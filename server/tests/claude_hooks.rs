//! Installing and removing the `Stop` hook in a Claude Code settings.json (`hooks`).

use std::fs;

use pokeagent_server::hooks::{
    HOOK_PATH, Settings, add_our_hook, build_stop_group, hook_status, install_hook,
    remove_our_hook, settings_has_our_hook, uninstall_hook,
};
use serde_json::{Value, json};
use tempfile::TempDir;

fn url() -> String {
    format!("http://localhost:4444{HOOK_PATH}")
}

/// A settings object from a JSON literal.
fn settings(value: Value) -> Settings {
    value
        .as_object()
        .expect("settings literal is an object")
        .clone()
}

fn array_len(value: &Value) -> usize {
    value.as_array().expect("an array").len()
}

mod add_our_hook {
    use super::*;

    #[test]
    fn adds_a_stop_hook_to_an_empty_settings_object() {
        let (next, changed) = add_our_hook(&Settings::new(), &url());
        assert!(changed);
        assert!(settings_has_our_hook(&next));
    }

    #[test]
    fn is_idempotent_no_duplicate_on_second_add() {
        let (once, _) = add_our_hook(&Settings::new(), &url());
        let (twice, changed) = add_our_hook(&once, &url());
        assert!(!changed);
        assert_eq!(array_len(&twice["hooks"]["Stop"]), 1);
    }

    #[test]
    fn preserves_the_users_existing_hooks_no_clobber() {
        let user_settings = settings(json!({
            "model": "opus",
            "hooks": {
                "PreToolUse": [{ "matcher": "Bash", "hooks": [{ "type": "command", "command": "echo hi" }] }],
                "Stop": [{ "hooks": [{ "type": "command", "command": "my-own-script" }] }],
            },
        }));
        let (next, changed) = add_our_hook(&user_settings, &url());
        assert!(changed);
        assert_eq!(array_len(&next["hooks"]["PreToolUse"]), 1); // untouched
        assert_eq!(array_len(&next["hooks"]["Stop"]), 2); // user's + ours
        assert_eq!(next["model"], "opus"); // unrelated keys preserved
    }
}

mod remove_our_hook {
    use super::*;

    #[test]
    fn removes_only_our_hook_keeping_the_users() {
        let base = settings(json!({
            "hooks": { "Stop": [{ "hooks": [{ "type": "command", "command": "my-own-script" }] }] },
        }));
        let (with_ours, _) = add_our_hook(&base, &url());
        let (next, changed) = remove_our_hook(&with_ours);
        assert!(changed);
        assert_eq!(array_len(&next["hooks"]["Stop"]), 1);
        assert!(!settings_has_our_hook(&next));
    }

    #[test]
    fn drops_the_empty_stop_array_and_hooks_object_when_nothing_else_remains() {
        let (with_ours, _) = add_our_hook(&Settings::new(), &url());
        let (next, changed) = remove_our_hook(&with_ours);
        assert!(changed);
        assert!(!next.contains_key("hooks"));
    }

    #[test]
    fn no_op_when_our_hook_is_absent() {
        let (_next, changed) = remove_our_hook(&settings(json!({
            "hooks": { "Stop": [{ "hooks": [{ "type": "command", "command": "x" }] }] },
        })));
        assert!(!changed);
    }

    #[test]
    fn no_op_on_settings_with_no_hooks_at_all() {
        let (_, changed) = remove_our_hook(&settings(json!({ "model": "sonnet" })));
        assert!(!changed);
    }
}

mod detection_across_transports {
    use super::*;

    #[test]
    fn recognizes_our_hook_whether_registered_as_http_url_or_curl_command() {
        let http_settings = settings(json!({ "hooks": { "Stop": [build_stop_group(&url())] } }));
        let cmd_settings = settings(json!({
            "hooks": {
                "Stop": [{
                    "hooks": [{
                        "type": "command",
                        "command": format!("curl -X POST http://localhost:4444{HOOK_PATH}"),
                    }],
                }],
            },
        }));
        assert!(settings_has_our_hook(&http_settings));
        assert!(settings_has_our_hook(&cmd_settings));
    }
}

mod install_uninstall_round_trip_on_disk {
    use super::*;

    /// A temp config dir, its path as the installer takes it, and its settings.json.
    fn temp_dir() -> (TempDir, Vec<String>, std::path::PathBuf) {
        let dir = tempfile::Builder::new()
            .prefix("aq-hooks-")
            .tempdir()
            .unwrap();
        let dirs = vec![dir.path().to_string_lossy().into_owned()];
        let path = dir.path().join("settings.json");
        (dir, dirs, path)
    }

    fn read_settings(path: &std::path::Path) -> Settings {
        settings(serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap())
    }

    #[test]
    fn creates_settings_json_when_none_exists_then_removes_cleanly() {
        let (_dir, dirs, path) = temp_dir();

        let ins = install_hook(&dirs, &url());
        assert!(ins[0].changed);
        assert_eq!(ins[0].error, None);
        assert!(hook_status(&dirs)[0].installed);

        let written = read_settings(&path);
        assert!(settings_has_our_hook(&written));

        // Idempotent second install.
        assert!(!install_hook(&dirs, &url())[0].changed);

        let uni = uninstall_hook(&dirs);
        assert!(uni[0].changed);
        assert!(!hook_status(&dirs)[0].installed);
    }

    #[test]
    fn preserves_unrelated_keys_and_existing_user_hooks_on_disk() {
        let (_dir, dirs, path) = temp_dir();
        fs::write(
            &path,
            json!({
                "model": "opus",
                "hooks": {
                    "PreToolUse": [{ "matcher": "Bash", "hooks": [{ "type": "command", "command": "echo hi" }] }],
                },
            })
            .to_string(),
        )
        .unwrap();

        install_hook(&dirs, &url());
        let after = read_settings(&path);
        assert_eq!(after["model"], "opus");
        assert_eq!(array_len(&after["hooks"]["PreToolUse"]), 1);
        assert!(settings_has_our_hook(&after));

        uninstall_hook(&dirs);
        let restored = read_settings(&path);
        assert_eq!(restored["model"], "opus");
        assert_eq!(array_len(&restored["hooks"]["PreToolUse"]), 1);
        assert!(!settings_has_our_hook(&restored));
    }

    #[test]
    fn aborts_reports_error_on_a_malformed_settings_json_without_clobbering_it() {
        let (_dir, dirs, path) = temp_dir();
        fs::write(&path, "{ this is not valid json").unwrap();

        let res = install_hook(&dirs, &url());
        assert!(!res[0].changed);
        assert!(res[0].error.is_some());
        // Original content is left untouched.
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "{ this is not valid json"
        );
    }
}
