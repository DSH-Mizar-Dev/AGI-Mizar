//! The three narrative-judge tiers, and the cloud key that never leaves disk.
//!
//! [`NarratorPrefs`] is the view a window is allowed to see. The key lives in
//! the same private file, mode `0600`, and [`NarratorPrefsStore::view`] reports
//! only whether one is stored. A tier that is not ready becomes
//! [`agi_layout::RuleNarrator`] here, before a turn has to wait on it.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use agi_layout::{
    ModelManifest, Narrator, OpenAiChatNarrator, RuleNarrator, CLOUD_NARRATOR_TIMEOUT,
    LOCAL_NARRATOR_TIMEOUT,
};
use agi_protocol::{NarratorPrefs, NarratorTier};
use serde::{Deserialize, Serialize};

/// Persisted judge settings. The cloud key is a field of this file only.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Stored {
    #[serde(default)]
    tier: NarratorTier,
    #[serde(default)]
    cloud_endpoint: String,
    #[serde(default)]
    cloud_model: String,
    #[serde(default)]
    cloud_api_key: String,
    /// Which local build the operator last asked for.
    ///
    /// Download, activate and rollback never read this file. Switching to the
    /// cloud tier leaves the hint alone, so coming back to a local tier still
    /// knows whether that was Lite.
    #[serde(default)]
    prefer_lite: bool,
}

impl Default for Stored {
    fn default() -> Self {
        Self {
            tier: NarratorTier::Mizarllm,
            cloud_endpoint: String::new(),
            cloud_model: String::new(),
            cloud_api_key: String::new(),
            prefer_lite: false,
        }
    }
}

impl Stored {
    fn view(&self) -> NarratorPrefs {
        NarratorPrefs {
            tier: self.tier,
            cloud_endpoint: self.cloud_endpoint.clone(),
            cloud_model: self.cloud_model.clone(),
            cloud_api_key_set: !self.cloud_api_key.is_empty(),
        }
    }
}

/// The judge choice for this install.
pub struct NarratorPrefsStore {
    path: Mutex<Option<PathBuf>>,
    stored: Mutex<Stored>,
}

impl NarratorPrefsStore {
    /// Memory only, until [`Self::bind`] points at a file.
    pub fn new() -> Self {
        Self {
            path: Mutex::new(None),
            stored: Mutex::new(Stored::default()),
        }
    }

    /// Read `path` if it is valid JSON, then remember it for the next write.
    ///
    /// A missing file is the default tier. A file that is not JSON is left
    /// unread rather than failing the launch; the next successful update
    /// replaces it.
    pub fn bind(&self, path: PathBuf) {
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(stored) = serde_json::from_str::<Stored>(&text) {
                *self.stored_mut() = stored;
            }
        }
        *self
            .path
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(path);
    }

    /// What a window may draw. The key itself is not a field.
    pub fn view(&self) -> NarratorPrefs {
        self.stored().view()
    }

    /// Which local build the operator last asked for.
    ///
    /// Cloud does not clear it, so coming back still knows whether that was Lite.
    pub fn prefer_lite(&self) -> bool {
        self.stored().prefer_lite
    }

    /// Whether the stored tier runs a model on this machine.
    pub fn is_local_tier(&self) -> bool {
        matches!(
            self.stored().tier,
            NarratorTier::Mizarllm | NarratorTier::MizarllmLite
        )
    }

    /// Apply one settings change.
    ///
    /// `None` keeps the stored endpoint, model or key. `Some("")` clears it.
    /// `Some(value)` replaces it. `tier` is always written. The returned view
    /// is the same value a snapshot carries, and it never contains the key.
    pub fn update(
        &self,
        tier: NarratorTier,
        cloud_endpoint: Option<String>,
        cloud_model: Option<String>,
        cloud_api_key: Option<String>,
    ) -> Result<NarratorPrefs, String> {
        let mut next = self.stored();
        next.tier = tier;
        next.prefer_lite = match tier {
            NarratorTier::MizarllmLite => true,
            NarratorTier::Mizarllm => false,
            NarratorTier::Cloud => next.prefer_lite,
        };
        if let Some(endpoint) = cloud_endpoint {
            next.cloud_endpoint = normalize_endpoint(&endpoint)?;
        }
        if let Some(model) = cloud_model {
            next.cloud_model = model.trim().to_string();
        }
        if let Some(key) = cloud_api_key {
            next.cloud_api_key = key.trim().to_string();
        }
        self.persist(&next)?;
        *self.stored_mut() = next.clone();
        Ok(next.view())
    }

    /// The narrator for the stored tier.
    ///
    /// `local_sidecar_endpoint` is the base URL of a sidecar that is already
    /// answering. `local_model` is the currently active model manifest; a
    /// local tier is only allowed to call it when the manifest advertises
    /// `narrative.v2.1` or the frozen `narrative.v2` prompt (legacy v1
    /// manifests have empty capabilities and fall back to the rule narrator).
    /// `narrative.v2.1` also receives the turn-facts line. Cloud needs a
    /// non-empty endpoint and model. Everything else is the rule narrator, and
    /// this function does not report why.
    pub fn build_narrator(
        &self,
        local_sidecar_endpoint: Option<String>,
        local_model: Option<&ModelManifest>,
    ) -> Arc<dyn Narrator> {
        let stored = self.stored();
        match stored.tier {
            NarratorTier::Cloud => {
                let endpoint = stored.cloud_endpoint.trim();
                let model = stored.cloud_model.trim();
                if !endpoint.is_empty() && !model.is_empty() {
                    let api_key =
                        (!stored.cloud_api_key.is_empty()).then_some(stored.cloud_api_key);
                    return Arc::new(OpenAiChatNarrator::cloud(
                        endpoint,
                        model,
                        api_key,
                        CLOUD_NARRATOR_TIMEOUT,
                    ));
                }
            }
            NarratorTier::Mizarllm | NarratorTier::MizarllmLite => {
                let supports_prompt = local_model.is_some_and(|manifest| {
                    manifest.supports("narrative.v2.1") || manifest.supports("narrative.v2")
                });
                if supports_prompt {
                    if let Some(endpoint) = local_sidecar_endpoint
                        .as_deref()
                        .map(str::trim)
                        .filter(|endpoint| !endpoint.is_empty())
                    {
                        let include_turn_facts =
                            local_model.is_some_and(|manifest| manifest.supports("narrative.v2.1"));
                        return Arc::new(
                            OpenAiChatNarrator::local(endpoint, LOCAL_NARRATOR_TIMEOUT)
                                .with_turn_facts(include_turn_facts),
                        );
                    }
                }
            }
        }
        Arc::new(RuleNarrator)
    }

    fn stored(&self) -> Stored {
        self.stored
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn stored_mut(&self) -> std::sync::MutexGuard<'_, Stored> {
        self.stored
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn persist(&self, stored: &Stored) -> Result<(), String> {
        let path = self
            .path
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let Some(path) = path else {
            return Ok(());
        };
        let bytes = serde_json::to_vec_pretty(stored)
            .map_err(|error| format!("could not encode narrator prefs: {error}"))?;
        write_private(&path, &bytes)
    }
}

impl Default for NarratorPrefsStore {
    fn default() -> Self {
        Self::new()
    }
}

fn normalize_endpoint(value: &str) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(String::new());
    }
    if value.chars().any(char::is_whitespace) {
        return Err("the cloud endpoint must not contain spaces".to_string());
    }
    if !(value.starts_with("https://") || value.starts_with("http://")) {
        return Err("the cloud endpoint must start with http:// or https://".to_string());
    }
    Ok(value.trim_end_matches('/').to_string())
}

/// Write `bytes` to `path` so a reader never sees half a file, and so the
/// result is owner-only on Unix.
fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, bytes)
        .map_err(|error| format!("could not write {}: {error}", temp.display()))?;
    restrict_owner(&temp)?;
    std::fs::rename(&temp, path)
        .map_err(|error| format!("could not replace {}: {error}", path.display()))?;
    restrict_owner(path)?;
    Ok(())
}

fn restrict_owner(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|error| format!("could not restrict {}: {error}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use agi_protocol::NarrativeLocale;

    fn secret() -> &'static str {
        "sk-test-narrator-key"
    }

    #[test]
    fn a_fresh_store_is_the_local_tier_with_no_key() {
        let store = NarratorPrefsStore::new();
        assert_eq!(store.view(), NarratorPrefs::default());
        assert_eq!(store.view().tier, NarratorTier::Mizarllm);
        assert!(!store.view().cloud_api_key_set);
    }

    #[test]
    fn update_keeps_replaces_and_clears_without_echoing_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("narrator-prefs.json");
        let store = NarratorPrefsStore::new();
        store.bind(path.clone());

        let view = store
            .update(
                NarratorTier::Cloud,
                Some("https://api.example.com/v1/".into()),
                Some(" gpt-4.1-mini ".into()),
                Some(format!("  {}  ", secret())),
            )
            .unwrap();
        assert_eq!(view.tier, NarratorTier::Cloud);
        assert_eq!(view.cloud_endpoint, "https://api.example.com/v1");
        assert_eq!(view.cloud_model, "gpt-4.1-mini");
        assert!(view.cloud_api_key_set);
        assert!(!serde_json::to_string(&view).unwrap().contains(secret()));

        let kept = store.update(NarratorTier::Cloud, None, None, None).unwrap();
        assert_eq!(kept.cloud_endpoint, "https://api.example.com/v1");
        assert_eq!(kept.cloud_model, "gpt-4.1-mini");
        assert!(kept.cloud_api_key_set);

        let cleared = store
            .update(
                NarratorTier::Mizarllm,
                Some(String::new()),
                None,
                Some(String::new()),
            )
            .unwrap();
        assert_eq!(cleared.tier, NarratorTier::Mizarllm);
        assert!(cleared.cloud_endpoint.is_empty());
        assert_eq!(cleared.cloud_model, "gpt-4.1-mini");
        assert!(!cleared.cloud_api_key_set);

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains(secret()));
        assert!(text.contains("gpt-4.1-mini"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn a_bad_endpoint_is_refused_and_the_previous_value_stays() {
        let store = NarratorPrefsStore::new();
        store
            .update(
                NarratorTier::Cloud,
                Some("https://ok.example".into()),
                Some("m".into()),
                Some(secret().into()),
            )
            .unwrap();
        let error = store
            .update(NarratorTier::Cloud, Some("not a url".into()), None, None)
            .unwrap_err();
        assert!(!error.contains(secret()));
        assert_eq!(store.view().cloud_endpoint, "https://ok.example");
        assert!(store.view().cloud_api_key_set);
    }

    #[test]
    fn the_file_round_trips_and_a_corrupt_file_does_not_block_launch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("narrator-prefs.json");
        let store = NarratorPrefsStore::new();
        store.bind(path.clone());
        store
            .update(
                NarratorTier::MizarllmLite,
                Some("https://cloud.example".into()),
                Some("lite-standin".into()),
                Some(secret().into()),
            )
            .unwrap();

        let again = NarratorPrefsStore::new();
        again.bind(path.clone());
        let view = again.view();
        assert_eq!(view.tier, NarratorTier::MizarllmLite);
        assert_eq!(view.cloud_endpoint, "https://cloud.example");
        assert!(view.cloud_api_key_set);
        assert!(!format!("{view:?}").contains(secret()));
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(on_disk.contains(secret()));
        assert!(on_disk.contains("\"preferLite\": true"));

        store.update(NarratorTier::Cloud, None, None, None).unwrap();
        let cloud = std::fs::read_to_string(&path).unwrap();
        assert!(cloud.contains("\"preferLite\": true"));
        assert!(cloud.contains("\"tier\": \"cloud\""));

        std::fs::write(&path, b"{not json").unwrap();
        let fresh = NarratorPrefsStore::new();
        fresh.bind(path);
        assert_eq!(fresh.view(), NarratorPrefs::default());
    }

    #[tokio::test]
    async fn an_unready_tier_is_the_rule_narrator_and_a_ready_one_is_not() {
        let store = NarratorPrefsStore::new();
        let rules = store.build_narrator(None, None);
        let gloss = rules
            .gloss_command("git status --short", NarrativeLocale::Zh)
            .await;
        assert_eq!(gloss.as_deref(), Some("正在查看工作区状态"));

        store
            .update(
                NarratorTier::Cloud,
                Some("http://127.0.0.1:1".into()),
                Some("gpt-4.1-mini".into()),
                Some(secret().into()),
            )
            .unwrap();
        let cloud = store.build_narrator(Some("http://127.0.0.1:9".into()), None);
        assert_eq!(
            cloud
                .gloss_command("git status --short", NarrativeLocale::Zh)
                .await,
            None
        );

        store
            .update(NarratorTier::Cloud, Some(String::new()), None, None)
            .unwrap();
        let fallen_back = store.build_narrator(None, None);
        assert_eq!(
            fallen_back
                .gloss_command("git status --short", NarrativeLocale::Zh)
                .await
                .as_deref(),
            Some("正在查看工作区状态")
        );

        store
            .update(NarratorTier::MizarllmLite, None, None, None)
            .unwrap();
        assert_eq!(
            store
                .build_narrator(None, None)
                .gloss_command("git status --short", NarrativeLocale::Zh)
                .await
                .as_deref(),
            Some("正在查看工作区状态")
        );
        assert_eq!(
            store
                .build_narrator(Some("http://127.0.0.1:1".into()), Some(&v2_manifest()))
                .gloss_command("git status --short", NarrativeLocale::Zh)
                .await,
            None
        );
    }
    fn v2_manifest() -> ModelManifest {
        ModelManifest::parse(
            r#"{
                "id": "mizarllm-v2",
                "version": "v2",
                "backend": { "kind": "rule" },
                "labels": { "done": 11, "needs_user": 4, "stalled": 9, "waiting": 8 },
                "capabilities": ["narrative.v2"]
            }"#,
        )
        .unwrap()
    }

    fn v1_manifest() -> ModelManifest {
        ModelManifest::parse(
            r#"{
                "id": "mizarllm-v1",
                "version": "v1",
                "backend": { "kind": "rule" },
                "labels": { "done": 11, "needs_user": 4, "stalled": 9, "waiting": 8 }
            }"#,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn local_narrator_requires_model_capability_narrative_v2() {
        let store = NarratorPrefsStore::new();
        store
            .update(NarratorTier::Mizarllm, None, None, None)
            .unwrap();
        let endpoint = Some("http://127.0.0.1:1".into());

        // Legacy v1 manifest (no capability) -> silent RuleNarrator fallback.
        let legacy = store.build_narrator(endpoint.clone(), Some(&v1_manifest()));
        assert_eq!(
            legacy
                .gloss_command("git status --short", NarrativeLocale::Zh)
                .await
                .as_deref(),
            Some("正在查看工作区状态")
        );
        let missing = store.build_narrator(endpoint.clone(), None);
        assert_eq!(
            missing
                .gloss_command("git status --short", NarrativeLocale::Zh)
                .await
                .as_deref(),
            Some("正在查看工作区状态")
        );
        // Advertised narrative.v2 can use the local sidecar (unreachable here -> None).
        let v2 = store.build_narrator(endpoint, Some(&v2_manifest()));
        assert_eq!(
            v2.gloss_command("git status --short", NarrativeLocale::Zh)
                .await,
            None
        );
    }

    fn v21_manifest() -> ModelManifest {
        ModelManifest::parse(
            r#"{
                "id": "mizarllm-v21",
                "version": "v2.1",
                "backend": { "kind": "rule" },
                "labels": { "done": 11, "needs_user": 4, "stalled": 9, "waiting": 8 },
                "capabilities": ["narrative.v2.1"]
            }"#,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn local_narrator_accepts_narrative_v2_and_v2_1_but_not_v1() {
        let store = NarratorPrefsStore::new();
        store
            .update(NarratorTier::Mizarllm, None, None, None)
            .unwrap();
        let endpoint = Some("http://127.0.0.1:1".into());

        let legacy = store.build_narrator(endpoint.clone(), Some(&v1_manifest()));
        assert_eq!(
            legacy
                .gloss_command("git status --short", NarrativeLocale::Zh)
                .await
                .as_deref(),
            Some("正在查看工作区状态"),
            "v1 stays on the rule narrator"
        );

        let v2 = store.build_narrator(endpoint.clone(), Some(&v2_manifest()));
        assert_eq!(
            v2.gloss_command("git status --short", NarrativeLocale::Zh)
                .await,
            None,
            "narrative.v2 activates the local narrator"
        );

        let v21 = store.build_narrator(endpoint, Some(&v21_manifest()));
        assert_eq!(
            v21.gloss_command("git status --short", NarrativeLocale::Zh)
                .await,
            None,
            "narrative.v2.1 activates the local narrator"
        );
    }
}
