//! Mapping OpenCode permission requests to the host's approval vocabulary.
//!
//! The host answers with `allowed-once` or `rejected` only. OpenCode's third
//! reply, `always`, persists a project rule and is deliberately not used by the
//! remote path. The probe exercises the same two decisions.

use serde::Serialize;
use serde_json::Value;

/// The decision the probe replies with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Once,
    Reject,
}

impl Decision {
    /// The spelling OpenCode's reply endpoint expects.
    pub fn as_reply(self) -> &'static str {
        match self {
            Self::Once => "once",
            Self::Reject => "reject",
        }
    }

    /// The spelling the host's `Answer.outcome` uses.
    pub fn as_outcome(self) -> &'static str {
        match self {
            Self::Once => "allowed-once",
            Self::Reject => "rejected",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Once => "once",
            Self::Reject => "reject",
        }
    }
}

/// One permission request, in the shape the host's approval card needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProbeApproval {
    /// The host-facing id; engine-prefixed so two engines cannot collide.
    pub id: String,
    /// The host-facing session key.
    pub session: String,
    /// OpenCode's own request id, used on the reply endpoint.
    pub request_id: String,
    /// OpenCode's own session id, used in the reply path.
    pub session_id: String,
    pub action: String,
    pub resources: Vec<String>,
    pub title: String,
    pub detail: Option<String>,
    pub requested_at: i64,
}

/// Read a `permission.asked` event, or a pending request, into one shape.
pub fn from_value(value: &Value) -> Option<ProbeApproval> {
    let data = value.get("data").unwrap_or(value);
    let request_id = data.get("id").and_then(Value::as_str)?.to_string();
    let session_id = data.get("sessionID").and_then(Value::as_str)?.to_string();
    let action = data
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("permission")
        .to_string();
    let resources: Vec<String> = data
        .get("resources")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let requested_at = value
        .get("created")
        .and_then(Value::as_i64)
        .or_else(|| value.get("requestedAt").and_then(Value::as_i64))
        .unwrap_or(0);
    let title = if resources.is_empty() {
        action.clone()
    } else {
        format!("{action}: {}", resources.join(", "))
    };
    let detail = data
        .get("message")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            data.get("metadata")
                .filter(|value| !value.is_null())
                .map(|value| truncate(&value.to_string(), 400))
        });
    Some(ProbeApproval {
        id: format!("opencode:{request_id}"),
        session: format!("opencode:{session_id}"),
        request_id,
        session_id,
        action,
        resources,
        title: truncate(&title, 200),
        detail,
        requested_at,
    })
}

fn truncate(text: &str, limit: usize) -> String {
    let mut out: String = text.chars().take(limit).collect();
    if text.chars().count() > limit {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_event_becomes_the_hosts_approval_shape() {
        let event = json!({
            "type": "permission.asked",
            "created": 1234,
            "data": {
                "id": "per_1",
                "sessionID": "ses_1",
                "action": "shell",
                "resources": ["printf probe"],
                "message": "run this",
            }
        });
        let approval = from_value(&event).expect("mapped");
        assert_eq!(approval.id, "opencode:per_1");
        assert_eq!(approval.session, "opencode:ses_1");
        assert_eq!(approval.request_id, "per_1");
        assert_eq!(approval.session_id, "ses_1");
        assert_eq!(approval.action, "shell");
        assert_eq!(approval.resources, vec!["printf probe"]);
        assert_eq!(approval.title, "shell: printf probe");
        assert_eq!(approval.detail.as_deref(), Some("run this"));
        assert_eq!(approval.requested_at, 1234);
    }

    #[test]
    fn a_pending_request_without_a_created_time_still_maps() {
        let pending = json!({
            "id": "per_2",
            "sessionID": "ses_2",
            "action": "edit",
            "resources": ["src/main.rs"],
        });
        let approval = from_value(&pending).expect("mapped");
        assert_eq!(approval.id, "opencode:per_2");
        assert_eq!(approval.requested_at, 0);
        assert_eq!(approval.title, "edit: src/main.rs");
        assert_eq!(approval.detail, None);
    }

    #[test]
    fn decisions_use_each_protocols_own_words() {
        assert_eq!(Decision::Once.as_reply(), "once");
        assert_eq!(Decision::Once.as_outcome(), "allowed-once");
        assert_eq!(Decision::Reject.as_reply(), "reject");
        assert_eq!(Decision::Reject.as_outcome(), "rejected");
    }
}
