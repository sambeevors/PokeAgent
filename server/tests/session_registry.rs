//! The live-pid session registry (`session_registry`).

use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};

use pokeagent_server::session_registry::SessionRegistry;
use pokeagent_server::state::SessionLivenessOracle;
use serde_json::json;
use tempfile::TempDir;

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis()
}

/// A Claude config dir whose `sessions/` holds one `<pid>.json` per entry.
fn make_claude_dir(with_sessions: &[(u32, &str)]) -> TempDir {
    let root = tempfile::Builder::new()
        .prefix("pokeagent-test-")
        .tempdir()
        .unwrap();
    let sessions_dir = root.path().join("sessions");
    fs::create_dir_all(&sessions_dir).unwrap();
    for (pid, session_id) in with_sessions {
        let body = json!({
            "pid": pid,
            "sessionId": session_id,
            "cwd": "/tmp",
            "startedAt": now_ms() as u64,
            "kind": "interactive",
            "entrypoint": "cli",
        });
        fs::write(sessions_dir.join(format!("{pid}.json")), body.to_string()).unwrap();
    }
    root
}

fn dir_of(dir: &TempDir) -> String {
    dir.path().to_string_lossy().into_owned()
}

mod session_registry {
    use super::*;

    #[test]
    fn has_any_live_returns_false_before_first_scan() {
        let reg = SessionRegistry::with_pid_check(vec![], Box::new(|_| true));
        assert!(!reg.has_any_live());
        assert!(!reg.is_live("anything"));
    }

    #[test]
    fn collects_session_ids_from_live_pid_files() {
        let dir = make_claude_dir(&[(1001, "live-a"), (1002, "live-b")]);

        let reg = SessionRegistry::with_pid_check(vec![dir_of(&dir)], Box::new(|_| true));
        reg.scan();

        assert!(reg.has_any_live());
        assert!(reg.is_live("live-a"));
        assert!(reg.is_live("live-b"));
        assert!(!reg.is_live("missing"));
    }

    #[test]
    fn skips_pid_files_for_dead_processes() {
        let dir = make_claude_dir(&[(5000, "alive-sid"), (5001, "dead-sid")]);

        let reg = SessionRegistry::with_pid_check(vec![dir_of(&dir)], Box::new(|pid| pid == 5000));
        reg.scan();

        assert!(reg.is_live("alive-sid"));
        assert!(!reg.is_live("dead-sid"));
    }

    #[test]
    fn aggregates_across_multiple_config_dirs() {
        let a = make_claude_dir(&[(10, "sid-from-a")]);
        let b = make_claude_dir(&[(20, "sid-from-b")]);

        let reg = SessionRegistry::with_pid_check(vec![dir_of(&a), dir_of(&b)], Box::new(|_| true));
        reg.scan();

        assert!(reg.is_live("sid-from-a"));
        assert!(reg.is_live("sid-from-b"));
        let mut snapshot = reg.snapshot();
        snapshot.sort();
        assert_eq!(snapshot, ["sid-from-a", "sid-from-b"]);
    }

    #[test]
    fn forgets_sessions_whose_pid_file_disappears_between_scans() {
        let dir = make_claude_dir(&[(42, "vanishing")]);

        let reg = SessionRegistry::with_pid_check(vec![dir_of(&dir)], Box::new(|_| true));
        reg.scan();
        assert!(reg.is_live("vanishing"));

        fs::remove_file(dir.path().join("sessions").join("42.json")).unwrap();
        reg.scan();
        assert!(!reg.is_live("vanishing"));
    }

    #[test]
    fn ignores_non_numeric_filenames_in_sessions_dir() {
        let dir = make_claude_dir(&[(99, "real")]);
        fs::write(
            dir.path().join("sessions").join("README.md"),
            "not a pid file",
        )
        .unwrap();
        fs::write(
            dir.path().join("sessions").join("abc.json"),
            json!({ "sessionId": "spurious" }).to_string(),
        )
        .unwrap();

        let reg = SessionRegistry::with_pid_check(vec![dir_of(&dir)], Box::new(|_| true));
        reg.scan();

        assert!(reg.is_live("real"));
        assert!(!reg.is_live("spurious"));
    }

    #[test]
    fn tolerates_missing_sessions_subdir() {
        let reg = SessionRegistry::with_pid_check(
            vec![format!("/nonexistent/path-{}", now_ms())],
            Box::new(|_| true),
        );
        reg.scan();
        assert!(!reg.has_any_live());
    }

    #[test]
    fn set_config_dirs_refreshes_the_watched_roots() {
        let a = make_claude_dir(&[(1, "in-a")]);
        let b = make_claude_dir(&[(2, "in-b")]);

        let reg = SessionRegistry::with_pid_check(vec![dir_of(&a)], Box::new(|_| true));
        reg.scan();
        assert!(reg.is_live("in-a"));
        assert!(!reg.is_live("in-b"));

        reg.set_config_dirs(&[dir_of(&b)]);
        reg.scan();
        assert!(!reg.is_live("in-a"));
        assert!(reg.is_live("in-b"));
    }
}
