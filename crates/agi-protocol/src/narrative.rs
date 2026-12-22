//! Narrative wire types (`narrative.v1` and `delegation.portal.v1`).
//!
//! One shape serves the live push, the reconnect snapshot, the static history
//! and the on-device cache. Field names are the camelCase contract in the
//! narrative design; phase and action enums stay snake_case.

use serde::{Deserialize, Serialize};

/// Interface language the phone reported at handshake.
///
/// The fast path and the narrator both speak this language, so a Chinese UI
/// never receives an English status line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum NarrativeLocale {
    #[default]
    Zh,
    En,
}

impl NarrativeLocale {
    /// The wire spelling, `zh` or `en`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Zh => "zh",
            Self::En => "en",
        }
    }
}

/// Where a process row sits in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NarrativePhase {
    Starting,
    Running,
    WaitingApproval,
    WaitingUser,
    Completed,
    Interrupted,
    Stalled,
}

/// What kind of micro-action a row records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NarrativeActionKind {
    Read,
    Write,
    Edit,
    Search,
    Command,
    Browser,
    Remote,
    Subagent,
    Tool,
    Group,
}

/// How a micro-action ended, or that it is still going.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NarrativeActionStatus {
    Running,
    Done,
    Failed,
    Rejected,
    Interrupted,
}

/// The quiet thinking row shown while no tool is in flight.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NarrativeThinking {
    pub active: bool,
    #[serde(default)]
    pub started_at: Option<i64>,
    #[serde(default)]
    pub elapsed_ms: Option<i64>,
}

/// Where a remote delegation was sent. Hangs off the caller's remote row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DelegationTarget {
    pub delegation_id: String,
    /// `local`, `lan` or `wan`.
    pub route: String,
    #[serde(default)]
    pub target_host_id: Option<String>,
    pub target_host_name: String,
    pub target_engine: String,
    pub target_session_id: String,
    #[serde(default)]
    pub archived: bool,
}

/// Where a delegated child session came from. Hangs off the child session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DelegationProvenance {
    pub delegation_id: String,
    /// `local`, `lan` or `wan`.
    pub route: String,
    pub caller_host_id: String,
    pub caller_host_name: String,
    pub caller_engine: String,
    pub caller_session_id: String,
    #[serde(default)]
    pub caller_title: Option<String>,
    #[serde(default)]
    pub prompt_preview: Option<String>,
}

/// One micro-action, already in the words the phone can draw.
///
/// `needs_gloss` is not on the wire. It tells the narrator that a raw command
/// was only truncated, so a model may replace the phrase. Remote and subagent
/// rows are never folded into a [`NarrativeActionKind::Group`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NarrativeAction {
    pub id: String,
    pub kind: NarrativeActionKind,
    pub status: NarrativeActionStatus,
    pub present_text: String,
    pub past_text: String,
    #[serde(default)]
    pub target: Option<String>,
    /// Workspace path of a file row, so a client can open and dedupe the file.
    /// Omitted on the wire when absent. `target` stays the short display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_path: Option<String>,
    #[serde(default)]
    pub file_ext: Option<String>,
    #[serde(default)]
    pub line_range: Option<String>,
    #[serde(default)]
    pub added_lines: Option<u32>,
    #[serde(default)]
    pub deleted_lines: Option<u32>,
    pub started_at: i64,
    #[serde(default)]
    pub ended_at: Option<i64>,
    #[serde(default)]
    pub long_running: bool,
    #[serde(default)]
    pub delegation: Option<DelegationTarget>,
    #[serde(default)]
    pub children: Vec<NarrativeAction>,
    /// Set when the fast path could not phrase a command and a narrator may.
    #[serde(skip, default)]
    pub needs_gloss: bool,
}

/// One process row, from the user bubble until the row is frozen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnNarrativeSegment {
    pub segment_id: String,
    #[serde(default)]
    pub turn: Option<u32>,
    #[serde(default)]
    pub anchor_seq: Option<i64>,
    pub phase: NarrativePhase,
    pub focus: String,
    #[serde(default)]
    pub summary: Option<String>,
    pub started_at: i64,
    #[serde(default)]
    pub ended_at: Option<i64>,
    #[serde(default)]
    pub thinking: Option<NarrativeThinking>,
    #[serde(default)]
    pub items: Vec<NarrativeAction>,
}

/// Server event `narrative.update`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NarrativeUpdateEvent {
    pub session_id: String,
    pub revision: u64,
    pub segment: TurnNarrativeSegment,
    #[serde(default)]
    pub provenance: Option<DelegationProvenance>,
}

/// Server event `narrative.answer`.
///
/// `final_` is the Rust name because `final` is a keyword. On the wire the
/// field is `final`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NarrativeAnswerEvent {
    pub session_id: String,
    pub segment_id: String,
    #[serde(default)]
    pub turn: Option<u32>,
    pub delta: String,
    #[serde(default)]
    pub full: bool,
    #[serde(rename = "final", default)]
    pub final_: bool,
}

/// The answer currently streaming for one segment, as a reconnect snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NarrativeActiveAnswer {
    pub segment_id: String,
    #[serde(default)]
    pub turn: Option<u32>,
    pub text: String,
    #[serde(rename = "final", default)]
    pub final_: bool,
}

/// RPC `session.narrative` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionNarrativeSnapshot {
    pub session_id: String,
    pub revision: u64,
    #[serde(default)]
    pub segments: Vec<TurnNarrativeSegment>,
    #[serde(default)]
    pub active_answer: Option<NarrativeActiveAnswer>,
    #[serde(default)]
    pub provenance: Option<DelegationProvenance>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn action() -> NarrativeAction {
        NarrativeAction {
            id: "act-1".into(),
            kind: NarrativeActionKind::Read,
            status: NarrativeActionStatus::Done,
            present_text: "正在分析 AppModel.swift L234-595".into(),
            past_text: "已分析 AppModel.swift L234-595".into(),
            target: Some("AppModel.swift".into()),
            file_path: None,
            file_ext: Some("swift".into()),
            line_range: Some("L234-595".into()),
            added_lines: None,
            deleted_lines: None,
            started_at: 1_766_304_001_000,
            ended_at: Some(1_766_304_002_500),
            long_running: false,
            delegation: None,
            children: vec![],
            needs_gloss: true,
        }
    }

    #[test]
    fn locale_wire_names_and_the_default_are_zh() {
        assert_eq!(serde_json::to_value(NarrativeLocale::Zh).unwrap(), "zh");
        assert_eq!(serde_json::to_value(NarrativeLocale::En).unwrap(), "en");
        assert_eq!(
            serde_json::from_str::<NarrativeLocale>("\"en\"").unwrap(),
            NarrativeLocale::En
        );

        #[derive(Deserialize)]
        struct Wrap {
            #[serde(default)]
            locale: NarrativeLocale,
        }
        let wrap: Wrap = serde_json::from_str("{}").unwrap();
        assert_eq!(wrap.locale, NarrativeLocale::Zh);
    }

    #[test]
    fn phase_kind_and_status_are_snake_case() {
        assert_eq!(
            serde_json::to_value(NarrativePhase::WaitingApproval).unwrap(),
            "waiting_approval"
        );
        assert_eq!(
            serde_json::to_value(NarrativePhase::WaitingUser).unwrap(),
            "waiting_user"
        );
        assert_eq!(
            serde_json::to_value(NarrativeActionKind::Subagent).unwrap(),
            "subagent"
        );
        assert_eq!(
            serde_json::to_value(NarrativeActionStatus::Rejected).unwrap(),
            "rejected"
        );
        assert_eq!(
            serde_json::from_str::<NarrativePhase>("\"stalled\"").unwrap(),
            NarrativePhase::Stalled
        );
    }

    #[test]
    fn the_segment_contract_is_camel_case_and_skips_the_gloss_flag() {
        let segment = TurnNarrativeSegment {
            segment_id: "turn-4-seg-0".into(),
            turn: Some(4),
            anchor_seq: Some(120),
            phase: NarrativePhase::Running,
            focus: "正在调查源代码远端CI问题".into(),
            summary: None,
            started_at: 1_766_304_000_000,
            ended_at: None,
            thinking: Some(NarrativeThinking {
                active: false,
                started_at: Some(1_766_304_015_000),
                elapsed_ms: Some(18_000),
            }),
            items: vec![action()],
        };
        let wire = serde_json::to_value(&segment).unwrap();
        for key in [
            "segmentId",
            "turn",
            "anchorSeq",
            "phase",
            "focus",
            "summary",
            "startedAt",
            "endedAt",
            "thinking",
            "items",
        ] {
            assert!(wire.get(key).is_some(), "missing {key}");
        }
        assert!(wire.get("segment_id").is_none());
        assert!(wire.get("anchor_seq").is_none());
        let item = &wire["items"][0];
        for key in [
            "id",
            "kind",
            "status",
            "presentText",
            "pastText",
            "target",
            "fileExt",
            "lineRange",
            "addedLines",
            "deletedLines",
            "startedAt",
            "endedAt",
            "longRunning",
            "delegation",
            "children",
        ] {
            assert!(item.get(key).is_some(), "missing {key} in {item}");
        }
        assert!(item.get("present_text").is_none());
        assert!(item.get("needs_gloss").is_none());
        assert!(item.get("needsGloss").is_none());
        assert_eq!(item["lineRange"], "L234-595");
        assert_eq!(wire["thinking"]["elapsedMs"], 18_000);
        assert_eq!(wire["thinking"]["startedAt"], 1_766_304_015_000_i64);

        let restored: TurnNarrativeSegment = serde_json::from_value(wire).unwrap();
        assert!(!restored.items[0].needs_gloss);
        assert!(restored.items[0].file_path.is_none());
        assert_eq!(restored.segment_id, "turn-4-seg-0");
    }

    #[test]
    fn file_path_serializes_as_file_path_and_stays_optional() {
        let mut with_path = action();
        with_path.file_path = Some("iOS/DSH-Mizar/App/AppModel.swift".into());
        let wire = serde_json::to_value(with_path).unwrap();
        assert_eq!(wire["filePath"], "iOS/DSH-Mizar/App/AppModel.swift");
        assert!(wire.get("file_path").is_none());
        let restored: NarrativeAction = serde_json::from_value(wire).unwrap();
        assert_eq!(
            restored.file_path.as_deref(),
            Some("iOS/DSH-Mizar/App/AppModel.swift")
        );

        let wire = serde_json::to_value(action()).unwrap();
        assert!(wire.get("filePath").is_none());
        assert!(wire.get("file_path").is_none());

        let legacy = serde_json::json!({
            "id": "act-old",
            "kind": "write",
            "status": "done",
            "presentText": "正在修改 AppModel.swift",
            "pastText": "已写入 AppModel.swift",
            "target": "AppModel.swift",
            "startedAt": 1
        });
        let old: NarrativeAction = serde_json::from_value(legacy).unwrap();
        assert!(old.file_path.is_none());
        assert_eq!(old.target.as_deref(), Some("AppModel.swift"));
    }

    #[test]
    fn delegation_objects_use_the_portal_field_names() {
        let target = DelegationTarget {
            delegation_id: "del_abc".into(),
            route: "wan".into(),
            target_host_id: Some("host-win-1".into()),
            target_host_name: "Windows PC".into(),
            target_engine: "dsh".into(),
            target_session_id: "dsh:sess-99".into(),
            archived: false,
        };
        let wire = serde_json::to_value(&target).unwrap();
        for key in [
            "delegationId",
            "route",
            "targetHostId",
            "targetHostName",
            "targetEngine",
            "targetSessionId",
            "archived",
        ] {
            assert!(wire.get(key).is_some(), "missing {key}");
        }
        assert!(wire.get("target_host_id").is_none());

        let provenance = DelegationProvenance {
            delegation_id: "del_abc".into(),
            route: "wan".into(),
            caller_host_id: "host-mac-1".into(),
            caller_host_name: "Mac Studio".into(),
            caller_engine: "claude".into(),
            caller_session_id: "claude:sess-12".into(),
            caller_title: Some("重构 iOS 会话流".into()),
            prompt_preview: Some("执行 Windows 构建验证".into()),
        };
        let wire = serde_json::to_value(&provenance).unwrap();
        for key in [
            "delegationId",
            "callerHostId",
            "callerHostName",
            "callerEngine",
            "callerSessionId",
            "callerTitle",
            "promptPreview",
        ] {
            assert!(wire.get(key).is_some(), "missing {key}");
        }
        assert_eq!(wire["callerTitle"], "重构 iOS 会话流");
    }

    #[test]
    fn answer_and_snapshot_spell_final_without_the_underscore() {
        let answer = NarrativeAnswerEvent {
            session_id: "claude:sess-12".into(),
            segment_id: "turn-4-seg-0".into(),
            turn: Some(4),
            delta: "改好了。".into(),
            full: true,
            final_: true,
        };
        let wire = serde_json::to_value(&answer).unwrap();
        assert_eq!(wire["sessionId"], "claude:sess-12");
        assert_eq!(wire["segmentId"], "turn-4-seg-0");
        assert_eq!(wire["final"], true);
        assert!(wire.get("final_").is_none());
        assert!(wire.get("finalField").is_none());
        let restored: NarrativeAnswerEvent = serde_json::from_value(wire).unwrap();
        assert!(restored.final_);

        let snapshot = SessionNarrativeSnapshot {
            session_id: "claude:sess-12".into(),
            revision: 3,
            segments: vec![],
            active_answer: Some(NarrativeActiveAnswer {
                segment_id: "turn-4-seg-0".into(),
                turn: Some(4),
                text: "改好了。".into(),
                final_: false,
            }),
            provenance: None,
        };
        let wire = serde_json::to_value(&snapshot).unwrap();
        assert_eq!(wire["activeAnswer"]["final"], false);
        assert!(wire.get("active_answer").is_none());
        assert!(wire["provenance"].is_null());

        // A history row written before `final` existed still loads.
        let old = serde_json::json!({
            "segmentId": "turn-1-seg-0",
            "text": "hello"
        });
        let active: NarrativeActiveAnswer = serde_json::from_value(old).unwrap();
        assert!(!active.final_);
        assert!(active.turn.is_none());
    }
}
