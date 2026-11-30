//! Polls every Claude Code config dir for session JSONL files and reports the
//! new ones and the bytes appended to the ones already known.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::{env, mem};

use crate::time::{now_ms, system_time_ms};

/// What a scan found.
#[derive(Debug, Clone, PartialEq)]
pub enum WatchEvent {
    /// A session file seen for the first time. `size` is how much of it had
    /// been written when it was found: read that much, and what comes after
    /// arrives as a `SessionUpdate`.
    NewSession {
        session_id: String,
        file_path: PathBuf,
        config_dir: String,
        size: u64,
    },
    /// A known session file grew; `new_content` is the appended part.
    SessionUpdate {
        session_id: String,
        file_path: PathBuf,
        new_content: String,
        config_dir: String,
    },
}

#[derive(Debug, Clone, Default)]
pub struct WatcherOptions {
    /// Skip JSONL files whose mtime is older than this (ms). Default: 30 minutes.
    pub max_age_ms: Option<i64>,
    /// Claude config directories to watch. If empty, `start` auto-discovers
    /// every `~/.claude*` dir with a `projects/` subdir.
    pub claude_dirs: Vec<String>,
}

pub struct FileWatcher {
    claude_dirs: Vec<String>,
    file_sizes: HashMap<PathBuf, u64>,
    max_age_ms: i64,
}

fn is_dir(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_dir())
}

/// Names in a directory, or `None` when it can't be listed.
fn list_dir(path: &Path) -> Option<Vec<String>> {
    let entries = fs::read_dir(path).ok()?;
    Some(
        entries
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect(),
    )
}

/// Read `len` bytes of a file starting at `offset`, as text.
pub(crate) fn read_range(path: &Path, offset: u64, len: u64) -> io::Result<String> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::with_capacity(len as usize);
    file.take(len).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The session id a transcript is named for: its file name without `.jsonl`.
fn session_id_of(file_name: &str) -> String {
    file_name.replacen(".jsonl", "", 1)
}

impl FileWatcher {
    pub fn new(opts: WatcherOptions) -> Self {
        Self {
            claude_dirs: opts.claude_dirs,
            file_sizes: HashMap::new(),
            max_age_ms: opts.max_age_ms.unwrap_or(30 * 60 * 1000),
        }
    }

    /// Find every `~/.claudeXXX` directory that contains a `projects/` subdir.
    pub fn auto_discover_dirs() -> Vec<String> {
        env::home_dir()
            .map(|home| Self::discover_dirs_in(&home))
            .unwrap_or_default()
    }

    /// As `auto_discover_dirs`, under a given home directory.
    pub fn discover_dirs_in(home: &Path) -> Vec<String> {
        let mut dirs: Vec<String> = list_dir(home)
            .unwrap_or_default()
            .into_iter()
            .filter(|entry| entry.starts_with(".claude"))
            .map(|entry| home.join(entry))
            .filter(|full| is_dir(full) && is_dir(&full.join("projects")))
            .map(|full| full.to_string_lossy().into_owned())
            .collect();
        dirs.sort();
        dirs
    }

    /// Resolve the directories to watch (auto-discovering if none were given)
    /// and run the first scan.
    pub fn start(&mut self) -> Vec<WatchEvent> {
        if self.claude_dirs.is_empty() {
            self.claude_dirs = Self::auto_discover_dirs();
        }
        self.scan()
    }

    /// Config dirs currently being watched. Populated once `start` has run.
    pub fn config_dirs(&self) -> &[String] {
        &self.claude_dirs
    }

    pub fn scan(&mut self) -> Vec<WatchEvent> {
        let mut events = Vec::new();
        let dirs = mem::take(&mut self.claude_dirs);
        for claude_dir in &dirs {
            self.scan_config_dir(claude_dir, &mut events);
        }
        self.claude_dirs = dirs;
        events
    }

    fn scan_config_dir(&mut self, claude_dir: &str, events: &mut Vec<WatchEvent>) {
        let projects_dir = Path::new(claude_dir).join("projects");
        // projects/ may not exist yet.
        let Some(project_dirs) = list_dir(&projects_dir) else {
            return;
        };

        for project_dir in project_dirs {
            let project_path = projects_dir.join(project_dir);
            if !is_dir(&project_path) {
                continue;
            }
            let Some(files) = list_dir(&project_path) else {
                continue;
            };

            for file in files {
                if file.ends_with(".jsonl") {
                    self.process_jsonl_file(
                        project_path.join(&file),
                        session_id_of(&file),
                        claude_dir,
                        events,
                    );
                    continue;
                }

                // Per-session subdirectories may contain subagent JSONLs at
                // <sessionId>/subagents/agent-*.jsonl
                let subagents_dir = project_path.join(&file).join("subagents");
                if !is_dir(&subagents_dir) {
                    continue;
                }
                let Some(sub_files) = list_dir(&subagents_dir) else {
                    continue;
                };

                for sub_file in sub_files {
                    if sub_file.ends_with(".jsonl") {
                        let path = subagents_dir.join(&sub_file);
                        self.process_jsonl_file(path, session_id_of(&sub_file), claude_dir, events);
                        continue;
                    }

                    // Ultra mode (Workflow tool) nests agent JSONLs one level deeper:
                    // <sessionId>/subagents/workflows/wf_<runId>/agent-*.jsonl
                    // (alongside agent-*.meta.json and an orchestration journal.jsonl)
                    if sub_file == "workflows" {
                        self.scan_workflows_dir(&subagents_dir.join(&sub_file), claude_dir, events);
                    }
                }
            }
        }
    }

    fn scan_workflows_dir(
        &mut self,
        workflows_dir: &Path,
        claude_dir: &str,
        events: &mut Vec<WatchEvent>,
    ) {
        let Some(run_dirs) = list_dir(workflows_dir) else {
            return;
        };

        for run_dir in run_dirs {
            let run_path = workflows_dir.join(run_dir);
            if !is_dir(&run_path) {
                continue;
            }
            let Some(run_files) = list_dir(&run_path) else {
                continue;
            };

            for run_file in run_files {
                // Only agent transcripts — skips journal.jsonl and agent-*.meta.json
                if !run_file.starts_with("agent-") || !run_file.ends_with(".jsonl") {
                    continue;
                }
                self.process_jsonl_file(
                    run_path.join(&run_file),
                    session_id_of(&run_file),
                    claude_dir,
                    events,
                );
            }
        }
    }

    fn process_jsonl_file(
        &mut self,
        file_path: PathBuf,
        session_id: String,
        claude_dir: &str,
        events: &mut Vec<WatchEvent>,
    ) {
        let Ok(meta) = fs::metadata(&file_path) else {
            return;
        };
        let current_size = meta.len();
        let config_dir = claude_dir.to_string();

        match self.file_sizes.get(&file_path).copied() {
            None => {
                // Remember the size either way: a stale file isn't re-checked
                // every poll, but still reacts if it grows later (the session
                // resumes).
                self.file_sizes.insert(file_path.clone(), current_size);
                let age_ms = now_ms() - meta.modified().map(system_time_ms).unwrap_or(0);
                // Skip stale session files (not modified recently).
                if age_ms <= self.max_age_ms {
                    events.push(WatchEvent::NewSession {
                        session_id,
                        file_path,
                        config_dir,
                        size: current_size,
                    });
                }
            }
            Some(previous_size) if current_size > previous_size => {
                // File grew — read only the new bytes.
                let Ok(new_content) =
                    read_range(&file_path, previous_size, current_size - previous_size)
                else {
                    return;
                };
                self.file_sizes.insert(file_path.clone(), current_size);
                events.push(WatchEvent::SessionUpdate {
                    session_id,
                    file_path,
                    new_content,
                    config_dir,
                });
            }
            Some(_) => {}
        }
    }
}
