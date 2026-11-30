//! Install/uninstall of PokéAgent's `Stop` hook in a Claude Code
//! `settings.json`. The pure merge functions (add/remove/detect) are split from
//! the filesystem IO so they can be unit-tested, and so the merge never clobbers
//! a user's existing hooks: we only ever append/remove our own group, identified
//! by our endpoint path appearing in a hook entry's `url` (or `command`).

use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use serde::Serialize;
use serde_json::{Map, Value, json};

/// Path fragment that marks a hook entry as ours, regardless of port/transport.
pub const HOOK_PATH: &str = "/api/hooks/claude";

/// A parsed `settings.json`.
pub type Settings = Map<String, Value>;

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HookDirResult {
    pub config_dir: String,
    pub settings_path: String,
    /// True if this dir's settings.json was modified.
    pub changed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HookDirStatus {
    pub config_dir: String,
    pub settings_path: String,
    pub installed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn hook_entry_is_ours(entry: &Value) -> bool {
    let field = |key: &str| entry.get(key).and_then(Value::as_str).unwrap_or("");
    entry.is_object() && (field("url").contains(HOOK_PATH) || field("command").contains(HOOK_PATH))
}

fn group_has_our_hook(group: &Value) -> bool {
    group.is_object()
        && group
            .get("hooks")
            .and_then(Value::as_array)
            .is_some_and(|hooks| hooks.iter().any(hook_entry_is_ours))
}

/// The `Stop` groups of a settings object, when it has any.
fn stop_groups(settings: &Settings) -> Option<&Vec<Value>> {
    settings.get("hooks")?.as_object()?.get("Stop")?.as_array()
}

/// Whether `settings` already contains our Stop hook.
pub fn settings_has_our_hook(settings: &Settings) -> bool {
    stop_groups(settings).is_some_and(|stop| stop.iter().any(group_has_our_hook))
}

/// The hook group we write — an `http` POST to our endpoint on every turn end.
pub fn build_stop_group(url: &str) -> Value {
    json!({ "matcher": "", "hooks": [{ "type": "http", "url": url }] })
}

/// Append our Stop hook group if absent. Pure; returns the (possibly new)
/// settings and whether they changed.
pub fn add_our_hook(settings: &Settings, url: &str) -> (Settings, bool) {
    if settings_has_our_hook(settings) {
        return (settings.clone(), false);
    }
    let mut next = settings.clone();
    let mut hooks = match next.get("hooks") {
        Some(Value::Object(hooks)) => hooks.clone(),
        _ => Map::new(),
    };
    let mut stop = match hooks.get("Stop") {
        Some(Value::Array(stop)) => stop.clone(),
        _ => Vec::new(),
    };
    stop.push(build_stop_group(url));
    hooks.insert("Stop".to_string(), Value::Array(stop));
    next.insert("hooks".to_string(), Value::Object(hooks));
    (next, true)
}

/// Remove our Stop hook group(s), tidying empty containers. Pure.
pub fn remove_our_hook(settings: &Settings) -> (Settings, bool) {
    let Some(stop) = stop_groups(settings) else {
        return (settings.clone(), false);
    };
    let filtered: Vec<Value> = stop
        .iter()
        .filter(|group| !group_has_our_hook(group))
        .cloned()
        .collect();
    if filtered.len() == stop.len() {
        return (settings.clone(), false);
    }

    let mut next = settings.clone();
    let mut hooks = settings
        .get("hooks")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if filtered.is_empty() {
        hooks.shift_remove("Stop");
    } else {
        hooks.insert("Stop".to_string(), Value::Array(filtered));
    }
    if hooks.is_empty() {
        next.shift_remove("hooks");
    } else {
        next.insert("hooks".to_string(), Value::Object(hooks));
    }
    (next, true)
}

// --- Filesystem IO -------------------------------------------------------

fn settings_path_for(config_dir: &str) -> String {
    Path::new(config_dir)
        .join("settings.json")
        .to_string_lossy()
        .into_owned()
}

/// Load and parse a settings.json. A missing file (or empty) yields `{}` (a
/// fresh file we may create); a present-but-malformed file is an error, so we
/// abort rather than overwrite and lose the user's data.
fn load_settings(settings_path: &str) -> Result<Settings, String> {
    let raw = match fs::read_to_string(settings_path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(e.to_string()),
    };
    if raw.trim().is_empty() {
        return Ok(Map::new());
    }
    match serde_json::from_str::<Value>(&raw) {
        Ok(Value::Object(settings)) => Ok(settings),
        Ok(_) => Err("settings.json is not a JSON object".to_string()),
        Err(e) => Err(e.to_string()),
    }
}

fn write_settings(settings_path: &str, settings: &Settings) -> Result<(), String> {
    let json = serde_json::to_string_pretty(settings).map_err(|e| e.to_string())?;
    fs::write(settings_path, format!("{json}\n")).map_err(|e| e.to_string())
}

/// Run `edit` over each dir's settings.json, writing back the ones it changed.
fn edit_each(
    config_dirs: &[String],
    edit: impl Fn(&Settings) -> (Settings, bool),
) -> Vec<HookDirResult> {
    config_dirs
        .iter()
        .map(|config_dir| {
            let settings_path = settings_path_for(config_dir);
            let outcome = load_settings(&settings_path).and_then(|settings| {
                let (next, changed) = edit(&settings);
                if changed {
                    write_settings(&settings_path, &next)?;
                }
                Ok(changed)
            });
            HookDirResult {
                config_dir: config_dir.clone(),
                settings_path,
                changed: outcome.as_ref().is_ok_and(|&changed| changed),
                error: outcome.err(),
            }
        })
        .collect()
}

pub fn install_hook(config_dirs: &[String], url: &str) -> Vec<HookDirResult> {
    edit_each(config_dirs, |settings| add_our_hook(settings, url))
}

pub fn uninstall_hook(config_dirs: &[String]) -> Vec<HookDirResult> {
    edit_each(config_dirs, remove_our_hook)
}

pub fn hook_status(config_dirs: &[String]) -> Vec<HookDirStatus> {
    config_dirs
        .iter()
        .map(|config_dir| {
            let settings_path = settings_path_for(config_dir);
            let loaded = load_settings(&settings_path);
            HookDirStatus {
                config_dir: config_dir.clone(),
                settings_path,
                installed: loaded.as_ref().is_ok_and(settings_has_our_hook),
                error: loaded.err(),
            }
        })
        .collect()
}
