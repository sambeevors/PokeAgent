//! Codex sessions: rollout files under `~/.codex/sessions/`.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use super::{ProviderHandlers, SessionEventsPayload, SessionStartPayload};
use crate::parsers::codex_parser::{parse_codex_file, parse_codex_session_meta};
use crate::time::{now_ms, system_time_ms};
use crate::types::AgentSource;

#[derive(Debug, Clone, Default)]
pub struct CodexProviderOptions {
    /// Defaults to `~/.codex`.
    pub codex_root: Option<PathBuf>,
    /// Ignore rollout files whose mtime is older than this when first seen. Default 3h.
    pub max_age_ms: Option<i64>,
}

/// A rollout file we have seen. `session` is `None` for one that was already
/// stale on first sight: its size is remembered so it still reacts if the
/// thread resumes, but it has emitted no start event.
struct TrackedFile {
    session: Option<TrackedSession>,
    size: u64,
}

struct TrackedSession {
    id: String,
    cwd: String,
}

pub struct CodexProvider {
    codex_root: PathBuf,
    max_age_ms: i64,
    tracked: HashMap<PathBuf, TrackedFile>,
    /// Set when `start` confirmed the codex root directory exists. Drives
    /// `config_dirs` — we must not advertise a non-existent install, otherwise
    /// the client suppresses its missing-install banner.
    root_exists: bool,
}

impl CodexProvider {
    pub const SOURCE: AgentSource = AgentSource::Codex;
    /// How often to rescan the sessions tree, in ms.
    pub const SCAN_INTERVAL_MS: u64 = 3000;

    pub fn new(opts: CodexProviderOptions) -> Self {
        Self {
            codex_root: opts
                .codex_root
                .unwrap_or_else(|| std::env::home_dir().unwrap_or_default().join(".codex")),
            max_age_ms: opts.max_age_ms.unwrap_or(3 * 60 * 60_000),
            tracked: HashMap::new(),
            root_exists: false,
        }
    }

    fn root(&self) -> String {
        self.codex_root.to_string_lossy().into_owned()
    }

    /// Check the install exists and replay the sessions already on disk.
    pub fn start(&mut self, handlers: &mut dyn ProviderHandlers) {
        if !fs::metadata(&self.codex_root).is_ok_and(|m| m.is_dir()) {
            log::info!(
                "[CodexProvider] {} not found — provider inactive",
                self.root()
            );
            return;
        }
        self.root_exists = true;
        self.scan(handlers);
        log::info!(
            "[CodexProvider] watching {} every {}ms",
            self.root(),
            Self::SCAN_INTERVAL_MS
        );
    }

    /// Directories currently being monitored (for the WS snapshot).
    pub fn config_dirs(&self) -> Vec<String> {
        if self.root_exists {
            vec![self.root()]
        } else {
            Vec::new()
        }
    }

    /// Pick up new rollouts and whatever the known ones have appended.
    /// A no-op until `start` has found the install.
    pub fn scan(&mut self, handlers: &mut dyn ProviderHandlers) {
        if !self.root_exists {
            return;
        }
        let mut files = Vec::new();
        list_rollout_files(&self.codex_root.join("sessions"), 0, &mut files);
        for file_path in files {
            self.process_file(&file_path, handlers);
        }
    }

    fn process_file(&mut self, file_path: &Path, handlers: &mut dyn ProviderHandlers) {
        let Ok(meta) = fs::metadata(file_path) else {
            return;
        };
        let size = meta.len();

        // A stale-on-first-sight sentinel that just grew: the thread resumed
        // after our grace window. Discard the sentinel and treat the file as a
        // fresh discovery.
        if self
            .tracked
            .get(file_path)
            .is_some_and(|t| t.session.is_none() && size > t.size)
        {
            self.tracked.remove(file_path);
        }

        let Some(tracked) = self.tracked.get_mut(file_path) else {
            // First time we see this file. Skip if too old.
            let age = now_ms() - meta.modified().map(system_time_ms).unwrap_or(0);
            if age > self.max_age_ms {
                // Remember the size so we still react if it resumes later, but
                // don't emit a start event.
                self.tracked.insert(
                    file_path.to_path_buf(),
                    TrackedFile {
                        session: None,
                        size,
                    },
                );
                return;
            }

            let Ok(bytes) = read_bytes(file_path, 0, size) else {
                return;
            };
            let contents = String::from_utf8_lossy(&bytes);
            // A malformed rollout (no session_meta as first line) is skipped
            // for now and rechecked on the next poll.
            let Some(header) = parse_codex_session_meta(contents.split('\n').next().unwrap_or(""))
            else {
                return;
            };
            let events = parse_codex_file(&contents, &header.id, &header.cwd);
            self.tracked.insert(
                file_path.to_path_buf(),
                TrackedFile {
                    session: Some(TrackedSession {
                        id: header.id.clone(),
                        cwd: header.cwd,
                    }),
                    size,
                },
            );
            handlers.on_session_start(SessionStartPayload {
                source: Self::SOURCE,
                session_id: header.id,
                config_dir: self.root(),
                events,
                name_override: None,
            });
            return;
        };

        // Follow-up scan.
        if size <= tracked.size {
            return;
        }
        let Some(session) = &tracked.session else {
            return;
        };
        let Ok(new_bytes) = read_bytes(file_path, tracked.size, size - tracked.size) else {
            return;
        };

        // Guard against partial JSONL writes: if polling catches Codex
        // mid-write, the tail will not end with '\n'. Process only up to the
        // last newline; hold back the trailing partial bytes until the next
        // scan completes the line.
        let Some(last_newline) = new_bytes.iter().rposition(|&b| b == b'\n') else {
            // No complete line yet — wait for the next scan, don't advance.
            return;
        };
        let complete = &new_bytes[..=last_newline];
        let events = parse_codex_file(
            &String::from_utf8_lossy(complete),
            &session.id,
            &session.cwd,
        );
        let session_id = session.id.clone();
        // Advance by the bytes actually processed, so the offset lines up
        // exactly with the file position.
        tracked.size += complete.len() as u64;

        if events.is_empty() {
            return;
        }
        handlers.on_session_events(SessionEventsPayload {
            source: Self::SOURCE,
            session_id,
            config_dir: self.root(),
            events,
        });
    }
}

fn read_bytes(path: &Path, offset: u64, len: u64) -> std::io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::with_capacity(len as usize);
    file.take(len).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn list_rollout_files(root: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 6 {
        return;
    }
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            list_rollout_files(&path, depth + 1, out);
        } else if entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.starts_with("rollout-") && n.ends_with(".jsonl"))
        {
            out.push(path);
        }
    }
}
