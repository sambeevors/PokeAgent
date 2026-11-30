//! Which Claude Code sessions still have a live process behind them.

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::Mutex;

use serde_json::Value;

use crate::state::SessionLivenessOracle;

/// Reads `sessionId` out of a `<pid>.json` file. Tolerates noise and missing fields.
fn read_session_id_from(file_path: &Path) -> Option<String> {
    // Unreadable / not JSON / partially-written — just ignore this file.
    let data: Value = serde_json::from_str(&fs::read_to_string(file_path).ok()?).ok()?;
    data.get("sessionId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

/// Dependency-injectable liveness check; the real one signals the pid with 0.
pub type PidLivenessCheck = Box<dyn Fn(u32) -> bool + Send + Sync>;

#[cfg(unix)]
fn default_pid_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 delivers nothing; it only asks whether the pid can be signalled.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Without a pid probe nothing is ever live, and the state manager falls back
/// to its JSONL-only lifecycle.
#[cfg(not(unix))]
fn default_pid_alive(_pid: u32) -> bool {
    false
}

#[derive(Default)]
struct Live {
    session_ids: HashSet<String>,
    scanned: bool,
}

/// Snapshots `<configDir>/sessions/<pid>.json` and keeps the set of Claude Code
/// session ids whose pid is still running. Used to filter out phantom agents
/// whose JSONLs were touched by Claude Code resume/hook machinery but whose
/// real process has long since exited.
///
/// Claude-only by design — the pidfile oracle is a Claude-specific signal.
/// Codex liveness is inferred purely from rollout-file activity.
pub struct SessionRegistry {
    config_dirs: Mutex<Vec<String>>,
    pid_alive: PidLivenessCheck,
    live: Mutex<Live>,
}

impl SessionRegistry {
    /// `config_dirs` are Claude Code config dirs, each scanned under `<dir>/sessions/*.json`.
    pub fn new(config_dirs: Vec<String>) -> Self {
        Self::with_pid_check(config_dirs, Box::new(default_pid_alive))
    }

    /// As `new`, with the pid probe replaced (for tests).
    pub fn with_pid_check(config_dirs: Vec<String>, pid_alive: PidLivenessCheck) -> Self {
        Self {
            config_dirs: Mutex::new(config_dirs),
            pid_alive,
            live: Mutex::new(Live::default()),
        }
    }

    /// Replace the watched set (e.g. after the watcher auto-discovers new dirs).
    pub fn set_config_dirs(&self, dirs: &[String]) {
        *self.config_dirs.lock().expect("registry lock") = dirs.to_vec();
    }

    /// Current live session ids (copy, for debugging/snapshots).
    pub fn snapshot(&self) -> Vec<String> {
        self.live
            .lock()
            .expect("registry lock")
            .session_ids
            .iter()
            .cloned()
            .collect()
    }

    pub fn scan(&self) {
        let config_dirs = self.config_dirs.lock().expect("registry lock").clone();
        let mut next = HashSet::new();
        for config_dir in &config_dirs {
            let sessions_dir = Path::new(config_dir).join("sessions");
            // sessions/ may not exist for this install.
            let Ok(entries) = fs::read_dir(&sessions_dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(pid) = name
                    .to_str()
                    .and_then(|n| n.strip_suffix(".json"))
                    .and_then(parse_pid)
                else {
                    continue;
                };
                if !(self.pid_alive)(pid) {
                    continue;
                }
                if let Some(session_id) = read_session_id_from(&entry.path()) {
                    next.insert(session_id);
                }
            }
        }
        let mut live = self.live.lock().expect("registry lock");
        live.session_ids = next;
        live.scanned = true;
    }
}

/// `<pid>.json` names a positive, all-digit pid.
fn parse_pid(stem: &str) -> Option<u32> {
    if stem.is_empty() || !stem.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    stem.parse::<u32>().ok().filter(|&pid| pid > 0)
}

impl SessionLivenessOracle for SessionRegistry {
    fn has_any_live(&self) -> bool {
        let live = self.live.lock().expect("registry lock");
        live.scanned && !live.session_ids.is_empty()
    }

    fn is_live(&self, session_id: &str) -> bool {
        self.live
            .lock()
            .expect("registry lock")
            .session_ids
            .contains(session_id)
    }
}
