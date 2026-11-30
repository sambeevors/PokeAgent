//! Every session's station time, kept on disk so the town's tallies outlive
//! the agents that earned them — the state manager forgets a session two hours
//! after it completes, and only re-reads the last three hours on a restart.
//!
//! Entries merge by taking the larger figure per activity, never by adding.
//! A replayed session rebuilds the same totals it had before (`station_time`
//! reads only event timestamps), so a restart lands on the figures already
//! here and changes nothing.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::{env, fs};

use serde_json::{Value, json};

use super::station_time::open_ms;
use crate::types::{ActivityMs, AgentActivity, AgentSource, AgentState, AgentStatus, LedgerEntry};

pub fn default_ledger_path() -> PathBuf {
    let dir = match env::var_os("POKEAGENT_DATA_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => env::home_dir().unwrap_or_default().join(".pokeagent"),
    };
    dir.join("ledger.json")
}

/// An agent's station time as of `now`: closed segments plus the open one so
/// far. A finished session's open segment is left out — nothing is happening
/// in it, and a session replayed hours later would otherwise be credited a
/// full cap of time the clock invented.
pub fn station_time(agent: &AgentState, now: i64) -> ActivityMs {
    let mut out = agent.activity_ms;
    if agent.status != AgentStatus::Completed && agent.status != AgentStatus::Error {
        let open = open_ms(agent.segment, now);
        if open > 0 {
            out.add(agent.segment.activity, open);
        }
    }
    out
}

/// Larger figure per activity. Returns `None` when `next` adds nothing to `prev`.
pub fn merge_max(prev: &ActivityMs, next: &ActivityMs) -> Option<ActivityMs> {
    let mut changed = false;
    let mut out = *prev;
    for (activity, ms) in next.iter() {
        if ms > out.get(activity) {
            out.set(activity, ms);
            changed = true;
        }
    }
    changed.then_some(out)
}

/// Read entries back defensively: a bad file starts an empty ledger, a bad entry is dropped.
pub fn parse_ledger(raw: &str) -> Vec<LedgerEntry> {
    let Ok(data) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let Some(list) = data.get("entries").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in list {
        let Some(id) = entry.get("id").and_then(Value::as_str) else {
            continue;
        };
        let Some(source) = entry
            .get("source")
            .and_then(Value::as_str)
            .and_then(AgentSource::parse)
        else {
            continue;
        };
        let mut activity_ms = ActivityMs::new();
        for activity in AgentActivity::ALL {
            let ms = entry
                .get("activityMs")
                .and_then(|raw| raw.get(activity.as_str()))
                .and_then(Value::as_f64)
                .filter(|ms| ms.is_finite() && *ms > 0.0);
            if let Some(ms) = ms {
                activity_ms.set(activity, ms as i64);
            }
        }
        let last_seen = entry
            .get("lastSeen")
            .and_then(Value::as_f64)
            .map_or(0, |ms| ms as i64);
        out.push(LedgerEntry {
            id: id.to_string(),
            source,
            activity_ms,
            last_seen,
        });
    }
    out
}

pub struct Ledger {
    path: PathBuf,
    /// In the order sessions were first recorded.
    entries: Vec<LedgerEntry>,
    index: HashMap<String, usize>,
    dirty: bool,
}

impl Ledger {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            entries: Vec::new(),
            index: HashMap::new(),
            dirty: false,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Load the file if there is one. Missing or corrupt → empty.
    pub fn load(&mut self) {
        let Ok(raw) = fs::read_to_string(&self.path) else {
            return;
        };
        for entry in parse_ledger(&raw) {
            self.put(entry);
        }
    }

    fn put(&mut self, entry: LedgerEntry) {
        match self.index.get(&entry.id) {
            Some(&i) => self.entries[i] = entry,
            None => {
                self.index.insert(entry.id.clone(), self.entries.len());
                self.entries.push(entry);
            }
        }
    }

    /// Fold each agent's station time into its entry. Returns the entries that
    /// grew, for the caller to broadcast.
    pub fn record<'a>(
        &mut self,
        agents: impl IntoIterator<Item = &'a AgentState>,
        now: i64,
    ) -> Vec<LedgerEntry> {
        let mut changed = Vec::new();
        for agent in agents {
            let prev = self.index.get(&agent.id).map(|&i| &self.entries[i]);
            let prev_ms = prev.map(|e| e.activity_ms).unwrap_or_default();
            let Some(merged) = merge_max(&prev_ms, &station_time(agent, now)) else {
                continue;
            };
            let entry = LedgerEntry {
                id: agent.id.clone(),
                source: agent.source,
                activity_ms: merged,
                last_seen: prev.map_or(0, |e| e.last_seen).max(agent.last_event),
            };
            self.put(entry.clone());
            changed.push(entry);
            self.dirty = true;
        }
        changed
    }

    pub fn all(&self) -> &[LedgerEntry] {
        &self.entries
    }

    /// Write if anything changed since the last save. Atomic: tmp file, then rename.
    pub fn save(&mut self) {
        if !self.dirty {
            return;
        }
        match self.write() {
            Ok(()) => self.dirty = false,
            Err(err) => log::warn!("[Ledger] save failed: {err}"),
        }
    }

    fn write(&self) -> std::io::Result<()> {
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir)?;
        }
        let mut tmp = self.path.clone().into_os_string();
        tmp.push(".tmp");
        fs::write(
            &tmp,
            json!({ "version": 1, "entries": self.entries }).to_string(),
        )?;
        fs::rename(&tmp, &self.path)
    }
}
