//! Claude Code session lines → events (`parsers::session_parser`).

use pokeagent_server::parsers::session_parser::{
    EventKind, ParsedEvent, extract_file_from_tool_use, parse_jsonl_line, parse_usage,
    tool_name_to_activity,
};
use pokeagent_server::types::{AgentActivity, TokenUsage};
use serde_json::{Value, json};

fn parse(line: &Value) -> Option<ParsedEvent> {
    parse_jsonl_line(&line.to_string())
}

mod parse_usage {
    use super::*;

    #[test]
    fn keeps_cache_read_and_cache_write_creation_in_separate_buckets() {
        let usage = json!({
            "input_tokens": 100,
            "output_tokens": 50,
            "cache_read_input_tokens": 20,
            "cache_creation_input_tokens": 5,
        });
        assert_eq!(
            parse_usage(Some(&usage)),
            Some(TokenUsage {
                input: 100,
                output: 50,
                cache_read: 20,
                cache_write: 5
            })
        );
    }

    #[test]
    fn returns_undefined_for_missing_empty_garbage_usage() {
        assert_eq!(parse_usage(None), None);
        assert_eq!(parse_usage(Some(&Value::Null)), None);
        assert_eq!(parse_usage(Some(&json!({}))), None);
        assert_eq!(
            parse_usage(Some(&json!({ "input_tokens": 0, "output_tokens": 0 }))),
            None
        );
        assert_eq!(parse_usage(Some(&json!("nope"))), None);
    }

    #[test]
    fn counts_a_cache_write_only_message_no_read_no_input_output() {
        let usage =
            json!({ "input_tokens": 0, "output_tokens": 0, "cache_creation_input_tokens": 7 });
        assert_eq!(
            parse_usage(Some(&usage)),
            Some(TokenUsage {
                input: 0,
                output: 0,
                cache_read: 0,
                cache_write: 7
            })
        );
    }

    #[test]
    fn ignores_negative_nan_values() {
        let usage = json!({ "input_tokens": -5, "output_tokens": 10 });
        assert_eq!(
            parse_usage(Some(&usage)),
            Some(TokenUsage {
                input: 0,
                output: 10,
                cache_read: 0,
                cache_write: 0
            })
        );
    }
}

mod tool_name_to_activity {
    use super::*;

    #[test]
    fn read_grep_glob_map_to_reading() {
        assert_eq!(tool_name_to_activity("Read"), AgentActivity::Reading);
        assert_eq!(tool_name_to_activity("Grep"), AgentActivity::Reading);
        assert_eq!(tool_name_to_activity("Glob"), AgentActivity::Reading);
    }

    #[test]
    fn edit_write_map_to_editing() {
        assert_eq!(tool_name_to_activity("Edit"), AgentActivity::Editing);
        assert_eq!(tool_name_to_activity("Write"), AgentActivity::Editing);
    }

    #[test]
    fn bash_maps_to_bash() {
        assert_eq!(tool_name_to_activity("Bash"), AgentActivity::Bash);
    }

    #[test]
    fn unknown_tool_maps_to_thinking() {
        assert_eq!(
            tool_name_to_activity("SomeUnknownTool"),
            AgentActivity::Thinking
        );
    }

    #[test]
    fn agent_maps_to_reviewing() {
        assert_eq!(tool_name_to_activity("Agent"), AgentActivity::Reviewing);
    }
}

mod extract_file_from_tool_use {
    use super::*;

    #[test]
    fn extracts_file_path_from_read_input() {
        assert_eq!(
            extract_file_from_tool_use("Read", &json!({ "file_path": "/src/foo.ts" })).as_deref(),
            Some("/src/foo.ts")
        );
    }

    #[test]
    fn extracts_command_from_bash_input() {
        assert_eq!(
            extract_file_from_tool_use(
                "Bash",
                &json!({ "command": "npm test", "description": "run tests" })
            )
            .as_deref(),
            Some("npm test")
        );
    }

    #[test]
    fn extracts_file_path_from_edit_input() {
        assert_eq!(
            extract_file_from_tool_use(
                "Edit",
                &json!({ "file_path": "/src/bar.ts", "old_string": "a", "new_string": "b" })
            )
            .as_deref(),
            Some("/src/bar.ts")
        );
    }

    #[test]
    fn returns_undefined_for_unknown_input() {
        assert_eq!(
            extract_file_from_tool_use("Skill", &json!({ "skill": "foo" })),
            None
        );
    }
}

mod parse_jsonl_line {
    use super::*;

    /// An assistant line carrying a single Bash tool_use.
    fn bash_line(uuid: &str, command: &str) -> Value {
        json!({
            "type": "assistant",
            "uuid": uuid,
            "timestamp": "2026-04-15T17:30:00.000Z",
            "sessionId": "sess-1",
            "message": {
                "role": "assistant",
                "content": [
                    { "type": "tool_use", "id": "t", "name": "Bash", "input": { "command": command } },
                ],
            },
        })
    }

    #[test]
    fn extracts_tool_use_from_assistant_message() {
        let line = json!({
            "type": "assistant",
            "uuid": "abc-123",
            "parentUuid": null,
            "timestamp": "2026-04-15T17:25:51.132Z",
            "sessionId": "sess-1",
            "cwd": "/project",
            "slug": "bubbly-waddling-cat",
            "message": {
                "role": "assistant",
                "content": [
                    { "type": "tool_use", "id": "tool-1", "name": "Read", "input": { "file_path": "/src/foo.ts" } },
                ],
            },
        });

        let result = parse(&line).expect("event");
        assert_eq!(result.tool_calls.len(), 1);
        assert_eq!(result.tool_calls[0].name, "Read");
        assert_eq!(result.activity, AgentActivity::Reading);
        assert_eq!(result.slug.as_deref(), Some("bubbly-waddling-cat"));
        assert_eq!(result.file.as_deref(), Some("/src/foo.ts"));
    }

    #[test]
    fn detects_git_activity_from_bash_command() {
        let line = json!({
            "type": "assistant",
            "uuid": "abc-456",
            "parentUuid": null,
            "timestamp": "2026-04-15T17:30:00.000Z",
            "sessionId": "sess-1",
            "slug": "bubbly-waddling-cat",
            "message": {
                "role": "assistant",
                "content": [
                    {
                        "type": "tool_use",
                        "id": "tool-2",
                        "name": "Bash",
                        "input": { "command": "git commit -m \"feat: something\"" },
                    },
                ],
            },
        });

        let result = parse(&line).expect("event");
        assert_eq!(result.activity, AgentActivity::Git);
    }

    #[test]
    fn detects_git_activity_when_git_command_is_chained_after_add() {
        let line = bash_line("git-chained", "git add . && git commit -m \"x\"");
        assert_eq!(parse(&line).expect("event").activity, AgentActivity::Git);
    }

    #[test]
    fn detects_git_activity_when_command_is_prefixed_with_cd() {
        let line = bash_line("git-cd", "cd /tmp/repo && git push origin main");
        assert_eq!(parse(&line).expect("event").activity, AgentActivity::Git);
    }

    #[test]
    fn read_only_git_commands_stay_as_bash_not_git() {
        let line = bash_line("git-status", "git status && git log --oneline");
        assert_eq!(parse(&line).expect("event").activity, AgentActivity::Bash);
    }

    #[test]
    fn bash_that_only_greps_maps_to_reading_not_bash() {
        let line = bash_line("bash-grep", "grep -rn 'foo' src | head -20");
        let result = parse(&line).expect("event");
        assert_eq!(result.activity, AgentActivity::Reading);
        assert_eq!(
            result.command.as_deref(),
            Some("grep -rn 'foo' src | head -20")
        );
    }

    #[test]
    fn bash_that_runs_a_build_stays_as_bash() {
        let line = bash_line("bash-build", "bun run build");
        assert_eq!(parse(&line).expect("event").activity, AgentActivity::Bash);
    }

    #[test]
    fn agent_tool_use_maps_to_reviewing_activity() {
        let line = json!({
            "type": "assistant",
            "uuid": "agent-tool",
            "timestamp": "2026-04-15T17:30:00.000Z",
            "sessionId": "sess-1",
            "message": {
                "role": "assistant",
                "content": [
                    {
                        "type": "tool_use",
                        "id": "t",
                        "name": "Agent",
                        "input": { "description": "review the code", "subagent_type": "code-reviewer" },
                    },
                ],
            },
        });
        assert_eq!(
            parse(&line).expect("event").activity,
            AgentActivity::Reviewing
        );
    }

    #[test]
    fn parses_user_role_string_prompt_as_a_task_event() {
        let line = json!({
            "type": "user",
            "uuid": "u-prompt",
            "parentUuid": null,
            "timestamp": "2026-04-15T17:30:00.000Z",
            "sessionId": "sess-1",
            "cwd": "/proj",
            "slug": "bubbly-waddling-cat",
            "message": { "role": "user", "content": "please refactor this module" },
        });

        let result = parse(&line).expect("event");
        assert_eq!(result.kind, EventKind::Task);
        assert_eq!(
            result.current_task.as_deref(),
            Some("please refactor this module")
        );
        assert_eq!(result.activity, AgentActivity::Thinking);
        assert_eq!(result.session_id, "sess-1");
        assert_eq!(result.cwd.as_deref(), Some("/proj"));
        // new Date('2026-04-15T17:30:00.000Z').getTime()
        assert_eq!(result.timestamp, 1_776_274_200_000);
    }

    #[test]
    fn user_role_string_with_is_meta_true_returns_null() {
        let line = json!({
            "type": "user",
            "uuid": "u-meta",
            "parentUuid": null,
            "isMeta": true,
            "timestamp": "2026-04-15T17:30:00.000Z",
            "sessionId": "sess-1",
            "message": { "role": "user", "content": "some system-generated note" },
        });
        assert_eq!(parse(&line), None);
    }

    #[test]
    fn user_role_string_with_slash_command_artefact_returns_null() {
        let user_line = |content: &str| {
            json!({
                "type": "user",
                "timestamp": "2026-04-15T17:30:00.000Z",
                "sessionId": "sess-1",
                "message": { "role": "user", "content": content },
            })
        };
        let command_name =
            user_line("<command-name>/effort</command-name>\n<command-args>max</command-args>");
        let stdout = user_line("<local-command-stdout>ok</local-command-stdout>");
        let caveat = user_line("<local-command-caveat>Caveat…</local-command-caveat>");

        assert_eq!(parse(&command_name), None);
        assert_eq!(parse(&stdout), None);
        assert_eq!(parse(&caveat), None);
    }

    #[test]
    fn user_role_string_with_empty_content_returns_null() {
        let line = json!({
            "type": "user",
            "timestamp": "2026-04-15T17:30:00.000Z",
            "sessionId": "sess-1",
            "message": { "role": "user", "content": "" },
        });
        assert_eq!(parse(&line), None);
    }

    #[test]
    fn returns_null_for_system_type_lines() {
        let line = json!({
            "type": "system",
            "uuid": "sys-1",
            "timestamp": "2026-04-15T17:25:00.000Z",
            "sessionId": "sess-1",
            "message": { "role": "system", "content": "system notice" },
        });
        assert_eq!(parse(&line), None);
    }

    /// An assistant line with the given content blocks and optional model.
    fn assistant_line(uuid: &str, model: Option<&str>, content: Value) -> Value {
        let mut message = json!({ "role": "assistant", "content": content });
        if let Some(model) = model {
            message["model"] = json!(model);
        }
        json!({
            "type": "assistant",
            "uuid": uuid,
            "parentUuid": null,
            "timestamp": "2026-04-15T17:25:00.000Z",
            "sessionId": "sess-1",
            "slug": "bubbly-waddling-cat",
            "message": message,
        })
    }

    #[test]
    fn detects_thinking_from_text_only_assistant_messages() {
        let line = assistant_line(
            "abc-text",
            None,
            json!([{ "type": "text", "text": "Let me analyze this carefully..." }]),
        );

        let result = parse(&line).expect("event");
        assert_eq!(result.activity, AgentActivity::Thinking);
        assert_eq!(result.tool_calls.len(), 0);
    }

    #[test]
    fn handles_malformed_json_gracefully() {
        assert_eq!(parse_jsonl_line("not valid json {{{"), None);
    }

    #[test]
    fn marks_is_turn_end_when_assistant_message_has_only_text_no_tool_use() {
        let line = assistant_line(
            "turn-end",
            None,
            json!([{ "type": "text", "text": "Done. Anything else?" }]),
        );
        assert!(parse(&line).expect("event").is_turn_end);
    }

    #[test]
    fn extracts_model_from_assistant_message_model() {
        let line = assistant_line(
            "model-1",
            Some("claude-opus-4-6"),
            json!([{ "type": "text", "text": "hi" }]),
        );
        assert_eq!(
            parse(&line).expect("event").model.as_deref(),
            Some("claude-opus-4-6")
        );
    }

    #[test]
    fn leaves_model_undefined_when_message_model_is_missing() {
        let line = assistant_line("model-2", None, json!([{ "type": "text", "text": "hi" }]));
        assert_eq!(parse(&line).expect("event").model, None);
    }

    #[test]
    fn does_not_mark_is_turn_end_when_assistant_message_includes_tool_use() {
        let line = assistant_line(
            "mixed",
            None,
            json!([
                { "type": "text", "text": "Reading file..." },
                { "type": "tool_use", "id": "tu-1", "name": "Read", "input": { "file_path": "/x.ts" } },
            ]),
        );
        assert!(!parse(&line).expect("event").is_turn_end);
    }

    #[test]
    fn parses_user_role_tool_result_with_is_error_true_into_has_error_event() {
        let line = json!({
            "type": "user",
            "uuid": "err-1",
            "parentUuid": null,
            "timestamp": "2026-04-15T17:30:00.000Z",
            "sessionId": "sess-1",
            "message": {
                "role": "user",
                "content": [
                    { "type": "tool_result", "tool_use_id": "tu-1", "is_error": true, "content": "ENOENT" },
                ],
            },
        });

        let result = parse(&line).expect("event");
        assert!(result.has_error);
        assert_eq!(result.kind, EventKind::Tool);
    }

    #[test]
    fn user_role_tool_result_without_errors_returns_null() {
        let line = json!({
            "type": "user",
            "uuid": "ok-1",
            "parentUuid": null,
            "timestamp": "2026-04-15T17:30:00.000Z",
            "sessionId": "sess-1",
            "message": {
                "role": "user",
                "content": [{ "type": "tool_result", "tool_use_id": "tu-1", "content": "ok" }],
            },
        });
        assert_eq!(parse(&line), None);
    }

    #[test]
    fn last_prompt_line_is_flagged_as_resume_hint_with_sentinel_timestamp() {
        let line = json!({
            "type": "last-prompt",
            "lastPrompt": "procedi",
            "sessionId": "sess-resume",
        });
        let result = parse(&line).expect("event");
        assert!(result.is_resume_hint);
        assert_eq!(result.timestamp, 0);
        assert_eq!(result.current_task.as_deref(), Some("procedi"));
        assert_eq!(result.kind, EventKind::Task);
    }

    #[test]
    fn last_prompt_with_empty_last_prompt_returns_null() {
        let line = json!({
            "type": "last-prompt",
            "lastPrompt": "",
            "sessionId": "sess-resume",
        });
        assert_eq!(parse(&line), None);
    }

    #[test]
    fn extracts_last_message_from_assistant_text_blocks() {
        let line = assistant_line(
            "abc-msg",
            None,
            json!([
                { "type": "text", "text": "I have completed the implementation. All tests pass." },
                { "type": "tool_use", "id": "tool-1", "name": "Bash", "input": { "command": "bun test" } },
            ]),
        );
        assert_eq!(
            parse(&line).expect("event").last_message.as_deref(),
            Some("I have completed the implementation. All tests pass.")
        );
    }
}
