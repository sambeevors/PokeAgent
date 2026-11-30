//! Session providers: one per agent CLI, each turning that CLI's logs on disk
//! into the same stream of session events.

pub mod claude;
pub mod codex;

use crate::parsers::session_parser::ParsedEvent;
use crate::types::AgentSource;

/// A session seen for the first time, with everything in its log so far.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionStartPayload {
    pub source: AgentSource,
    pub session_id: String,
    pub config_dir: String,
    pub events: Vec<ParsedEvent>,
    /// Optional name override resolved by the provider (e.g. Claude subagent label).
    pub name_override: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionEventsPayload {
    pub source: AgentSource,
    pub session_id: String,
    pub config_dir: String,
    /// Incremental events since the last update.
    pub events: Vec<ParsedEvent>,
}

/// Where a provider sends what it finds.
pub trait ProviderHandlers {
    fn on_session_start(&mut self, payload: SessionStartPayload);
    fn on_session_events(&mut self, payload: SessionEventsPayload);
}
