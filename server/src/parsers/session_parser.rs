//! Claude Code session JSONL → `ParsedEvent`.

use serde_json::{Map, Value};

use super::bash_activity::classify_bash_command;
use crate::time::parse_timestamp;
use crate::types::{AgentActivity, TokenUsage, ToolCall};

pub fn tool_name_to_activity(tool_name: &str) -> AgentActivity {
    match tool_name {
        "Read" | "Grep" | "Glob" => AgentActivity::Reading,
        "Edit" | "Write" | "NotebookEdit" => AgentActivity::Editing,
        "Bash" => AgentActivity::Bash,
        // Dispatching a subagent (Task/code review/etc.) → Gym.
        "Agent" => AgentActivity::Reviewing,
        _ => AgentActivity::Thinking,
    }
}

fn as_non_neg_int(v: Option<&Value>) -> u64 {
    match v.and_then(Value::as_f64) {
        Some(n) if n.is_finite() && n > 0.0 => n.floor() as u64,
        _ => 0,
    }
}

/// Parse Claude's `message.usage` block into the four *billable* token buckets.
/// Cache READ tokens (`cache_read_input_tokens`, billed at 0.1× input) and cache
/// WRITE tokens (`cache_creation_input_tokens`, billed at 1.25×–2× input) are kept
/// SEPARATE: writes are 12.5–20× more expensive than reads, so folding them into
/// a single "cached" bucket and pricing it at the read rate massively misprices a
/// session. Returns `None` when there's no usable usage data so we don't
/// manufacture zero rows.
pub fn parse_usage(usage: Option<&Value>) -> Option<TokenUsage> {
    let u = usage?.as_object()?;
    let parsed = TokenUsage {
        input: as_non_neg_int(u.get("input_tokens")),
        output: as_non_neg_int(u.get("output_tokens")),
        cache_read: as_non_neg_int(u.get("cache_read_input_tokens")),
        cache_write: as_non_neg_int(u.get("cache_creation_input_tokens")),
    };
    (parsed != TokenUsage::default()).then_some(parsed)
}

/// The file a tool call touches — or, for Bash, the command it runs.
pub fn extract_file_from_tool_use(tool_name: &str, input: &Value) -> Option<String> {
    let key = if tool_name == "Bash" {
        "command"
    } else {
        "file_path"
    };
    input.get(key).and_then(Value::as_str).map(str::to_string)
}

/// Discriminator: `Tool` from assistant tool_use, `Task` from prompt updates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EventKind {
    #[default]
    Tool,
    Task,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ParsedEvent {
    pub session_id: String,
    pub slug: Option<String>,
    /// Timestamp in ms.
    pub timestamp: i64,
    pub activity: AgentActivity,
    pub tool_calls: Vec<ToolCall>,
    pub file: Option<String>,
    pub command: Option<String>,
    pub cwd: Option<String>,
    pub last_message: Option<String>,
    pub kind: EventKind,
    /// Current user prompt — populated on `Task` events only.
    pub current_task: Option<String>,
    /// True when the assistant message has only text blocks (turn ended, awaiting user).
    pub is_turn_end: bool,
    /// True when this user-message line carried at least one tool_result with `is_error: true`.
    pub has_error: bool,
    /// True when this event was synthesized from a session-state dump (e.g.
    /// `last-prompt`) rather than a timestamped user/assistant message. The
    /// state manager must not use it to create agents or advance `last_event` —
    /// those dumps are re-appended by Claude Code to historical JSONLs on
    /// resume and would otherwise resurrect long-dead sessions.
    pub is_resume_hint: bool,
    /// Model id from `message.model` on Claude assistant lines (e.g.
    /// `claude-opus-4-6`). Populated only on assistant events; the state
    /// manager carries forward the last seen value so a mid-session model
    /// change is reflected.
    pub model: Option<String>,
    /// Token usage from a Claude assistant line's `message.usage`. Per-message
    /// and additive across the session (each turn's `input` re-bills the
    /// context — that is the real cost basis, so the state manager sums these).
    /// `None` for lines without usage and for Codex (which doesn't report tokens).
    pub usage: Option<TokenUsage>,
    /// The assistant `message.id`. Claude splits one logical assistant message
    /// across several JSONL lines (one per content block) that all repeat the
    /// same `usage`, so the state manager dedupes token accounting by this id
    /// to avoid counting a message's tokens 2-3×.
    pub usage_message_id: Option<String>,
}

fn is_slash_command_artefact(content: &str) -> bool {
    content.starts_with("<command-") || content.starts_with("<local-command-")
}

fn str_field(obj: &Map<String, Value>, key: &str) -> Option<String> {
    obj.get(key).and_then(Value::as_str).map(str::to_string)
}

pub fn parse_jsonl_line(raw: &str) -> Option<ParsedEvent> {
    let parsed: Value = serde_json::from_str(raw).ok()?;
    let line = parsed.as_object()?;
    let line_type = line.get("type").and_then(Value::as_str);
    let session_id = str_field(line, "sessionId").unwrap_or_default();

    if line_type == Some("last-prompt") {
        let last_prompt = line
            .get("lastPrompt")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())?;
        // Sentinel timestamp 0 + is_resume_hint: Claude Code re-appends this
        // line to historical JSONL files on resume, so trusting the clock here
        // would make long-dead sessions look freshly active. The real user
        // prompt arrives via a properly-timestamped `type: "user"` line.
        return Some(ParsedEvent {
            session_id,
            timestamp: 0,
            activity: AgentActivity::Idle,
            kind: EventKind::Task,
            current_task: Some(last_prompt.to_string()),
            is_resume_hint: true,
            ..ParsedEvent::default()
        });
    }

    let message = line.get("message").and_then(Value::as_object);
    let role = message.and_then(|m| m.get("role")).and_then(Value::as_str);
    let content = message.and_then(|m| m.get("content"));
    let slug = str_field(line, "slug");
    let cwd = str_field(line, "cwd");
    // A line with no readable timestamp is dropped: it would poison the
    // `last_event` arithmetic and freeze the trainer in 'active' forever.
    let timestamp = || parse_timestamp(line.get("timestamp"));

    if line_type == Some("user") && role == Some("user") {
        // User-typed prompts (string content). Surfacing these lets the trainer
        // react the moment the user hits Enter, instead of waiting for the first
        // assistant response (which on Opus with reasoning can be 30–90s later).
        if let Some(Value::String(content)) = content {
            let is_meta = line.get("isMeta").and_then(Value::as_bool) == Some(true);
            if is_meta || content.is_empty() || is_slash_command_artefact(content) {
                return None;
            }
            return Some(ParsedEvent {
                session_id,
                slug,
                timestamp: timestamp()?,
                activity: AgentActivity::Thinking,
                cwd,
                kind: EventKind::Task,
                current_task: Some(content.clone()),
                ..ParsedEvent::default()
            });
        }

        // User-role messages may carry tool_result blocks that signal tool errors.
        if let Some(Value::Array(blocks)) = content {
            let has_error = blocks.iter().any(|b| {
                b.get("type").and_then(Value::as_str) == Some("tool_result")
                    && b.get("is_error").and_then(Value::as_bool) == Some(true)
            });
            if !has_error {
                return None;
            }
            return Some(ParsedEvent {
                session_id,
                slug,
                timestamp: timestamp()?,
                activity: AgentActivity::Debugging,
                cwd,
                kind: EventKind::Tool,
                has_error: true,
                ..ParsedEvent::default()
            });
        }
    }

    if line_type != Some("assistant") || role != Some("assistant") {
        return None;
    }
    let message = message?;
    let content = content?.as_array()?;
    let timestamp = timestamp()?;

    // Last text content of the assistant message.
    let last_message = content
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .next_back()
        .map(str::to_string);

    let mut tool_calls: Vec<ToolCall> = Vec::new();
    let mut activity = AgentActivity::Thinking;
    let mut file: Option<String> = None;
    let mut command: Option<String> = None;

    for block in content {
        if block.get("type").and_then(Value::as_str) != Some("tool_use") {
            continue;
        }
        let name = block
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let input = match block.get("input") {
            Some(input @ Value::Object(_)) => input.clone(),
            _ => Value::Object(Map::new()),
        };

        // A Bash call is classified by what it actually runs: a `git commit` is
        // flower-bed work and a `grep`/`cat` is Trade House work, even though
        // both arrive as the same tool.
        let bash_command = if name == "Bash" {
            input.get("command").and_then(Value::as_str)
        } else {
            None
        };
        if let Some(bash_command) = bash_command {
            let bash_activity = classify_bash_command(bash_command);
            // 'git' is specific enough to override an earlier tool in the same
            // message; 'reading'/'bash' follow the first-wins rule below.
            if bash_activity == AgentActivity::Git {
                activity = AgentActivity::Git;
            } else if activity == AgentActivity::Thinking {
                activity = bash_activity;
            }
        } else if activity == AgentActivity::Thinking {
            // Only override if we haven't already set a more specific activity.
            activity = tool_name_to_activity(name);
        }

        if let Some(extracted) = extract_file_from_tool_use(name, &input) {
            if name == "Bash" {
                command = Some(extracted);
            } else {
                file = Some(extracted);
            }
        }

        tool_calls.push(ToolCall {
            id: block
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            name: name.to_string(),
            timestamp,
            input,
        });
    }

    // Turn end: assistant message has text output but no tool_use → awaiting user input.
    let is_turn_end = tool_calls.is_empty() && last_message.is_some();

    Some(ParsedEvent {
        session_id,
        slug,
        timestamp,
        activity,
        tool_calls,
        file,
        command,
        cwd,
        last_message,
        kind: EventKind::Tool,
        is_turn_end,
        model: str_field(message, "model").filter(|m| !m.is_empty()),
        usage: parse_usage(message.get("usage")),
        usage_message_id: str_field(message, "id"),
        ..ParsedEvent::default()
    })
}

/// Parse an entire JSONL file's contents and return all events in order.
pub fn parse_session_file(contents: &str) -> Vec<ParsedEvent> {
    contents
        .split('\n')
        .filter(|line| !line.trim().is_empty())
        .filter_map(parse_jsonl_line)
        .collect()
}
