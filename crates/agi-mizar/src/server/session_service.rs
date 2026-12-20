use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use agi_core::Core;
use agi_engine::EngineError;
use agi_protocol::domain::SessionKey;
use agi_protocol::engine::EngineId;
use agi_protocol::settings::{SessionSettingsConfiguration, SessionSettingsView};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex as AsyncMutex, OnceCell, OwnedMutexGuard};

use crate::operation_ledger::{request_fingerprint, OperationScope};

const SCHEMA_VERSION: u32 = 1;
const SETTINGS_READBACK_ATTEMPTS: usize = 20;
const SETTINGS_READBACK_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SettingsError {
    Unavailable,
    Unsupported,
    Conflict,
    NotApplied,
    Partial,
    Ambiguous,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct StoredSettings {
    revision: u64,
    permission_generation: u64,
    observed: SessionSettingsConfiguration,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct PersistedSettings {
    schema_version: u32,
    sessions: BTreeMap<String, StoredSettings>,
}

/// Durable settings observations and the per-session locks that protect writes.
pub(crate) struct SessionService {
    path: PathBuf,
    locks: Mutex<HashMap<String, Weak<AsyncMutex<()>>>>,
    loaded: OnceCell<Result<(), SettingsError>>,
    state: Mutex<BTreeMap<String, StoredSettings>>,
    state_gate: AsyncMutex<()>,
}

impl SessionService {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self {
            path,
            locks: Mutex::new(HashMap::new()),
            loaded: OnceCell::new(),
            state: Mutex::new(BTreeMap::new()),
            state_gate: AsyncMutex::new(()),
        }
    }

    pub(crate) async fn lock_session(&self, session: &SessionKey) -> OwnedMutexGuard<()> {
        let key = session.to_string();
        let lock = {
            let mut locks = self
                .locks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            locks.retain(|_, weak| weak.strong_count() > 0);
            match locks.get(&key).and_then(Weak::upgrade) {
                Some(lock) => lock,
                None => {
                    let lock = Arc::new(AsyncMutex::new(()));
                    locks.insert(key, Arc::downgrade(&lock));
                    lock
                }
            }
        };
        lock.lock_owned().await
    }

    pub(crate) async fn read_settings(
        &self,
        core: &Core,
        session: &SessionKey,
        scope: &OperationScope,
    ) -> Result<SessionSettingsView, SettingsError> {
        let configuration = authoritative_configuration(core, session).await?;
        self.observe(scope, configuration).await
    }

    pub(crate) async fn wait_until_idle(
        &self,
        core: &Core,
        session: &SessionKey,
    ) -> Result<(), SettingsError> {
        loop {
            let row = core
                .snapshot()
                .sessions
                .into_iter()
                .find(|row| row.key == *session)
                .ok_or(SettingsError::Unavailable)?;
            if !row.running {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    pub(crate) async fn apply(
        &self,
        core: &Core,
        session: &SessionKey,
        scope: &OperationScope,
        expected_revision: &str,
        requested: SessionSettingsConfiguration,
    ) -> Result<SessionSettingsView, SettingsError> {
        let current = self.read_settings(core, session, scope).await?;
        if current.revision != expected_revision {
            return Err(SettingsError::Conflict);
        }
        let target = SessionSettingsConfiguration {
            model: requested.model.or(current.configuration.model.clone()),
            permission_preset: requested
                .permission_preset
                .or(current.configuration.permission_preset.clone()),
        };
        validate_configuration(&target)?;
        let engine = core
            .engine(session.engine)
            .ok_or(SettingsError::Unavailable)?;
        if uses_frozen_settings(session.engine) {
            let live = engine
                .read_frozen_settings(session)
                .await
                .map_err(map_engine_error)?;
            let model = target.model.as_ref().ok_or(SettingsError::NotApplied)?;
            let permission = target
                .permission_preset
                .as_deref()
                .ok_or(SettingsError::NotApplied)?;
            let requested = agi_engine::FrozenPromptSettings {
                provider: live.provider,
                model: model.model.clone(),
                reasoning_effort: model.reasoning_effort.clone(),
                permission: permission.to_string(),
                approval_policy: live.approval_policy,
            };
            engine
                .apply_frozen_settings(session, &requested)
                .await
                .map_err(map_engine_error)?;
            return self.read_settings(core, session, scope).await;
        }
        if session.engine != EngineId::Dsh {
            return Err(SettingsError::Unsupported);
        }

        // Validate both choices before either setter can mutate the session.
        let model_catalog = engine.model_catalog().await;
        validate_model_choice(&model_catalog, &target)?;
        let permission_catalog = engine.permission_catalog().await;
        validate_permission_choice(&permission_catalog, &target)?;

        let model_changed = target.model != current.configuration.model;
        let permission_changed =
            target.permission_preset != current.configuration.permission_preset;
        if model_changed {
            let model = target.model.as_ref().ok_or(SettingsError::NotApplied)?;
            let name = if session.engine == EngineId::Dsh {
                format!("{}/{}", model.provider, model.model)
            } else {
                model.model.clone()
            };
            if let Err(error) = engine
                .set_model_with_effort(session, &name, model.reasoning_effort.as_deref())
                .await
            {
                let _ = self.read_settings(core, session, scope).await;
                return Err(map_engine_error(error));
            }
        }
        if permission_changed {
            let permission = target
                .permission_preset
                .as_deref()
                .ok_or(SettingsError::NotApplied)?;
            if let Err(error) = engine.set_permission(session, permission).await {
                // The model may have changed already. Persist the observed
                // partial state before failing closed.
                let _ = self.read_settings(core, session, scope).await;
                return Err(if model_changed {
                    SettingsError::Partial
                } else {
                    map_engine_error(error)
                });
            }
        }

        for attempt in 0..SETTINGS_READBACK_ATTEMPTS {
            match self.read_settings(core, session, scope).await {
                Ok(actual) if actual.configuration == target => return Ok(actual),
                Ok(_) if attempt + 1 < SETTINGS_READBACK_ATTEMPTS => {
                    tokio::time::sleep(SETTINGS_READBACK_INTERVAL).await;
                }
                Ok(_) => return Err(SettingsError::NotApplied),
                Err(SettingsError::Unavailable | SettingsError::Unsupported)
                    if attempt + 1 < SETTINGS_READBACK_ATTEMPTS =>
                {
                    tokio::time::sleep(SETTINGS_READBACK_INTERVAL).await;
                }
                Err(error) => return Err(error),
            }
        }
        Err(SettingsError::NotApplied)
    }

    async fn observe(
        &self,
        scope: &OperationScope,
        configuration: SessionSettingsConfiguration,
    ) -> Result<SessionSettingsView, SettingsError> {
        let key = settings_scope_key(scope)?;
        let _gate = self.state_gate.lock().await;
        self.ensure_loaded().await?;
        let mut next = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let previous = next.get(&key).cloned();
        let changed = previous
            .as_ref()
            .is_some_and(|stored| stored.observed != configuration);
        let permission_changed = previous.as_ref().is_some_and(|stored| {
            stored.observed.permission_preset != configuration.permission_preset
        });
        let revision = previous
            .as_ref()
            .map(|stored| stored.revision.saturating_add(u64::from(changed)))
            .unwrap_or(0);
        let permission_generation = previous
            .as_ref()
            .map(|stored| {
                stored
                    .permission_generation
                    .saturating_add(u64::from(permission_changed))
            })
            .unwrap_or(0);
        let stored = StoredSettings {
            revision,
            permission_generation,
            observed: configuration.clone(),
        };
        if previous.as_ref() != Some(&stored) {
            next.insert(key, stored);
            let bytes = serde_json::to_vec_pretty(&PersistedSettings {
                schema_version: SCHEMA_VERSION,
                sessions: next.clone(),
            })
            .map_err(|_| SettingsError::Unavailable)?;
            let path = self.path.clone();
            tokio::task::spawn_blocking(move || atomic_write(&path, &bytes))
                .await
                .map_err(|_| SettingsError::Unavailable)?
                .map_err(|_| SettingsError::Unavailable)?;
            *self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = next;
        }
        Ok(SessionSettingsView {
            configuration,
            revision: revision.to_string(),
            permission_generation: Some(permission_generation.to_string()),
        })
    }

    async fn ensure_loaded(&self) -> Result<(), SettingsError> {
        self.loaded
            .get_or_init(|| async {
                let path = self.path.clone();
                let loaded = match tokio::task::spawn_blocking(move || read_state(&path)).await {
                    Ok(Ok(state)) => Ok(state),
                    Ok(Err(error)) => {
                        tracing::warn!("mizar: session settings state unavailable: {error}");
                        Err(SettingsError::Unavailable)
                    }
                    Err(error) => {
                        tracing::warn!("mizar: session settings task failed: {error}");
                        Err(SettingsError::Unavailable)
                    }
                };
                if let Ok(state) = &loaded {
                    *self
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) = state.clone();
                }
                loaded.map(|_| ())
            })
            .await
            .as_ref()
            .map_err(|error| *error)
            .copied()
    }
}

/// Adapters whose next turn is described by a frozen snapshot.
///
/// DSH reads that answer from usage instead. Everyone else that the phone is
/// told can queue (`probe_settings_capability`) has to answer here too, or the
/// composer is offered a queue and then told the computer never sent settings.
fn uses_frozen_settings(engine: EngineId) -> bool {
    matches!(
        engine,
        EngineId::Claude
            | EngineId::Codex
            | EngineId::Opencode
            | EngineId::Grok
            | EngineId::Antigravity
    )
}

async fn authoritative_configuration(
    core: &Core,
    session: &SessionKey,
) -> Result<SessionSettingsConfiguration, SettingsError> {
    let engine = core
        .engine(session.engine)
        .ok_or(SettingsError::Unavailable)?;
    if uses_frozen_settings(session.engine) {
        let frozen = engine
            .read_frozen_settings(session)
            .await
            .map_err(map_engine_error)?;
        return Ok(SessionSettingsConfiguration {
            model: Some(agi_protocol::usage::ModelSelection {
                provider: frozen.provider,
                model: frozen.model,
                reasoning_effort: frozen.reasoning_effort,
            }),
            permission_preset: Some(frozen.permission),
        });
    }
    if session.engine != EngineId::Dsh {
        return Err(SettingsError::Unsupported);
    }
    let usage = engine.usage(session).await.map_err(map_engine_error)?;
    // `last_used` describes the previous turn. Only `next` is authority for the
    // configuration a subsequent turn would use.
    let model = usage.model.and_then(|pair| pair.next);
    let permission_preset = usage.permission_preset;
    if model.is_none() && permission_preset.is_none() {
        return Err(SettingsError::Unsupported);
    }
    Ok(SessionSettingsConfiguration {
        model,
        permission_preset,
    })
}

fn validate_model_choice(
    catalog: &Result<agi_protocol::catalog::ModelCatalog, EngineError>,
    target: &SessionSettingsConfiguration,
) -> Result<(), SettingsError> {
    let Some(model) = target.model.as_ref() else {
        return Ok(());
    };
    let catalog = catalog.as_ref().map_err(|error| match error {
        EngineError::Unsupported { .. } => SettingsError::Unsupported,
        _ => SettingsError::Unavailable,
    })?;
    let option = catalog
        .providers
        .iter()
        .find(|provider| provider.id == model.provider)
        .and_then(|provider| {
            provider
                .models
                .iter()
                .find(|option| option.id == model.model)
        })
        .ok_or(SettingsError::Unsupported)?;
    if model
        .reasoning_effort
        .as_deref()
        .is_some_and(|effort| !option.efforts.iter().any(|known| known.id == effort))
    {
        return Err(SettingsError::Unsupported);
    }
    Ok(())
}

fn validate_permission_choice(
    catalog: &Result<agi_protocol::catalog::PermissionCatalog, EngineError>,
    target: &SessionSettingsConfiguration,
) -> Result<(), SettingsError> {
    let Some(permission) = target.permission_preset.as_deref() else {
        return Ok(());
    };
    let catalog = catalog.as_ref().map_err(|error| match error {
        EngineError::Unsupported { .. } => SettingsError::Unsupported,
        _ => SettingsError::Unavailable,
    })?;
    if !catalog
        .options
        .iter()
        .any(|option| option.value == permission)
    {
        return Err(SettingsError::Unsupported);
    }
    Ok(())
}

fn validate_configuration(
    configuration: &SessionSettingsConfiguration,
) -> Result<(), SettingsError> {
    if configuration.model.as_ref().is_some_and(|model| {
        model.provider.trim().is_empty()
            || model.model.trim().is_empty()
            || model
                .reasoning_effort
                .as_deref()
                .is_some_and(|effort| effort.trim().is_empty())
    }) {
        return Err(SettingsError::Unsupported);
    }
    if configuration
        .permission_preset
        .as_deref()
        .is_some_and(|permission| permission.trim().is_empty())
    {
        return Err(SettingsError::Unsupported);
    }
    Ok(())
}

fn settings_scope_key(scope: &OperationScope) -> Result<String, SettingsError> {
    let canonical = serde_json::to_vec(&serde_json::json!({
        "server": scope.server,
        "account": scope.account,
        "engine": scope.engine,
        "session": scope.session,
    }))
    .map_err(|_| SettingsError::Unavailable)?;
    Ok(request_fingerprint(&canonical))
}

fn map_engine_error(error: EngineError) -> SettingsError {
    match error {
        EngineError::Unsupported { .. } => SettingsError::Unsupported,
        EngineError::Upstream { ref code, .. } if code == "CODEX_SETTINGS_OUTCOME_UNKNOWN" => {
            SettingsError::Ambiguous
        }
        EngineError::NotConnected { .. }
        | EngineError::Upstream { .. }
        | EngineError::Timeout(_)
        | EngineError::UnknownSession(_) => SettingsError::Unavailable,
    }
}

fn read_state(path: &Path) -> io::Result<BTreeMap<String, StoredSettings>> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let persisted: PersistedSettings = serde_json::from_slice(&bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if persisted.schema_version != SCHEMA_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported session settings schema",
        ));
    }
    Ok(persisted.sessions)
}

fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("session-settings.json");
    let temp = parent.join(format!(".{file_name}.{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        file.write_all(bytes)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        replace_file(&temp, path)?;
        #[cfg(unix)]
        File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

#[cfg(not(windows))]
fn replace_file(temp: &Path, path: &Path) -> io::Result<()> {
    std::fs::rename(temp, path)
}

#[cfg(windows)]
fn replace_file(temp: &Path, path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "Kernel32")]
    extern "system" {
        fn MoveFileExW(
            existing_file_name: *const u16,
            new_file_name: *const u16,
            flags: u32,
        ) -> i32;
    }

    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    let existing = temp
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let destination = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let result = unsafe {
        MoveFileExW(
            existing.as_ptr(),
            destination.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
