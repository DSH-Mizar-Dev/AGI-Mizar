//! Pure mappings from OpenCode's JSON to the host's domain types.
//!
//! Everything here is side-effect free so the shapes can be unit-tested with
//! recorded fixtures. The engine owns the cache and the event loop; this module
//! owns "what does this row mean".

use std::path::Path;

use agi_engine::EngineError;
use agi_protocol::domain::{
    ContextPressure, Interaction, InteractionKind, ModelInfo, PermissionPreset, Question, Session,
    SessionKey, Workspace,
};
use agi_protocol::engine::EngineId;
use serde_json::{json, Value};

use crate::permission;

/// The provider/model/variant triple OpenCode stores on a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelParts {
    pub provider: String,
    pub model: String,
    pub variant: Option<String>,
}

/// Cumulative token counters, as OpenCode's `tokens` object reports them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenTotals {
    pub input: u64,
    pub output: u64,
    pub reasoning: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

impl TokenTotals {
    /// All billed input: fresh input plus prompt-cache reads and writes.
    pub fn billed_input(self) -> u64 {
        self.input
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
    }

    /// All generated tokens; OpenCode reports reasoning separately from output.
    pub fn output_total(self) -> u64 {
        self.output.saturating_add(self.reasoning)
    }

    /// The total the host's per-turn footer shows.
    pub fn total(self) -> u64 {
        self.billed_input().saturating_add(self.output_total())
    }
}

/// The engine's four permission presets.
pub const PRESET_DEFAULT: &str = "default";
pub const PRESET_ASK: &str = "ask";
pub const PRESET_ALLOW: &str = "allow";
pub const PRESET_READ_ONLY: &str = "read-only";

pub fn raw_session_id(value: &Value) -> Option<&str> {
    value
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
}

/// The directory a session's tools run in, including a worktree subpath.
pub fn session_location(value: &Value) -> Option<String> {
    let directory = value
        .pointer("/location/directory")
        .and_then(Value::as_str)?;
    let subpath = value.get("subpath").and_then(Value::as_str).unwrap_or("");
    if subpath.is_empty() {
        Some(directory.to_string())
    } else {
        Some(
            Path::new(directory)
                .join(subpath)
                .to_string_lossy()
                .to_string(),
        )
    }
}

pub fn session_project_id(value: &Value) -> Option<&str> {
    value.get("projectID").and_then(Value::as_str)
}

pub fn session_agent(value: &Value) -> Option<&str> {
    value.get("agent").and_then(Value::as_str)
}

pub fn session_permissions(value: &Value) -> Vec<Value> {
    value
        .get("permissions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

pub fn session_model_parts(value: &Value) -> Option<ModelParts> {
    let model = value.get("model")?;
    let provider = model.get("providerID").and_then(Value::as_str)?;
    let id = model.get("id").and_then(Value::as_str)?;
    Some(ModelParts {
        provider: provider.to_string(),
        model: id.to_string(),
        variant: model
            .get("variant")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

/// The model an assistant message actually used, when the session row does not
/// carry one (new sessions that still run on the server's default).
pub fn model_from_message(message: &Value) -> Option<ModelParts> {
    let model = message.get("model")?;
    let provider = model.get("providerID").and_then(Value::as_str)?;
    let id = model.get("id").and_then(Value::as_str)?;
    Some(ModelParts {
        provider: provider.to_string(),
        model: id.to_string(),
        variant: model
            .get("variant")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

/// `provider/model`, with `#variant` when one is set.
pub fn model_string(parts: &ModelParts) -> String {
    let mut text = format!("{}/{}", parts.provider, parts.model);
    if let Some(variant) = &parts.variant {
        text.push('#');
        text.push_str(variant);
    }
    text
}

/// Parse `provider/model[#variant]`. A missing provider is left empty for the
/// caller to fill from the session or the catalog.
pub fn parse_model_string(text: &str) -> ModelParts {
    let (base, variant) = match text.split_once('#') {
        Some((base, variant)) if !variant.is_empty() => (base, Some(variant.to_string())),
        _ => (text, None),
    };
    let (provider, model) = match base.split_once('/') {
        Some((provider, model)) => (provider.to_string(), model.to_string()),
        None => (String::new(), base.to_string()),
    };
    ModelParts {
        provider,
        model,
        variant,
    }
}

/// The `Model.Ref` body OpenCode's switch-model endpoint expects.
pub fn model_ref(parts: &ModelParts) -> Value {
    let mut body = json!({
        "id": parts.model,
        "providerID": parts.provider,
    });
    if let Some(variant) = &parts.variant {
        body["variant"] = json!(variant);
    }
    body
}

/// One model row, with the provider-qualified id the host sends back.
pub fn model_info(value: &Value) -> Option<ModelInfo> {
    let model_id = value
        .get("modelID")
        .or_else(|| value.get("id"))
        .and_then(Value::as_str)?;
    let provider = value
        .get("providerID")
        .and_then(Value::as_str)
        .unwrap_or("opencode");
    let label = value
        .get("name")
        .and_then(Value::as_str)
        .or_else(|| value.get("id").and_then(Value::as_str))
        .unwrap_or(model_id);
    let reasoning = value
        .get("variants")
        .and_then(Value::as_array)
        .map(|variants| {
            variants
                .iter()
                .filter_map(|variant| variant.get("id").and_then(Value::as_str))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    Some(ModelInfo {
        id: format!("{provider}/{model_id}"),
        label: label.to_string(),
        provider: Some(provider.to_string()),
        reasoning,
    })
}

/// Whether the model row is a chat model that is enabled.
pub fn model_is_chat(value: &Value) -> bool {
    if value.get("enabled").and_then(Value::as_bool) == Some(false) {
        return false;
    }
    match value.get("type").and_then(Value::as_str) {
        None | Some("chat") => true,
        Some(_) => false,
    }
}

pub fn tokens(value: &Value) -> TokenTotals {
    let tokens = value.get("tokens").unwrap_or(&Value::Null);
    TokenTotals {
        input: u64_of(tokens, "input"),
        output: u64_of(tokens, "output"),
        reasoning: u64_of(tokens, "reasoning"),
        cache_read: u64_of(tokens, "cache/read"),
        cache_write: u64_of(tokens, "cache/write"),
    }
}

fn u64_of(value: &Value, path: &str) -> u64 {
    let mut cursor = value;
    for part in path.split('/') {
        cursor = &cursor[part];
        if cursor.is_null() {
            return 0;
        }
    }
    cursor
        .as_u64()
        .or_else(|| cursor.as_i64().map(|number| number.max(0) as u64))
        .or_else(|| cursor.as_f64().map(|number| number.max(0.0) as u64))
        .unwrap_or(0)
}

fn number_i64(value: Option<&Value>) -> Option<i64> {
    value.and_then(|value| {
        value
            .as_i64()
            .or_else(|| value.as_f64().map(|number| number as i64))
    })
}

/// One session row. `turns` and `context` come from the engine's cache, which
/// is filled lazily by the record reader.
pub fn session_from_value(
    value: &Value,
    running: bool,
    turns: u32,
    context: Option<ContextPressure>,
) -> Result<Session, EngineError> {
    let id = raw_session_id(value).ok_or_else(|| {
        EngineError::upstream("OpenCode returned a session without a non-empty id")
    })?;
    let parent = value
        .get("parentID")
        .and_then(Value::as_str)
        .map(str::to_string);
    let origin = if value.get("fork").is_some() {
        Some("fork".to_string())
    } else if parent.is_some() {
        Some("subagent".to_string())
    } else {
        None
    };
    let updated_at = number_i64(value.pointer("/time/updated"))
        .or_else(|| number_i64(value.pointer("/time/created")))
        .unwrap_or(0);
    Ok(Session {
        key: SessionKey::new(EngineId::Opencode, id),
        cwd: session_location(value),
        title: value
            .get("title")
            .and_then(Value::as_str)
            .filter(|title| !title.is_empty())
            .map(str::to_string),
        model: session_model_parts(value).map(|parts| model_string(&parts)),
        updated_at,
        running,
        parent,
        origin,
        source: None,
        turns,
        context,
    })
}

pub fn permission_presets() -> Vec<PermissionPreset> {
    vec![
        PermissionPreset {
            id: PRESET_DEFAULT.to_string(),
            label: "Default".to_string(),
            description: Some("Follow the OpenCode agent and global permission rules".to_string()),
        },
        PermissionPreset {
            id: PRESET_ASK.to_string(),
            label: "Ask".to_string(),
            description: Some(
                "Ask before every tool except questions; the phone receives the approval"
                    .to_string(),
            ),
        },
        PermissionPreset {
            id: PRESET_ALLOW.to_string(),
            label: "Auto-approve".to_string(),
            description: Some("Allow every tool without asking".to_string()),
        },
        PermissionPreset {
            id: PRESET_READ_ONLY.to_string(),
            label: "Read-only".to_string(),
            description: Some(
                "Allow reads, search and questions; deny edits, shell and web access".to_string(),
            ),
        },
    ]
}

pub fn preset_rules(id: &str) -> Option<Value> {
    match id {
        PRESET_DEFAULT => Some(json!([])),
        PRESET_ASK => Some(json!([
            { "action": "*", "resource": "*", "effect": "ask" },
            { "action": "question", "resource": "*", "effect": "allow" }
        ])),
        PRESET_ALLOW => Some(json!([
            { "action": "*", "resource": "*", "effect": "allow" }
        ])),
        PRESET_READ_ONLY => Some(json!([
            { "action": "*", "resource": "*", "effect": "deny" },
            { "action": "read", "resource": "*", "effect": "allow" },
            { "action": "glob", "resource": "*", "effect": "allow" },
            { "action": "grep", "resource": "*", "effect": "allow" },
            { "action": "question", "resource": "*", "effect": "allow" }
        ])),
        _ => None,
    }
}

/// Which known preset a session's rule list is, or `default` for an empty list.
pub fn preset_of(permissions: &[Value]) -> String {
    if permissions.is_empty() {
        return PRESET_DEFAULT.to_string();
    }
    for preset in permission_presets() {
        if let Some(rules) = preset_rules(&preset.id) {
            if rules
                .as_array()
                .is_some_and(|rules| rules.as_slice() == permissions)
            {
                return preset.id;
            }
        }
    }
    PRESET_DEFAULT.to_string()
}

/// A permission request as the host's approval card.
pub fn interaction_from_permission(value: &Value) -> Option<Interaction> {
    let approval = permission::from_value(value)?;
    Some(Interaction {
        id: approval.id,
        session: Some(SessionKey::new(EngineId::Opencode, approval.session_id)),
        kind: InteractionKind::Approval,
        title: approval.title,
        detail: approval.detail,
        requested_at: approval.requested_at,
        questions: Vec::new(),
    })
}

/// A form as the host's question card, when every visible field can be
/// answered with the host's options-only question model.
pub fn interaction_from_form(value: &Value) -> Option<Interaction> {
    let form = value
        .get("data")
        .and_then(|data| data.get("form"))
        .unwrap_or(value);
    let id = form.get("id").and_then(Value::as_str)?;
    let session_id = form.get("sessionID").and_then(Value::as_str)?;
    let title = form
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("OpenCode question");
    let questions = questions_from_form(form)?;
    if questions.is_empty() {
        return None;
    }
    let requested_at = number_i64(value.get("created")).unwrap_or(0);
    Some(Interaction {
        id: format!("opencode:{id}"),
        session: Some(SessionKey::new(EngineId::Opencode, session_id)),
        kind: InteractionKind::Question,
        title: title.to_string(),
        detail: None,
        requested_at,
        questions,
    })
}

pub fn questions_from_form(form: &Value) -> Option<Vec<Question>> {
    let fields = form.get("fields").and_then(Value::as_array)?;
    let mut questions = Vec::new();
    for field in fields {
        if field.get("hidden").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        // Conditional fields need the other answers to be interpreted; the
        // host's question model has no conditional UI.
        if field.get("when").is_some() {
            return None;
        }
        let key = field.get("key").and_then(Value::as_str)?;
        let question_type = field.get("type").and_then(Value::as_str)?;
        let text = field
            .get("title")
            .and_then(Value::as_str)
            .filter(|title| !title.is_empty())
            .unwrap_or(key);
        let detail = field.get("description").and_then(Value::as_str);
        let (options, multi_select) = match question_type {
            "multiselect" => (option_labels(field)?, true),
            "string" => {
                let options = field.get("options").and_then(Value::as_array);
                match options {
                    Some(options) if !options.is_empty() => (option_labels(field)?, false),
                    _ => return None,
                }
            }
            "boolean" => (vec!["true".to_string(), "false".to_string()], false),
            _ => return None,
        };
        questions.push(Question {
            id: key.to_string(),
            text: text.to_string(),
            header: field
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_string),
            detail: detail.map(str::to_string),
            options,
            multi_select,
        });
    }
    Some(questions)
}

fn option_labels(field: &Value) -> Option<Vec<String>> {
    let options = field.get("options").and_then(Value::as_array)?;
    let labels: Vec<String> = options
        .iter()
        .filter_map(|option| {
            option
                .get("label")
                .or_else(|| option.get("value"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect();
    (!labels.is_empty()).then_some(labels)
}

/// Turn the host's `[{id, selected: [...]}]` into OpenCode's field map.
pub fn form_answer(form: &Value, answers: &[Value]) -> Result<Value, String> {
    let form = form
        .get("data")
        .and_then(|data| data.get("form"))
        .unwrap_or(form);
    let fields = form
        .get("fields")
        .and_then(Value::as_array)
        .ok_or_else(|| "the form has no fields".to_string())?;
    let mut by_key: std::collections::HashMap<&str, &[Value]> = std::collections::HashMap::new();
    for answer in answers {
        let id = answer
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| "an answer has no id".to_string())?;
        let selected = answer
            .get("selected")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("answer {id} has no selected array"))?;
        by_key.insert(id, selected.as_slice());
    }

    let mut out = serde_json::Map::new();
    for field in fields {
        if field.get("hidden").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let key = field
            .get("key")
            .and_then(Value::as_str)
            .ok_or_else(|| "a form field has no key".to_string())?;
        let selected = by_key.get(key).copied().unwrap_or(&[]);
        let required = field.get("required").and_then(Value::as_bool) == Some(true);
        if selected.is_empty() {
            if required {
                return Err(format!("field {key} was not answered"));
            }
            continue;
        }
        let field_type = field
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("field {key} has no type"))?;
        let value = match field_type {
            "multiselect" => Value::Array(
                selected
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|selected| {
                        option_value(field, selected).unwrap_or_else(|| selected.to_string())
                    })
                    .map(Value::String)
                    .collect(),
            ),
            "string" => {
                let selected = selected
                    .first()
                    .and_then(Value::as_str)
                    .ok_or_else(|| format!("field {key} has no selected string"))?;
                Value::String(option_value(field, selected).unwrap_or_else(|| selected.to_string()))
            }
            "boolean" => {
                let selected = selected
                    .first()
                    .and_then(Value::as_str)
                    .ok_or_else(|| format!("field {key} has no selected boolean"))?;
                match selected {
                    "true" => Value::Bool(true),
                    "false" => Value::Bool(false),
                    other => other
                        .parse::<bool>()
                        .map(Value::Bool)
                        .map_err(|_| format!("field {key} expects true or false, not {other:?}"))?,
                }
            }
            other => return Err(format!("field {key} has unsupported type {other}")),
        };
        out.insert(key.to_string(), value);
    }
    Ok(Value::Object(out))
}

fn option_value(field: &Value, label: &str) -> Option<String> {
    let options = field.get("options").and_then(Value::as_array)?;
    options.iter().find_map(|option| {
        let option_label = option.get("label").and_then(Value::as_str)?;
        if option_label == label {
            option
                .get("value")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| Some(label.to_string()))
        } else {
            None
        }
    })
}

/// One project as a workspace. `session_ids` are raw engine ids; the host adds
/// the `opencode:` prefix.
pub fn workspace_from_project(project: &Value, session_ids: Vec<String>) -> Option<Workspace> {
    let id = project.get("id").and_then(Value::as_str)?;
    let path = project
        .get("canonical")
        .and_then(Value::as_str)
        .unwrap_or("");
    if path.is_empty() {
        return None;
    }
    let name = Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_string);
    Some(Workspace {
        id: id.to_string(),
        path: path.to_string(),
        name,
        session_ids: Some(session_ids),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session_json() -> Value {
        json!({
            "id": "ses_1",
            "projectID": "proj_1",
            "title": "Probe",
            "agent": "build",
            "model": { "id": "deepseek-v4.1-flash", "providerID": "opencode-go", "variant": "max" },
            "tokens": { "input": 100, "output": 20, "reasoning": 5, "cache": { "read": 40, "write": 10 } },
            "time": { "created": 1000, "updated": 2000 },
            "location": { "directory": "/tmp/project" },
            "permissions": [],
        })
    }

    #[test]
    fn a_session_row_maps_to_the_shared_model() {
        let session = session_from_value(&session_json(), true, 3, None).unwrap();
        assert_eq!(session.key.to_string(), "opencode:ses_1");
        assert_eq!(session.cwd.as_deref(), Some("/tmp/project"));
        assert_eq!(session.title.as_deref(), Some("Probe"));
        assert_eq!(
            session.model.as_deref(),
            Some("opencode-go/deepseek-v4.1-flash#max")
        );
        assert!(session.running);
        assert_eq!(session.turns, 3);
        assert_eq!(session.updated_at, 2000);
    }

    #[test]
    fn a_child_session_is_a_subagent_and_a_fork_is_a_fork() {
        let mut child = session_json();
        child["parentID"] = json!("ses_parent");
        let child = session_from_value(&child, false, 0, None).unwrap();
        assert_eq!(child.parent.as_deref(), Some("ses_parent"));
        assert_eq!(child.origin.as_deref(), Some("subagent"));
        let mut fork = session_json();
        fork["parentID"] = json!("ses_parent");
        fork["fork"] = json!({ "sessionID": "ses_parent", "boundary": {} });
        let fork = session_from_value(&fork, false, 0, None).unwrap();
        assert_eq!(fork.origin.as_deref(), Some("fork"));
    }

    #[test]
    fn model_strings_round_trip() {
        let parts = parse_model_string("opencode-go/deepseek-v4.1-flash#max");
        assert_eq!(parts.provider, "opencode-go");
        assert_eq!(parts.model, "deepseek-v4.1-flash");
        assert_eq!(parts.variant.as_deref(), Some("max"));
        assert_eq!(model_string(&parts), "opencode-go/deepseek-v4.1-flash#max");
        assert_eq!(model_ref(&parts)["providerID"], "opencode-go");
    }

    #[test]
    fn token_totals_include_cache() {
        let totals = tokens(&session_json());
        assert_eq!(totals.input, 100);
        assert_eq!(totals.output, 20);
        assert_eq!(totals.reasoning, 5);
        assert_eq!(totals.cache_read, 40);
        assert_eq!(totals.cache_write, 10);
        assert_eq!(totals.billed_input(), 150);
        assert_eq!(totals.output_total(), 25);
        assert_eq!(totals.total(), 175);
    }

    #[test]
    fn permission_presets_have_exact_rulesets() {
        assert_eq!(preset_rules(PRESET_DEFAULT).unwrap(), json!([]));
        let ask = preset_rules(PRESET_ASK).unwrap();
        assert!(ask.as_array().unwrap().iter().any(|rule| {
            rule.get("action").and_then(Value::as_str) == Some("*")
                && rule.get("effect").and_then(Value::as_str) == Some("ask")
        }));
        assert_eq!(preset_of(&[]), PRESET_DEFAULT);
        assert_eq!(
            preset_of(preset_rules(PRESET_ALLOW).unwrap().as_array().unwrap()),
            PRESET_ALLOW
        );
    }

    #[test]
    fn a_choice_form_becomes_questions_and_back_to_values() {
        let form = json!({
            "id": "form_1",
            "sessionID": "ses_1",
            "title": "Pick one",
            "fields": [
                {
                    "key": "pm",
                    "type": "string",
                    "title": "Package manager",
                    "required": true,
                    "options": [
                        { "value": "bun", "label": "Bun" },
                        { "value": "npm", "label": "npm" }
                    ]
                },
                {
                    "key": "clean",
                    "type": "boolean",
                    "title": "Clean install",
                    "required": false
                }
            ]
        });
        let interaction = interaction_from_form(&form).expect("answerable");
        assert_eq!(interaction.id, "opencode:form_1");
        assert_eq!(interaction.questions.len(), 2);
        assert_eq!(interaction.questions[0].options, vec!["Bun", "npm"]);
        let answer = form_answer(
            &form,
            &[
                json!({ "id": "pm", "selected": ["Bun"] }),
                json!({ "id": "clean", "selected": ["true"] }),
            ],
        )
        .unwrap();
        assert_eq!(answer, json!({ "pm": "bun", "clean": true }));
    }

    #[test]
    fn a_free_text_form_is_not_answerable() {
        let form = json!({
            "id": "form_2",
            "sessionID": "ses_1",
            "title": "Name",
            "fields": [
                { "key": "name", "type": "string", "title": "Your name", "required": true }
            ]
        });
        assert!(interaction_from_form(&form).is_none());
    }

    #[test]
    fn a_project_becomes_a_workspace_with_raw_membership() {
        let project = json!({ "id": "proj_1", "canonical": "/tmp/project" });
        let workspace = workspace_from_project(&project, vec!["ses_1".to_string()]).unwrap();
        assert_eq!(workspace.id, "proj_1");
        assert_eq!(workspace.path, "/tmp/project");
        assert_eq!(workspace.session_ids, Some(vec!["ses_1".to_string()]));
    }
}
