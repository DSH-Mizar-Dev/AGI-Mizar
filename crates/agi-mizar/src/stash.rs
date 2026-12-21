//! The sending half of the offline mailbox.
//!
//! A phone in a pocket has no socket, so the live state channel cannot reach it.
//! The host already keeps the turn's journal (`session.stream`), so when a device
//! goes away this module seals that journal into a bundle and PUTs it to the
//! relay's mailbox. The relay stores ciphertext only; the phone pulls and opens it
//! when the host is offline.
//!
//! ### Why the key never leaves the two ends
//!
//! `K` comes from the device token's hash and the room (`derive_key`), and the
//! relay is handed only `stash_cred`, a one-way digest. Neither can be turned
//! back into the token, and the relay holding the ciphertext learns nothing but
//! sizes and times.
//!
//! ### Why one bundle per session
//!
//! The relay keeps the newest few bundles per `(device, session)` and the PUT
//! headers name one session, so a mailbox entry is exactly one session's current
//! turn. Grouping sessions would make retention drop turns from unrelated
//! conversations together.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use agi_core::{Core, StreamReplay};
use agi_layout::JournalEntry;
use agi_protocol::session_state::StateKind;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use futures_util::future::BoxFuture;
use hkdf::Hkdf;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot};

use crate::server::MizarServer;
use crate::store::Device;

/// The capability a phone names in its `hello` to ask for a mailbox.
pub const CAPABILITY: &str = "stash.v1";

/// HKDF context, shared with the phone. Do not change without a new version.
const KEY_INFO: &[u8] = b"mizar/offline-stash/v1";

/// The domain separator the pull credential is hashed under.
const CRED_PREFIX: &str = "mizar/offline-stash/cred:v1";

/// Envelope version byte.
const ENVELOPE_VERSION: u8 = 1;

/// A bundle is capped at 512 KiB by the wire spec.
const MAX_BUNDLE_BYTES: usize = 512 * 1024;

/// How long a state change may sit before it becomes one refreshed bundle.
const DEBOUNCE: Duration = Duration::from_secs(2);

/// Bytes the envelope adds around the plaintext: version, reserved, nonce, tag.
const ENVELOPE_OVERHEAD: usize = 2 + 12 + 16;

/// The longest a quiet detached device can go without a fresh bundle.
const FALLBACK: Duration = Duration::from_secs(30);

/// The longest retry pause after a failed PUT.
const MAX_BACKOFF: Duration = Duration::from_secs(300);

/// Content key for one `(token, room)` pair.
pub fn derive_key(token_hash: &str, room: &str) -> [u8; 32] {
    // `token_hash` is already lowercase hex (store::hash_token), which is the
    // exact input the phone hashes, so use it as bytes rather than re-hashing.
    let hkdf = Hkdf::<Sha256>::new(Some(room.as_bytes()), token_hash.as_bytes());
    let mut key = [0u8; 32];
    hkdf.expand(KEY_INFO, &mut key)
        .expect("32 bytes is a valid HKDF output length");
    key
}

/// The credential the relay compares when a phone pulls.
pub fn derive_cred(token_hash: &str, room: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(CRED_PREFIX.as_bytes());
    hasher.update(token_hash.as_bytes());
    hasher.update(room.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// The AEAD's associated data, byte-for-byte as the wire spec spells it.
pub fn aad(room: &str, host_id: &str, device_id: &str, bundle_id: &str, created_at: i64) -> String {
    format!("v1|{room}|{host_id}|{device_id}|{bundle_id}|{created_at}")
}

/// Seal a bundle into the wire envelope:
/// `[version=1][reserved=0][nonce 12][ciphertext || tag]`.
pub fn seal(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &str,
    plaintext: &[u8],
) -> Result<Vec<u8>, String> {
    let cipher = ChaCha20Poly1305::new_from_slice(key).map_err(|error| error.to_string())?;
    let ciphertext = cipher
        .encrypt(
            Nonce::from_slice(nonce),
            Payload {
                msg: plaintext,
                aad: aad.as_bytes(),
            },
        )
        .map_err(|_| "the bundle did not encrypt".to_string())?;
    let mut envelope = Vec::with_capacity(2 + nonce.len() + ciphertext.len());
    envelope.push(ENVELOPE_VERSION);
    envelope.push(0);
    envelope.extend_from_slice(nonce);
    envelope.extend_from_slice(&ciphertext);
    Ok(envelope)
}

/// Open an envelope, returning `None` for anything this build cannot read.
pub fn open(key: &[u8; 32], envelope: &[u8], aad: &str) -> Option<Vec<u8>> {
    if envelope.len() < 2 + 12 || envelope[0] != ENVELOPE_VERSION {
        return None;
    }
    let cipher = ChaCha20Poly1305::new_from_slice(key).ok()?;
    cipher
        .decrypt(
            Nonce::from_slice(&envelope[2..14]),
            Payload {
                msg: &envelope[14..],
                aad: aad.as_bytes(),
            },
        )
        .ok()
}

/// One bundle of turns, encrypted before it leaves this process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Bundle {
    pub v: u8,
    pub bundle_id: String,
    pub room: String,
    pub host_id: String,
    pub device_id: String,
    pub epoch: u64,
    pub created_at: i64,
    pub turns: Vec<Turn>,
}

/// One session's current turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Turn {
    pub session_id: String,
    pub turn: u32,
    pub started_at: i64,
    pub ended_at: i64,
    pub state: u8,
    pub interval: u32,
    pub text_seq: u32,
    pub truncated: bool,
    pub entries: Vec<Entry>,
}

/// One journal interval, shaped exactly like `session.stream` hands it out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub interval: u32,
    pub state: u8,
    pub text: String,
    #[serde(rename = "final")]
    pub final_: bool,
}

impl From<&JournalEntry> for Entry {
    fn from(entry: &JournalEntry) -> Self {
        Self {
            interval: entry.interval,
            state: entry.state.code(),
            text: entry.text.clone(),
            final_: entry.final_,
        }
    }
}

/// Build the turn a bundle carries, if the journal has anything worth sending.
///
/// An interval with no text is still part of the turn (the phone uses interval
/// numbers to order the narration), but a turn whose every interval is empty is
/// a state change the phone gains nothing from.
/// Stable journal fingerprint for deduplicating PUTs.
///
/// Bundle metadata (`bundleId`, `createdAt`, nonce) changes every attempt; only
/// the turn body matters for "did the phone already have this text".
#[derive(Serialize)]
struct TurnContentDigest {
    #[serde(rename = "sessionId")]
    session_id: String,
    turn: u32,
    #[serde(rename = "startedAt")]
    started_at: i64,
    #[serde(rename = "endedAt")]
    ended_at: i64,
    state: u8,
    entries: Vec<Entry>,
}

/// Hash the plaintext turn fields that define journal content.
pub fn turn_content_hash(turn: &Turn) -> [u8; 32] {
    let digest = TurnContentDigest {
        session_id: turn.session_id.clone(),
        turn: turn.turn,
        started_at: turn.started_at,
        ended_at: turn.ended_at,
        state: turn.state,
        entries: turn.entries.clone(),
    };
    let bytes = serde_json::to_vec(&digest).unwrap_or_default();
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    hasher.finalize().into()
}

/// A process epoch every client can read back.
///
/// The value exists to tell "the desktop restarted" from "the same process
/// caught up", and it crosses the wire as a JSON number. Clients decode that
/// number into a *signed* 64-bit integer, so a seed above `i64::MAX` -- half of
/// all random seeds -- made the whole bundle fail to decode on the phone: the
/// turn was acknowledged and thrown away, and the only symptom was a pull that
/// reported `0 opened`. Masking to 63 bits keeps every process distinct while
/// keeping the number readable.
pub fn wire_epoch(seed: u64) -> u64 {
    (seed & i64::MAX as u64).max(1)
}

/// Seed the offline-stash recipient set at process start.
pub fn seed_recipients(roster: &[Device], live_sockets: &HashSet<String>) -> HashSet<String> {
    roster
        .iter()
        .filter(|device| {
            device.is_live() && device.stash_cred.is_some() && !live_sockets.contains(&device.id)
        })
        .map(|device| device.id.clone())
        .collect()
}

/// Which devices a flush should target.
pub fn flush_device_ids(
    recipients: &HashSet<String>,
    roster: &[Device],
    exit: bool,
) -> Vec<String> {
    if exit {
        roster
            .iter()
            .filter(|device| device.is_live() && device.stash_cred.is_some())
            .map(|device| device.id.clone())
            .collect()
    } else {
        recipients.iter().cloned().collect()
    }
}

/// Whether a successful PUT already carried this journal body.
pub fn unchanged_since_last_put(
    last: &HashMap<(String, String), [u8; 32]>,
    device_id: &str,
    session_id: &str,
    turn: &Turn,
) -> bool {
    let key = (device_id.to_string(), session_id.to_string());
    last.get(&key)
        .is_some_and(|previous| *previous == turn_content_hash(turn))
}

pub fn turn_of(
    session_id: &str,
    replay: &StreamReplay,
    started_at: i64,
    ended_at: i64,
) -> Option<Turn> {
    let turn = replay.turn?;
    if !replay.entries.iter().any(|entry| !entry.text.is_empty()) {
        return None;
    }
    Some(Turn {
        session_id: session_id.to_string(),
        turn,
        started_at,
        ended_at,
        state: replay.state.code(),
        interval: replay.interval,
        text_seq: replay.text_seq,
        truncated: replay.truncated,
        entries: replay.entries.iter().map(Entry::from).collect(),
    })
}

/// Turn timestamps remembered by the host.
///
/// The state machine is deliberately clock-free, and the journal carries no
/// times, so the stash is where "this turn started before the phone left" is
/// recorded. The first time a turn is seen stands in for its start; it is exact
/// when the device detaches and approximate when the host restarts mid-turn.
#[derive(Default)]
pub struct TurnTimes {
    turns: HashMap<String, (u32, i64, i64)>,
}

impl TurnTimes {
    /// The `(startedAt, endedAt)` for this session's current turn.
    pub fn stamps(&mut self, session_id: &str, replay: &StreamReplay, now: i64) -> (i64, i64) {
        let Some(turn) = replay.turn else {
            return (0, 0);
        };
        let terminal = replay.state.kind() == StateKind::Terminal;
        match self.turns.get_mut(session_id) {
            Some((seen, started, ended)) if *seen == turn => {
                if terminal && *ended == 0 {
                    *ended = now;
                }
                (*started, *ended)
            }
            _ => {
                let ended = if terminal { now } else { 0 };
                self.turns
                    .insert(session_id.to_string(), (turn, now, ended));
                (now, ended)
            }
        }
    }
}

/// The 2 s debounce, as a pure state so its window can be tested without tokio.
#[derive(Default)]
pub struct Debouncer {
    deadline: Option<Instant>,
}

impl Debouncer {
    /// A state change arrived: wait two seconds for the next one.
    pub fn trigger(&mut self, now: Instant) {
        self.deadline = Some(now + DEBOUNCE);
    }

    pub fn clear(&mut self) {
        self.deadline = None;
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    pub fn due(&self, now: Instant) -> bool {
        self.deadline.is_some_and(|deadline| now >= deadline)
    }
}

/// Exponential retry for one `(device, session)` after a failed PUT.
#[derive(Default)]
struct Backoff {
    attempts: u32,
    next_at: Option<Instant>,
}

impl Backoff {
    fn allows(&self, now: Instant) -> bool {
        self.next_at.is_none_or(|next| now >= next)
    }

    fn fail(&mut self, now: Instant) {
        self.attempts = self.attempts.saturating_add(1);
        // 2 s, 4 s, 8 s … capped. The cap matters because the relay may be down
        // for the whole time the laptop lid is shut.
        let seconds = 1u64 << self.attempts.min(8);
        let delay = Duration::from_secs(seconds).min(MAX_BACKOFF);
        self.next_at = Some(now + delay);
    }

    fn reset(&mut self) {
        self.attempts = 0;
        self.next_at = None;
    }
}

/// Why a PUT or DELETE did not succeed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StashError {
    /// The relay does not know the mailbox routes (404/405). Do not retry.
    Unsupported,
    /// Anything else worth retrying with backoff.
    Transport,
}

/// One bundle on its way to the relay.
pub struct PutRequest {
    pub device_id: String,
    pub session_id: String,
    pub bundle_id: String,
    pub created_at: i64,
    pub cred: String,
    pub body: Vec<u8>,
}

/// The network seam, so the mailbox logic is testable without a relay.
pub trait StashTransport: Send + Sync {
    fn put(&self, request: PutRequest) -> BoxFuture<'_, Result<(), StashError>>;
    fn delete_device(&self, device_id: String) -> BoxFuture<'_, Result<(), StashError>>;
}

/// Signals the socket lifecycle and the state channel send the manager.
enum Signal {
    Attached(String),
    Detached(String),
    Flush(oneshot::Sender<()>),
}

/// What the manager task and the server share.
struct Shared {
    core: Arc<Core>,
    server: Weak<MizarServer>,
    transport: Arc<dyn StashTransport>,
    epoch: u64,
    detached: Mutex<HashSet<String>>,
    /// Relay origins that answered 404/405: this process does not try again.
    unsupported: Mutex<HashSet<String>>,
    backoff: Mutex<HashMap<(String, String), Backoff>>,
    times: Mutex<TurnTimes>,
    /// Last successful PUT fingerprint per `(device, session)`.
    last_put: Mutex<HashMap<(String, String), [u8; 32]>>,
}

/// The handle the server keeps.
pub struct StashManager {
    shared: Arc<Shared>,
    signals: mpsc::UnboundedSender<Signal>,
}

/// Managers alive in this process, so the exit path can flush them.
fn registry() -> &'static Mutex<Vec<Weak<StashManager>>> {
    static REGISTRY: OnceLock<Mutex<Vec<Weak<StashManager>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(Vec::new()))
}

impl StashManager {
    /// Create the manager and start its task.
    pub fn start(server: &Arc<MizarServer>) -> Arc<Self> {
        let (signals, receiver) = mpsc::unbounded_channel();
        let transport: Arc<dyn StashTransport> = Arc::new(RelayTransport {
            server: Arc::downgrade(server),
        });
        let mut seed = [0u8; 8];
        rand::rngs::OsRng.fill_bytes(&mut seed);
        let live = server.stash_live_socket_devices();
        let recipients = seed_recipients(&server.roster(), &live);
        let shared = Arc::new(Shared {
            core: Arc::clone(server.core()),
            server: Arc::downgrade(server),
            transport,
            // One value per process: the phone uses it to tell "the desktop
            // restarted" from "the same process caught up".
            epoch: wire_epoch(u64::from_le_bytes(seed)),
            detached: Mutex::new(recipients),
            unsupported: Mutex::new(HashSet::new()),
            backoff: Mutex::new(HashMap::new()),
            times: Mutex::new(TurnTimes::default()),
            last_put: Mutex::new(HashMap::new()),
        });
        let manager = Arc::new(Self { shared, signals });
        registry()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(Arc::downgrade(&manager));
        tokio::spawn(run(Arc::clone(&manager.shared), receiver));
        manager
    }

    /// A phone opened a socket: this device is no longer a candidate.
    pub fn attached(&self, device_id: &str) {
        let _ = self.signals.send(Signal::Attached(device_id.to_string()));
    }

    /// The last socket for this device closed: write now, then debounce.
    pub fn detached(&self, device_id: &str) {
        let _ = self.signals.send(Signal::Detached(device_id.to_string()));
    }

    /// Best-effort flush during process exit.
    pub async fn flush_on_exit(&self) {
        let (tx, rx) = oneshot::channel();
        if self.signals.send(Signal::Flush(tx)).is_err() {
            return;
        }
        let _ = tokio::time::timeout(Duration::from_secs(3), rx).await;
    }

    /// A revoked device's mailbox is deleted from the relay.
    ///
    /// Best-effort and detached from the revoke call: revocation is a local
    /// decision that must not fail because the tunnel happens to be down.
    pub fn revoke_device(&self, device_id: String) {
        let transport = Arc::clone(&self.shared.transport);
        tokio::spawn(async move {
            match transport.delete_device(device_id).await {
                Ok(()) => tracing::info!("stash: deleted a revoked device's mailbox"),
                Err(error) => tracing::debug!("stash: could not delete the mailbox: {error:?}"),
            }
        });
    }
}

/// Whether the mailbox may write at all.
///
/// `MIZAR_STASH=0` turns the feature off without needing an account, so a test
/// run never reaches a real relay. `MIZAR_STASH=1` forces it on: the entitlement
/// the gate reads is the account snapshot the window last fetched, and a
/// development machine that has never signed in (or is signed in to a plan the
/// account service will not confirm yet) would otherwise make the feature
/// impossible to try at all.
///
/// The implicit developer mode forces it on too, at the same priority: a lab
/// relay is where sealed turns are being tried, and the account's plan is
/// exactly the signal a lab machine does not have. The marker's URL is parsed
/// by `agi_core::developer` so the relay decision and this one cannot disagree
/// about what counts as the mode being on.
pub fn enabled(core: &Core, now: i64) -> bool {
    match std::env::var("MIZAR_STASH").as_deref() {
        Ok("0") => return false,
        Ok("1") => return true,
        _ => {}
    }
    if developer_mode() {
        return true;
    }
    core.account_user()
        .is_some_and(|user| plan_allows(&user.plan, user.paid_until, now))
}

/// Whether the implicit developer mode is on.
///
/// Same inputs as the tunnel decision: the `MIZAR_DEV_RELAY` override first,
/// then `<data_dir>/developer-relay`. A value this module cannot parse as an
/// HTTP(S) base is not the mode — a typo in the marker must not silently force a
/// feature the account has not paid for.
fn developer_mode() -> bool {
    agi_core::developer::developer_relay(
        &agi_platform::data_dir(),
        std::env::var(agi_core::developer::DEVELOPER_RELAY_ENV)
            .ok()
            .as_deref(),
    )
    .is_some()
}

/// Whether an account's plan is eligible.
///
/// A missing `paid_until` is treated as "no paid period": the plan string comes
/// from the relay, and only an explicit future end is evidence the subscription
/// is current. A lifetime plan that omitted the field would stay silent rather
/// than write a mailbox nobody asked for.
pub fn plan_allows(plan: &str, paid_until: Option<i64>, now: i64) -> bool {
    plan == "paid" && paid_until.is_some_and(|until| until > now)
}

/// A settled narrative is the phone's last look at the turn, same as a terminal
/// state frame. Anything still moving only marks the mailbox dirty.
fn narrative_flushes_now(event: &agi_layout::NarrativeEvent) -> bool {
    match event {
        agi_layout::NarrativeEvent::Answer(answer) => answer.final_,
        agi_layout::NarrativeEvent::Update(update) => {
            update.segment.ended_at.is_some()
                || matches!(
                    update.segment.phase,
                    agi_protocol::NarrativePhase::Completed
                        | agi_protocol::NarrativePhase::Interrupted
                        | agi_protocol::NarrativePhase::Stalled
                )
        }
    }
}

async fn run(shared: Arc<Shared>, mut signals: mpsc::UnboundedReceiver<Signal>) {
    let mut states = shared.core.subscribe_states();
    let mut narratives = shared.core.subscribe_narrative();
    let mut fallback = tokio::time::interval(FALLBACK);
    fallback.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut debouncer = Debouncer::default();

    loop {
        let deadline = debouncer.deadline();
        tokio::select! {
            signal = signals.recv() => match signal {
                None => break,
                Some(Signal::Attached(device)) => {
                    let mut set = shared.detached.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    set.remove(&device);
                    if set.is_empty() {
                        debouncer.clear();
                    }
                }
                Some(Signal::Detached(device)) => {
                    shared.detached.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(device);
                    debouncer.clear();
                    shared.flush().await;
                }
                Some(Signal::Flush(done)) => {
                    shared.flush_on_exit().await;
                    let _ = done.send(());
                }
            },
            frame = states.recv() => match frame {
                Ok((_session, bytes)) => {
                    if shared.has_detached() {
                        let terminal = agi_protocol::state_frame::StateFrame::decode(&bytes)
                            .is_ok_and(|frame| frame.state.kind() == StateKind::Terminal);
                        if terminal {
                            // `turn/end` is the phone's last chance to get the
                            // final answer before the mailbox goes quiet.
                            debouncer.clear();
                            shared.flush().await;
                        } else {
                            debouncer.trigger(Instant::now());
                        }
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            },
            narrative = narratives.recv() => match narrative {
                Ok(event) => {
                    if !shared.has_detached() {
                        continue;
                    }
                    if narrative_flushes_now(&event) {
                        debouncer.clear();
                        shared.flush().await;
                    } else {
                        debouncer.trigger(Instant::now());
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            },
            _ = fallback.tick() => {
                if shared.has_detached() {
                    debouncer.clear();
                    shared.flush().await;
                }
            },
            _ = sleep_until(deadline) => {
                if debouncer.due(Instant::now()) {
                    debouncer.clear();
                    shared.flush().await;
                }
            },
        }
    }
}

/// Sleep until `deadline`, or forever when there is none.
async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => {
            let now = Instant::now();
            if deadline > now {
                tokio::time::sleep(deadline - now).await;
            }
        }
        None => futures_util::future::pending::<()>().await,
    }
}

impl Shared {
    fn has_detached(&self) -> bool {
        !self
            .detached
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_empty()
    }

    async fn flush(&self) {
        self.flush_mode(false).await;
    }

    async fn flush_on_exit(&self) {
        self.flush_mode(true).await;
    }

    async fn flush_mode(&self, exit: bool) {
        let Some(server) = self.server.upgrade() else {
            return;
        };
        let now_ms = crate::pairing::now_ms();
        if !enabled(&self.core, now_ms) {
            return;
        }
        let Some((origin, room)) = server.relay_place() else {
            return;
        };
        if self
            .unsupported
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(&origin)
        {
            return;
        }
        let recipients = self
            .detached
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let roster = server.roster();
        let device_ids = flush_device_ids(&recipients, &roster, exit);
        if device_ids.is_empty() {
            return;
        }
        if exit {
            // The exit path is the only one that writes for a device that still
            // looks connected, so the count is the difference between "the last
            // turn went out" and "the mailbox is empty because nothing was
            // targeted".
            tracing::info!(
                devices = device_ids.len(),
                "stash: writing every registered device before exit"
            );
        }
        let streams = self.core.stream_snapshot();
        tracing::debug!(
            streams = streams.len(),
            devices = device_ids.len(),
            "stash: flush candidates"
        );
        for device_id in device_ids {
            let Some(device) = roster
                .iter()
                .find(|device| device.id == device_id && device.is_live())
            else {
                continue;
            };
            let Some(cred) = device.stash_cred.clone() else {
                continue;
            };
            let key = derive_key(&device.token_hash, &room);
            for (session, replay) in &streams {
                if !server.session_visible_to(device, session) {
                    continue;
                }
                let session_id = session.to_string();
                let (started_at, ended_at) = self
                    .times
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .stamps(&session_id, replay, now_ms);
                let Some(turn) = turn_of(&session_id, replay, started_at, ended_at) else {
                    tracing::debug!(
                        session = %session_id,
                        turn = ?replay.turn,
                        entries = replay.entries.len(),
                        "stash: nothing to send for this session"
                    );
                    continue;
                };
                let backoff_key = (device.id.clone(), session_id.clone());
                {
                    let backoff = self
                        .backoff
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if backoff
                        .get(&backoff_key)
                        .is_some_and(|backoff| !backoff.allows(Instant::now()))
                    {
                        continue;
                    }
                }
                {
                    let last_put = self
                        .last_put
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if unchanged_since_last_put(&last_put, &device.id, &session_id, &turn) {
                        continue;
                    }
                }
                let fingerprint = turn_content_hash(&turn);
                let bundle_id = uuid::Uuid::new_v4().simple().to_string();
                let bundle = Bundle {
                    v: 1,
                    bundle_id: bundle_id.clone(),
                    room: room.clone(),
                    host_id: server.host_id(),
                    device_id: device.id.clone(),
                    epoch: self.epoch,
                    created_at: now_ms,
                    turns: vec![turn],
                };
                let Ok(plaintext) = serde_json::to_vec(&bundle) else {
                    continue;
                };
                // The relay caps the *envelope*, and the envelope is the plaintext
                // plus a two-byte header, the nonce and the tag. Checking the
                // plaintext alone would let a bundle that fits here be refused
                // there as a 413.
                if plaintext.len() + ENVELOPE_OVERHEAD > MAX_BUNDLE_BYTES {
                    tracing::warn!(
                        bytes = plaintext.len(),
                        "stash: a bundle was too large for the mailbox"
                    );
                    continue;
                }
                let mut nonce = [0u8; 12];
                rand::rngs::OsRng.fill_bytes(&mut nonce);
                let aad = aad(
                    &room,
                    &bundle.host_id,
                    &bundle.device_id,
                    &bundle.bundle_id,
                    bundle.created_at,
                );
                let Ok(envelope) = seal(&key, &nonce, &aad, &plaintext) else {
                    continue;
                };
                let request = PutRequest {
                    device_id: bundle.device_id.clone(),
                    session_id: session_id.clone(),
                    bundle_id,
                    created_at: bundle.created_at,
                    cred: cred.clone(),
                    body: envelope,
                };
                match self.transport.put(request).await {
                    Ok(()) => {
                        // The mailbox is the only place these letters exist:
                        // there is no way to read them back from the relay, and
                        // a silent success leaves "was it written?" answerable
                        // only by moving the phone. One line per bundle, at
                        // info, is what a staged run is checked against.
                        tracing::info!(
                            bytes = plaintext.len(),
                            exit,
                            session = %session_id,
                            device = %device.id,
                            "stash: wrote a bundle"
                        );
                        self.last_put
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .insert(backoff_key.clone(), fingerprint);
                        if let Some(backoff) = self
                            .backoff
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .get_mut(&backoff_key)
                        {
                            backoff.reset();
                        }
                    }
                    Err(StashError::Unsupported) => {
                        // A relay from before the mailbox existed. Remember it
                        // for the life of this process; a PUT every 30 s that
                        // can never succeed is pure noise.
                        tracing::info!("stash: this relay has no mailbox; not trying again");
                        self.unsupported
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .insert(origin.clone());
                        return;
                    }
                    Err(StashError::Transport) => {
                        self.backoff
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .entry(backoff_key)
                            .or_default()
                            .fail(Instant::now());
                    }
                }
            }
        }
    }
}

/// The real transport: the server's tunnel HTTP client.
struct RelayTransport {
    server: Weak<MizarServer>,
}

impl StashTransport for RelayTransport {
    fn put(&self, request: PutRequest) -> BoxFuture<'_, Result<(), StashError>> {
        Box::pin(async move {
            let Some(server) = self.server.upgrade() else {
                return Err(StashError::Transport);
            };
            let headers = [
                ("x-stash-device", request.device_id),
                ("x-stash-session", request.session_id),
                ("x-stash-bundle", request.bundle_id),
                ("x-stash-created", request.created_at.to_string()),
                ("x-stash-cred", request.cred),
            ];
            match server
                .relay_request(
                    reqwest::Method::PUT,
                    "/stash/v1/put",
                    &headers,
                    Some(request.body),
                )
                .await
            {
                Ok((status, _)) if (200..300).contains(&status) => Ok(()),
                Ok((404 | 405, _)) => Err(StashError::Unsupported),
                Ok((413, _)) => {
                    // Too large for the relay's body cap. Retrying cannot help:
                    // the bundle is assembled from the same journal each time,
                    // so drop it and let the next turn's smaller one through.
                    tracing::debug!("stash: the relay refused a bundle as too large");
                    Ok(())
                }
                Ok((status, _)) => {
                    tracing::debug!(status, "stash: the relay refused a bundle");
                    Err(StashError::Transport)
                }
                Err(error) => {
                    tracing::debug!("stash: the PUT did not leave the host: {error}");
                    Err(StashError::Transport)
                }
            }
        })
    }

    fn delete_device(&self, device_id: String) -> BoxFuture<'_, Result<(), StashError>> {
        Box::pin(async move {
            let Some(server) = self.server.upgrade() else {
                return Err(StashError::Transport);
            };
            let body = serde_json::to_vec(&json!({ "deviceId": device_id })).unwrap_or_default();
            let headers = [("content-type", "application/json".to_string())];
            match server
                .relay_request(
                    reqwest::Method::DELETE,
                    "/stash/v1/device",
                    &headers,
                    Some(body),
                )
                .await
            {
                // An older relay has no mailbox and therefore nothing to delete.
                Ok((404 | 405, _)) => Ok(()),
                Ok((status, _)) if (200..300).contains(&status) => Ok(()),
                Ok((_status, _)) => Err(StashError::Transport),
                Err(_) => Err(StashError::Transport),
            }
            .inspect(|result| {
                tracing::debug!(?result, "stash: device revocation acknowledged");
            })
        })
    }
}

/// Flush every live manager, best-effort, for the process exit path.
pub async fn flush_all_on_exit() {
    let managers: Vec<Arc<StashManager>> = registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .filter_map(Weak::upgrade)
        .collect();
    for manager in managers {
        manager.flush_on_exit().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agi_protocol::SessionState;
    use base64::Engine;

    fn narrative_segment(
        phase: agi_protocol::NarrativePhase,
    ) -> agi_protocol::TurnNarrativeSegment {
        agi_protocol::TurnNarrativeSegment {
            segment_id: "seg".into(),
            turn: None,
            anchor_seq: None,
            phase,
            focus: "reading".into(),
            summary: None,
            started_at: 1,
            ended_at: None,
            thinking: None,
            items: Vec::new(),
        }
    }

    #[test]
    fn a_settled_narrative_flushes_the_mailbox_immediately() {
        let final_answer = agi_protocol::NarrativeAnswerEvent {
            session_id: "dsh:s".into(),
            segment_id: "seg".into(),
            turn: None,
            delta: String::new(),
            full: true,
            final_: true,
        };
        assert!(narrative_flushes_now(&agi_layout::NarrativeEvent::Answer(
            final_answer
        )));
        let partial = agi_protocol::NarrativeAnswerEvent {
            session_id: "dsh:s".into(),
            segment_id: "seg".into(),
            turn: None,
            delta: "…".into(),
            full: false,
            final_: false,
        };
        assert!(!narrative_flushes_now(&agi_layout::NarrativeEvent::Answer(
            partial
        )));
        let settled =
            agi_layout::NarrativeEvent::Update(Box::new(agi_protocol::NarrativeUpdateEvent {
                session_id: "dsh:s".into(),
                revision: 1,
                segment: narrative_segment(agi_protocol::NarrativePhase::Completed),
                provenance: None,
            }));
        assert!(narrative_flushes_now(&settled));
        let running =
            agi_layout::NarrativeEvent::Update(Box::new(agi_protocol::NarrativeUpdateEvent {
                session_id: "dsh:s".into(),
                revision: 2,
                segment: narrative_segment(agi_protocol::NarrativePhase::Running),
                provenance: None,
            }));
        assert!(!narrative_flushes_now(&running));
    }

    fn vectors() -> serde_json::Value {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../protocol/fixtures/stash/vectors.json"
        );
        serde_json::from_str(&std::fs::read_to_string(path).expect("vectors.json")).expect("json")
    }

    #[test]
    fn derivation_matches_the_cross_language_vectors() {
        let vectors = vectors();
        let derivation = &vectors["derivation"];
        let token = derivation["token"].as_str().unwrap();
        let room = derivation["room"].as_str().unwrap();
        let token_hash = crate::store::hash_token(token);
        assert_eq!(token_hash, derivation["tokenHash"].as_str().unwrap());
        let key = derive_key(&token_hash, room);
        let key_hex: String = key.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(key_hex, derivation["key"].as_str().unwrap());
        assert_eq!(
            derive_cred(&token_hash, room),
            derivation["cred"].as_str().unwrap()
        );
    }

    #[test]
    fn envelopes_match_the_cross_language_vectors() {
        let vectors = vectors();
        let derivation = &vectors["derivation"];
        let token_hash = crate::store::hash_token(derivation["token"].as_str().unwrap());
        let key = derive_key(&token_hash, derivation["room"].as_str().unwrap());
        for envelope in vectors["envelopes"].as_array().unwrap() {
            let nonce_hex = envelope["nonce"].as_str().unwrap();
            let mut nonce = [0u8; 12];
            for (index, byte) in nonce.iter_mut().enumerate() {
                *byte = u8::from_str_radix(&nonce_hex[index * 2..index * 2 + 2], 16).unwrap();
            }
            let aad = envelope["aad"].as_str().unwrap();
            let plaintext = envelope["plaintext"].as_str().unwrap();
            let expected = base64::engine::general_purpose::STANDARD
                .decode(envelope["envelope"].as_str().unwrap())
                .unwrap();
            let sealed = seal(&key, &nonce, aad, plaintext.as_bytes()).unwrap();
            assert_eq!(sealed, expected, "{}", envelope["name"]);
            assert_eq!(
                open(&key, &expected, aad).unwrap(),
                plaintext.as_bytes(),
                "{}",
                envelope["name"]
            );
        }
    }

    #[test]
    fn a_turn_is_shaped_like_session_stream() {
        let replay = StreamReplay {
            turn: Some(12),
            state: SessionState::Completed,
            interval: 58,
            text_seq: 2710,
            entries: vec![
                JournalEntry {
                    interval: 55,
                    state: SessionState::StreamNarration,
                    text: "我先看一下…".to_string(),
                    final_: false,
                },
                JournalEntry {
                    interval: 56,
                    state: SessionState::Tool,
                    text: String::new(),
                    final_: false,
                },
                JournalEntry {
                    interval: 58,
                    state: SessionState::StreamFinal,
                    text: "改好了。".to_string(),
                    final_: true,
                },
            ],
            truncated: false,
        };
        let turn = turn_of(
            "dsh:session-76fadc3d-4383-4ede-8bbf-39b0fcdea9fd",
            &replay,
            1795087000000,
            1795088000000,
        )
        .expect("a non-empty turn");
        assert_eq!(
            serde_json::to_value(&turn).unwrap(),
            json!({
                "sessionId": "dsh:session-76fadc3d-4383-4ede-8bbf-39b0fcdea9fd",
                "turn": 12,
                "startedAt": 1795087000000i64,
                "endedAt": 1795088000000i64,
                "state": 11,
                "interval": 58,
                "textSeq": 2710,
                "truncated": false,
                "entries": [
                    {"interval": 55, "state": 5, "text": "我先看一下…", "final": false},
                    {"interval": 56, "state": 2, "text": "", "final": false},
                    {"interval": 58, "state": 6, "text": "改好了。", "final": true}
                ]
            })
        );
    }

    #[test]
    fn an_empty_journal_is_not_a_turn() {
        let replay = StreamReplay {
            turn: Some(3),
            state: SessionState::Thinking,
            interval: 1,
            text_seq: 0,
            entries: vec![JournalEntry {
                interval: 1,
                state: SessionState::Thinking,
                text: String::new(),
                final_: false,
            }],
            truncated: false,
        };
        assert!(turn_of("dsh:x", &replay, 0, 0).is_none());
    }

    #[test]
    fn several_changes_within_two_seconds_produce_one_flush() {
        let start = Instant::now();
        let mut debouncer = Debouncer::default();
        let mut flushes = 0;
        for at in [
            start,
            start + Duration::from_millis(700),
            start + Duration::from_millis(1900),
        ] {
            debouncer.trigger(at);
            if debouncer.due(at) {
                flushes += 1;
                debouncer.clear();
            }
        }
        // Each change moved the deadline, so none of them was due yet.
        assert_eq!(flushes, 0);
        assert!(!debouncer.due(start + Duration::from_millis(3800)));
        assert!(debouncer.due(start + Duration::from_millis(3901)));
        flushes += 1;
        debouncer.clear();
        assert_eq!(flushes, 1);
        assert!(!debouncer.due(start + Duration::from_secs(60)));
    }

    #[test]
    fn a_failed_put_backs_off_and_then_recovers() {
        let start = Instant::now();
        let mut backoff = Backoff::default();
        assert!(backoff.allows(start));
        backoff.fail(start);
        assert!(!backoff.allows(start + Duration::from_millis(500)));
        assert!(backoff.allows(start + Duration::from_secs(3)));
        backoff.reset();
        assert!(backoff.allows(start));
    }

    #[test]
    fn only_a_current_paid_plan_may_write() {
        assert!(plan_allows("paid", Some(2_000), 1_000));
        assert!(!plan_allows("paid", Some(1_000), 1_000));
        assert!(!plan_allows("paid", Some(999), 1_000));
        assert!(!plan_allows("paid", None, 1_000));
        assert!(!plan_allows("free", Some(2_000), 1_000));
    }

    #[test]
    fn turn_times_record_a_start_and_a_terminal_end() {
        let mut times = TurnTimes::default();
        let running = StreamReplay {
            turn: Some(4),
            state: SessionState::StreamNarration,
            interval: 2,
            text_seq: 3,
            entries: Vec::new(),
            truncated: false,
        };
        assert_eq!(times.stamps("dsh:x", &running, 100), (100, 0));
        assert_eq!(times.stamps("dsh:x", &running, 200), (100, 0));
        let finished = StreamReplay {
            state: SessionState::Completed,
            ..running
        };
        assert_eq!(times.stamps("dsh:x", &finished, 300), (100, 300));
        assert_eq!(times.stamps("dsh:x", &finished, 400), (100, 300));
    }

    /// Environment variables are process-wide and tests run on threads, so the
    /// one test that sets them takes this lock. Nothing else in this crate reads
    /// these three today; this is here so a future test that does cannot race.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn restore(key: &str, value: Option<std::ffi::OsString>) {
        match value {
            Some(value) => std::env::set_var(key, value),
            None => std::env::remove_var(key),
        }
    }

    fn sample_device(id: &str, cred: Option<&str>) -> crate::store::Device {
        crate::store::Device {
            id: id.to_string(),
            name: "phone".to_string(),
            model: None,
            live_activity_at: None,
            hardware: None,
            locale: None,
            token_hash: "abc".to_string(),
            stash_cred: cred.map(str::to_string),
            created_at: 0,
            last_seen_at: 0,
            revoked_at: None,
            access: crate::store::DeviceAccess::Full,
            expires_at: None,
        }
    }

    #[test]
    fn a_registered_offline_phone_is_a_recipient_at_start() {
        let roster = vec![sample_device("phone-1", Some("cred"))];
        let recipients = seed_recipients(&roster, &HashSet::new());
        assert!(recipients.contains("phone-1"));
        assert_eq!(
            flush_device_ids(&recipients, &roster, false),
            vec!["phone-1".to_string()]
        );
    }

    #[test]
    fn a_live_socket_excludes_continuous_flush() {
        let roster = vec![sample_device("phone-1", Some("cred"))];
        let live = HashSet::from([String::from("phone-1")]);
        assert!(seed_recipients(&roster, &live).is_empty());
        let mut recipients = seed_recipients(&roster, &HashSet::new());
        recipients.remove("phone-1");
        assert!(flush_device_ids(&recipients, &roster, false).is_empty());
    }

    #[test]
    fn detach_puts_the_device_back_on_the_recipient_list() {
        let roster = vec![sample_device("phone-1", Some("cred"))];
        let mut recipients = seed_recipients(&roster, &HashSet::from([String::from("phone-1")]));
        assert!(recipients.is_empty());
        recipients.insert("phone-1".to_string());
        assert_eq!(
            flush_device_ids(&recipients, &roster, false),
            vec!["phone-1".to_string()]
        );
    }

    #[test]
    fn unchanged_journal_skips_a_repeat_put() {
        let turn = turn_of(
            "dsh:s",
            &StreamReplay {
                turn: Some(1),
                state: SessionState::Completed,
                interval: 2,
                text_seq: 1,
                entries: vec![JournalEntry {
                    interval: 2,
                    state: SessionState::StreamFinal,
                    text: "done".to_string(),
                    final_: true,
                }],
                truncated: false,
            },
            10,
            20,
        )
        .unwrap();
        let hash = turn_content_hash(&turn);
        let mut last = HashMap::new();
        last.insert((String::from("phone-1"), String::from("dsh:s")), hash);
        assert!(unchanged_since_last_put(&last, "phone-1", "dsh:s", &turn));
        let mut changed = turn.clone();
        changed.entries[0].text.push('!');
        assert!(!unchanged_since_last_put(
            &last, "phone-1", "dsh:s", &changed
        ));
    }

    #[test]
    fn exit_flush_reaches_never_connected_registered_phones() {
        let roster = vec![sample_device("phone-1", Some("cred"))];
        let recipients = HashSet::new();
        let targets = flush_device_ids(&recipients, &roster, true);
        assert_eq!(targets, vec!["phone-1".to_string()]);
    }

    /// A seed above `i64::MAX` made every bundle from that process undecodable
    /// on the phone, which read as "the mailbox is empty".
    #[test]
    fn a_process_epoch_fits_a_signed_client_integer() {
        assert_eq!(wire_epoch(0), 1);
        assert_eq!(wire_epoch(7), 7);
        assert!(wire_epoch(u64::MAX) <= i64::MAX as u64);
        // Distinct processes keep distinct epochs: only the top bit is dropped.
        assert_ne!(wire_epoch(u64::MAX), wire_epoch(1));
    }

    #[test]
    fn phones_without_stash_cred_are_not_recipients() {
        let roster = vec![sample_device("phone-1", None)];
        assert!(seed_recipients(&roster, &HashSet::new()).is_empty());
        assert!(flush_device_ids(&HashSet::new(), &roster, true).is_empty());
    }

    #[test]
    fn a_developer_relay_forces_the_mailbox_on_without_a_paid_plan() {
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let data = tempfile::tempdir().expect("tempdir");
        let previous_data = std::env::var_os("MIZAR_DATA_DIR");
        let previous_stash = std::env::var_os("MIZAR_STASH");
        let previous_dev = std::env::var_os("MIZAR_DEV_RELAY");
        std::env::set_var("MIZAR_DATA_DIR", data.path());
        std::env::remove_var("MIZAR_STASH");

        // The override the CI and a quick manual test use.
        std::env::set_var(
            "MIZAR_DEV_RELAY",
            "https://dshmizar-1.shirazu-nagisa.com/lab",
        );
        let core = Core::new(Vec::new());
        let from_env = enabled(&core, crate::pairing::now_ms());

        // The marker file, which is how the mode actually ships.
        std::env::remove_var("MIZAR_DEV_RELAY");
        std::fs::write(
            data.path().join(agi_core::developer::DEVELOPER_RELAY_FILE),
            "https://dshmizar-1.shirazu-nagisa.com/lab\n",
        )
        .expect("marker");
        let from_file = enabled(&core, crate::pairing::now_ms());

        // A signed-out core has no plan, so both answers came from the mode.
        restore("MIZAR_DATA_DIR", previous_data);
        restore("MIZAR_STASH", previous_stash);
        restore("MIZAR_DEV_RELAY", previous_dev);
        assert!(from_env);
        assert!(from_file);
    }
}
