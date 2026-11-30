//! Codex rollout JSONL → `ParsedEvent`.
//!
//! Every line of a `rollout-*.jsonl` file is `{ timestamp, type, payload }`;
//! the payload's shape depends on `type`. Only `event_msg` lines drive the
//! town. Payloads are read defensively, field by field — the schema moves
//! between Codex versions.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use super::bash_activity::{GIT_COMMAND_PATTERN, classify_bash_command};
use super::session_parser::{EventKind, ParsedEvent};
use crate::time::{parse_timestamp, parse_timestamp_str};
use crate::types::{AgentActivity, ToolCall};

static SHELL_BINARY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"/zsh$|/bash$|/sh$").expect("valid regex"));

fn str_of<'a>(payload: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

/// Parse one line of a Codex rollout JSONL file. `None` when the line is noise or malformed.
pub fn parse_codex_line(raw: &str, session_id: &str, session_cwd: &str) -> Option<ParsedEvent> {
    let line: Value = serde_json::from_str(raw).ok()?;

    // Everything else (`session_meta`, `token_count`, `turn_context`,
    // `response_item`, …) is noise we drop outright.
    if line.get("type").and_then(Value::as_str) != Some("event_msg") {
        return None;
    }
    let payload = line.get("payload")?.as_object()?;

    // A malformed or missing timestamp would poison last_event arithmetic and
    // freeze the trainer in 'active' forever — drop the event instead.
    let ts_ms = parse_timestamp(line.get("timestamp"))?;

    let base = ParsedEvent {
        session_id: session_id.to_string(),
        timestamp: ts_ms,
        cwd: Some(session_cwd.to_string()),
        ..ParsedEvent::default()
    };
    let call_id = |fallback: &str| {
        str_of(payload, "call_id").map_or_else(|| format!("{fallback}-{ts_ms}"), str::to_string)
    };

    match str_of(payload, "type")? {
        "user_message" => {
            let message = str_of(payload, "message").filter(|m| !m.is_empty())?;
            Some(ParsedEvent {
                activity: AgentActivity::Thinking,
                kind: EventKind::Task,
                current_task: Some(message.to_string()),
                ..base
            })
        }

        // `agent_message` and `reasoning` fire INTERLEAVED with tool events
        // during a Codex turn (reasoning happens between every tool call;
        // agent_message is the final answer chunk). Emitting them as events
        // with `activity: thinking` would override the tool activity mid-turn
        // and make the trainer ping-pong between the Badge House and the tool
        // buildings.
        //
        // Drop both:
        //  - The "Reply" line in the activity feed is already populated from
        //    `task_complete.last_agent_message`, so no information is lost.
        //  - While Codex is silently reasoning between tool calls, the trainer
        //    stays in the last tool building — same UX as Claude's
        //    assistant-with-thinking-blocks-between-tool-uses path.
        "agent_message" | "reasoning" => None,

        "exec_command_end" => {
            let command = match payload.get("command").and_then(Value::as_array) {
                Some(argv) if !argv.is_empty() => strip_shell_wrapper(argv),
                _ => String::new(),
            };
            let parsed_first = payload
                .get("parsed_cmd")
                .and_then(Value::as_array)
                .and_then(|entries| entries.first())
                .and_then(|entry| entry.get("type"))
                .and_then(Value::as_str);

            let activity = if GIT_COMMAND_PATTERN.is_match(&command) {
                AgentActivity::Git
            } else if matches!(parsed_first, Some("read" | "search" | "list_files")) {
                // Codex classifies the command for us; trust it when it's there.
                AgentActivity::Reading
            } else {
                // No `parsed_cmd` (older rollouts, or a shape Codex didn't
                // classify) — fall back to the same shell classifier the
                // Claude parser uses.
                classify_bash_command(&command)
            };

            Some(ParsedEvent {
                activity,
                tool_calls: vec![ToolCall {
                    id: call_id("codex-exec"),
                    name: "Bash".to_string(),
                    timestamp: ts_ms,
                    input: json!({ "command": command }),
                }],
                command: Some(command),
                cwd: Some(str_of(payload, "cwd").unwrap_or(session_cwd).to_string()),
                ..base
            })
        }

        "patch_apply_end" => {
            let paths = extract_patch_files(payload);
            let id = call_id("codex-patch");
            let mut tool_calls: Vec<ToolCall> = paths
                .iter()
                .enumerate()
                .map(|(i, path)| ToolCall {
                    id: format!("{id}-{i}"),
                    name: "Edit".to_string(),
                    timestamp: ts_ms,
                    input: json!({ "file_path": path }),
                })
                .collect();
            if tool_calls.is_empty() {
                // Fallback: emit a single generic edit event without path.
                tool_calls.push(ToolCall {
                    id,
                    name: "Edit".to_string(),
                    timestamp: ts_ms,
                    input: json!({}),
                });
            }
            Some(ParsedEvent {
                activity: AgentActivity::Editing,
                tool_calls,
                file: paths.into_iter().next(),
                ..base
            })
        }

        "web_search_end" => {
            let query = str_of(payload, "query");
            Some(ParsedEvent {
                activity: AgentActivity::Reading,
                tool_calls: vec![ToolCall {
                    id: call_id("codex-web"),
                    name: "Grep".to_string(),
                    timestamp: ts_ms,
                    input: json!({ "query": query.unwrap_or("") }),
                }],
                command: query.map(str::to_string),
                ..base
            })
        }

        "task_complete" => Some(ParsedEvent {
            activity: AgentActivity::Idle,
            last_message: str_of(payload, "last_agent_message").map(str::to_string),
            is_turn_end: true,
            ..base
        }),

        "turn_aborted" => Some(ParsedEvent {
            activity: AgentActivity::Idle,
            is_turn_end: true,
            ..base
        }),

        // `task_started`, `thread_name_updated` and anything unknown.
        _ => None,
    }
}

pub fn parse_codex_file(contents: &str, session_id: &str, session_cwd: &str) -> Vec<ParsedEvent> {
    contents
        .split('\n')
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| parse_codex_line(line, session_id, session_cwd))
        .collect()
}

/// Session meta from the first JSONL line of a rollout file.
#[derive(Debug, Clone, PartialEq)]
pub struct CodexSessionHeader {
    pub id: String,
    pub cwd: String,
    /// Timestamp in ms; `None` when the header carries no readable one.
    pub started_at: Option<i64>,
}

/// Extract session meta from the first JSONL line of a rollout file. `None` if absent/malformed.
pub fn parse_codex_session_meta(first_line: &str) -> Option<CodexSessionHeader> {
    let line: Value = serde_json::from_str(first_line).ok()?;
    if line.get("type").and_then(Value::as_str) != Some("session_meta") {
        return None;
    }
    let payload = line.get("payload")?.as_object()?;
    let started_at = match str_of(payload, "timestamp") {
        Some(ts) => parse_timestamp_str(ts),
        None => parse_timestamp(line.get("timestamp")),
    };
    Some(CodexSessionHeader {
        id: str_of(payload, "id")?.to_string(),
        cwd: str_of(payload, "cwd")?.to_string(),
        started_at,
    })
}

/// Codex serializes every command as `["/bin/zsh", "-lc", "<cmd>"]` — unwrap when possible.
fn strip_shell_wrapper(argv: &[Value]) -> String {
    let words: Vec<String> = argv
        .iter()
        .map(|word| match word {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })
        .collect();
    if words.len() == 3 && SHELL_BINARY.is_match(&words[0]) && words[1] == "-lc" {
        return words[2].clone();
    }
    words.join(" ")
}

/// The files a patch touched. The schema is version-tolerant: check known shapes in order.
fn extract_patch_files(payload: &Map<String, Value>) -> Vec<String> {
    let mut out = Vec::new();

    if let Some(changes) = payload.get("changes").and_then(Value::as_object) {
        out.extend(changes.keys().cloned());
    }

    if let Some(files) = payload.get("files").and_then(Value::as_array) {
        for file in files {
            match file {
                Value::String(path) => out.push(path.clone()),
                Value::Object(entry) => {
                    let path = match entry.get("path") {
                        None | Some(Value::Null) => entry.get("file_path"),
                        path => path,
                    };
                    if let Some(path) = path.and_then(Value::as_str) {
                        out.push(path.to_string());
                    }
                }
                _ => {}
            }
        }
    }

    out
}
