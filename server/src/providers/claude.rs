//! Claude Code sessions: every `~/.claude*` directory with a `projects/` subdir.

use super::{ProviderHandlers, SessionEventsPayload, SessionStartPayload};
use crate::parsers::session_parser::parse_session_file;
use crate::parsers::subagent_label::resolve_subagent_label;
use crate::types::AgentSource;
use crate::watcher::{FileWatcher, WatchEvent, WatcherOptions, read_range};

#[derive(Debug, Clone, Default)]
pub struct ClaudeProviderOptions {
    /// Config dirs to watch. Empty → auto-discover `~/.claude*`.
    pub claude_dirs: Vec<String>,
    /// Ignore session files whose mtime is older than this when first seen.
    pub max_age_ms: Option<i64>,
}

pub struct ClaudeProvider {
    watcher: FileWatcher,
}

impl ClaudeProvider {
    pub const SOURCE: AgentSource = AgentSource::Claude;
    /// How often to rescan, in ms.
    pub const POLL_INTERVAL_MS: u64 = 2000;

    pub fn new(opts: ClaudeProviderOptions) -> Self {
        Self {
            watcher: FileWatcher::new(WatcherOptions {
                max_age_ms: opts.max_age_ms,
                claude_dirs: opts.claude_dirs,
            }),
        }
    }

    /// Discover the config dirs and replay the sessions already on disk.
    pub fn start(&mut self, handlers: &mut dyn ProviderHandlers) {
        let events = self.watcher.start();
        Self::dispatch(events, handlers);

        let dirs = self.watcher.config_dirs();
        if dirs.is_empty() {
            // Per-provider diagnostic only. If *both* providers end up empty,
            // the server prints a single aggregated warning.
            log::info!("[ClaudeProvider] no ~/.claude* dir — provider inactive");
        } else {
            log::info!(
                "[ClaudeProvider] watching {} config dir(s) every {}ms:",
                dirs.len(),
                Self::POLL_INTERVAL_MS
            );
            for dir in dirs {
                log::info!("  - {dir}");
            }
        }
    }

    /// Pick up new sessions and whatever the known ones have appended.
    pub fn scan(&mut self, handlers: &mut dyn ProviderHandlers) {
        let events = self.watcher.scan();
        Self::dispatch(events, handlers);
    }

    /// Directories currently being monitored (for the WS snapshot).
    pub fn config_dirs(&self) -> &[String] {
        self.watcher.config_dirs()
    }

    fn dispatch(events: Vec<WatchEvent>, handlers: &mut dyn ProviderHandlers) {
        for event in events {
            match event {
                WatchEvent::NewSession {
                    session_id,
                    file_path,
                    config_dir,
                    size,
                } => {
                    let Ok(contents) = read_range(&file_path, 0, size) else {
                        continue;
                    };
                    let name_override = if session_id.starts_with("agent-") {
                        resolve_subagent_label(&file_path)
                    } else {
                        None
                    };
                    handlers.on_session_start(SessionStartPayload {
                        source: Self::SOURCE,
                        session_id,
                        config_dir,
                        events: parse_session_file(&contents),
                        name_override,
                    });
                }
                WatchEvent::SessionUpdate {
                    session_id,
                    new_content,
                    config_dir,
                    ..
                } => {
                    let events = parse_session_file(&new_content);
                    if events.is_empty() {
                        continue;
                    }
                    handlers.on_session_events(SessionEventsPayload {
                        source: Self::SOURCE,
                        session_id,
                        config_dir,
                        events,
                    });
                }
            }
        }
    }
}
