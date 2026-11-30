//! Naming a subagent from the files around its transcript (`parsers::subagent_label`).

use std::fs;
use std::path::{Path, PathBuf};

use pokeagent_server::parsers::subagent_label::resolve_subagent_label;
use serde_json::{Value, json};
use tempfile::TempDir;

const PARENT_SESSION_ID: &str = "abc123";

/// A project dir with a subagents dir under
/// the parent session, removed when dropped.
struct Fixture {
    _root: TempDir,
    project_dir: PathBuf,
    parent_path: PathBuf,
    subagent_path: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::Builder::new()
            .prefix("subagent-label-")
            .tempdir()
            .expect("tempdir");
        let project_dir = root.path().join("projects").join("slug");
        let parent_path = project_dir.join(format!("{PARENT_SESSION_ID}.jsonl"));
        let subagents_dir = project_dir.join(PARENT_SESSION_ID).join("subagents");
        fs::create_dir_all(&subagents_dir).expect("mkdir");
        let subagent_path = subagents_dir.join("agent-deadbeefcafed00d.jsonl");
        Self {
            _root: root,
            project_dir,
            parent_path,
            subagent_path,
        }
    }

    /// `subagents/workflows/<run>/<file>`, with the run dir created.
    fn workflow_agent_path(&self, run: &str, file: &str) -> PathBuf {
        let workflow_dir = self
            .project_dir
            .join(PARENT_SESSION_ID)
            .join("subagents")
            .join("workflows")
            .join(run);
        fs::create_dir_all(&workflow_dir).expect("mkdir");
        workflow_dir.join(file)
    }
}

fn jsonline(obj: &Value) -> String {
    format!("{obj}\n")
}

fn write(path: &Path, contents: impl AsRef<[u8]>) {
    fs::write(path, contents).expect("write");
}

fn meta_path(jsonl: &Path) -> PathBuf {
    PathBuf::from(
        jsonl
            .to_str()
            .expect("utf-8 path")
            .replace(".jsonl", ".meta.json"),
    )
}

/// A subagent transcript's first line: the prompt it was given.
fn user_prompt(content: &str) -> String {
    jsonline(&json!({ "type": "user", "message": { "role": "user", "content": content } }))
}

/// A parent transcript line dispatching an `Agent` with the given input.
fn agent_call(input: Value) -> String {
    jsonline(&json!({
        "type": "assistant",
        "message": {
            "role": "assistant",
            "content": [{ "type": "tool_use", "name": "Agent", "input": input }],
        },
    }))
}

// describe('resolveSubagentLabel')

#[test]
fn returns_undefined_for_non_subagent_paths() {
    let fx = Fixture::new();
    let plain = fx.project_dir.join("session.jsonl");
    write(&plain, "");
    assert_eq!(resolve_subagent_label(&plain), None);
}

#[test]
fn returns_parent_description_when_prompt_matches() {
    let fx = Fixture::new();
    write(&fx.subagent_path, user_prompt("Run a thorough audit of X"));
    write(
        &fx.parent_path,
        agent_call(json!({
            "subagent_type": "Explore",
            "description": "Audit X for regressions",
            "prompt": "Run a thorough audit of X",
        })),
    );

    assert_eq!(
        resolve_subagent_label(&fx.subagent_path).as_deref(),
        Some("Audit X for regressions")
    );
}

#[test]
fn falls_back_to_subagent_type_when_description_missing() {
    let fx = Fixture::new();
    write(&fx.subagent_path, user_prompt("Do the thing."));
    write(
        &fx.parent_path,
        agent_call(json!({ "subagent_type": "general-purpose", "prompt": "Do the thing." })),
    );

    assert_eq!(
        resolve_subagent_label(&fx.subagent_path).as_deref(),
        Some("general-purpose")
    );
}

#[test]
fn falls_back_to_first_sentence_when_parent_file_is_absent() {
    let fx = Fixture::new();
    write(
        &fx.subagent_path,
        user_prompt("You are a review bot. Check the PR thoroughly."),
    );

    assert_eq!(
        resolve_subagent_label(&fx.subagent_path).as_deref(),
        Some("You are a review bot")
    );
}

#[test]
fn truncates_long_descriptions() {
    let fx = Fixture::new();
    let long_desc = "x".repeat(200);
    write(&fx.subagent_path, user_prompt("prompt text"));
    write(
        &fx.parent_path,
        agent_call(json!({ "description": long_desc, "prompt": "prompt text" })),
    );

    let label = resolve_subagent_label(&fx.subagent_path).expect("label");
    assert!(label.chars().count() <= 61, "{label:?}"); // 60 + ellipsis
    assert!(label.ends_with('…'));
}

#[test]
fn resolves_labels_for_workflow_ultra_mode_agent_paths() {
    let fx = Fixture::new();
    let workflow_agent_path =
        fx.workflow_agent_path("wf_2ca7ddd8-324", "agent-a4f3fba033446cc4f.jsonl");
    write(
        &workflow_agent_path,
        user_prompt("You are a senior engineer writing a plan. Read the spec first."),
    );

    assert_eq!(
        resolve_subagent_label(&workflow_agent_path).as_deref(),
        Some("You are a senior engineer writing a plan")
    );
}

#[test]
fn workflow_agents_still_match_parent_agent_invocations_when_present() {
    let fx = Fixture::new();
    let workflow_agent_path =
        fx.workflow_agent_path("wf_deadbeef-123", "agent-bb11cc22dd33ee44f.jsonl");
    write(&workflow_agent_path, user_prompt("Audit module Y"));
    write(
        &fx.parent_path,
        agent_call(json!({ "description": "Audit Y", "prompt": "Audit module Y" })),
    );

    assert_eq!(
        resolve_subagent_label(&workflow_agent_path).as_deref(),
        Some("Audit Y")
    );
}

#[test]
fn prefers_description_from_the_sibling_meta_json_over_everything() {
    let fx = Fixture::new();
    write(&fx.subagent_path, user_prompt("Run a thorough audit of X"));
    write(
        &meta_path(&fx.subagent_path),
        json!({
            "agentType": "Explore",
            "description": "Verify Claude Code lifecycle hooks",
            "toolUseId": "toolu_123",
        })
        .to_string(),
    );
    write(
        &fx.parent_path,
        agent_call(
            json!({ "description": "Audit X for regressions", "prompt": "Run a thorough audit of X" }),
        ),
    );

    assert_eq!(
        resolve_subagent_label(&fx.subagent_path).as_deref(),
        Some("Verify Claude Code lifecycle hooks")
    );
}

#[test]
fn combines_meta_agent_type_with_the_prompt_first_sentence_for_workflow_agents() {
    let fx = Fixture::new();
    let workflow_agent_path =
        fx.workflow_agent_path("wf_0f3513d0-3cc", "agent-a2282a1d2c6a1932f.jsonl");
    write(
        &workflow_agent_path,
        user_prompt("Esplora il backend Laravel. Rispondi con snippet."),
    );
    write(
        &meta_path(&workflow_agent_path),
        json!({ "agentType": "Explore" }).to_string(),
    );

    assert_eq!(
        resolve_subagent_label(&workflow_agent_path).as_deref(),
        Some("Explore: Esplora il backend Laravel")
    );
}

#[test]
fn drops_the_generic_workflow_subagent_agent_type_from_meta_json() {
    let fx = Fixture::new();
    let workflow_agent_path =
        fx.workflow_agent_path("wf_2ca7ddd8-324", "agent-afa8678eb14a03831.jsonl");
    write(
        &workflow_agent_path,
        user_prompt("Write the plan. Then stop."),
    );
    write(
        &meta_path(&workflow_agent_path),
        json!({ "agentType": "workflow-subagent" }).to_string(),
    );

    assert_eq!(
        resolve_subagent_label(&workflow_agent_path).as_deref(),
        Some("Write the plan")
    );
}

#[test]
fn ignores_parent_agent_invocations_with_non_matching_prompt() {
    let fx = Fixture::new();
    write(&fx.subagent_path, user_prompt("my actual prompt"));
    write(
        &fx.parent_path,
        agent_call(json!({ "description": "different task", "prompt": "unrelated prompt body" })),
    );

    assert_eq!(
        resolve_subagent_label(&fx.subagent_path).as_deref(),
        Some("my actual prompt")
    );
}
