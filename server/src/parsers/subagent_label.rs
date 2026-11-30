//! A human-readable name for a Claude Code subagent, from the files around its transcript.

use std::fs;
use std::path::Path;

use serde_json::Value;

const MAX_LABEL_LEN: usize = 60;

fn truncate(s: &str) -> String {
    if s.chars().count() > MAX_LABEL_LEN {
        let head: String = s.chars().take(MAX_LABEL_LEN).collect();
        format!("{head}…")
    } else {
        s.to_string()
    }
}

fn first_sentence_fallback(prompt: &str) -> Option<String> {
    let head = prompt.trim().split(['.', '\n']).next()?.trim();
    (!head.is_empty()).then(|| truncate(head))
}

#[derive(Default)]
struct SubagentMeta {
    description: Option<String>,
    agent_type: Option<String>,
}

/// Read the sibling `agent-*.meta.json` the CLI writes next to each subagent
/// transcript. Classic Task subagents carry `description` + `agentType`;
/// workflow agents usually only `agentType` (the generic `workflow-subagent`
/// value carries no information and is dropped).
fn read_subagent_meta(file_path: &Path) -> SubagentMeta {
    let Some(path) = file_path.to_str() else {
        return SubagentMeta::default();
    };
    let meta_path = match path.strip_suffix(".jsonl") {
        Some(stem) => format!("{stem}.meta.json"),
        None => path.to_string(),
    };
    let Some(meta) = fs::read_to_string(meta_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
    else {
        return SubagentMeta::default();
    };
    let field = |key: &str| {
        meta.get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    SubagentMeta {
        description: field("description"),
        agent_type: field("agentType").filter(|t| t != "workflow-subagent"),
    }
}

/// The subagent's prompt: the string content of its transcript's first line.
fn read_first_line_content(text: &str) -> Option<String> {
    let first_line = text.split('\n').next()?;
    if first_line.trim().is_empty() {
        return None;
    }
    let parsed: Value = serde_json::from_str(first_line).ok()?;
    parsed
        .get("message")?
        .get("content")?
        .as_str()
        .map(str::to_string)
}

/// Find the parent's `Agent` tool_use that carried this prompt, and name the subagent after it.
fn match_agent_label(parent_text: &str, target_prompt: &str) -> Option<String> {
    for line in parent_text.split('\n') {
        // Cheap pre-filter: skip lines that can't possibly hold an Agent tool_use.
        if line.trim().is_empty() || !line.contains("\"Agent\"") {
            continue;
        }
        let Ok(parsed) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if parsed.get("type").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(content) = parsed
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for block in content {
            if block.get("type").and_then(Value::as_str) != Some("tool_use")
                || block.get("name").and_then(Value::as_str) != Some("Agent")
            {
                continue;
            }
            let input = |key: &str| {
                block
                    .get("input")
                    .and_then(|i| i.get(key))
                    .and_then(Value::as_str)
            };
            if input("prompt") != Some(target_prompt) {
                continue;
            }
            if let Some(description) = input("description").filter(|s| !s.is_empty()) {
                return Some(truncate(description));
            }
            if let Some(subagent_type) = input("subagent_type").filter(|s| !s.is_empty()) {
                return Some(truncate(subagent_type));
            }
        }
    }
    None
}

fn dir_name(path: &Path) -> Option<&str> {
    path.file_name().and_then(|name| name.to_str())
}

/// Given a subagent JSONL path (`.../<parentSessionId>/subagents/agent-*.jsonl`,
/// or the ultra-mode variant
/// `.../<parentSessionId>/subagents/workflows/wf_<runId>/agent-*.jsonl`),
/// return a human-readable label. Tiers, best first:
///
/// 1. `description` from the sibling `agent-*.meta.json`
/// 2. the parent's matching `Agent` tool_use (description / subagent_type)
/// 3. `agentType` from meta.json combined with the prompt's first sentence —
///    the only informative pair for workflow agents, whose prompts live in
///    the Workflow script rather than in the parent transcript
/// 4. the first sentence of the subagent prompt
///
/// Returns `None` for non-subagent paths or when nothing usable is available.
pub fn resolve_subagent_label(file_path: &Path) -> Option<String> {
    let mut subagents_dir = file_path.parent()?;
    // Workflow runs nest two levels deeper: subagents/workflows/wf_<runId>/
    if subagents_dir.parent().and_then(dir_name) == Some("workflows") {
        subagents_dir = subagents_dir.parent()?.parent()?;
    }
    if dir_name(subagents_dir) != Some("subagents") {
        return None;
    }

    let meta = read_subagent_meta(file_path);
    if let Some(description) = &meta.description {
        return Some(truncate(description));
    }

    let parent_session_dir = subagents_dir.parent()?;
    let parent_path = parent_session_dir
        .parent()?
        .join(format!("{}.jsonl", dir_name(parent_session_dir)?));

    let child_text = String::from_utf8_lossy(&fs::read(file_path).ok()?).into_owned();
    let prompt = read_first_line_content(&child_text);

    if let Some(prompt) = &prompt
        && let Ok(parent) = fs::read(&parent_path)
        && let Some(matched) = match_agent_label(&String::from_utf8_lossy(&parent), prompt)
    {
        return Some(matched);
    }

    let sentence = prompt.as_deref().and_then(first_sentence_fallback);
    match (meta.agent_type, sentence) {
        (Some(agent_type), Some(sentence)) => Some(truncate(&format!("{agent_type}: {sentence}"))),
        (Some(agent_type), None) => Some(truncate(&agent_type)),
        (None, sentence) => sentence,
    }
}
