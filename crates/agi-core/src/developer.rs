//! The implicit developer mode: an experimental relay, switched on by a file.
//!
//! A build sometimes has to be pointed at the lab relay without a setting, a
//! command-line flag or a visible button: an operator drops one line into
//! `<data_dir>/developer-relay` and the next launch dials it. There is no UI for
//! this on purpose — it is not a product feature, it is a switch for the people
//! building the product, and a setting would make it look supported.
//!
//! `MIZAR_DEV_RELAY` wins over the file so a test or CI run can turn the mode on
//! without writing anything. A malformed override answers `None` instead of
//! falling back to the file: the value someone typed by hand is the one they
//! meant, and silently dialling a different relay would hide the typo.

use std::path::Path;

/// The marker file's name inside the data directory.
pub const DEVELOPER_RELAY_FILE: &str = "developer-relay";

/// The environment variable that overrides the marker file.
pub const DEVELOPER_RELAY_ENV: &str = "MIZAR_DEV_RELAY";

/// The experimental relay the visible Developer Mode switch turns on.
pub const DEVELOPER_RELAY_URL: &str = "https://dshmizar-1.shirazu-nagisa.com/lab";

/// The relay base the implicit developer mode points at, if it is on.
///
/// Apart from reading the marker file this is pure — the caller supplies both
/// the data directory and the environment value — so a test can describe either
/// case without touching the real profile.
pub fn developer_relay(data_dir: &Path, env_value: Option<&str>) -> Option<String> {
    let value = match env_value {
        Some(value) if !value.trim().is_empty() => value.to_string(),
        _ => std::fs::read_to_string(data_dir.join(DEVELOPER_RELAY_FILE)).ok()?,
    };
    clean_relay_url(&value)
}

/// Write or remove the marker file.
///
/// The visible switch and the implicit file share this one marker, so a person
/// who flips the switch in Settings and a person who drops the file by hand see
/// the same state. The environment override is deliberately outside this write:
/// it is a test escape hatch, not something the UI can erase.
pub fn write_marker(data_dir: &Path, enabled: bool) -> std::io::Result<()> {
    let path = data_dir.join(DEVELOPER_RELAY_FILE);
    if enabled {
        std::fs::create_dir_all(data_dir)?;
        std::fs::write(path, format!("{DEVELOPER_RELAY_URL}\n"))
    } else {
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

/// Trim a candidate relay base and reject anything that is not an HTTP(S) URL.
///
/// The value ends up in a WebSocket dial, so a scheme this build cannot speak,
/// or a second line smuggled in by a hand-edited file, is dropped rather than
/// passed on. A scheme is case-insensitive; the base keeps its written case.
fn clean_relay_url(value: &str) -> Option<String> {
    let trimmed = value.trim().trim_end_matches('/');
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("http://")
        .or_else(|| lower.strip_prefix("https://"))?;
    (!rest.is_empty()).then(|| trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn marker(dir: &Path, contents: &str) {
        std::fs::write(dir.join(DEVELOPER_RELAY_FILE), contents).expect("marker");
    }

    #[test]
    fn the_visible_switch_writes_and_removes_the_same_marker() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_marker(dir.path(), true).expect("write");
        assert_eq!(
            developer_relay(dir.path(), None),
            Some(DEVELOPER_RELAY_URL.to_string())
        );
        write_marker(dir.path(), false).expect("remove");
        assert_eq!(developer_relay(dir.path(), None), None);
        write_marker(dir.path(), false).expect("removing twice is fine");
    }

    #[test]
    fn no_marker_and_no_environment_is_off() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(developer_relay(dir.path(), None), None);
    }

    #[test]
    fn the_marker_file_is_trimmed_of_whitespace_and_trailing_slashes() {
        let dir = tempfile::tempdir().expect("tempdir");
        marker(
            dir.path(),
            "  https://dshmizar-1.shirazu-nagisa.com/lab/  \n",
        );
        assert_eq!(
            developer_relay(dir.path(), None),
            Some("https://dshmizar-1.shirazu-nagisa.com/lab".to_string())
        );
    }

    #[test]
    fn the_environment_wins_over_the_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        marker(dir.path(), "https://from-file.example.com/lab");
        assert_eq!(
            developer_relay(dir.path(), Some("http://127.0.0.1:9000/")),
            Some("http://127.0.0.1:9000".to_string())
        );
    }

    #[test]
    fn a_value_that_is_not_http_is_not_a_relay() {
        let dir = tempfile::tempdir().expect("tempdir");
        marker(dir.path(), "ftp://relay.example.com");
        assert_eq!(developer_relay(dir.path(), None), None);
        assert_eq!(
            developer_relay(dir.path(), Some("wss://relay.example.com")),
            None
        );
        // A scheme with nothing after it is not a base either.
        assert_eq!(developer_relay(dir.path(), Some("https://")), None);
    }

    #[test]
    fn an_empty_marker_is_off() {
        let dir = tempfile::tempdir().expect("tempdir");
        marker(dir.path(), "  \n\t\n");
        assert_eq!(developer_relay(dir.path(), None), None);
    }

    #[test]
    fn a_malformed_override_does_not_fall_back_to_the_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        marker(dir.path(), "https://from-file.example.com/lab");
        assert_eq!(developer_relay(dir.path(), Some("relay.example.com")), None);
    }

    #[test]
    fn an_empty_override_is_the_same_as_none() {
        let dir = tempfile::tempdir().expect("tempdir");
        marker(dir.path(), "https://from-file.example.com/lab");
        assert_eq!(
            developer_relay(dir.path(), Some("   ")),
            Some("https://from-file.example.com/lab".to_string())
        );
    }
}
