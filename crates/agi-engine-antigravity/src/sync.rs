//! Safe cold-sync between the Antigravity Desktop App and the mirror CLI.
//!
//! SQLite files are copied with the Online Backup API so live WAL databases are
//! never replaced with a raw byte copy. Both directions are fail-closed on the
//! conversation schema and refuse to touch a session the App is actively using.

use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::backup::{Backup, StepResult};
use rusqlite::Connection;

use crate::app_store::{
    self, conversation_step_count as count_connection_steps, load_project_registry,
    verify_conversation_db_schema,
};

pub const GUI_RUNNING_MESSAGE: &str =
    "Antigravity desktop is currently running a turn in this session. Watch live progress here and send once it finishes.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncOutcome {
    pub steps: u64,
    pub project_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncBackOutcome {
    pub existed_in_app: bool,
    pub steps: u64,
    pub project_id: Option<String>,
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0)
}

fn temp_db_path(dir: &Path, cid: &str, tag: &str) -> PathBuf {
    dir.join(format!(
        ".{cid}.{tag}-{}-{}.db",
        std::process::id(),
        now_nanos()
    ))
}

fn remove_if_exists(path: &Path) {
    let _ = fs::remove_file(path);
}

fn remove_sidecars(db_path: &Path) {
    let mut wal = db_path.as_os_str().to_os_string();
    wal.push("-wal");
    remove_if_exists(Path::new(&wal));
    let mut shm = db_path.as_os_str().to_os_string();
    shm.push("-shm");
    remove_if_exists(Path::new(&shm));
}

fn create_dir(path: &Path) -> Result<(), String> {
    fs::create_dir_all(path).map_err(|error| format!("create {}: {error}", path.display()))
}

const MAX_BACKUP_BUSY_RETRIES: u32 = 600;

fn run_backup_with_limit(
    src: &Connection,
    dst: &mut Connection,
    label: &str,
    max_busy_retries: u32,
) -> Result<(), String> {
    let backup =
        Backup::new(src, dst).map_err(|error| format!("backup {label}: {error}"))?;
    let mut busy_retries = 0u32;
    loop {
        match backup
            .step(-1)
            .map_err(|error| format!("backup {label}: {error}"))?
        {
            StepResult::Done => break,
            StepResult::More => {}
            StepResult::Busy | StepResult::Locked => {
                if busy_retries >= max_busy_retries {
                    return Err(format!("backup {label}: database busy timeout"));
                }
                busy_retries += 1;
                thread::sleep(Duration::from_millis(5));
            }
            _ => {}
        }
    }
    Ok(())
}

fn run_backup(src: &Connection, dst: &mut Connection, label: &str) -> Result<(), String> {
    run_backup_with_limit(src, dst, label, MAX_BACKUP_BUSY_RETRIES)
}

/// Copy one SQLite database with the Online Backup API.
fn backup_database(src_path: &Path, dst_path: &Path, src_read_only: bool) -> Result<(), String> {
    let src = if src_read_only {
        app_store::open_read_only(src_path)?
    } else {
        Connection::open(src_path)
            .map_err(|error| format!("open {}: {error}", src_path.display()))?
    };
    if let Some(parent) = dst_path.parent() {
        create_dir(parent)?;
    }
    let mut dst = Connection::open(dst_path)
        .map_err(|error| format!("open {}: {error}", dst_path.display()))?;
    run_backup(&src, &mut dst, &src_path.display().to_string())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    if !src.is_dir() {
        return Ok(());
    }
    create_dir(dst)?;
    let entries = fs::read_dir(src).map_err(|error| format!("read {}: {error}", src.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("read {}: {error}", src.display()))?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let file_type = entry
            .file_type()
            .map_err(|error| format!("stat {}: {error}", src_path.display()))?;
        if file_type.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else if file_type.is_file() {
            fs::copy(&src_path, &dst_path).map_err(|error| {
                format!(
                    "copy {} to {}: {error}",
                    src_path.display(),
                    dst_path.display()
                )
            })?;
        } else if file_type.is_symlink() {
            if let Ok(metadata) = fs::metadata(&src_path) {
                if metadata.is_file() {
                    fs::copy(&src_path, &dst_path).map_err(|error| {
                        format!(
                            "copy {} to {}: {error}",
                            src_path.display(),
                            dst_path.display()
                        )
                    })?;
                }
            }
        }
    }
    Ok(())
}

fn mirror_config(config_home: &Path, config_target: &Path) -> Result<(), String> {
    let target_projects = config_target.join("projects");
    create_dir(&target_projects)?;
    let source_projects = config_home.join("projects");
    let Ok(entries) = fs::read_dir(&source_projects) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Some(name) = path.file_name() else {
            continue;
        };
        let target = target_projects.join(name);
        if path != target {
            fs::copy(&path, &target).map_err(|error| {
                format!("copy {} to {}: {error}", path.display(), target.display())
            })?;
        }
    }
    Ok(())
}

/// Create the isolated mirror layout with an `antigravity-cli` home and a
/// linked/shared `config` directory.
pub fn ensure_mirror_ready(mirror_gemini_dir: &Path, config_home: &Path) -> Result<(), String> {
    let cli_home = mirror_gemini_dir.join("antigravity-cli");
    create_dir(&cli_home.join("conversations"))?;
    create_dir(&cli_home.join("brain"))?;
    create_dir(&cli_home.join("annotations"))?;
    let config_target = mirror_gemini_dir.join("config");
    #[cfg(unix)]
    {
        let already_symlink = fs::symlink_metadata(&config_target)
            .map(|meta| meta.file_type().is_symlink())
            .unwrap_or(false);
        if already_symlink {
            return Ok(());
        }
        if config_home.is_dir() && !config_target.exists() {
            if let Some(parent) = config_target.parent() {
                create_dir(parent)?;
            }
            if std::os::unix::fs::symlink(config_home, &config_target).is_err() {
                mirror_config(config_home, &config_target)?;
            }
            return Ok(());
        }
    }
    mirror_config(config_home, &config_target)
}

fn query_busy(error: &rusqlite::Error) -> bool {
    app_store::is_busy_error(error)
}

fn check_gui_session_running_once(app_home: &Path, cid: &str) -> Result<bool, rusqlite::Error> {
    let summaries_db = app_home.join("conversation_summaries.db");
    if summaries_db.is_file() {
        let conn = Connection::open_with_flags(
            &summaries_db,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let row = conn
            .query_row(
                "SELECT status, not_fully_idle FROM conversation_summaries \
                 WHERE conversation_id = ?1 LIMIT 1",
                [cid],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<i64>>(1)?,
                    ))
                },
            )
            .optional_busy()?;
        if let Some((status, not_fully_idle)) = row {
            if status.as_deref() == Some("CASCADE_RUN_STATUS_RUNNING")
                || not_fully_idle.unwrap_or(0) != 0
            {
                return Ok(true);
            }
        }
    }
    let conversation_db = app_home.join("conversations").join(format!("{cid}.db"));
    if conversation_db.is_file() {
        let conn = Connection::open_with_flags(
            &conversation_db,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let running: Option<i64> = conn
            .query_row("SELECT 1 FROM steps WHERE status = 2 LIMIT 1", [], |row| {
                row.get(0)
            })
            .optional_busy()?;
        if running.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

trait OptionalBusy<T> {
    fn optional_busy(self) -> Result<Option<T>, rusqlite::Error>;
}

impl<T> OptionalBusy<T> for Result<T, rusqlite::Error> {
    fn optional_busy(self) -> Result<Option<T>, rusqlite::Error> {
        match self {
            Ok(value) => Ok(Some(value)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

/// Whether the desktop App is currently running a turn for this conversation.
///
/// A locked database is treated as busy: the App is mid-write, so the safe
/// answer is to refuse the cold sync.
pub fn is_gui_session_running(app_home: &Path, cid: &str) -> bool {
    for attempt in 0..3 {
        match check_gui_session_running_once(app_home, cid) {
            Ok(running) => return running,
            Err(error) if query_busy(&error) => {
                if attempt < 2 {
                    thread::sleep(Duration::from_millis(25));
                    continue;
                }
                return true;
            }
            Err(_) => return false,
        }
    }
    false
}

fn copy_annotation(
    src_annotations: &Path,
    dst_annotations: &Path,
    cid: &str,
) -> Result<(), String> {
    let src = src_annotations.join(format!("{cid}.pbtxt"));
    if !src.is_file() {
        return Ok(());
    }
    create_dir(dst_annotations)?;
    let dst = dst_annotations.join(format!("{cid}.pbtxt"));
    fs::copy(&src, &dst)
        .map(|_| ())
        .map_err(|error| format!("copy {} to {}: {error}", src.display(), dst.display()))
}

/// Clone a desktop App conversation into the isolated mirror CLI home.
pub fn sync_app_to_mirror(
    app_home: &Path,
    mirror_cli_home: &Path,
    cid: &str,
) -> Result<SyncOutcome, String> {
    if is_gui_session_running(app_home, cid) {
        return Err(GUI_RUNNING_MESSAGE.to_string());
    }
    let app_db = app_home.join("conversations").join(format!("{cid}.db"));
    if !app_db.is_file() {
        return Err(format!(
            "Antigravity conversation {cid} was not found in the desktop App"
        ));
    }
    let schema = verify_conversation_db_schema(&app_db)?;
    tracing::debug!(
        target: "agi_engine_antigravity",
        "app conversation schema fingerprint {}",
        schema.fingerprint
    );
    let conversations = mirror_cli_home.join("conversations");
    create_dir(&conversations)?;
    create_dir(&mirror_cli_home.join("brain"))?;
    create_dir(&mirror_cli_home.join("annotations"))?;
    let staging = temp_db_path(&conversations, cid, "app2mirror");
    remove_if_exists(&staging);
    backup_database(&app_db, &staging, true)?;
    let (project_id, steps) = {
        let conn = Connection::open(&staging)
            .map_err(|error| format!("open {}: {error}", staging.display()))?;
        conn.execute("UPDATE trajectory_meta SET source = 17", [])
            .map_err(|error| format!("patch trajectory_meta: {error}"))?;
        app_store::patch_trajectory_blob_table(&conn, 2, true, None)?;
        let project_id = app_store::read_trajectory_project_id(&conn);
        let steps = count_connection_steps(&conn)?;
        (project_id, steps)
    };
    let dest = conversations.join(format!("{cid}.db"));
    remove_sidecars(&dest);
    #[cfg(windows)]
    remove_if_exists(&dest);
    fs::rename(&staging, &dest).map_err(|error| {
        remove_if_exists(&staging);
        format!("replace {}: {error}", dest.display())
    })?;
    copy_dir_recursive(
        &app_home.join("brain").join(cid),
        &mirror_cli_home.join("brain").join(cid),
    )?;
    copy_annotation(
        &app_home.join("annotations"),
        &mirror_cli_home.join("annotations"),
        cid,
    )?;
    Ok(SyncOutcome { steps, project_id })
}

fn database_step_count(db_path: &Path) -> Result<u64, String> {
    let conn = app_store::open_read_only(db_path)?;
    count_connection_steps(&conn)
}

/// Count steps in an existing conversation database.
pub fn conversation_step_count(db_path: &Path) -> Result<u64, String> {
    database_step_count(db_path)
}

/// Write a mirror CLI conversation back into the desktop App storage.
pub fn sync_mirror_to_app(
    mirror_cli_home: &Path,
    app_home: &Path,
    config_home: &Path,
    cid: &str,
    cwd: &str,
    title: Option<&str>,
    archived: bool,
) -> Result<SyncBackOutcome, String> {
    if is_gui_session_running(app_home, cid) {
        return Err(GUI_RUNNING_MESSAGE.to_string());
    }
    let mirror_db = mirror_cli_home
        .join("conversations")
        .join(format!("{cid}.db"));
    if !mirror_db.is_file() {
        return Err(format!(
            "Antigravity mirror conversation {cid} was not found"
        ));
    }
    verify_conversation_db_schema(&mirror_db)?;
    let steps = database_step_count(&mirror_db)?;
    let app_conversations = app_home.join("conversations");
    let app_db = app_conversations.join(format!("{cid}.db"));
    let existed_in_app = app_db.is_file();
    if existed_in_app {
        verify_conversation_db_schema(&app_db)?;
        let app_steps = database_step_count(&app_db)?;
        if steps < app_steps {
            return Err("refusing to overwrite newer Antigravity desktop conversation".to_string());
        }
    }
    let registry = load_project_registry(config_home);
    let project_id = registry.project_id_for_cwd(cwd);
    create_dir(&app_conversations)?;
    let staging = temp_db_path(&app_conversations, cid, "mirror2app");
    remove_if_exists(&staging);
    backup_database(&mirror_db, &staging, false)?;
    {
        let conn = Connection::open(&staging)
            .map_err(|error| format!("open {}: {error}", staging.display()))?;
        conn.execute("UPDATE trajectory_meta SET source = 1", [])
            .map_err(|error| format!("patch trajectory_meta: {error}"))?;
        app_store::patch_trajectory_blob_table(&conn, 1, true, project_id.as_deref())?;
    }
    let staging_src = app_store::open_read_only(&staging)?;
    let mut app_dst =
        Connection::open(&app_db).map_err(|error| format!("open {}: {error}", app_db.display()))?;
    run_backup(&staging_src, &mut app_dst, "into App conversation")?;
    drop(app_dst);
    drop(staging_src);
    remove_if_exists(&staging);
    copy_dir_recursive(
        &mirror_cli_home.join("brain").join(cid),
        &app_home.join("brain").join(cid),
    )?;
    let annotations_dir = app_home.join("annotations");
    create_dir(&annotations_dir)?;
    let clean_title = title.map(str::trim).filter(|value| !value.is_empty());
    app_store::write_annotation_pbtxt(
        &annotations_dir.join(format!("{cid}.pbtxt")),
        clean_title,
        Some(archived),
    )?;
    Ok(SyncBackOutcome {
        existed_in_app,
        steps,
        project_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto_wire::{patch_trajectory_metadata_blob, read_project_id, read_surface};

    fn make_db(path: &Path, source: i64, steps: i64, status: i64) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let conn = Connection::open(path).unwrap();
        let blob =
            patch_trajectory_metadata_blob(&[], 2, true, Some("default-cli-project")).unwrap();
        conn.execute_batch(
            "PRAGMA user_version = 1;
             CREATE TABLE battle_mode_infos (id INTEGER PRIMARY KEY);
             CREATE TABLE executor_metadata (id INTEGER PRIMARY KEY);
             CREATE TABLE gen_metadata (id INTEGER PRIMARY KEY);
             CREATE TABLE parent_references (id INTEGER PRIMARY KEY);
             CREATE TABLE trajectory_meta (source INTEGER);
             CREATE TABLE trajectory_metadata_blob (blob BLOB);
             CREATE TABLE steps (idx INTEGER, step_type INTEGER, status INTEGER, step_format INTEGER);",
        )
        .unwrap();
        conn.execute("INSERT INTO trajectory_meta (source) VALUES (?1)", [source])
            .unwrap();
        conn.execute(
            "INSERT INTO trajectory_metadata_blob (blob) VALUES (?1)",
            [blob],
        )
        .unwrap();
        for idx in 0..steps {
            let step_status = if idx == steps - 1 { status } else { 3 };
            conn.execute(
                "INSERT INTO steps (idx, step_type, status, step_format) VALUES (?1, 1, ?2, 0)",
                rusqlite::params![idx, step_status],
            )
            .unwrap();
        }
    }

    fn write_summary_db(app_home: &Path, cid: &str, status: &str, not_idle: i64) {
        fs::create_dir_all(app_home).unwrap();
        let conn = Connection::open(app_home.join("conversation_summaries.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS conversation_summaries (
                conversation_id TEXT, title TEXT, preview TEXT, step_count INTEGER,
                last_modified_time INTEGER, workspace_uris TEXT, status TEXT,
                project_id TEXT, not_fully_idle INTEGER, app_data_dir TEXT,
                nesting_depth INTEGER, parent_conversation_id TEXT, killed INTEGER
            );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_summaries VALUES (?1, 'T', '', 1, 1, '', ?2, '', ?3, 'antigravity', 0, NULL, 0)",
            rusqlite::params![cid, status, not_idle],
        )
        .unwrap();
    }

    fn temp_app(temp: &tempfile::TempDir) -> (PathBuf, PathBuf, PathBuf) {
        let app = temp.path().join("antigravity");
        let config = temp.path().join("config");
        let mirror = temp.path().join("mirror");
        fs::create_dir_all(config.join("projects")).unwrap();
        fs::write(
            config.join("projects/proj.json"),
            r#"{"id":"proj-1","name":"P","projectResources":{"resources":[{"gitFolder":{"folderUri":"file:///tmp/work"}}]}}"#,
        )
        .unwrap();
        (app, config, mirror)
    }

    #[test]
    fn mirror_ready_creates_dirs_and_links_or_copies_config() {
        let temp = tempfile::tempdir().unwrap();
        let (_, config, mirror) = temp_app(&temp);
        ensure_mirror_ready(&mirror, &config).unwrap();
        assert!(mirror.join("antigravity-cli/conversations").is_dir());
        assert!(mirror.join("antigravity-cli/brain").is_dir());
        assert!(mirror.join("antigravity-cli/annotations").is_dir());
        assert!(mirror.join("config/projects/proj.json").is_file());
    }

    #[test]
    fn app_to_mirror_patches_source_and_surface_and_refuses_running() {
        let temp = tempfile::tempdir().unwrap();
        let (app, _config, mirror) = temp_app(&temp);
        let app_db = app.join("conversations/c1.db");
        make_db(&app_db, 1, 2, 3);
        fs::create_dir_all(app.join("annotations")).unwrap();
        fs::write(app.join("annotations/c1.pbtxt"), "title: \"GUI\"\n").unwrap();
        let mirror_home = mirror.join("antigravity-cli");
        let outcome = sync_app_to_mirror(&app, &mirror_home, "c1").unwrap();
        assert_eq!(outcome.steps, 2);
        assert_eq!(outcome.project_id.as_deref(), Some("default-cli-project"));
        let conn = Connection::open(mirror_home.join("conversations/c1.db")).unwrap();
        let source: i64 = conn
            .query_row("SELECT source FROM trajectory_meta", [], |row| row.get(0))
            .unwrap();
        assert_eq!(source, 17);
        let blob = app_store::read_trajectory_blob(&conn).unwrap().unwrap();
        assert_eq!(read_surface(&blob), Some(2));
        assert!(mirror_home.join("annotations/c1.pbtxt").is_file());

        write_summary_db(&app, "c1", "CASCADE_RUN_STATUS_RUNNING", 0);
        assert!(is_gui_session_running(&app, "c1"));
        assert_eq!(
            sync_app_to_mirror(&app, &mirror_home, "c1").unwrap_err(),
            GUI_RUNNING_MESSAGE
        );
    }

    #[test]
    fn mirror_to_app_patches_back_and_enforces_monotonic_steps() {
        let temp = tempfile::tempdir().unwrap();
        let (app, config, mirror) = temp_app(&temp);
        let mirror_home = mirror.join("antigravity-cli");
        let mirror_db = mirror_home.join("conversations/c1.db");
        make_db(&mirror_db, 17, 3, 3);
        fs::create_dir_all(mirror_home.join("annotations")).unwrap();
        fs::write(mirror_home.join("annotations/c1.pbtxt"), "title: \"M\"\n").unwrap();
        fs::create_dir_all(mirror_home.join("brain/c1/.system_generated/logs")).unwrap();
        fs::write(
            mirror_home.join("brain/c1/.system_generated/logs/transcript.jsonl"),
            "{\"type\":\"SYSTEM_MESSAGE\"}\n",
        )
        .unwrap();
        let outcome = sync_mirror_to_app(
            &mirror_home,
            &app,
            &config,
            "c1",
            "/tmp/work",
            Some("Renamed"),
            false,
        )
        .unwrap();
        assert!(!outcome.existed_in_app);
        assert_eq!(outcome.steps, 3);
        assert_eq!(outcome.project_id.as_deref(), Some("proj-1"));
        let conn = Connection::open(app.join("conversations/c1.db")).unwrap();
        let source: i64 = conn
            .query_row("SELECT source FROM trajectory_meta", [], |row| row.get(0))
            .unwrap();
        assert_eq!(source, 1);
        let blob = app_store::read_trajectory_blob(&conn).unwrap().unwrap();
        assert_eq!(read_surface(&blob), Some(1));
        assert_eq!(read_project_id(&blob).as_deref(), Some("proj-1"));
        assert!(app
            .join("brain/c1/.system_generated/logs/transcript.jsonl")
            .is_file());
        let annotation = app_store::parse_annotation_pbtxt(&app.join("annotations/c1.pbtxt"));
        assert_eq!(annotation.title.as_deref(), Some("Renamed"));
        assert!(!annotation.archived);

        // App is now ahead: refuse to overwrite it with the older mirror.
        let conn = Connection::open(app.join("conversations/c1.db")).unwrap();
        conn.execute(
            "INSERT INTO steps (idx, step_type, status, step_format) VALUES (9, 1, 3, 0)",
            [],
        )
        .unwrap();
        assert_eq!(
            sync_mirror_to_app(&mirror_home, &app, &config, "c1", "/tmp/work", None, false,)
                .unwrap_err(),
            "refusing to overwrite newer Antigravity desktop conversation"
        );
    }

    #[test]
    fn backup_retry_cap_returns_busy_timeout_instead_of_spinning() {
        let temp = tempfile::tempdir().unwrap();
        let src_path = temp.path().join("src.db");
        make_db(&src_path, 1, 1, 3);
        let dst_path = temp.path().join("dst.db");
        drop(Connection::open(&dst_path).unwrap());

        let lock = Connection::open(&dst_path).unwrap();
        lock.execute_batch("BEGIN EXCLUSIVE;").unwrap();
        let src = Connection::open(&src_path).unwrap();
        let mut dst = Connection::open(&dst_path).unwrap();
        let error = run_backup_with_limit(&src, &mut dst, "test", 3).unwrap_err();
        assert_eq!(error, "backup test: database busy timeout");
    }
}
