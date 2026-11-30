//! The data model that flows from the server to the client. Field names and
//! shapes are the wire format — `client/src/types/agent.ts` reads them as they
//! are serialised here.

use serde::ser::SerializeMap;
use serde::{Serialize, Serializer};
use serde_json::Value;

/// Hero classes (3 unit types, assigned cyclically).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum HeroClass {
    Warrior,
    Archer,
    Pawn,
}

pub const HERO_CLASSES: [HeroClass; 3] = [HeroClass::Warrior, HeroClass::Archer, HeroClass::Pawn];

/// Hero colors (assigned cyclically, independent of class).
///
/// Kept in sync with `client/src/types/agent.ts` — the state manager assigns
/// round-robin across the full palette. Add new entries on BOTH sides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum HeroColor {
    Blue,
    Yellow,
    Red,
    Black,
    Purple,
    Teal,
    Orange,
    Green,
}

pub const HERO_COLORS: [HeroColor; 8] = [
    HeroColor::Blue,
    HeroColor::Yellow,
    HeroColor::Red,
    HeroColor::Black,
    HeroColor::Purple,
    HeroColor::Teal,
    HeroColor::Orange,
    HeroColor::Green,
];

/// Which external agent produced a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentSource {
    Claude,
    Codex,
}

impl AgentSource {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }
}

/// What an agent is doing, which is also where its trainer stands in town.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentActivity {
    /// Trade House: Read, Grep, Glob
    Reading,
    /// Bike Shop: Edit, Write
    Editing,
    /// Badge House: long text, thinking blocks
    Thinking,
    /// Nugget Bridge: Bash
    Bash,
    /// Pokémon Center: no activity
    #[default]
    Idle,
    /// Flower bed: git commit/push inside Bash
    Git,
    /// Poké Mart: fix after errors
    Debugging,
    /// Gym: Agent subagent, review
    Reviewing,
}

impl AgentActivity {
    pub const ALL: [AgentActivity; 8] = [
        Self::Reading,
        Self::Editing,
        Self::Thinking,
        Self::Bash,
        Self::Idle,
        Self::Git,
        Self::Debugging,
        Self::Reviewing,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reading => "reading",
            Self::Editing => "editing",
            Self::Thinking => "thinking",
            Self::Bash => "bash",
            Self::Idle => "idle",
            Self::Git => "git",
            Self::Debugging => "debugging",
            Self::Reviewing => "reviewing",
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// Milliseconds spent at each station (see `progress::station_time`).
///
/// On the wire this is an object holding only the stations with time on them,
/// so a station nobody has visited is absent rather than zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ActivityMs([i64; 8]);

impl ActivityMs {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_pairs(pairs: &[(AgentActivity, i64)]) -> Self {
        let mut out = Self::default();
        for &(activity, ms) in pairs {
            out.set(activity, ms);
        }
        out
    }

    pub fn get(&self, activity: AgentActivity) -> i64 {
        self.0[activity.index()]
    }

    pub fn set(&mut self, activity: AgentActivity, ms: i64) {
        self.0[activity.index()] = ms;
    }

    pub fn add(&mut self, activity: AgentActivity, ms: i64) {
        self.0[activity.index()] += ms;
    }

    pub fn is_empty(&self) -> bool {
        self.0.iter().all(|&ms| ms <= 0)
    }

    /// The stations with time on them, in declaration order.
    pub fn iter(&self) -> impl Iterator<Item = (AgentActivity, i64)> + '_ {
        AgentActivity::ALL
            .into_iter()
            .map(|a| (a, self.get(a)))
            .filter(|&(_, ms)| ms > 0)
    }
}

impl Serialize for ActivityMs {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        for (activity, ms) in self.iter() {
            map.serialize_entry(activity.as_str(), &ms)?;
        }
        map.end()
    }
}

/// What an agent has been doing since its last event, and since when.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Segment {
    pub activity: AgentActivity,
    pub since: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// Timestamp in ms.
    pub timestamp: i64,
    pub input: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentStatus {
    Active,
    Waiting,
    Idle,
    Completed,
    Error,
}

/// One tracked session.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentState {
    /// The session id.
    pub id: String,
    /// Slug from the JSONL (e.g. "bubbly-waddling-cat"), project folder, or subagent descriptor.
    pub name: String,
    pub hero_class: HeroClass,
    pub hero_color: HeroColor,
    pub status: AgentStatus,
    pub current_activity: AgentActivity,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_command: Option<String>,
    pub token_usage: TokenUsage,
    /// Estimated USD spend for this session at public list prices. Excludes its subagents.
    pub cost: f64,
    /// False once any usage was billed against a model the pricing table
    /// doesn't know, making `cost` a lower bound. The UI shows a "≥" marker
    /// rather than presenting a partial total as complete.
    pub cost_known: bool,
    /// Timestamp in ms.
    pub session_start: i64,
    pub tool_calls: Vec<ToolCall>,
    pub errors: Vec<String>,
    pub files_modified: Vec<String>,
    /// Timestamp in ms.
    pub last_event: i64,
    /// Last text output from the agent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_message: Option<String>,
    /// Timestamp in ms of the last tool_result with `is_error: true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error_at: Option<i64>,
    /// True when the agent is mid-turn (user prompt or tool_use without a turn end).
    pub busy: bool,
    /// Current user prompt — what the agent is working on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_task: Option<String>,
    /// Project working directory.
    pub cwd: String,
    /// Config dir of the provider that produced the session (e.g. `~/.claude`,
    /// `~/.claude-work`, `~/.codex`) — identifies which installation.
    pub config_dir: String,
    pub source: AgentSource,
    /// Model id as emitted by Claude Code in `message.model` of assistant
    /// lines. Absent for Codex sessions and for JSONL that predates the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// True for Claude Code subagents (their session id is filename-derived
    /// with an `agent-` prefix). Always false for Codex.
    pub is_subagent: bool,
    /// Station time from closed segments — the gaps between events, credited
    /// to what the agent was doing and capped. Rebuilt identically on replay.
    pub activity_ms: ActivityMs,
    /// The open segment, which the next event closes into `activity_ms`.
    pub segment: Segment,
}

/// One session's station time, as the ledger keeps it after the session itself
/// has been cleaned up — so the town's tallies outlive the agents that earned them.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LedgerEntry {
    pub id: String,
    pub source: AgentSource,
    pub activity_ms: ActivityMs,
    pub last_seen: i64,
}

/// Everything the server pushes over the WebSocket.
#[derive(Debug, Serialize)]
#[serde(tag = "type")]
pub enum WsEvent<'a> {
    #[serde(rename = "agent:update")]
    AgentUpdate { agent: &'a AgentState },
    #[serde(rename = "agent:new")]
    AgentNew { agent: &'a AgentState },
    #[serde(rename = "agent:complete")]
    AgentComplete { id: &'a str },
    #[serde(rename = "activity:log", rename_all = "camelCase")]
    ActivityLog {
        agent_id: &'a str,
        action: &'a str,
        detail: &'a str,
        timestamp: i64,
    },
    #[serde(rename = "snapshot", rename_all = "camelCase")]
    Snapshot {
        agents: &'a [&'a AgentState],
        config_dirs: &'a [String],
        ledger: &'a [LedgerEntry],
    },
    #[serde(rename = "ledger:update")]
    LedgerUpdate { entries: &'a [LedgerEntry] },
}
