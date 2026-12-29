//! The Claude Code adapter.
//!
//! Claude Code has no inbound service and no driver protocol. Everything here is
//! built from the three seams it does offer:
//!
//! - **Transcripts** (`~/.claude/projects/<slug>/<session>.jsonl`) are the record.
//!   Reading is a file read; there is nothing to ask.
//! - **Hooks** are the only way to observe a running session, and `PreToolUse` is
//!   the only one that can answer for the operator — it blocks until we reply.
//!   A hook, a child poll, and the disk refresh also publish new transcript rows
//!   as [`EngineEvent::RecordAppended`]. A file that already existed is seeded
//!   at its current sequence and is not replayed.
//! - **`claude -p`** starts a turn. One process per prompt: keeping one alive
//!   across turns means speaking a streaming-input protocol, which is a second
//!   contract to keep working across CLI versions.
//!
//! ### What "connected" means here
//!
//! There is no socket to hold, so the engine is always available. What matters is
//! whether a **UI is watching**: a hook that blocks for an approval nobody can
//! answer is worse than no hook at all, so `PreToolUse` only blocks while
//! [`ClaudeEngine::set_attended`] is true.
//!
//! ### Cancelling
//!
//! A `claude` process spawns children of its own. Killing the process group is
//! what actually stops the work; killing the direct child leaves a tool running.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant, SystemTime};

use agi_engine::{
    process_presence::{running as agent_process_running, AgentProcess},
    Answer, Engine, EngineError, EngineEvent, FrozenPromptSettings, PromptEngineTurnReceipt,
    PromptMode, PromptTurnObservation, PromptTurnReceipt,
};
use agi_protocol::domain::{
    ActivityEntry, ActivityKind, Interaction, InteractionKind, PermissionPreset, Record,
    RecordKind, Session, SessionKey,
};
use agi_protocol::engine::{Capabilities, EngineId};
use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::desktop;
use crate::frozen;
use crate::paths::{self, TranscriptFile};
use crate::transcript;

/// How long a hook may block waiting for the operator.
///
/// Claude Code gives a hook 60 s by default; staying under it means the answer
/// arrives before Claude Code gives up on us.
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(55);

/// How much of a transcript is read to guess its title.
const PEEK_BYTES: u64 = 64 * 1024;

/// How far back the title search walks when the head has no prompt in it.
///
/// Measured on a real home: transcripts run from 24 MB to 50 MB, and the tail of
/// one is entirely tool output for hundreds of kilobytes. A single fixed window
/// therefore finds nothing; walking back in chunks stops as soon as it finds the
/// most recent prompt, which is the title.
const PEEK_TAIL_BUDGET: u64 = 2 * 1024 * 1024;

/// One backward step of that walk.
const PEEK_TAIL_CHUNK: u64 = 128 * 1024;

/// How many sessions the list will read metadata for.
const LIST_LIMIT: usize = 300;

/// How long a frozen call waits for the CLI to acknowledge the frame and name
/// the turn on an assistant frame.
const FROZEN_ACCEPT_TIMEOUT: Duration = Duration::from_secs(30);

/// How long it waits for the acknowledged frame to appear in the transcript
/// under this engine's projects root.
const FROZEN_TRANSCRIPT_TIMEOUT: Duration = Duration::from_secs(5);

/// How often the transcript and the child are checked while waiting.
const FROZEN_POLL: Duration = Duration::from_millis(100);

/// How long a frozen call waits, after stdout closes, for the child watcher to
/// publish the terminal exit status.
///
/// stdout EOF and the child's exit are observed by two different tasks. The
/// reader can reach EOF while `watch_child` has not yet reaped the process, so
/// an immediate check would misclassify a real nonzero exit as an unknown turn.
const FROZEN_EXIT_TIMEOUT: Duration = Duration::from_secs(3);

/// What the operator decided, as the hook layer sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Allowed,
    Rejected,
}

/// One approval a hook is blocked on.
struct Pending {
    settle: oneshot::Sender<Outcome>,
    /// The transcript this approval belongs to, so a read-only desktop session
    /// cannot be answered through the CLI engine's approval path.
    session: Option<String>,
}

/// What the UI chose for a session, applied on the next prompt.
#[derive(Debug, Clone, Default)]
struct Overrides {
    model: Option<String>,
    permission_mode: Option<String>,
    reasoning_effort: Option<String>,
}

/// The durable identity of one frozen prompt.
#[derive(Debug, Clone)]
struct FrozenTurn {
    /// The CLI's own assistant identity, once an assistant frame named it.
    turn_id: Option<String>,
    turn_ended: bool,
    end_reason: Option<String>,
    /// Whether the watcher has observed the process terminate.
    ///
    /// This is published under the same lock that removes the child from
    /// `children`, so a reader that saw stdout EOF never has to depend on the
    /// child still being present in that map.
    exited: bool,
    /// The terminal status, when the watcher reaped it. `exited && status.is_none()`
    /// means the process is gone but its status is genuinely unknown; that must
    /// stay unknown rather than be mistaken for success.
    status: Option<std::process::ExitStatus>,
}

impl FrozenTurn {
    fn new() -> Self {
        Self {
            turn_id: None,
            turn_ended: false,
            end_reason: None,
            exited: false,
            status: None,
        }
    }
}

/// The engine receipt for a transcript row. The client message id is the
/// deterministic frame UUID; the turn id is the native assistant `message.id`.
fn engine_receipt(
    request_id: &str,
    message_id: &str,
    turn_id: &str,
    turn_ended: bool,
) -> PromptEngineTurnReceipt {
    PromptEngineTurnReceipt {
        request_id: request_id.to_string(),
        message_id: message_id.to_string(),
        turn_id: turn_id.to_string(),
        turn_ended,
    }
}

/// The full journal-shaped receipt for a transcript row.
///
/// Claude has no DSH journal, so the numeric `turn` stays absent rather than
/// inventing an ordering. The config is what the transcript itself proves: the
/// provider is Claude's own and the model is the one the assistant reported.
fn observed_receipt(
    request_id: &str,
    message_id: &str,
    receipt: &frozen::TranscriptReceipt,
) -> PromptTurnReceipt {
    PromptTurnReceipt {
        request_id: request_id.to_string(),
        message_id: message_id.to_string(),
        turn: None,
        turn_id: Some(receipt.turn_id.clone()),
        config: agi_engine::PromptTurnConfig {
            provider: Some("anthropic".to_string()),
            model: receipt.model.clone(),
            reasoning_effort: None,
            permission: None,
        },
        turn_ended: receipt.turn_ended,
        end_reason: receipt.end_reason.clone(),
    }
}

/// What the frozen child's stdout reader reports while the call waits.
enum FrozenEvent {
    Replay,
    Assistant {
        turn_id: String,
    },
    Result,
    Problem {
        code: String,
        message: String,
    },
    /// stdout closed. Until this point the CLI may still have been working;
    /// after it, no further frame can name the turn.
    Eof,
}

struct State {
    sessions: HashMap<String, Session>,
    /// Sessions hidden by `archive`; excluded from the live list but kept in
    /// the transcript store on disk.
    archived: HashSet<String>,
    /// Running `claude -p` children, by session id.
    children: HashMap<String, tokio::process::Child>,
    /// Sessions a hook says are mid-turn.
    ///
    /// Hooks are the only signal that covers a turn started in the operator's own
    /// terminal: the transcript cannot say "still running", it only stops being
    /// appended to. `UserPromptSubmit` opens this and `Stop` closes it.
    active: HashSet<String>,
    /// Sessions whose lifecycle hooks prove AGI Mizar is driving them.
    ///
    /// Distinct from `active`: a global `PreToolUse` can arrive for a session
    /// this app never saw start, and that must not become a phone notification.
    /// `SessionStart` / `UserPromptSubmit` add; `Stop` / `SessionEnd` remove.
    bridged: HashSet<String>,
    overrides: HashMap<String, Overrides>,
    /// One writer per session: a plain or frozen child owns it until exit.
    writers: HashSet<String>,
    /// Frozen turns by (session id, deterministic frame uuid).
    frozen: HashMap<(String, String), FrozenTurn>,
    /// Highest `seq` already published, or the silent seed for a transcript
    /// that was already on disk. [`ClaudeEngine::create`] stores 0 so the first
    /// turn, including a `turn/start` at byte offset 0, is live.
    emitted_seq: HashMap<String, i64>,
    /// `(len, mtime)` of the transcript last parsed. An unchanged pair skips
    /// the read.
    transcript_watermark: HashMap<String, (u64, Option<SystemTime>)>,
    /// `running` as of the last parse. Closing a turn synthesizes `turn/end`
    /// without a write, so a flip has to read again.
    transcript_running: HashMap<String, bool>,
}

impl State {
    fn new() -> Self {
        Self {
            sessions: HashMap::new(),
            archived: HashSet::new(),
            children: HashMap::new(),
            active: HashSet::new(),
            bridged: HashSet::new(),
            overrides: HashMap::new(),
            writers: HashSet::new(),
            frozen: HashMap::new(),
            emitted_seq: HashMap::new(),
            transcript_watermark: HashMap::new(),
            transcript_running: HashMap::new(),
        }
    }
}

/// The bridge's health and the sentence explaining it.
type BridgeHealth = (bool, Option<String>);

/// The Claude Code engine.
pub struct ClaudeEngine {
    events: broadcast::Sender<EngineEvent>,
    state: Mutex<State>,
    approvals: Mutex<HashMap<String, Pending>>,
    next_local: AtomicU64,
    /// Whether a UI is watching, which is what makes blocking on a hook safe.
    attended: AtomicBool,
    projects: PathBuf,
    binary: String,
    /// Whether the CLI behind `binary` was actually found at boot.
    ///
    /// Transcripts alone keep the list readable on a machine that never
    /// installed Claude Code, but they cannot start a session. The bridge lamp
    /// must not claim otherwise.
    binary_available: AtomicBool,
    /// Parsed transcripts, per file, so a fold reads only what changed.
    usage_cache: Mutex<agi_engine::usage::ScanCache>,
    /// Last answer to "are the hooks and their endpoint still there?".
    ///
    /// `status_of` is read by every snapshot and every engine event, and the
    /// answer only changes when the operator edits settings or installs the
    /// app. Five seconds keeps the lamp responsive without a file read per poll.
    bridge_cache: Mutex<Option<(Instant, BridgeHealth)>>,
    /// One live-record scan at a time, so a hook and a child poll cannot emit
    /// the same `seq` twice.
    record_sync: Mutex<()>,
    /// A weak handle to self, so a method taking `&self` can start a task that
    /// owns the engine. `Arc::new_cyclic` fills it in after construction.
    me: Weak<ClaudeEngine>,
    /// Live per-process Claude records. Test constructors default to an empty
    /// path so they never read the real `~/.claude/sessions`.
    sessions_dir: Mutex<PathBuf>,
    /// Claude Desktop `claude-code-sessions` roots. Test constructors default
    /// to empty so they never touch a real Desktop profile.
    desktop_roots: Mutex<Vec<PathBuf>>,
}

impl ClaudeEngine {
    /// Build the engine over a projects directory and a `claude` executable.
    pub fn new(projects: impl Into<PathBuf>, binary: impl Into<String>) -> Arc<Self> {
        let (events, _) = broadcast::channel(512);
        Arc::new_cyclic(|me| Self {
            events,
            state: Mutex::new(State::new()),
            approvals: Mutex::new(HashMap::new()),
            next_local: AtomicU64::new(1),
            attended: AtomicBool::new(false),
            projects: projects.into(),
            binary: binary.into(),
            binary_available: AtomicBool::new(true),
            usage_cache: Mutex::new(agi_engine::usage::ScanCache::new()),
            bridge_cache: Mutex::new(None),
            record_sync: Mutex::new(()),
            me: me.clone(),
            sessions_dir: Mutex::new(PathBuf::new()),
            desktop_roots: Mutex::new(Vec::new()),
        })
    }

    /// Build an adapter wired to this machine's `~/.claude` directories and
    /// Claude Desktop profile roots, using the discovered `claude` executable.
    pub fn for_local_binary(binary: impl Into<String>) -> Arc<Self> {
        let engine = Self::new(paths::projects_dir(), binary);
        engine.set_sessions_dir(paths::sessions_dir());
        engine.set_desktop_roots(desktop::session_roots());
        engine
    }

    /// Build over the real `~/.claude/projects` and a `claude` found on `PATH`.
    pub fn from_environment() -> Arc<Self> {
        let binary = std::env::var("AGI_CLAUDE_BIN").unwrap_or_else(|_| "claude".to_string());
        let engine = Self::for_local_binary(binary);
        // This constructor is the boot path's "no executable was found" arm.
        // Transcripts make the list readable; they do not make the bridge.
        engine.binary_available.store(false, Ordering::Relaxed);
        engine
    }

    /// Point live-state checks at a custom `sessions/` directory (tests).
    pub fn set_sessions_dir(&self, dir: impl Into<PathBuf>) {
        *self
            .sessions_dir
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = dir.into();
    }

    /// Point sidebar-card sync at custom `claude-code-sessions` roots (tests).
    pub fn set_desktop_roots(&self, roots: Vec<PathBuf>) {
        *self
            .desktop_roots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = roots;
    }

    /// Point sidebar-card sync at one custom `claude-code-sessions` root (tests).
    pub fn set_desktop_root(&self, root: impl Into<PathBuf>) {
        self.set_desktop_roots(vec![root.into()]);
    }

    fn sessions_dir(&self) -> PathBuf {
        self.sessions_dir
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn desktop_roots(&self) -> Vec<PathBuf> {
        self.desktop_roots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Tell the engine whether a UI is watching.
    pub fn set_attended(&self, attended: bool) {
        self.attended.store(attended, Ordering::Relaxed);
    }

    /// Whether the hook bridge is installed, reachable, and backed by a running
    /// Claude Code process.
    ///
    /// The facts a phone needs before it can say "this agent is ready": Claude
    /// Code is told to call us, the CLI exists, the endpoint the hook shim reads
    /// is published by a running AGI Mizar, and a `claude` process is actually
    /// running. The last one is the operator's "opened the agent" signal; the
    /// first three alone would light the lamp for an installation nobody is
    /// using. None of them depends on a turn, which is what makes the lamp
    /// persistent while the agent sits idle.
    fn bridge_health(&self) -> BridgeHealth {
        let now = Instant::now();
        if let Some((at, health)) = &*self
            .bridge_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
        {
            if now.duration_since(*at) < Duration::from_secs(5) {
                return health.clone();
            }
        }

        let installed = crate::installer::installed_count(&paths::settings_path()).unwrap_or(0);
        let endpoint = paths::hook_endpoint_path().is_file();
        let binary = Path::new(&self.binary);
        let binary_ok = self.binary_available.load(Ordering::Relaxed)
            && (!binary.is_absolute() || binary.is_file());
        let health = if installed < crate::installer::HOOK_EVENTS.len() {
            (
                false,
                Some(format!(
                    "Claude Code hooks: {installed}/{}",
                    crate::installer::HOOK_EVENTS.len()
                )),
            )
        } else if !endpoint {
            (
                false,
                Some("the AGI Mizar hook endpoint is missing".to_string()),
            )
        } else if !binary_ok {
            (
                false,
                Some(format!("claude was not found at {}", self.binary)),
            )
        } else if !agent_process_running(AgentProcess::Claude) {
            // Hooks installed and the endpoint reachable is not the same as
            // Claude Code being open. The operator asked the lamp to mean
            // "the agent is running and bridged", not "the agent is installed".
            (false, Some("Claude Code is not running".to_string()))
        } else {
            (true, Some("Claude Code hooks are installed".to_string()))
        };
        *self
            .bridge_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((now, health.clone()));
        health
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn approvals(&self) -> MutexGuard<'_, HashMap<String, Pending>> {
        self.approvals
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn emit(&self, event: EngineEvent) {
        let _ = self.events.send(event);
    }

    /// The transcript file for a session, when it exists.
    fn transcript_of(&self, session_id: &str) -> Option<TranscriptFile> {
        paths::list_transcripts(&self.projects)
            .into_iter()
            .find(|file| file.session_id == session_id)
    }

    /// Re-read the session list.
    fn refresh_sessions(&self) -> Vec<Session> {
        let running: Vec<String> = {
            let state = self.state();
            state
                .children
                .keys()
                .chain(state.active.iter())
                .cloned()
                .collect()
        };
        let mut sessions = Vec::new();
        let archived: HashSet<String> = self.state().archived.clone();
        let sessions_dir = self.sessions_dir();
        let desktop_roots = self.desktop_roots();
        // The desktop Code tab writes the same transcripts, with a title and a
        // model the transcript's first line may not have. Reading its metadata
        // is what lets the row say "Claude 桌面" instead of guessing from a path.
        let desktop = desktop::by_cli_session(desktop::read_from_roots(&desktop_roots));
        let live_states = desktop::live_desktop_states(&sessions_dir);

        for file in paths::list_transcripts(&self.projects)
            .into_iter()
            .take(LIST_LIMIT)
        {
            if archived.contains(&file.session_id) {
                continue;
            }
            let gui = desktop.get(&file.session_id);
            if gui.is_some_and(|card| card.is_archived) {
                continue;
            }
            let meta = peek(&file.path);
            let mut session = Session::bare(
                SessionKey::new(EngineId::Claude, &file.session_id),
                file.mtime,
            );
            session.cwd = meta.cwd;
            session.title = meta.custom_title.or(meta.title);
            session.model = meta.model;
            let live = live_states
                .get(&file.session_id)
                .copied()
                .unwrap_or_default();
            session.running = running.contains(&file.session_id) || live.running;
            session.turns = meta.turns;
            if let Some(gui) = gui {
                session.source = Some("claude_desktop".to_string());
                session.title = gui.title.clone().or(session.title);
                session.cwd = gui.cwd.clone().or(session.cwd);
                session.model = gui.model.clone().or(session.model);
                session.turns = session.turns.max(gui.completed_turns);
            }
            sessions.push(session);
        }

        {
            let mut state = self.state();
            let known: Vec<String> = state.sessions.keys().cloned().collect();
            for session in &sessions {
                state
                    .sessions
                    .insert(session.key.id.clone(), session.clone());
            }
            for id in known {
                if sessions.iter().any(|session| session.key.id == id) {
                    continue;
                }
                // A session minted by `create` has no file yet. Keep its zero
                // cursor so the first turn is not mistaken for cold history
                // when the transcript appears.
                let pending_create = state.emitted_seq.get(&id).copied() == Some(0)
                    && !state.transcript_watermark.contains_key(&id);
                state.sessions.remove(&id);
                if !pending_create {
                    state.emitted_seq.remove(&id);
                    state.transcript_watermark.remove(&id);
                    state.transcript_running.remove(&id);
                }
            }
        }

        sessions
    }

    /// Re-read the transcript directory and desktop metadata, then announce
    /// only the rows that actually changed.
    ///
    /// Hooks cover a running Claude Code turn, but a Claude desktop Code session
    /// that nobody prompts through the phone still has to appear (and later go
    /// quiet) without a hook. A small poll is the honest fallback: file reads,
    /// no socket, no invented running state.
    pub fn refresh_from_disk(&self) {
        let before = self.state().sessions.clone();
        let sessions = self.refresh_sessions();
        let after = self.state().sessions.clone();
        for session in sessions {
            let id = &session.key.id;
            let changed = before.get(id) != Some(&session);
            let unseen = !self.state().emitted_seq.contains_key(id);
            // A cold session that is already seeded stays on disk. Running and
            // just-changed rows publish whatever was appended since the cursor.
            if session.running || changed || unseen {
                self.sync_live_records(id, false);
            }
            if changed {
                self.emit(EngineEvent::SessionUpdated(session));
            }
        }
        for id in before.keys() {
            if !after.contains_key(id) {
                self.emit(EngineEvent::SessionRemoved(SessionKey::new(
                    EngineId::Claude,
                    id.clone(),
                )));
            }
        }
    }

    /// Publish transcript rows whose `seq` is past this session's cursor.
    ///
    /// `force` re-reads even when the file's size and mtime are unchanged. The
    /// read is also repeated when `running` flips, because `turn/end` and the
    /// final assistant message are synthesized from that flag. The first time a
    /// transcript is seen, and the session was not minted by [`Self::create`],
    /// the cursor is set to the current maximum and nothing is emitted.
    fn sync_live_records(&self, session_id: &str, force: bool) {
        let _gate = self
            .record_sync
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let Some(file) = self.transcript_of(session_id) else {
            return;
        };
        let Ok(metadata) = std::fs::metadata(&file.path) else {
            return;
        };
        let stamp = (metadata.len(), metadata.modified().ok());
        let live_running = desktop::live_desktop_state(&self.sessions_dir(), session_id).running;
        let running = {
            let state = self.state();
            state.children.contains_key(session_id)
                || state.active.contains(session_id)
                || live_running
        };
        let (cursor, has_watermark, previous_running) = {
            let state = self.state();
            let cursor = state.emitted_seq.get(session_id).copied();
            let same_file = state.transcript_watermark.get(session_id) == Some(&stamp);
            let same_running = state.transcript_running.get(session_id).copied() == Some(running);
            if !force && cursor.is_some() && same_file && same_running {
                return;
            }
            (
                cursor,
                state.transcript_watermark.contains_key(session_id),
                state.transcript_running.get(session_id).copied(),
            )
        };

        let Ok(text) = std::fs::read_to_string(&file.path) else {
            return;
        };
        let parsed = transcript::parse(&text, running);

        // Cold history is not a live event. An empty file is not history: the
        // cursor stays at 0 so the first real rows still emit.
        if cursor.is_none() {
            let mut state = self.state();
            if parsed.records.is_empty() {
                state.emitted_seq.insert(session_id.to_string(), 0);
                state
                    .transcript_running
                    .insert(session_id.to_string(), running);
                return;
            }
            let seed = parsed
                .records
                .iter()
                .map(|record| record.seq)
                .max()
                .unwrap_or(0);
            state.emitted_seq.insert(session_id.to_string(), seed);
            state
                .transcript_watermark
                .insert(session_id.to_string(), stamp);
            state
                .transcript_running
                .insert(session_id.to_string(), running);
            return;
        }

        let cursor = cursor.unwrap_or(0);
        // `create` stores 0 and no watermark. `seq == 0` is the turn/start at
        // byte 0; a strict `>` would drop it.
        let origin_open = cursor == 0 && !has_watermark;
        let mut seen = HashSet::new();
        let mut fresh = Vec::new();
        for record in &parsed.records {
            let past_cursor = record.seq > cursor || (origin_open && record.seq == 0);
            if past_cursor && seen.insert(record.seq) {
                fresh.push(record.clone());
            }
        }
        // Closing the turn adds the assistant message and `turn/end` on seqs
        // that may sit below a tool slot already published from the same line.
        if let Some(was_running) = previous_running {
            if was_running != running {
                let prior = transcript::parse(&text, was_running);
                let prior_seqs: HashSet<i64> =
                    prior.records.iter().map(|record| record.seq).collect();
                for record in &parsed.records {
                    if !prior_seqs.contains(&record.seq) && seen.insert(record.seq) {
                        fresh.push(record.clone());
                    }
                }
            }
        }
        fresh.sort_by_key(|record| record.seq);
        let new_cursor = fresh
            .last()
            .map(|record| record.seq)
            .unwrap_or(cursor)
            .max(cursor);

        {
            let mut state = self.state();
            state.emitted_seq.insert(session_id.to_string(), new_cursor);
            // Leave the watermark unset while a created session is still empty,
            // so the first append is still the origin (and still includes seq 0).
            let still_open = origin_open && parsed.records.is_empty();
            if !still_open {
                state
                    .transcript_watermark
                    .insert(session_id.to_string(), stamp);
            }
            state
                .transcript_running
                .insert(session_id.to_string(), running);
        }

        if fresh.is_empty() {
            return;
        }
        let key = SessionKey::new(EngineId::Claude, session_id);
        for record in fresh {
            self.emit(EngineEvent::RecordAppended {
                session: key.clone(),
                record,
            });
        }
    }

    /// Whether this transcript belongs to Claude Desktop's Code tab.
    fn is_desktop_session(&self, session: &SessionKey) -> bool {
        self.state()
            .sessions
            .get(&session.id)
            .and_then(|row| row.source.as_deref())
            == Some("claude_desktop")
    }

    /// Refuse only while Claude Desktop is actively running a turn for this
    /// session. An idle or closed Desktop session is fully controllable here.
    fn reject_if_desktop_running(&self, session: &SessionKey) -> Result<(), EngineError> {
        let live = desktop::live_desktop_state(&self.sessions_dir(), &session.id);
        let external_active = {
            let state = self.state();
            state.active.contains(&session.id) && !state.children.contains_key(&session.id)
        };
        if live.running || external_active {
            return Err(EngineError::Upstream {
                code: "DESKTOP_TURN_RUNNING".to_string(),
                message: "Claude Desktop is currently running a turn in this session. Watch live progress here and send once it finishes.".to_string(),
                details: None,
            });
        }
        Ok(())
    }

    /// Claim the single writer slot for a session.
    ///
    /// The plain and frozen paths share this slot: Claude Code has one process
    /// per session, so a second child would race the first transcript.
    fn claim_writer(&self, session_id: &str) -> Result<(), EngineError> {
        let mut state = self.state();
        if state.writers.contains(session_id) || state.children.contains_key(session_id) {
            return Err(EngineError::Upstream {
                code: "WRITER_HELD".to_string(),
                message: "this session is already running a turn".to_string(),
                details: None,
            });
        }
        state.writers.insert(session_id.to_string());
        Ok(())
    }

    fn release_writer(&self, session_id: &str) {
        self.state().writers.remove(session_id);
    }

    fn remember_frozen(&self, session_id: &str, frame_uuid: &str) {
        self.state()
            .frozen
            .entry((session_id.to_string(), frame_uuid.to_string()))
            .or_insert_with(FrozenTurn::new);
    }

    fn frozen_turn(&self, session_id: &str, frame_uuid: &str) -> Option<FrozenTurn> {
        self.state()
            .frozen
            .get(&(session_id.to_string(), frame_uuid.to_string()))
            .cloned()
    }

    fn record_frozen_assistant(&self, session_id: &str, frame_uuid: &str, turn_id: &str) {
        let mut state = self.state();
        if let Some(turn) = state
            .frozen
            .get_mut(&(session_id.to_string(), frame_uuid.to_string()))
        {
            if turn.turn_id.is_none() {
                turn.turn_id = Some(turn_id.to_string());
            }
        }
    }

    fn record_frozen_result(&self, session_id: &str, frame_uuid: &str, end_reason: Option<String>) {
        let mut state = self.state();
        if let Some(turn) = state
            .frozen
            .get_mut(&(session_id.to_string(), frame_uuid.to_string()))
        {
            turn.turn_ended = true;
            if turn.end_reason.is_none() {
                turn.end_reason = end_reason;
            }
        }
    }

    /// Wait a bounded interval for the watcher to publish the terminal state.
    ///
    /// Returns the recorded status when the process is known to have exited
    /// (which may itself be `None` when the status could not be reaped), or
    /// `None` when the watcher has not published anything in time. The caller
    /// must treat both `None` cases as unknown, never as success.
    async fn await_frozen_exit(
        &self,
        session_id: &str,
        frame_uuid: &str,
    ) -> Option<Option<std::process::ExitStatus>> {
        let deadline = tokio::time::Instant::now() + FROZEN_EXIT_TIMEOUT;
        loop {
            if let Some(turn) = self.frozen_turn(session_id, frame_uuid) {
                if turn.exited {
                    return Some(turn.status);
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(FROZEN_POLL).await;
        }
    }

    /// Read the durable receipt from the transcript, off the async runtime.
    ///
    /// A missing transcript is `Absent`, not an error: the operation may never
    /// have reached the engine. An unreadable or malformed transcript is also
    /// unknown, which is why the parse errors are folded into `Absent` here and
    /// the caller must not turn that into success.
    async fn lookup_frozen(&self, session_id: &str, frame_uuid: &str) -> frozen::TranscriptLookup {
        let Some(file) = self.transcript_of(session_id) else {
            return frozen::TranscriptLookup::Absent;
        };
        let path = file.path;
        let session = session_id.to_string();
        let frame_uuid = frame_uuid.to_string();
        tokio::task::spawn_blocking(move || {
            frozen::transcript_lookup(&path, &session, &frame_uuid)
                .unwrap_or(frozen::TranscriptLookup::Absent)
        })
        .await
        .unwrap_or(frozen::TranscriptLookup::Absent)
    }

    /// Watch one child until it exits, then release the session.
    ///
    /// The terminal state is published in the same critical section that
    /// removes the child: `stdout` EOF may be observed first, and the reader
    /// must be able to classify a nonzero exit without finding the child.
    fn watch_child(&self, session_id: String, frozen_key: Option<(String, String)>) {
        let Some(engine) = self.me.upgrade() else {
            return;
        };
        tokio::spawn(async move {
            loop {
                let exited = {
                    let mut state = engine.state();
                    let outcome = match state.children.get_mut(&session_id) {
                        Some(child) => match child.try_wait() {
                            Ok(Some(status)) => Some(Some(status)),
                            Ok(None) => None,
                            // The process is gone but its status cannot be
                            // reaped. Publish "exited, unknown" rather than
                            // inventing success.
                            Err(_) => Some(None),
                        },
                        None => Some(None),
                    };
                    if let Some(status) = outcome {
                        state.children.remove(&session_id);
                        if let Some(key) = &frozen_key {
                            if let Some(turn) = state.frozen.get_mut(key) {
                                turn.exited = true;
                                if turn.status.is_none() {
                                    turn.status = status;
                                }
                                if !turn.turn_ended {
                                    turn.turn_ended = true;
                                    turn.end_reason = Some("process_exit".to_string());
                                }
                            }
                        }
                        state.writers.remove(&session_id);
                        state.bridged.remove(&session_id);
                        true
                    } else {
                        false
                    }
                };
                if exited {
                    break;
                }
                // The transcript is appended while the child runs. An unchanged
                // file is one stat inside `sync_live_records`.
                engine.sync_live_records(&session_id, false);
                tokio::time::sleep(Duration::from_millis(350)).await;
            }
            // The child is already out of `children`, so this parse sees the
            // turn as finished and publishes `turn/end`.
            engine.sync_live_records(&session_id, true);
            engine.refresh_sessions();
            engine.touch(&session_id);
            engine.sync_desktop_card(&session_id, None, None).await;
        });
    }

    /// Mirror this session into Claude Desktop's `local_*.json` sidebar card.
    ///
    /// Best-effort: a machine without Claude Desktop has no account directory
    /// and that is not an error. When an existing Desktop window is attached,
    /// a non-creation update appends one non-intrusive notice because the open
    /// window only picks up refreshes after a restart.
    async fn sync_desktop_card(
        &self,
        session_id: &str,
        title_override: Option<String>,
        is_archived: Option<bool>,
    ) {
        let roots = self.desktop_roots();
        if roots.is_empty() {
            return;
        }
        let row = self.state().sessions.get(session_id).cloned();
        let file = self.transcript_of(session_id);
        let meta = file.as_ref().map(|file| peek(&file.path));
        let cwd = row
            .as_ref()
            .and_then(|session| session.cwd.clone())
            .or_else(|| meta.as_ref().and_then(|meta| meta.cwd.clone()))
            .unwrap_or_default();
        let title = title_override
            .or_else(|| row.as_ref().and_then(|session| session.title.clone()))
            .or_else(|| {
                meta.as_ref()
                    .and_then(|meta| meta.custom_title.clone().or_else(|| meta.title.clone()))
            });
        let model = row
            .as_ref()
            .and_then(|session| session.model.clone())
            .or_else(|| meta.as_ref().and_then(|meta| meta.model.clone()));
        let now = now_ms();
        let last_activity_at = now
            .max(row.as_ref().map(|session| session.updated_at).unwrap_or(0))
            .max(file.as_ref().map(|file| file.mtime).unwrap_or(0));
        let last_assistant_uuid = file
            .as_ref()
            .and_then(|file| latest_assistant_uuid(&file.path));
        let update = desktop::DesktopCardSync {
            cli_session_id: session_id.to_string(),
            cwd,
            title,
            model,
            last_activity_at,
            last_assistant_uuid,
            is_archived,
        };
        let sessions_dir = self.sessions_dir();
        let id = session_id.to_string();
        let result = tokio::task::spawn_blocking(move || {
            let outcome = desktop::sync_session_card(&roots, &update);
            let attached = desktop::live_desktop_state(&sessions_dir, &id)
                .attached_pid
                .is_some();
            (outcome, attached)
        })
        .await;
        match result {
            Ok((Ok(outcome), true)) if !outcome.created => {
                self.emit(EngineEvent::Notice {
                    level: "info".to_string(),
                    message: "Updated a Claude Desktop session; restart Claude if its window shows stale content."
                        .to_string(),
                });
            }
            Ok((Err(error), _)) => tracing::debug!("desktop card sync skipped: {error}"),
            _ => {}
        }
    }

    /// Drain a frozen child's stdout, record its facts, and stop at EOF.
    ///
    /// `expected_model` and `expected_permission` are the frozen settings this
    /// run asked for. The CLI's `system/init` frame reports what it actually
    /// adopted, so accepting a turn without a matching init frame would only
    /// prove the flags were parsed, not that they took effect.
    fn read_frozen_stdout(
        &self,
        session_id: String,
        frame_uuid: String,
        expected_model: String,
        expected_permission: String,
        stdout: tokio::process::ChildStdout,
        events: mpsc::UnboundedSender<FrozenEvent>,
    ) {
        let Some(engine) = self.me.upgrade() else {
            return;
        };
        tokio::spawn(async move {
            use tokio::io::AsyncBufReadExt;
            let mut lines = tokio::io::BufReader::new(stdout).lines();
            let mut init_seen = false;
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(frame) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                match frozen::classify_frame(&frame, &frame_uuid) {
                    frozen::FrameKind::Init {
                        model,
                        permission_mode,
                        session_id: found,
                    } => {
                        if found.as_deref().is_some_and(|id| id != session_id) {
                            let _ = events.send(FrozenEvent::Problem {
                                code: "CLAUDE_FROZEN_SESSION_MISMATCH".to_string(),
                                message: "the CLI initialised a different session".to_string(),
                            });
                            continue;
                        }
                        if model.as_deref() != Some(expected_model.as_str()) {
                            let _ = events.send(FrozenEvent::Problem {
                                code: "CLAUDE_FROZEN_MODEL_NOT_ADOPTED".to_string(),
                                message: format!(
                                    "the CLI initialised the model {model:?}, not {expected_model:?}"
                                ),
                            });
                            continue;
                        }
                        if permission_mode.as_deref() != Some(expected_permission.as_str()) {
                            let _ = events.send(FrozenEvent::Problem {
                                code: "CLAUDE_FROZEN_PERMISSION_NOT_ADOPTED".to_string(),
                                message: format!(
                                    "the CLI initialised the permission mode {permission_mode:?}, not {expected_permission:?}"
                                ),
                            });
                            continue;
                        }
                        init_seen = true;
                    }
                    frozen::FrameKind::Replay { session_id: found } => {
                        if found.as_deref().is_some_and(|id| id != session_id) {
                            let _ = events.send(FrozenEvent::Problem {
                                code: "CLAUDE_FROZEN_SESSION_MISMATCH".to_string(),
                                message: "the CLI acknowledged a different session".to_string(),
                            });
                        } else {
                            let _ = events.send(FrozenEvent::Replay);
                        }
                    }
                    frozen::FrameKind::Assistant {
                        turn_id,
                        session_id: found,
                    } => {
                        if !init_seen {
                            let _ = events.send(FrozenEvent::Problem {
                                code: "CLAUDE_FROZEN_INIT_MISSING".to_string(),
                                message:
                                    "the CLI named a turn without adopting the frozen settings"
                                        .to_string(),
                            });
                            continue;
                        }
                        if found.as_deref().is_some_and(|id| id != session_id) {
                            let _ = events.send(FrozenEvent::Problem {
                                code: "CLAUDE_FROZEN_SESSION_MISMATCH".to_string(),
                                message: "the CLI answered under a different session".to_string(),
                            });
                            continue;
                        }
                        engine.record_frozen_assistant(&session_id, &frame_uuid, &turn_id);
                        let _ = events.send(FrozenEvent::Assistant { turn_id });
                    }
                    frozen::FrameKind::Result {
                        end_reason,
                        session_id: found,
                    } => {
                        if found.as_deref().is_some_and(|id| id != session_id) {
                            let _ = events.send(FrozenEvent::Problem {
                                code: "CLAUDE_FROZEN_SESSION_MISMATCH".to_string(),
                                message: "the CLI finished a different session".to_string(),
                            });
                            continue;
                        }
                        engine.record_frozen_result(&session_id, &frame_uuid, end_reason.clone());
                        let _ = events.send(FrozenEvent::Result);
                    }
                    frozen::FrameKind::Other => {}
                }
            }
            // stdout closed. The caller must stop waiting for a native turn id
            // and report the operation as unknown/pending, never success.
            let _ = events.send(FrozenEvent::Eof);
        });
    }

    /// Start, acknowledge, and confirm one frozen durable prompt.
    async fn run_frozen(
        self: &Arc<Self>,
        session: &SessionKey,
        text: &str,
        operation_id: &str,
        settings: &FrozenPromptSettings,
    ) -> Result<PromptEngineTurnReceipt, EngineError> {
        let frame_uuid = frozen::frame_uuid(operation_id);

        // A retry must never start a second child. Chrome state only proves the
        // operation was submitted; the transcript is what can prove its turn.
        let already_submitted = self.frozen_turn(&session.id, &frame_uuid).is_some();

        let existing = self.transcript_of(session.raw());
        // Presence in the session cache is what lets `reject_if_desktop_running`
        // classify the owner. A transcript on disk alone does not say whether
        // the CLI or Claude Desktop's GUI wrote it, so it cannot authorise a
        // new child.
        let known_session = self.state().sessions.contains_key(&session.id);
        if existing.is_none() && !known_session {
            return Err(EngineError::UnknownSession(session.clone()));
        }
        frozen::validate_settings(settings)?;

        match self.lookup_frozen(&session.id, &frame_uuid).await {
            frozen::TranscriptLookup::Observed(observed) => {
                // The operation completed before this engine object existed, or
                // before a retry: adopt the durable row instead of resubmitting.
                self.remember_frozen(&session.id, &frame_uuid);
                let receipt = engine_receipt(
                    operation_id,
                    &frame_uuid,
                    &observed.turn_id,
                    observed.turn_ended,
                );
                self.record_frozen_assistant(&session.id, &frame_uuid, &observed.turn_id);
                self.record_frozen_result(&session.id, &frame_uuid, observed.end_reason.clone());
                return Ok(receipt);
            }
            frozen::TranscriptLookup::Pending => {
                return Err(frozen::error(
                    "CLAUDE_FROZEN_OPERATION_PENDING",
                    "the transcript already holds this operation's user row without a turn",
                ))
            }
            frozen::TranscriptLookup::Absent => {
                if already_submitted {
                    return Err(frozen::error(
                        "CLAUDE_FROZEN_OPERATION_PENDING",
                        "this operation was already submitted and has no confirmed transcript row",
                    ));
                }
                // The transcript exists (the UnknownSession check above only
                // passes when it does) but this engine object has no metadata
                // for it. That is the fresh-restart shape: the row may belong
                // to Claude Desktop or the native GUI, and spawning `claude -p`
                // would race that owner. Only a session whose metadata was
                // loaded (or one minted by `create`) may start a child here.
                if !known_session {
                    return Err(frozen::error(
                        "CLAUDE_FROZEN_SESSION_UNVERIFIED",
                        "the transcript exists but this engine has no session metadata to prove its owner",
                    ));
                }
            }
        }

        self.claim_writer(&session.id)?;

        let mut command = agi_platform::command(Path::new(&self.binary));
        command
            .args(frozen::launch_args(
                session.raw(),
                existing.is_some(),
                settings,
            ))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        if let Some(cwd) = self
            .state()
            .sessions
            .get(&session.id)
            .and_then(|session| session.cwd.clone())
        {
            command.current_dir(cwd);
        }

        self.state().bridged.insert(session.id.clone());
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                self.state().bridged.remove(&session.id);
                self.release_writer(&session.id);
                return Err(EngineError::upstream(format!(
                    "could not start {}: {error}",
                    self.binary
                )));
            }
        };

        // Exactly one frame, then EOF: closing stdin is what tells the CLI to
        // finish this turn and exit instead of waiting for another prompt.
        if let Some(mut stdin) = child.stdin.take() {
            use tokio::io::AsyncWriteExt;
            let frame = frozen::user_frame(session.raw(), &frame_uuid, text);
            if let Err(error) = stdin.write_all(frame.as_bytes()).await {
                let _ = child.start_kill();
                self.release_writer(&session.id);
                return Err(EngineError::upstream(format!(
                    "could not send the frozen prompt: {error}"
                )));
            }
            let _ = stdin.shutdown().await;
        }

        let stdout = child.stdout.take();
        let stderr_tail = Arc::new(Mutex::new(String::new()));
        if let Some(mut stderr) = child.stderr.take() {
            let stderr_tail = Arc::clone(&stderr_tail);
            tokio::spawn(async move {
                use tokio::io::AsyncReadExt;
                let mut text = String::new();
                let _ = stderr.read_to_string(&mut text).await;
                if !text.trim().is_empty() {
                    tracing::debug!("claude frozen stderr: {}", text.trim());
                    let mut tail = stderr_tail.lock().unwrap_or_else(|p| p.into_inner());
                    *tail = text.chars().take(4000).collect();
                }
            });
        }

        {
            let mut state = self.state();
            state.children.insert(session.id.clone(), child);
            state.bridged.insert(session.id.clone());
        }
        self.remember_frozen(&session.id, &frame_uuid);
        self.watch_child(
            session.id.clone(),
            Some((session.id.clone(), frame_uuid.clone())),
        );

        let (events, mut receiver) = mpsc::unbounded_channel();
        match stdout {
            Some(stdout) => self.read_frozen_stdout(
                session.id.clone(),
                frame_uuid.clone(),
                settings.model.clone(),
                settings.permission.clone(),
                stdout,
                events,
            ),
            None => {
                return Err(EngineError::upstream(
                    "the CLI did not expose a stdout stream",
                ))
            }
        }

        let deadline = tokio::time::Instant::now() + FROZEN_ACCEPT_TIMEOUT;
        let mut turn_id = None;
        while turn_id.is_none() {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, receiver.recv()).await {
                Ok(Some(FrozenEvent::Assistant { turn_id: found })) => {
                    turn_id = Some(found);
                }
                Ok(Some(FrozenEvent::Problem { code, message })) => {
                    return Err(EngineError::Upstream {
                        code,
                        message,
                        details: None,
                    })
                }
                // A result before an assistant means the CLI finished a turn it
                // never named on this operation. Waiting for another frame
                // would turn that partial outcome into a timeout.
                Ok(Some(FrozenEvent::Result | FrozenEvent::Eof)) | Ok(None) => break,
                Ok(Some(FrozenEvent::Replay)) => {}
                Err(_) => break,
            }
        }

        let Some(turn_id) = turn_id else {
            // A child that already exited unsuccessfully is an upstream error,
            // not merely an unnamed turn. A clean EOF without an assistant is
            // partial/unknown. Neither may become a receipt.
            //
            // stdout EOF can arrive before `watch_child` reaps the process and
            // removes the child, so consult the terminal state the watcher
            // publishes rather than the `children` map. Waiting is bounded: an
            // exit that never becomes known stays unknown below.
            match self.await_frozen_exit(&session.id, &frame_uuid).await {
                Some(Some(status)) if !status.success() => {
                    let stderr = stderr_tail
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .clone();
                    return Err(frozen::error(
                        "CLAUDE_FROZEN_UPSTREAM_EXIT",
                        format!("Claude Code exited with {status}: {}", stderr.trim()),
                    ));
                }
                _ => {}
            }
            return Err(frozen::error(
                "CLAUDE_FROZEN_TURN_UNAVAILABLE",
                "Claude Code did not name the turn before its output ended",
            ));
        };

        // Adopt only a transcript under this engine's projects root, and only
        // when it contains the exact client uuid this operation wrote.
        let transcript_deadline = tokio::time::Instant::now() + FROZEN_TRANSCRIPT_TIMEOUT;
        let mut observed = None;
        while tokio::time::Instant::now() < transcript_deadline {
            match self.lookup_frozen(&session.id, &frame_uuid).await {
                frozen::TranscriptLookup::Observed(receipt) => {
                    observed = Some(receipt);
                    break;
                }
                frozen::TranscriptLookup::Pending => {}
                frozen::TranscriptLookup::Absent => {}
            }
            tokio::time::sleep(FROZEN_POLL).await;
        }
        let Some(observed) = observed else {
            return Err(frozen::error(
                "CLAUDE_FROZEN_TRANSCRIPT_UNCONFIRMED",
                "the frozen prompt was sent but its transcript row was not confirmed",
            ));
        };
        if observed.turn_id != turn_id {
            return Err(frozen::error(
                "CLAUDE_FROZEN_TURN_MISMATCH",
                "the stream and the transcript disagree on the turn identity",
            ));
        }

        let receipt = engine_receipt(
            operation_id,
            &frame_uuid,
            &observed.turn_id,
            observed.turn_ended,
        );
        if let Some(turn) = self
            .state()
            .frozen
            .get_mut(&(session.id.clone(), frame_uuid))
        {
            turn.turn_id = Some(receipt.turn_id.clone());
            turn.turn_ended = receipt.turn_ended;
            if turn.end_reason.is_none() {
                turn.end_reason = observed.end_reason;
            }
        }
        Ok(receipt)
    }

    /// Tell the UI that one session's row changed.
    fn touch(&self, session_id: &str) {
        let session = {
            let mut state = self.state();
            let Some(session) = state.sessions.get_mut(session_id) else {
                return;
            };
            session.updated_at = now_ms();
            session.clone()
        };
        self.emit(EngineEvent::SessionUpdated(session));
    }

    /// Handle one hook invocation.
    ///
    /// Returns the JSON Claude Code should read from the hook's stdout, or `None`
    /// when the hook has nothing to say. A hook that returns nothing is a hook
    /// that let Claude Code decide — which is what every failure here does.
    pub async fn handle_hook(&self, event: &str, payload: &Value) -> Option<Value> {
        let session = payload
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::to_string);

        // `PreToolUse` may block for the operator. Publish rows that are already
        // on disk before that wait; the lifecycle flag is unchanged by this hook.
        if event == "PreToolUse" {
            if let Some(id) = &session {
                self.sync_live_records(id, false);
            }
            return self.pre_tool_use(payload, session).await;
        }

        match event {
            // Everything else is a hint that a row changed. The transcript is
            // the truth; this only decides when to look at it again — and, for
            // the two lifecycle hooks, whether the turn is still open.
            // A session starting is not enough to prove AGI Mizar is driving
            // it: a global `PreToolUse` from an unrelated process may share the
            // same Claude install. A submitted prompt is the lifecycle event
            // that says this session is ours. AGI's own `claude -p` children
            // are marked by `run_prompt`/the frozen path instead.
            "SessionStart" => {
                if let Some(id) = &session {
                    self.state().active.insert(id.clone());
                }
                if let Some(id) = &session {
                    self.refresh_sessions();
                    self.touch(id);
                }
            }
            "UserPromptSubmit" => {
                if let Some(id) = &session {
                    let mut state = self.state();
                    state.active.insert(id.clone());
                    state.bridged.insert(id.clone());
                }
                if let Some(id) = &session {
                    self.refresh_sessions();
                    self.touch(id);
                }
            }
            "Stop" | "SessionEnd" => {
                if let Some(id) = &session {
                    let mut state = self.state();
                    state.active.remove(id);
                    state.bridged.remove(id);
                }
                if let Some(id) = &session {
                    self.refresh_sessions();
                    self.touch(id);
                }
            }
            "PostToolUse" | "SubagentStop" | "Notification" | "PreCompact" => {
                if let Some(id) = &session {
                    self.refresh_sessions();
                    self.touch(id);
                }
            }
            _ => {}
        }
        if let Some(id) = &session {
            self.sync_live_records(id, false);
        }
        None
    }

    /// The one hook that can answer for the operator.
    async fn pre_tool_use(&self, payload: &Value, session: Option<String>) -> Option<Value> {
        // A Desktop GUI turn that this engine is not driving keeps its own
        // approval dialog. When AGI Mizar spawned the child for an idle Desktop
        // session, approvals do come to the phone.
        if let Some(id) = &session {
            let driven_by_child = self.state().children.contains_key(id);
            let skip_for_desktop_gui = !driven_by_child
                && self.is_desktop_session(&SessionKey::new(EngineId::Claude, id));
            if skip_for_desktop_gui {
                return None;
            }
        }
        // Nobody is watching: blocking for a decision nobody can make would stall
        // the operator's own terminal.
        if !self.attended.load(Ordering::Relaxed) {
            return None;
        }

        // Only when Claude Code was going to ask anyway. In `acceptEdits` the
        // operator already approved edits, in `plan` nothing runs, and in
        // `bypassPermissions` there is no question to relay — answering one there
        // would be us granting what they deliberately left ungated.
        let mode = payload
            .get("permission_mode")
            .and_then(Value::as_str)
            .unwrap_or("default");
        if mode != "default" {
            return None;
        }

        let tool = payload.get("tool_name").and_then(Value::as_str)?;
        if tool.is_empty() {
            return None;
        }

        let local = format!("cl-{}", self.next_local.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = oneshot::channel();
        self.approvals().insert(
            local.clone(),
            Pending {
                settle: tx,
                session: session.clone(),
            },
        );

        let interaction = Interaction {
            id: local.clone(),
            session: session.map(|id| SessionKey::new(EngineId::Claude, id)),
            kind: InteractionKind::Approval,
            title: tool.to_string(),
            detail: payload.get("tool_input").and_then(describe_tool_input),
            requested_at: now_ms(),
            questions: Vec::new(),
        };
        self.emit(EngineEvent::InteractionRequested(interaction));

        let outcome = tokio::time::timeout(APPROVAL_TIMEOUT, rx).await;
        // Whatever happened, the card must go: an answered one was removed by
        // `answer`, and an unanswered one is a decision that can no longer be
        // made.
        self.approvals().remove(&local);

        match outcome {
            Ok(Ok(Outcome::Allowed)) => Some(decision("allow", "Approved in AGI Mizar.")),
            Ok(Ok(Outcome::Rejected)) => Some(decision("deny", "Rejected in AGI Mizar.")),
            // A timeout or a dropped sender claims nothing: Claude Code asks its
            // own question, which is the behaviour the operator had before.
            _ => None,
        }
    }

    /// Start a turn for one session.
    async fn run_prompt(
        self: &Arc<Self>,
        session: &SessionKey,
        text: &str,
    ) -> Result<(), EngineError> {
        let existing = self.transcript_of(session.raw());
        let overrides = self
            .state()
            .overrides
            .get(&session.id)
            .cloned()
            .unwrap_or_default();

        // The binary came from `which`, which on Windows may answer with an npm
        // `claude.cmd` shim. `agi_platform::command` knows a `.cmd` has to go
        // through `cmd /C`; a bare `Command::new` on it is `os error 193`.
        let mut command = agi_platform::command(Path::new(&self.binary));
        command
            .arg("-p")
            .arg("--output-format")
            .arg("stream-json")
            .arg("--verbose")
            .args(if existing.is_some() {
                ["--resume", session.raw()]
            } else {
                ["--session-id", session.raw()]
            })
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);

        if let Some(model) = overrides.model {
            command.args(["--model", &model]);
        }
        if let Some(effort) = overrides.reasoning_effort {
            command.args(["--effort", &effort]);
        }
        if let Some(mode) = overrides.permission_mode {
            command.args(["--permission-mode", &mode]);
        }
        if let Some(cwd) = self
            .state()
            .sessions
            .get(&session.id)
            .and_then(|session| session.cwd.clone())
        {
            command.current_dir(cwd);
        }

        self.state().bridged.insert(session.id.clone());
        let mut child = command.spawn().map_err(|error| {
            self.state().bridged.remove(&session.id);
            EngineError::upstream(format!("could not start {}: {error}", self.binary))
        })?;

        // The prompt goes in on stdin, not as an argument: a prompt carrying a
        // file list can exceed a platform's argument limit, and a failed spawn is
        // a message the operator loses.
        if let Some(mut stdin) = child.stdin.take() {
            use tokio::io::AsyncWriteExt;
            let text = text.to_string();
            tokio::spawn(async move {
                let _ = stdin.write_all(text.as_bytes()).await;
                let _ = stdin.shutdown().await;
            });
        }

        // Drain the stream so the child cannot block on a full pipe. The
        // transcript is the record; this output is only useful for logging.
        if let Some(stdout) = child.stdout.take() {
            tokio::spawn(async move {
                use tokio::io::AsyncBufReadExt;
                let mut lines = tokio::io::BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Ok(frame) = serde_json::from_str::<Value>(&line) {
                        if frame.get("type").and_then(Value::as_str) == Some("result") {
                            tracing::debug!("claude: run finished");
                        }
                    }
                }
            });
        }

        {
            let mut state = self.state();
            state.children.insert(session.id.clone(), child);
            state.bridged.insert(session.id.clone());
        }

        // The same watcher the frozen path uses: poll the transcript while the
        // child is alive, then force one last read after it leaves `children`.
        self.watch_child(session.id.clone(), None);

        Ok(())
    }
}

/// The JSON a `PreToolUse` hook prints to answer.
fn decision(decision: &str, reason: &str) -> Value {
    json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": decision,
            "permissionDecisionReason": reason,
        }
    })
}

/// A one-line description of a tool call, for the approval card.
fn describe_tool_input(input: &Value) -> Option<String> {
    let text = match input {
        Value::String(text) => text.clone(),
        Value::Object(map) => {
            for key in ["command", "file_path", "path", "pattern", "url"] {
                if let Some(value) = map.get(key).and_then(Value::as_str) {
                    return Some(truncate(value));
                }
            }
            truncate(&input.to_string())
        }
        other => truncate(&other.to_string()),
    };
    Some(text)
}

/// Cut a description to something a card can show.
fn truncate(text: &str) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    if line.chars().count() <= 160 {
        line.to_string()
    } else {
        let mut shortened: String = line.chars().take(157).collect();
        shortened.push('…');
        shortened
    }
}

/// Metadata a session list needs, without parsing the whole file.
#[derive(Debug, Default)]
struct Meta {
    title: Option<String>,
    custom_title: Option<String>,
    cwd: Option<String>,
    model: Option<String>,
    turns: u32,
}

/// Read the head of a transcript for its title, cwd and model.
///
/// Deliberately not a full parse: a list of three hundred sessions must not read
/// three hundred megabytes. A `custom-title` written later in the file is missed
/// here and picked up when the session is opened, which is the right trade.
fn peek(path: &Path) -> Meta {
    use std::io::Read;

    let Ok(mut file) = std::fs::File::open(path) else {
        return Meta::default();
    };
    let mut buffer = vec![0u8; PEEK_BYTES as usize];
    let Ok(read) = file.read(&mut buffer) else {
        return Meta::default();
    };
    buffer.truncate(read);
    let text = String::from_utf8_lossy(&buffer);

    let mut meta = Meta::default();
    for line in text.lines() {
        let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        if meta.cwd.is_none() {
            meta.cwd = value.get("cwd").and_then(Value::as_str).map(str::to_string);
        }
        if value.get("type").and_then(Value::as_str) == Some("custom-title") {
            meta.custom_title = value
                .get("customTitle")
                .and_then(Value::as_str)
                .map(str::to_string);
        }
        if value.get("type").and_then(Value::as_str) == Some("assistant") && meta.model.is_none() {
            meta.model = value
                .get("message")
                .and_then(|message| message.get("model"))
                .and_then(Value::as_str)
                .map(str::to_string);
        }
        if meta.title.is_none() && transcript::is_human_prompt(&value) {
            let text = value
                .get("message")
                .and_then(|message| message.get("content"))
                .and_then(Value::as_array)
                .map(|parts| {
                    parts
                        .iter()
                        .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
                        .filter_map(|part| part.get("text").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
            if !text.trim().is_empty() {
                meta.turns += 1;
                if meta.title.is_none() {
                    meta.title = transcript::title_of(&text);
                }
            }
        }
    }
    if meta.title.is_none() {
        meta.title = last_prompt_in_tail(path);
    }
    meta
}

/// The most recent human prompt, walking back from the end of the file.
///
/// Returns as soon as a chunk yields one: a chunk closer to the end contains a
/// later prompt, so the first chunk that has any has the newest.
fn last_prompt_in_tail(path: &Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};

    let mut file = std::fs::File::open(path).ok()?;
    let size = file.metadata().ok()?.len();
    let mut end = size;
    let mut budget = PEEK_TAIL_BUDGET;

    while end > 0 && budget > 0 {
        let start = end.saturating_sub(PEEK_TAIL_CHUNK);
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut buffer = vec![0u8; (end - start) as usize];
        let read = file.read(&mut buffer).ok()?;
        buffer.truncate(read);
        let text = String::from_utf8_lossy(&buffer);

        let mut found = None;
        // A chunk that does not begin at the file start begins mid-line.
        for line in text.lines().skip(if start == 0 { 0 } else { 1 }) {
            let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            if !transcript::is_human_prompt(&value) {
                continue;
            }
            if let Some(first) = first_line(&value) {
                found = Some(first);
            }
        }
        if found.is_some() {
            return found;
        }

        budget = budget.saturating_sub(end - start);
        end = start;
    }
    None
}

/// The first line of a prompt, shortened for a title.
fn first_line(value: &Value) -> Option<String> {
    let content = value
        .get("message")
        .and_then(|message| message.get("content"))?;
    let text = match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    if transcript::looks_injected(&text) {
        return None;
    }
    let first = text.lines().next().unwrap_or("").trim();
    if first.is_empty() {
        return None;
    }
    Some(if first.chars().count() <= 60 {
        first.to_string()
    } else {
        first.chars().take(57).collect::<String>() + "…"
    })
}

/// Epoch milliseconds.
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

#[async_trait]
impl Engine for ClaudeEngine {
    fn id(&self) -> EngineId {
        EngineId::Claude
    }

    fn capabilities(&self) -> Capabilities {
        // Model metadata is the one API Claude Code does not offer; the picker
        // stays hidden rather than listing nothing. File preview follows from
        // the cwd in the transcript.
        Capabilities {
            attachments: false,
            file_preview: true,
            fork: false,
            archive: true,
            activity: true,
            balance: false,
            models: false,
            permissions: true,
        }
    }

    async fn reconnect(&self) -> Result<(), EngineError> {
        // There is no link to drop: the transcripts are read straight off disk,
        // so the next read is the reconnection.
        Ok(())
    }

    fn status(&self) -> (bool, Option<String>) {
        // There is nothing to connect to: the engine is usable exactly when a
        // projects directory exists, and a missing one is the normal state on a
        // machine that has never run Claude Code.
        (
            true,
            Some(if self.projects.is_dir() {
                format!("transcripts at {}", self.projects.display())
            } else {
                format!("no transcripts yet at {}", self.projects.display())
            }),
        )
    }

    fn bridge_attached(&self) -> (bool, Option<String>) {
        self.bridge_health()
    }

    fn session_bridged(&self, session: &SessionKey) -> bool {
        self.state().bridged.contains(&session.id)
    }

    async fn sessions(&self) -> Result<Vec<Session>, EngineError> {
        let sessions = self.refresh_sessions();
        for session in &sessions {
            self.emit(EngineEvent::SessionUpdated(session.clone()));
        }
        Ok(sessions)
    }

    async fn records(
        &self,
        session: &SessionKey,
        limit: usize,
        before: Option<i64>,
    ) -> Result<Vec<Record>, EngineError> {
        if session.engine != EngineId::Claude {
            return Err(EngineError::UnknownSession(session.clone()));
        }
        let Some(file) = self.transcript_of(session.raw()) else {
            return Err(EngineError::UnknownSession(session.clone()));
        };
        let text = std::fs::read_to_string(&file.path).map_err(|error| {
            EngineError::upstream(format!("could not read the transcript: {error}"))
        })?;
        let running = {
            let state = self.state();
            state.children.contains_key(&session.id) || state.active.contains(&session.id)
        } || desktop::live_desktop_state(&self.sessions_dir(), &session.id).running;
        let parsed = transcript::parse(&text, running);

        // A full read is the authoritative source for a title. The list guesses
        // from a window; a session whose first prompt sits behind megabytes of
        // tool output only learns its name when somebody opens it.
        if let Some(title) = &parsed.title {
            let changed = {
                let mut state = self.state();
                match state.sessions.get_mut(&session.id) {
                    Some(cached) if cached.title.as_deref() != Some(title.as_str()) => {
                        cached.title = Some(title.clone());
                        Some(cached.clone())
                    }
                    _ => None,
                }
            };
            if let Some(session) = changed {
                self.emit(EngineEvent::SessionUpdated(session));
            }
        }

        let mut records = parsed.records;
        if let Some(before) = before {
            records.retain(|record| record.seq < before);
        }
        let start = records.len().saturating_sub(limit);
        Ok(records.split_off(start))
    }

    /// What the current/latest turn did, folded from the records.
    async fn activity(
        &self,
        session: &SessionKey,
        limit: usize,
    ) -> Result<Vec<ActivityEntry>, EngineError> {
        let records = self.records(session, 200, None).await?;
        let Some(latest) = records.iter().filter_map(|record| record.turn).max() else {
            return Ok(Vec::new());
        };
        let mut entries: Vec<ActivityEntry> = records
            .iter()
            .filter(|record| record.turn == Some(latest))
            .filter_map(|record| {
                let tool = record.tool.as_ref()?;
                let kind = match record.kind {
                    RecordKind::ToolCall => {
                        if matches!(tool.name.as_str(), "Bash" | "bash" | "Shell" | "shell") {
                            ActivityKind::Command
                        } else {
                            ActivityKind::Tool
                        }
                    }
                    RecordKind::ToolResult => ActivityKind::Output,
                    _ => return None,
                };
                let text = match kind {
                    ActivityKind::Output => first_line_of(tool.output.as_deref()),
                    _ => first_line_of(tool.arguments.as_deref()),
                };
                Some(ActivityEntry {
                    id: format!("{}-{}", record.seq, kind_slug(kind)),
                    seq: record.seq,
                    at: record.time,
                    kind,
                    title: tool.name.clone(),
                    text,
                    turn: Some(latest),
                })
            })
            .collect();
        if entries.len() > limit {
            entries = entries.split_off(entries.len() - limit);
        }
        Ok(entries)
    }

    /// The modes the CLI accepts for `--permission-mode`.
    ///
    /// A fixed list, because the modes are the tool's own vocabulary rather than
    /// something the host reports: there is no endpoint to ask.
    async fn permissions(&self) -> Result<Vec<PermissionPreset>, EngineError> {
        const MODES: &[(&str, &str, &str)] = &[
            ("default", "Default", "Ask before edits and commands"),
            ("acceptEdits", "Accept edits", "Edit files without asking"),
            ("plan", "Plan", "Read-only; propose a plan first"),
            ("auto", "Auto", "Let the CLI choose what to approve"),
            ("dontAsk", "Don't ask", "Skip prompts that would block"),
            (
                "bypassPermissions",
                "Bypass permissions",
                "Run every tool without asking",
            ),
        ];
        Ok(MODES
            .iter()
            .map(|(id, label, description)| PermissionPreset {
                id: (*id).to_string(),
                label: (*label).to_string(),
                description: Some((*description).to_string()),
            })
            .collect())
    }

    /// A session that exists before its first turn does.
    ///
    /// Claude Code names a session with `--session-id` when the transcript does
    /// not exist yet, so all this side has to mint is the id and the directory;
    /// the first prompt writes the transcript the list then reads.
    async fn create(&self, cwd: Option<&str>) -> Result<SessionKey, EngineError> {
        let id = uuid::Uuid::new_v4().to_string();
        let key = SessionKey::new(EngineId::Claude, &id);
        let mut session = Session::bare(key.clone(), now_ms());
        session.cwd = cwd.map(str::to_string);
        {
            let mut state = self.state();
            state.sessions.insert(id.clone(), session.clone());
            state.emitted_seq.insert(id, 0);
        }
        self.emit(EngineEvent::SessionUpdated(session));
        Ok(key)
    }

    /// The directory a session works in.
    async fn session_cwd(&self, session: &SessionKey) -> Result<String, EngineError> {
        if session.engine != EngineId::Claude {
            return Err(EngineError::UnknownSession(session.clone()));
        }
        if let Some(cwd) = self
            .state()
            .sessions
            .get(session.raw())
            .and_then(|session| session.cwd.clone())
        {
            return Ok(cwd);
        }
        let file = self
            .transcript_of(session.raw())
            .ok_or_else(|| EngineError::UnknownSession(session.clone()))?;
        peek(&file.path)
            .cwd
            .ok_or_else(|| EngineError::upstream("the transcript does not name a cwd"))
    }

    /// What this session has cost so far.
    ///
    /// The tokens and the counts come from the transcript; Claude Code records
    /// no durations, so the two time fields stay zero rather than being invented
    /// from wall-clock gaps that would blame the model for a slow tool.
    async fn stats(
        &self,
        session: &SessionKey,
    ) -> Result<agi_protocol::domain::SessionStats, EngineError> {
        if session.engine != EngineId::Claude {
            return Err(EngineError::UnknownSession(session.clone()));
        }
        let file = self
            .transcript_of(session.raw())
            .ok_or_else(|| EngineError::UnknownSession(session.clone()))?;
        let text = std::fs::read_to_string(&file.path).map_err(|error| {
            EngineError::upstream(format!("could not read the transcript: {error}"))
        })?;
        let (turns, steps, input, output) = crate::usage::session_facts(&text);
        Ok(agi_protocol::domain::SessionStats {
            turns,
            steps,
            llm_ms: 0,
            tool_ms: 0,
            input_tokens: input,
            output_tokens: output,
        })
    }

    /// Files the model wrote or edited, folded from its tool calls.
    ///
    /// Claude names the file in the tool's own arguments (`file_path`, and
    /// `notebook_path` for notebooks); the path is made relative to the session
    /// directory, which is what the file endpoints accept.
    async fn deliverables(
        &self,
        session: &SessionKey,
    ) -> Result<Vec<agi_protocol::domain::DeliveredFile>, EngineError> {
        let records = self.records(session, 500, None).await?;
        let cwd = self.session_cwd(session).await.ok();
        let mut files: Vec<agi_protocol::domain::DeliveredFile> = Vec::new();
        for record in records {
            if record.kind != RecordKind::ToolCall {
                continue;
            }
            let Some(tool) = record.tool.as_ref() else {
                continue;
            };
            if !matches!(
                tool.name.as_str(),
                "Write" | "Edit" | "MultiEdit" | "NotebookEdit"
            ) {
                continue;
            }
            let Some(arguments) = tool.arguments.as_deref() else {
                continue;
            };
            let Ok(parsed) = serde_json::from_str::<serde_json::Value>(arguments) else {
                continue;
            };
            let Some(path) = parsed
                .get("file_path")
                .or_else(|| parsed.get("notebook_path"))
                .and_then(serde_json::Value::as_str)
            else {
                continue;
            };
            let mut relative = path.to_string();
            if let Some(cwd) = &cwd {
                if let Ok(rest) = std::path::Path::new(path).strip_prefix(cwd) {
                    relative = rest.to_string_lossy().to_string();
                }
            }
            if files.iter().any(|file| file.path == relative) {
                continue;
            }
            let name = std::path::Path::new(&relative)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(&relative)
                .to_string();
            files.push(agi_protocol::domain::DeliveredFile {
                path: relative,
                name,
                description: None,
            });
        }
        Ok(files)
    }

    /// Every day of activity in every transcript.
    ///
    /// A directory read rather than a call: Claude Code writes the usage the
    /// provider billed into each `assistant` line, so there is nothing to ask.
    async fn usage_history(&self) -> Result<Vec<agi_protocol::api::UsageDay>, EngineError> {
        let mut cache = self
            .usage_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Ok(crate::usage::days_with_cache(&self.projects, &mut cache))
    }

    /// The settings this session would freeze for its next turn.
    ///
    /// Claude Code's transcript records the model it actually used but not the
    /// permission mode or reasoning effort, and it has no settings endpoint.
    /// The overrides set through this engine are the request-side truth; the
    /// last assistant model is the durable fallback after a restart. Anything
    /// that cannot be proven stays `None` instead of being guessed.
    async fn read_frozen_settings(
        &self,
        session: &SessionKey,
    ) -> Result<FrozenPromptSettings, EngineError> {
        frozen::validate_session(session)?;
        self.reject_if_desktop_running(session)?;
        let (model_override, permission_override, effort_override) = self
            .state()
            .overrides
            .get(&session.id)
            .map(|overrides| {
                (
                    overrides.model.clone(),
                    overrides.permission_mode.clone(),
                    overrides.reasoning_effort.clone(),
                )
            })
            .unwrap_or_default();

        let transcript_model = self
            .transcript_of(session.raw())
            .and_then(|file| frozen::last_assistant_model(&file.path));
        let cached_model = self
            .state()
            .sessions
            .get(&session.id)
            .and_then(|row| row.model.clone());
        let model = model_override
            .or(transcript_model)
            .or(cached_model)
            .ok_or_else(|| {
                frozen::error(
                    "CLAUDE_FROZEN_SETTINGS_UNAVAILABLE",
                    "the transcript does not name a model for this session",
                )
            })?;

        Ok(FrozenPromptSettings {
            provider: "anthropic".to_string(),
            model,
            // The transcript carries no effort, so only an explicit request-side
            // override can be reported. A missing override stays `None` rather
            // than guessing the CLI's default.
            reasoning_effort: effort_override,
            permission: permission_override.unwrap_or_else(|| "default".to_string()),
            approval_policy: Value::Null,
        })
    }

    /// Apply one complete settings selection to the next frozen turn.
    ///
    /// Claude Code has no live settings endpoint: the choices become process
    /// arguments on the next run. This stores the same request-side overrides
    /// `set_model`/`set_permission` use, then reads the boundary back so the
    /// caller receives the exact values a subsequent turn will freeze.
    async fn apply_frozen_settings(
        &self,
        session: &SessionKey,
        target: &FrozenPromptSettings,
    ) -> Result<FrozenPromptSettings, EngineError> {
        frozen::validate_session(session)?;
        self.reject_if_desktop_running(session)?;
        frozen::validate_settings(target)?;
        let effort = target
            .reasoning_effort
            .as_deref()
            .map(str::trim)
            .filter(|effort| !effort.is_empty())
            .map(str::to_string);
        {
            let mut state = self.state();
            let overrides = state.overrides.entry(session.id.clone()).or_default();
            overrides.model = Some(target.model.clone());
            overrides.permission_mode = Some(target.permission.clone());
            overrides.reasoning_effort = effort;
        }
        self.read_frozen_settings(session).await
    }

    /// Submit one durable prompt with the exact frozen settings.
    ///
    /// A Desktop session that is actively running a turn is refused to avoid a
    /// second `claude -p` racing that process; an idle one is controllable.
    /// `Steer` is refused because this path launches a fresh child rather than
    /// writing into a live one.
    async fn prompt_with_frozen_settings(
        &self,
        session: &SessionKey,
        text: &str,
        attachments: &[agi_protocol::domain::PromptAttachment],
        mode: PromptMode,
        operation_id: &str,
        settings: &FrozenPromptSettings,
    ) -> Result<PromptEngineTurnReceipt, EngineError> {
        frozen::validate_session(session)?;
        frozen::require_queue(mode)?;
        self.reject_if_desktop_running(session)?;
        if operation_id.trim().is_empty() {
            return Err(frozen::error(
                "CLAUDE_FROZEN_OPERATION_ID",
                "a stable operation id cannot be empty",
            ));
        }
        if !attachments.is_empty() {
            return Err(EngineError::Unsupported {
                engine: EngineId::Claude,
                feature: "FROZEN_ATTACHMENTS",
            });
        }
        let Some(engine) = self.me.upgrade() else {
            return Err(EngineError::upstream("the engine is shutting down"));
        };
        engine
            .run_frozen(session, text, operation_id, settings)
            .await
    }

    /// Look up the durable row for one operation under this engine's root.
    ///
    /// Claude has no DSH journal, so this is a transcript scan keyed by the
    /// deterministic client uuid. A missing or partial row is `Unknown`; it is
    /// never reported as a completed turn.
    async fn prompt_turn_observation(
        &self,
        session: &SessionKey,
        request_id: &str,
    ) -> Result<PromptTurnObservation, EngineError> {
        frozen::validate_session(session)?;
        let frame_uuid = frozen::frame_uuid(request_id);
        match self.lookup_frozen(&session.id, &frame_uuid).await {
            frozen::TranscriptLookup::Observed(observed) => Ok(PromptTurnObservation::Observed {
                receipt: observed_receipt(request_id, &frame_uuid, &observed),
            }),
            frozen::TranscriptLookup::Absent | frozen::TranscriptLookup::Pending => {
                Ok(PromptTurnObservation::Unknown {
                    request_id: request_id.to_string(),
                })
            }
        }
    }

    /// The native assistant `message.id` for this operation, when the engine
    /// can prove it from a durable transcript row.
    async fn prompt_engine_turn_receipt(
        &self,
        session: &SessionKey,
        request_id: &str,
    ) -> Result<Option<PromptEngineTurnReceipt>, EngineError> {
        frozen::validate_session(session)?;
        let frame_uuid = frozen::frame_uuid(request_id);
        match self.lookup_frozen(&session.id, &frame_uuid).await {
            frozen::TranscriptLookup::Observed(observed) => Ok(Some(engine_receipt(
                request_id,
                &frame_uuid,
                &observed.turn_id,
                observed.turn_ended,
            ))),
            frozen::TranscriptLookup::Absent | frozen::TranscriptLookup::Pending => Ok(None),
        }
    }

    async fn prompt(&self, session: &SessionKey, text: &str) -> Result<(), EngineError> {
        if session.engine != EngineId::Claude {
            return Err(EngineError::UnknownSession(session.clone()));
        }
        self.reject_if_desktop_running(session)?;
        // One process per prompt, so a session that is already running has no
        // room for a second. Saying so is better than a queue nobody can see.
        // The claim also covers a frozen child that has not reached `children`
        // yet, which is the window a plain prompt would otherwise race.
        self.claim_writer(&session.id)?;
        let Some(engine) = self.me.upgrade() else {
            self.release_writer(&session.id);
            return Err(EngineError::upstream("the engine is shutting down"));
        };
        match engine.run_prompt(session, text).await {
            Ok(()) => Ok(()),
            Err(error) => {
                self.release_writer(&session.id);
                Err(error)
            }
        }
    }

    async fn compact(&self, session: &SessionKey) -> Result<(), EngineError> {
        if session.engine != EngineId::Claude {
            return Err(EngineError::UnknownSession(session.clone()));
        }
        // Claude Code handles `/compact` as a local slash command before it
        // reaches the model. In `-p` mode with `--resume`, that is the same
        // path its own input box takes; a prompt containing the words "please
        // compact" would be a model request and would not rewrite the
        // transcript.
        self.prompt(session, "/compact").await?;
        // Wait for the CLI process, so the caller's stats read sees the new
        // context rather than the pre-compaction frame. A local command is
        // quick; the cap only exists so a wedged CLI cannot hold the phone's
        // request forever.
        for _ in 0..600 {
            if !self.state().children.contains_key(&session.id) {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        Err(EngineError::upstream(
            "Claude Code did not finish compacting",
        ))
    }

    async fn cancel(&self, session: &SessionKey) -> Result<(), EngineError> {
        if session.engine != EngineId::Claude {
            return Err(EngineError::UnknownSession(session.clone()));
        }
        self.reject_if_desktop_running(session)?;
        let mut state = self.state();
        let Some(mut child) = state.children.remove(&session.id) else {
            // Nothing running is not a failure.
            return Ok(());
        };
        // Killing the direct child leaves the tools it spawned running; the
        // process group is the unit that actually stops the work.
        #[cfg(unix)]
        if let Some(pid) = child.id() {
            let _ = agi_platform::std_command("kill")
                .args(["-TERM", &format!("-{pid}")])
                .status();
        }
        // Windows has no process group to signal, and the child here is usually
        // the `cmd /C` wrapper around an npm `.cmd` shim: killing the wrapper
        // alone would orphan the real agent. `taskkill /T` walks the child tree,
        // which is the same intent as the group kill above.
        #[cfg(windows)]
        if let Some(pid) = child.id() {
            let _ = agi_platform::std_command("taskkill")
                .args(["/T", "/F", "/PID", &pid.to_string()])
                .status();
        }
        let _ = child.start_kill();
        Ok(())
    }

    async fn answer(&self, id: &str, answer: Answer) -> Result<(), EngineError> {
        if let Some(session) = self
            .approvals()
            .get(id)
            .and_then(|pending| pending.session.clone())
        {
            let driven_by_child = self.state().children.contains_key(&session);
            let desktop_gui_owned = !driven_by_child
                && self.is_desktop_session(&SessionKey::new(EngineId::Claude, &session));
            if desktop_gui_owned {
                return Err(EngineError::Unsupported {
                    engine: EngineId::Claude,
                    feature: "answering a Claude Desktop approval",
                });
            }
        }
        let Some(pending) = self.approvals().remove(id) else {
            return Err(EngineError::upstream(format!("no pending approval {id}")));
        };
        let outcome = if answer.outcome.as_deref() == Some("allowed-once") {
            Outcome::Allowed
        } else {
            Outcome::Rejected
        };
        let _ = pending.settle.send(outcome);
        self.emit(EngineEvent::InteractionResolved { id: id.to_string() });
        Ok(())
    }

    async fn set_model(&self, session: &SessionKey, model: &str) -> Result<(), EngineError> {
        if session.engine != EngineId::Claude {
            return Err(EngineError::UnknownSession(session.clone()));
        }
        self.reject_if_desktop_running(session)?;
        // Claude Code has no live model switch on a running turn: the choice is
        // an argument to the next process. Storing it is honest; pretending it
        // applied now would not be. A model-only choice selects the model's
        // default effort, so a previous explicit effort does not survive it.
        let mut state = self.state();
        let overrides = state.overrides.entry(session.id.clone()).or_default();
        overrides.model = Some(model.to_string());
        overrides.reasoning_effort = None;
        Ok(())
    }

    async fn set_model_with_effort(
        &self,
        session: &SessionKey,
        model: &str,
        reasoning_effort: Option<&str>,
    ) -> Result<(), EngineError> {
        if session.engine != EngineId::Claude {
            return Err(EngineError::UnknownSession(session.clone()));
        }
        self.reject_if_desktop_running(session)?;
        let mut state = self.state();
        let overrides = state.overrides.entry(session.id.clone()).or_default();
        overrides.model = Some(model.to_string());
        overrides.reasoning_effort = reasoning_effort
            .map(str::trim)
            .filter(|effort| !effort.is_empty())
            .map(str::to_string);
        Ok(())
    }

    async fn set_permission(&self, session: &SessionKey, preset: &str) -> Result<(), EngineError> {
        if session.engine != EngineId::Claude {
            return Err(EngineError::UnknownSession(session.clone()));
        }
        self.reject_if_desktop_running(session)?;
        self.state()
            .overrides
            .entry(session.id.clone())
            .or_default()
            .permission_mode = Some(preset.to_string());
        Ok(())
    }

    async fn rename(&self, session: &SessionKey, title: &str) -> Result<(), EngineError> {
        if session.engine != EngineId::Claude {
            return Err(EngineError::UnknownSession(session.clone()));
        }
        let title = title.trim();
        if title.is_empty() {
            return Err(EngineError::upstream("a session title cannot be empty"));
        }
        let exists = self.state().sessions.contains_key(&session.id)
            || self.transcript_of(session.raw()).is_some();
        if !exists {
            return Err(EngineError::UnknownSession(session.clone()));
        }
        self.reject_if_desktop_running(session)?;
        let changed = {
            let mut state = self.state();
            state.sessions.get_mut(&session.id).map(|row| {
                row.title = Some(title.to_string());
                row.clone()
            })
        };
        if let Some(row) = changed {
            self.emit(EngineEvent::SessionUpdated(row));
        }
        self.sync_desktop_card(&session.id, Some(title.to_string()), None)
            .await;
        Ok(())
    }

    async fn archive(
        &self,
        session: &SessionKey,
        stop_activity: bool,
    ) -> Result<(), EngineError> {
        if session.engine != EngineId::Claude {
            return Err(EngineError::UnknownSession(session.clone()));
        }
        let exists = self.state().sessions.contains_key(&session.id)
            || self.transcript_of(session.raw()).is_some();
        if !exists {
            return Err(EngineError::UnknownSession(session.clone()));
        }
        self.reject_if_desktop_running(session)?;
        if stop_activity {
            let _ = self.cancel(session).await;
        }
        self.sync_desktop_card(&session.id, None, Some(true)).await;
        {
            let mut state = self.state();
            state.archived.insert(session.id.clone());
            state.sessions.remove(&session.id);
        }
        self.emit(EngineEvent::SessionRemoved(session.clone()));
        Ok(())
    }

    fn subscribe(&self) -> broadcast::Receiver<EngineEvent> {
        self.events.subscribe()
    }
}

/// The `uuid` of the newest assistant row in a transcript, if any.
fn latest_assistant_uuid(path: &Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};

    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let window = 1024 * 1024u64;
    let start = len.saturating_sub(window);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buffer = Vec::new();
    file.read_to_end(&mut buffer).ok()?;
    let text = String::from_utf8_lossy(&buffer);
    let mut lines: Vec<&str> = text.lines().collect();
    if start > 0 && !lines.is_empty() {
        // The first line may begin mid-JSON after seeking into the tail.
        lines.remove(0);
    }
    for line in lines.into_iter().rev() {
        let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        if let Some(uuid) = value
            .get("uuid")
            .and_then(Value::as_str)
            .or_else(|| value.pointer("/message/uuid").and_then(Value::as_str))
        {
            if !uuid.is_empty() {
                return Some(uuid.to_string());
            }
        }
    }
    None
}

/// The first line of a tool's argument or output, cut to one readable line.
fn first_line_of(text: Option<&str>) -> String {
    let line = text
        .unwrap_or_default()
        .lines()
        .next()
        .unwrap_or_default()
        .trim();
    line.chars().take(160).collect()
}

/// The suffix an activity id ends with, one per kind.
fn kind_slug(kind: ActivityKind) -> &'static str {
    match kind {
        ActivityKind::Thinking => "thinking",
        ActivityKind::Command => "command",
        ActivityKind::Output => "output",
        ActivityKind::Tool => "tool",
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    fn write_live_session(sessions_dir: &Path, name: &str, session_id: &str, status: &str) {
        std::fs::create_dir_all(sessions_dir).unwrap();
        let record = json!({
            "pid": std::process::id(),
            "sessionId": session_id,
            "hostSessionId": null,
            "entrypoint": "claude-desktop-app",
            "status": status,
            "updatedAt": now_ms(),
        });
        std::fs::write(
            sessions_dir.join(format!("{name}.json")),
            record.to_string(),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn a_desktop_session_refuses_cli_writes() {
        let dir = tempfile::tempdir().unwrap();
        let engine = ClaudeEngine::new(dir.path().join("projects"), "claude");
        let sessions_dir = dir.path().join("sessions");
        engine.set_sessions_dir(&sessions_dir);
        let key = SessionKey::new(EngineId::Claude, "s-desktop");
        {
            let mut state = engine.state();
            let mut session = Session::bare(key.clone(), 0);
            session.source = Some("claude_desktop".to_string());
            state.sessions.insert(key.id.clone(), session);
        }
        write_live_session(&sessions_dir, "running", &key.id, "running");

        let prompt = engine.prompt(&key, "hello").await;
        assert!(matches!(
            prompt,
            Err(EngineError::Upstream { ref code, .. }) if code == "DESKTOP_TURN_RUNNING"
        ));
        let model = engine.set_model(&key, "claude-sonnet").await;
        assert!(matches!(
            model,
            Err(EngineError::Upstream { ref code, .. }) if code == "DESKTOP_TURN_RUNNING"
        ));
        let permission = engine.set_permission(&key, "acceptEdits").await;
        assert!(matches!(
            permission,
            Err(EngineError::Upstream { ref code, .. }) if code == "DESKTOP_TURN_RUNNING"
        ));

        // An external hook-observed turn is also still running.
        let hooked = SessionKey::new(EngineId::Claude, "s-hooked");
        engine.state().active.insert(hooked.id.clone());
        assert!(matches!(
            engine.set_model(&hooked, "claude-sonnet").await,
            Err(EngineError::Upstream { ref code, .. }) if code == "DESKTOP_TURN_RUNNING"
        ));
    }

    #[tokio::test]
    async fn lifecycle_hooks_mark_a_session_as_bridged() {
        let dir = tempfile::tempdir().unwrap();
        let engine = ClaudeEngine::new(dir.path(), "claude");
        let key = SessionKey::new(EngineId::Claude, "s-lifecycle");
        let payload = json!({ "session_id": "s-lifecycle" });

        assert!(!engine.session_bridged(&key));
        engine.handle_hook("UserPromptSubmit", &payload).await;
        assert!(
            engine.session_bridged(&key),
            "the prompt started a bridged turn"
        );
        engine.handle_hook("Stop", &payload).await;
        assert!(
            !engine.session_bridged(&key),
            "the turn is no longer bridged"
        );
    }

    #[tokio::test]
    async fn a_desktop_session_refuses_the_frozen_path() {
        let dir = tempfile::tempdir().unwrap();
        let engine = ClaudeEngine::new(dir.path().join("projects"), "claude");
        let sessions_dir = dir.path().join("sessions");
        engine.set_sessions_dir(&sessions_dir);
        let key = SessionKey::new(EngineId::Claude, "11111111-1111-4111-8111-111111111111");
        {
            let mut state = engine.state();
            let mut session = Session::bare(key.clone(), 0);
            session.source = Some("claude_desktop".to_string());
            state.sessions.insert(key.id.clone(), session);
        }
        write_live_session(&sessions_dir, "running", &key.id, "running");
        let settings = FrozenPromptSettings {
            provider: "anthropic".to_string(),
            model: "claude-opus-4".to_string(),
            reasoning_effort: None,
            permission: "default".to_string(),
            approval_policy: Value::Null,
        };
        let prompt = engine
            .prompt_with_frozen_settings(
                &key,
                "hello",
                &[],
                PromptMode::Queue,
                "operation",
                &settings,
            )
            .await;
        assert!(matches!(
            prompt,
            Err(EngineError::Upstream { ref code, .. }) if code == "DESKTOP_TURN_RUNNING"
        ));
        let read = engine.read_frozen_settings(&key).await;
        assert!(matches!(
            read,
            Err(EngineError::Upstream { ref code, .. }) if code == "DESKTOP_TURN_RUNNING"
        ));
        let applied = engine.apply_frozen_settings(&key, &settings).await;
        assert!(matches!(
            applied,
            Err(EngineError::Upstream { ref code, .. }) if code == "DESKTOP_TURN_RUNNING"
        ));
    }

    #[tokio::test]
    async fn an_idle_desktop_session_is_controllable_and_updates_its_card() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let projects = root.join("projects");
        let sessions_dir = root.join("sessions");
        let desktop_root = root.join("desktop").join("claude-code-sessions");
        let workdir = root.join("workdir");
        std::fs::create_dir_all(&workdir).unwrap();
        let binary = if cfg!(windows) { "cmd" } else { "true" };
        let engine = ClaudeEngine::new(&projects, binary);
        engine.set_sessions_dir(&sessions_dir);
        engine.set_desktop_root(&desktop_root);

        let session_id = "44444444-4444-4444-8444-444444444444";
        let key = SessionKey::new(EngineId::Claude, session_id);
        write_live_session(&sessions_dir, "idle", session_id, "idle");
        {
            let mut state = engine.state();
            let mut session = Session::bare(key.clone(), 10);
            session.source = Some("claude_desktop".to_string());
            session.cwd = Some(workdir.to_string_lossy().to_string());
            session.title = Some("Old card".to_string());
            state.sessions.insert(key.id.clone(), session);
        }

        let account = desktop_root.join("org-1").join("acct-1");
        std::fs::create_dir_all(&account).unwrap();
        let card_path = account.join("local_other-gui-id.json");
        std::fs::write(
            &card_path,
            json!({
                "sessionId": "local_other-gui-id",
                "cliSessionId": session_id,
                "cwd": workdir.to_string_lossy(),
                "title": "Old card",
                "lastActivityAt": 10,
                "isArchived": false,
                "recordKind": "cliTranscript",
                "cliBinaryPin": "2.1.358",
                "extraUnknown": { "kept": true }
            })
            .to_string(),
        )
        .unwrap();
        let transcript = format!(
            "{}{}",
            user_line("hello", "2026-12-29T12:00:00Z"),
            line(json!({
                "type": "assistant",
                "uuid": "assistant-tail-uuid",
                "timestamp": "2026-12-29T12:00:01Z",
                "cwd": workdir,
                "message": {
                    "role": "assistant",
                    "model": "claude-opus-4",
                    "content": [{ "type": "text", "text": "hi" }]
                }
            }))
        );
        write_transcript(&projects, session_id, &transcript);

        engine.set_model(&key, "claude-sonnet-4").await.unwrap();
        engine.set_permission(&key, "acceptEdits").await.unwrap();
        let frozen = engine.read_frozen_settings(&key).await.unwrap();
        assert_eq!(frozen.model, "claude-sonnet-4");
        assert_eq!(frozen.permission, "acceptEdits");

        let mut rx = engine.subscribe();
        engine.prompt(&key, "hello").await.unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut updated = false;
        let mut saw_notice = false;
        while Instant::now() < deadline {
            let value: Value =
                serde_json::from_str(&std::fs::read_to_string(&card_path).unwrap()).unwrap();
            if value.get("lastAssistantUuid").and_then(Value::as_str)
                == Some("assistant-tail-uuid")
            {
                updated = true;
            }
            while let Ok(event) = rx.try_recv() {
                if let EngineEvent::Notice { message, .. } = event {
                    if message.contains("restart Claude") {
                        saw_notice = true;
                    }
                }
            }
            if updated && saw_notice {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(updated, "the idle desktop card was not updated");
        assert!(saw_notice, "an attached desktop window should get a notice");
        let value: Value =
            serde_json::from_str(&std::fs::read_to_string(&card_path).unwrap()).unwrap();
        assert_eq!(value["recordKind"], "cliTranscript");
        assert_eq!(value["cliBinaryPin"], "2.1.358");
        assert_eq!(value["extraUnknown"]["kept"], true);
        assert!(value["lastActivityAt"].as_i64().unwrap() > 10);
        assert!(!account.join(format!("local_{session_id}.json")).exists());
    }

    #[tokio::test]
    async fn refresh_uses_desktop_roots_skips_archived_cards_and_exposes_archive_capability() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let projects = root.join("projects");
        let sessions_dir = root.join("sessions");
        let desktop_root = root.join("desktop").join("claude-code-sessions");
        let account = desktop_root.join("org-1").join("acct-1");
        std::fs::create_dir_all(&account).unwrap();

        let active_id = "55555555-5555-4555-8555-555555555555";
        let archived_id = "66666666-6666-4666-8666-666666666666";
        write_transcript(
            &projects,
            active_id,
            &user_line("active", "2026-12-29T12:00:00Z"),
        );
        write_transcript(
            &projects,
            archived_id,
            &user_line("archived", "2026-12-29T12:00:01Z"),
        );
        std::fs::write(
            account.join(format!("local_{active_id}.json")),
            json!({
                "sessionId": format!("local_{active_id}"),
                "cliSessionId": active_id,
                "title": "Active Desktop Card",
                "lastActivityAt": 200,
                "isArchived": false
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            account.join(format!("local_{archived_id}.json")),
            json!({
                "sessionId": format!("local_{archived_id}"),
                "cliSessionId": archived_id,
                "title": "Archived Desktop Card",
                "lastActivityAt": 201,
                "isArchived": true
            })
            .to_string(),
        )
        .unwrap();
        write_live_session(&sessions_dir, "active", active_id, "running");

        let engine = ClaudeEngine::new(&projects, "claude");
        engine.set_sessions_dir(&sessions_dir);
        engine.set_desktop_root(&desktop_root);
        assert!(engine.capabilities().archive);

        let listed = engine.sessions().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].key.id, active_id);
        assert_eq!(listed[0].source.as_deref(), Some("claude_desktop"));
        assert_eq!(listed[0].title.as_deref(), Some("Active Desktop Card"));
        assert!(listed[0].running);
    }

    #[tokio::test]
    async fn a_cli_session_still_accepts_a_model_override() {
        let dir = tempfile::tempdir().unwrap();
        let engine = ClaudeEngine::new(dir.path(), "claude");
        let key = SessionKey::new(EngineId::Claude, "s-cli");
        {
            let mut state = engine.state();
            state
                .sessions
                .insert(key.id.clone(), Session::bare(key.clone(), 0));
        }
        engine
            .set_model(&key, "claude-sonnet")
            .await
            .expect("the CLI surface is controllable");
    }

    fn line(value: Value) -> String {
        format!("{value}\n")
    }

    fn write_transcript(root: &std::path::Path, session_id: &str, body: &str) -> PathBuf {
        let dir = root.join("proj");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{session_id}.jsonl"));
        std::fs::write(&path, body).unwrap();
        path
    }

    fn user_line(text: &str, at: &str) -> String {
        line(json!({
            "type": "user",
            "timestamp": at,
            "cwd": "/tmp/work",
            "message": { "role": "user", "content": [{ "type": "text", "text": text }] }
        }))
    }

    fn assistant_line(blocks: Value, at: &str) -> String {
        line(json!({
            "type": "assistant",
            "timestamp": at,
            "message": { "role": "assistant", "model": "claude-opus-4", "content": blocks }
        }))
    }

    fn tool_result_line(output: &str, at: &str) -> String {
        line(json!({
            "type": "user",
            "timestamp": at,
            "message": {
                "role": "user",
                "content": [{ "type": "tool_result", "tool_use_id": "toolu_1", "content": output }]
            }
        }))
    }

    fn tool_use_line(at: &str) -> String {
        assistant_line(
            json!([{ "type": "tool_use", "id": "toolu_1", "name": "Bash", "input": { "command": "ls" } }]),
            at,
        )
    }

    fn drain(rx: &mut broadcast::Receiver<EngineEvent>) -> Vec<EngineEvent> {
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        events
    }

    fn appended(events: &[EngineEvent]) -> Vec<Record> {
        events
            .iter()
            .filter_map(|event| match event {
                EngineEvent::RecordAppended { record, .. } => Some(record.clone()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn cold_transcript_seeds_the_cursor_and_appends_only_new_records() {
        let dir = tempfile::tempdir().unwrap();
        let session_id = "aaaa1111-2222-3333-4444-555566667777";
        let history = format!(
            "{}{}",
            user_line("history prompt", "2026-10-27T05:00:00Z"),
            assistant_line(
                json!([{ "type": "text", "text": "history answer" }]),
                "2026-10-27T05:00:05Z"
            )
        );
        write_transcript(dir.path(), session_id, &history);

        let engine = ClaudeEngine::new(dir.path(), "claude");
        let mut rx = engine.subscribe();
        engine.refresh_from_disk();
        let seeded_events = drain(&mut rx);
        assert!(
            appended(&seeded_events).is_empty(),
            "cold history must not be replayed as RecordAppended"
        );
        let seeded = engine
            .state()
            .emitted_seq
            .get(session_id)
            .copied()
            .expect("the cursor is seeded");
        let history_max = transcript::parse(&history, false)
            .records
            .iter()
            .map(|record| record.seq)
            .max()
            .unwrap();
        assert_eq!(seeded, history_max);

        let addition = format!(
            "{}{}{}{}",
            user_line("new prompt", "2026-10-27T05:01:00Z"),
            tool_use_line("2026-10-27T05:01:02Z"),
            tool_result_line("a.txt", "2026-10-27T05:01:03Z"),
            assistant_line(
                json!([{ "type": "text", "text": "one file" }]),
                "2026-10-27T05:01:05Z"
            )
        );
        let path = dir.path().join("proj").join(format!("{session_id}.jsonl"));
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(addition.as_bytes())
            .unwrap();

        engine.sync_live_records(session_id, false);
        let live = appended(&drain(&mut rx));
        let full = format!("{history}{addition}");
        let expected: Vec<Record> = transcript::parse(&full, false)
            .records
            .into_iter()
            .filter(|record| record.seq > seeded)
            .collect();
        assert_eq!(live, expected);
        assert!(live.windows(2).all(|pair| pair[0].seq < pair[1].seq));
        let kinds: Vec<RecordKind> = live.iter().map(|record| record.kind).collect();
        assert!(kinds.contains(&RecordKind::UserMessage));
        assert!(kinds.contains(&RecordKind::ToolCall));
        assert!(kinds.contains(&RecordKind::ToolResult));
        assert!(kinds.contains(&RecordKind::AssistantMessage));
        assert!(kinds.contains(&RecordKind::TurnEnd));
        assert!(live
            .iter()
            .all(|record| record.text.as_deref() != Some("history prompt")));
        assert!(live
            .iter()
            .any(|record| record.text.as_deref() == Some("new prompt")));

        engine.sync_live_records(session_id, false);
        assert!(
            appended(&drain(&mut rx)).is_empty(),
            "a second sync must not emit the same rows"
        );
    }

    #[tokio::test]
    async fn a_created_session_emits_its_first_turn_and_closes_it() {
        let dir = tempfile::tempdir().unwrap();
        let engine = ClaudeEngine::new(dir.path(), "claude");
        let mut rx = engine.subscribe();
        let key = engine.create(Some("/tmp/work")).await.unwrap();
        assert_eq!(engine.state().emitted_seq.get(&key.id).copied(), Some(0));
        let _ = drain(&mut rx);

        let body = format!(
            "{}{}{}{}",
            user_line("do the thing", "2026-10-27T05:00:00Z"),
            tool_use_line("2026-10-27T05:00:02Z"),
            tool_result_line("ok", "2026-10-27T05:00:03Z"),
            assistant_line(
                json!([{ "type": "text", "text": "done" }]),
                "2026-10-27T05:00:05Z"
            )
        );
        write_transcript(dir.path(), &key.id, &body);
        engine.state().active.insert(key.id.clone());

        engine.sync_live_records(&key.id, false);
        let open = appended(&drain(&mut rx));
        assert!(open.windows(2).all(|pair| pair[0].seq < pair[1].seq));
        assert!(open
            .iter()
            .any(|record| record.kind == RecordKind::TurnStart));
        assert!(open
            .iter()
            .any(|record| record.kind == RecordKind::UserMessage));
        assert!(open
            .iter()
            .any(|record| record.kind == RecordKind::ToolCall));
        assert!(open
            .iter()
            .any(|record| record.kind == RecordKind::ToolResult));
        assert!(open.iter().all(|record| record.kind != RecordKind::TurnEnd));
        assert!(open.iter().any(|record| {
            record.kind == RecordKind::AssistantMessage && record.text.as_deref() == Some("done")
        }));

        engine.state().active.remove(&key.id);
        engine.sync_live_records(&key.id, false);
        let closed = appended(&drain(&mut rx));
        assert!(closed.windows(2).all(|pair| pair[0].seq < pair[1].seq));
        assert!(closed
            .iter()
            .all(|record| record.kind != RecordKind::AssistantMessage));
        assert!(closed
            .iter()
            .any(|record| record.kind == RecordKind::TurnEnd));
        assert!(closed.iter().all(|record| {
            record.kind == RecordKind::AssistantMessage || record.kind == RecordKind::TurnEnd
        }));

        let mut all = open;
        all.extend(closed);
        let expected = transcript::parse(&body, false).records;
        assert_eq!(all, expected);

        engine.sync_live_records(&key.id, false);
        assert!(appended(&drain(&mut rx)).is_empty());
    }

    #[tokio::test]
    async fn running_text_blocks_are_emitted_incrementally_without_replays() {
        let dir = tempfile::tempdir().unwrap();
        let session_id = "bbbb1111-2222-3333-4444-555566667777";
        let engine = ClaudeEngine::new(dir.path(), "claude");
        let mut rx = engine.subscribe();
        write_transcript(dir.path(), session_id, "");
        engine.state().emitted_seq.insert(session_id.to_string(), 0);
        engine.state().active.insert(session_id.to_string());

        let first = format!(
            "{}{}",
            user_line("check this", "2026-10-27T05:00:00Z"),
            assistant_line(
                json!([
                    { "type": "text", "text": "first report" },
                    { "type": "tool_use", "id": "toolu_1", "name": "Bash", "input": { "command": "ls" } },
                    { "type": "text", "text": "checking files" }
                ]),
                "2026-10-27T05:00:01Z"
            )
        );
        write_transcript(dir.path(), session_id, &first);
        engine.sync_live_records(session_id, false);
        let first_events = appended(&drain(&mut rx));
        let expected = transcript::parse(&first, true).records;
        assert_eq!(first_events, expected);
        assert_eq!(
            first_events
                .iter()
                .filter(|record| record.kind == RecordKind::AssistantMessage)
                .filter_map(|record| record.text.as_deref())
                .collect::<Vec<_>>(),
            vec!["first report", "checking files"]
        );

        let addition = assistant_line(
            json!([{ "type": "text", "text": "third report" }]),
            "2026-10-27T05:00:02Z",
        );
        std::fs::OpenOptions::new()
            .append(true)
            .open(dir.path().join("proj").join(format!("{session_id}.jsonl")))
            .unwrap()
            .write_all(addition.as_bytes())
            .unwrap();
        engine.sync_live_records(session_id, false);
        let appended_live = appended(&drain(&mut rx));
        assert_eq!(appended_live.len(), 1);
        assert_eq!(appended_live[0].text.as_deref(), Some("third report"));
        engine.sync_live_records(session_id, false);
        assert!(appended(&drain(&mut rx)).is_empty());

        engine.state().active.remove(session_id);
        engine.sync_live_records(session_id, false);
        let closed = appended(&drain(&mut rx));
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].kind, RecordKind::TurnEnd);
    }
}
