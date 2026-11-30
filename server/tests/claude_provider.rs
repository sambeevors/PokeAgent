//! The Claude Code session provider (`providers::claude`).

use pokeagent_server::providers::claude::{ClaudeProvider, ClaudeProviderOptions};
use pokeagent_server::providers::{ProviderHandlers, SessionEventsPayload, SessionStartPayload};
use pokeagent_server::types::AgentSource;

struct Ignore;

impl ProviderHandlers for Ignore {
    fn on_session_start(&mut self, _payload: SessionStartPayload) {}
    fn on_session_events(&mut self, _payload: SessionEventsPayload) {}
}

#[test]
fn claude_provider_identifies_as_claude_source() {
    assert_eq!(ClaudeProvider::SOURCE, AgentSource::Claude);
}

#[test]
fn claude_provider_exposes_file_watcher_discovered_config_dirs() {
    let mut p = ClaudeProvider::new(ClaudeProviderOptions {
        claude_dirs: vec!["/tmp/fake-claude-dir-that-does-not-exist".to_string()],
        max_age_ms: None,
    });
    // Starting with a non-existent dir must not panic; config_dirs returns the injected list.
    p.start(&mut Ignore);
    assert_eq!(
        p.config_dirs(),
        ["/tmp/fake-claude-dir-that-does-not-exist".to_string()]
    );
}
