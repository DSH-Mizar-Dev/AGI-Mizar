//! Light narrative snapshots and the provenance of a delegated session.
//!
//! One directory, two kinds of file, both written by rename. The session key
//! is encoded into the file name so a key that contains `..` or a separator
//! cannot leave the directory. A file that is not JSON is skipped.

use std::path::{Path, PathBuf};
use std::sync::RwLock;

use agi_protocol::{DelegationProvenance, SessionKey, SessionNarrativeSnapshot};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;

/// Where one install keeps narrative snapshots and delegation provenance.
pub struct NarrativeStore {
    root: RwLock<Option<PathBuf>>,
}

impl NarrativeStore {
    /// No directory yet. Saves fail until [`Self::bind`].
    pub fn new() -> Self {
        Self {
            root: RwLock::new(None),
        }
    }

    /// Point the store at `root`. The directory is created on the first save.
    pub fn bind(&self, root: PathBuf) {
        *self
            .root
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(root);
    }

    /// The snapshot last saved for `session`, if the file is readable JSON.
    pub fn load_snapshot(&self, session: &SessionKey) -> Option<SessionNarrativeSnapshot> {
        self.read_json("snapshots", session)
    }

    /// Replace the snapshot for `session`.
    pub fn save_snapshot(
        &self,
        session: &SessionKey,
        snapshot: &SessionNarrativeSnapshot,
    ) -> Result<(), String> {
        self.write_json("snapshots", session, snapshot)
    }

    /// Where `session` was delegated from, if that file is readable JSON.
    pub fn load_provenance(&self, session: &SessionKey) -> Option<DelegationProvenance> {
        self.read_json("provenance", session)
    }

    /// Remember where `session` was delegated from.
    pub fn save_provenance(
        &self,
        session: &SessionKey,
        provenance: &DelegationProvenance,
    ) -> Result<(), String> {
        self.write_json("provenance", session, provenance)
    }

    /// Every provenance file that is still valid JSON, in file-name order.
    ///
    /// A torn or foreign file is skipped. The rest of the directory is still
    /// returned.
    pub fn all_provenances(&self) -> Vec<(SessionKey, DelegationProvenance)> {
        let Some(root) = self.root() else {
            return Vec::new();
        };
        let directory = root.join("provenance");
        let Ok(entries) = std::fs::read_dir(&directory) else {
            return Vec::new();
        };
        let mut found = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_stem().and_then(|name| name.to_str()) else {
                continue;
            };
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Some(session) = decode_session(name) else {
                continue;
            };
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(provenance) = serde_json::from_str::<DelegationProvenance>(&text) else {
                continue;
            };
            found.push((session, provenance));
        }
        found.sort_by(|left, right| left.0.cmp(&right.0));
        found
    }

    fn root(&self) -> Option<PathBuf> {
        self.root
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn read_json<T: serde::de::DeserializeOwned>(
        &self,
        kind: &str,
        session: &SessionKey,
    ) -> Option<T> {
        let root = self.root()?;
        let path = file_for(&root, kind, session).ok()?;
        let text = std::fs::read_to_string(path).ok()?;
        serde_json::from_str(&text).ok()
    }

    fn write_json(
        &self,
        kind: &str,
        session: &SessionKey,
        value: &impl serde::Serialize,
    ) -> Result<(), String> {
        let root = self
            .root()
            .ok_or_else(|| "narrative store is not configured".to_string())?;
        let path = file_for(&root, kind, session)?;
        let bytes = serde_json::to_vec_pretty(value)
            .map_err(|error| format!("could not encode narrative state: {error}"))?;
        write_atomic(&path, &bytes)
    }
}

impl Default for NarrativeStore {
    fn default() -> Self {
        Self::new()
    }
}

fn file_for(root: &Path, kind: &str, session: &SessionKey) -> Result<PathBuf, String> {
    let name = encode_session(session)?;
    let directory = root.join(kind);
    let path = directory.join(format!("{name}.json"));
    if path.parent() != Some(directory.as_path()) || !path.starts_with(root) {
        return Err("session key escaped the narrative store".to_string());
    }
    Ok(path)
}

fn encode_session(session: &SessionKey) -> Result<String, String> {
    let text = session.to_string();
    if text.is_empty() || session.id.contains('\0') {
        return Err("session key is empty".to_string());
    }
    let name = URL_SAFE_NO_PAD.encode(text);
    if name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
        || name == "."
    {
        return Err("session key is not a safe file name".to_string());
    }
    Ok(name)
}

fn decode_session(name: &str) -> Option<SessionKey> {
    let bytes = URL_SAFE_NO_PAD.decode(name).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    text.parse().ok()
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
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
    use agi_protocol::engine::EngineId;

    fn provenance() -> DelegationProvenance {
        DelegationProvenance {
            delegation_id: "del_abc".into(),
            route: "lan".into(),
            caller_host_id: "host-mac-1".into(),
            caller_host_name: "Mac Studio".into(),
            caller_engine: "claude".into(),
            caller_session_id: "claude:sess-12".into(),
            caller_title: Some("重构 iOS 会话流".into()),
            prompt_preview: Some("执行构建验证".into()),
        }
    }

    fn snapshot(session: &SessionKey) -> SessionNarrativeSnapshot {
        SessionNarrativeSnapshot {
            session_id: session.to_string(),
            revision: 4,
            segments: vec![],
            active_answer: None,
            provenance: Some(provenance()),
        }
    }

    #[test]
    fn snapshots_and_provenance_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = NarrativeStore::new();
        assert!(store
            .save_provenance(&SessionKey::new(EngineId::Dsh, "s"), &provenance())
            .is_err());
        store.bind(dir.path().to_path_buf());

        let session = SessionKey::new(EngineId::Claude, "sess-12");
        store.save_snapshot(&session, &snapshot(&session)).unwrap();
        store.save_provenance(&session, &provenance()).unwrap();
        assert_eq!(store.load_snapshot(&session), Some(snapshot(&session)));
        assert_eq!(store.load_provenance(&session), Some(provenance()));
        assert_eq!(store.all_provenances(), vec![(session, provenance())]);
        assert!(store
            .load_snapshot(&SessionKey::new(EngineId::Dsh, "missing"))
            .is_none());
    }

    #[test]
    fn corrupt_json_is_skipped_and_the_other_files_remain() {
        let dir = tempfile::tempdir().unwrap();
        let store = NarrativeStore::new();
        store.bind(dir.path().to_path_buf());
        let good = SessionKey::new(EngineId::Dsh, "good");
        let bad = SessionKey::new(EngineId::Dsh, "bad");
        store.save_provenance(&good, &provenance()).unwrap();
        store.save_snapshot(&bad, &snapshot(&bad)).unwrap();

        let bad_snapshot = file_for(dir.path(), "snapshots", &bad).unwrap();
        std::fs::write(&bad_snapshot, b"{not json").unwrap();
        assert!(store.load_snapshot(&bad).is_none());

        let bad_provenance = file_for(dir.path(), "provenance", &bad).unwrap();
        if let Some(parent) = bad_provenance.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&bad_provenance, b"[]").unwrap();
        assert!(store.load_provenance(&bad).is_none());
        assert_eq!(store.all_provenances(), vec![(good, provenance())]);
    }

    #[test]
    fn a_session_key_cannot_escape_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = NarrativeStore::new();
        store.bind(dir.path().to_path_buf());
        let sneaky = SessionKey::new(EngineId::Dsh, "../../etc/passwd");
        store.save_provenance(&sneaky, &provenance()).unwrap();
        store.save_snapshot(&sneaky, &snapshot(&sneaky)).unwrap();

        assert!(!dir.path().join("etc").exists());
        assert!(store.load_provenance(&sneaky).is_some());
        let listed = store.all_provenances();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].0, sneaky);

        let path = file_for(dir.path(), "provenance", &sneaky).unwrap();
        assert!(path.starts_with(dir.path().join("provenance")));
        assert_eq!(path.parent(), Some(dir.path().join("provenance").as_path()));
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(!name.contains('/'));
        assert!(!name.contains(".."));
    }
}
