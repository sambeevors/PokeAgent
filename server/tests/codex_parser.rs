//! Codex rollout lines → events (`parsers::codex_parser`).

use pokeagent_server::parsers::codex_parser::{parse_codex_file, parse_codex_line};
use pokeagent_server::parsers::session_parser::{EventKind, ParsedEvent};
use pokeagent_server::types::AgentActivity;
use serde_json::{Value, json};

const FIXTURE: &str = include_str!("fixtures/codex-rollout-sample.jsonl");

fn parse(line: &Value) -> Option<ParsedEvent> {
    parse_codex_line(&line.to_string(), "sess-1", "/cwd")
}

#[test]
fn parse_codex_line_returns_null_for_session_meta() {
    // First line is session_meta in our fixture.
    let meta = FIXTURE
        .split('\n')
        .find(|l| !l.is_empty())
        .expect("fixture has lines");
    assert_eq!(parse_codex_line(meta, "sess-1", "/cwd"), None);
}

#[test]
fn parse_codex_line_maps_user_message_to_thinking_task() {
    let raw = json!({
        "timestamp": "2026-04-23T18:00:00Z",
        "type": "event_msg",
        "payload": { "type": "user_message", "message": "implement X" },
    });
    let ev = parse(&raw).expect("event");
    assert_eq!(ev.activity, AgentActivity::Thinking);
    assert_eq!(ev.kind, EventKind::Task);
    assert_eq!(ev.current_task.as_deref(), Some("implement X"));
    assert_eq!(ev.session_id, "sess-1");
}

#[test]
fn parse_codex_line_maps_exec_command_end_with_read_parsed_cmd_to_reading() {
    let raw = json!({
        "timestamp": "2026-04-23T18:00:00Z",
        "type": "event_msg",
        "payload": {
            "type": "exec_command_end",
            "command": ["/bin/zsh", "-lc", "cat file.md"],
            "parsed_cmd": [{ "type": "read", "cmd": "cat file.md" }],
            "cwd": "/cwd",
        },
    });
    let ev = parse(&raw).expect("event");
    assert_eq!(ev.activity, AgentActivity::Reading);
    assert_eq!(ev.command.as_deref(), Some("cat file.md"));
}

#[test]
fn parse_codex_line_maps_exec_command_end_with_git_commit_to_git_activity() {
    let raw = json!({
        "timestamp": "2026-04-23T18:00:00Z",
        "type": "event_msg",
        "payload": {
            "type": "exec_command_end",
            "command": ["/bin/zsh", "-lc", "git commit -m \"x\""],
            "parsed_cmd": [{ "type": "unknown", "cmd": "git commit -m \"x\"" }],
            "cwd": "/cwd",
        },
    });
    let ev = parse(&raw).expect("event");
    assert_eq!(ev.activity, AgentActivity::Git);
}

#[test]
fn parse_codex_line_maps_exec_command_end_generic_to_bash() {
    let raw = json!({
        "timestamp": "2026-04-23T18:00:00Z",
        "type": "event_msg",
        "payload": {
            "type": "exec_command_end",
            "command": ["/bin/zsh", "-lc", "npm test"],
            "parsed_cmd": [{ "type": "unknown", "cmd": "npm test" }],
            "cwd": "/cwd",
        },
    });
    let ev = parse(&raw).expect("event");
    assert_eq!(ev.activity, AgentActivity::Bash);
    assert_eq!(ev.command.as_deref(), Some("npm test"));
}

#[test]
fn parse_codex_line_maps_task_complete_to_is_turn_end_with_last_message() {
    let raw = json!({
        "timestamp": "2026-04-23T18:00:00Z",
        "type": "event_msg",
        "payload": {
            "type": "task_complete",
            "last_agent_message": "Done. Ran tests, all green.",
            "completed_at": 1_776_967_462,
            "duration_ms": 169_623,
        },
    });
    let ev = parse(&raw).expect("event");
    assert!(ev.is_turn_end);
    assert_eq!(
        ev.last_message.as_deref(),
        Some("Done. Ran tests, all green.")
    );
}

#[test]
fn parse_codex_line_maps_turn_aborted_to_is_turn_end_without_last_message() {
    let raw = json!({
        "timestamp": "2026-04-23T18:00:00Z",
        "type": "event_msg",
        "payload": { "type": "turn_aborted", "reason": "user_cancel" },
    });
    let ev = parse(&raw).expect("event");
    assert!(ev.is_turn_end);
    assert_eq!(ev.last_message, None);
}

#[test]
fn parse_codex_line_returns_null_for_token_count_turn_context_response_item() {
    for t in ["token_count", "turn_context", "response_item"] {
        let raw = json!({ "timestamp": "2026-04-23T18:00:00Z", "type": t, "payload": {} });
        assert_eq!(parse(&raw), None, "{t}");
    }
}

#[test]
fn parse_codex_line_returns_null_for_agent_message_and_reasoning() {
    // These events fire INTERLEAVED with tool events mid-turn. Emitting them as
    // `activity: thinking` would make the hero ping-pong between buildings.
    let agent_msg = json!({
        "timestamp": "2026-04-23T18:00:00Z",
        "type": "event_msg",
        "payload": { "type": "agent_message", "message": "reasoning chunk" },
    });
    assert_eq!(parse(&agent_msg), None);

    let reasoning = json!({
        "timestamp": "2026-04-23T18:00:00Z",
        "type": "event_msg",
        "payload": { "type": "reasoning", "text": "thinking about it" },
    });
    assert_eq!(parse(&reasoning), None);
}

#[test]
fn parse_codex_line_maps_patch_apply_end_to_editing_with_file_tool_call() {
    // The payload comes in more than one shape across Codex versions; this is
    // the `changes` one.
    let with_changes = json!({
        "timestamp": "2026-04-23T18:00:00Z",
        "type": "event_msg",
        "payload": {
            "type": "patch_apply_end",
            "success": true,
            "changes": { "/abs/path/file.ts": { "type": "update" } },
        },
    });
    let ev1 = parse(&with_changes).expect("event");
    assert_eq!(ev1.activity, AgentActivity::Editing);
    assert!(!ev1.tool_calls.is_empty());
    assert_eq!(ev1.file.as_deref(), Some("/abs/path/file.ts"));
}

#[test]
fn parse_codex_line_returns_null_for_malformed_json() {
    assert_eq!(parse_codex_line("{not json", "sess-1", "/cwd"), None);
}

#[test]
fn parse_codex_line_returns_null_when_timestamp_is_missing_or_malformed() {
    let missing = json!({
        "type": "event_msg",
        "payload": { "type": "user_message", "message": "hi" },
    });
    assert_eq!(parse(&missing), None);

    let garbage = json!({
        "timestamp": "not a date",
        "type": "event_msg",
        "payload": { "type": "user_message", "message": "hi" },
    });
    assert_eq!(parse(&garbage), None);
}

#[test]
fn parse_codex_file_processes_every_fixture_line_without_throwing() {
    let events = parse_codex_file(FIXTURE, "sess-1", "/cwd");
    // At least one event should be emitted from the 30-event fixture.
    assert!(!events.is_empty());
    // No returned event should have session_id other than 'sess-1'.
    for e in &events {
        assert_eq!(e.session_id, "sess-1");
    }
}
