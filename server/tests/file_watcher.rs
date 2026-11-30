//! Discovery of Claude Code session files (`watcher`).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use pokeagent_server::watcher::{FileWatcher, WatchEvent, WatcherOptions};
use serde_json::{Value, json};
use tempfile::TempDir;

/// A Claude config dir with `projects/slug/` in it.
fn setup() -> (TempDir, PathBuf) {
    let claude_dir = tempfile::Builder::new()
        .prefix("file-watcher-")
        .tempdir()
        .unwrap();
    let project_dir = claude_dir.path().join("projects").join("slug");
    fs::create_dir_all(&project_dir).unwrap();
    (claude_dir, project_dir)
}

fn jsonline(obj: Value) -> String {
    format!("{obj}\n")
}

#[derive(Default)]
struct ScanResult {
    new_sessions: Vec<String>,
    updates: Vec<String>,
}

impl ScanResult {
    fn record(&mut self, events: Vec<WatchEvent>) {
        for event in events {
            match event {
                WatchEvent::NewSession { session_id, .. } => self.new_sessions.push(session_id),
                WatchEvent::SessionUpdate { session_id, .. } => self.updates.push(session_id),
            }
        }
    }
}

fn make_watcher(claude_dir: &Path) -> (FileWatcher, ScanResult) {
    let watcher = FileWatcher::new(WatcherOptions {
        max_age_ms: None,
        claude_dirs: vec![claude_dir.to_string_lossy().into_owned()],
    });
    (watcher, ScanResult::default())
}

fn has(list: &[String], id: &str) -> bool {
    list.iter().any(|s| s == id)
}

mod file_watcher_workflow_ultra_mode_discovery {
    use super::*;

    #[test]
    fn discovers_agent_jsonls_nested_under_subagents_workflows_wf() {
        let (claude_dir, project_dir) = setup();
        let session_id = "e20383a7-8361-4ea9-bfee-305ea79263bc";
        fs::write(
            project_dir.join(format!("{session_id}.jsonl")),
            jsonline(json!({ "type": "user" })),
        )
        .unwrap();

        let subagents_dir = project_dir.join(session_id).join("subagents");
        fs::create_dir_all(&subagents_dir).unwrap();
        fs::write(
            subagents_dir.join("agent-1111111111111111.jsonl"),
            jsonline(json!({ "type": "user" })),
        )
        .unwrap();

        let workflow_dir = subagents_dir.join("workflows").join("wf_2ca7ddd8-324");
        fs::create_dir_all(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("agent-a4f3fba033446cc4f.jsonl"),
            jsonline(json!({ "type": "user" })),
        )
        .unwrap();
        fs::write(
            workflow_dir.join("agent-a4f3fba033446cc4f.meta.json"),
            r#"{"agentType":"workflow-subagent"}"#,
        )
        .unwrap();
        fs::write(
            workflow_dir.join("journal.jsonl"),
            jsonline(json!({ "type": "started" })),
        )
        .unwrap();

        let (mut watcher, mut result) = make_watcher(claude_dir.path());
        result.record(watcher.scan());

        assert!(has(&result.new_sessions, session_id));
        assert!(has(&result.new_sessions, "agent-1111111111111111"));
        assert!(has(&result.new_sessions, "agent-a4f3fba033446cc4f"));
        // Orchestration journal and meta files must not become agents
        assert!(!has(&result.new_sessions, "journal"));
        assert!(!has(&result.new_sessions, "agent-a4f3fba033446cc4f.meta"));
    }

    #[test]
    fn emits_updates_when_a_workflow_agent_jsonl_grows() {
        let (claude_dir, project_dir) = setup();
        let session_id = "f207718a-066f-4609-82cb-eccf36a9e5a2";
        let workflow_dir = project_dir
            .join(session_id)
            .join("subagents")
            .join("workflows")
            .join("wf_9ca5aadf-8ab");
        fs::create_dir_all(&workflow_dir).unwrap();
        let agent_path = workflow_dir.join("agent-afa8678eb14a03831.jsonl");
        fs::write(&agent_path, jsonline(json!({ "type": "user" }))).unwrap();

        let (mut watcher, mut result) = make_watcher(claude_dir.path());
        result.record(watcher.scan());
        assert!(has(&result.new_sessions, "agent-afa8678eb14a03831"));

        OpenOptions::new()
            .append(true)
            .open(&agent_path)
            .unwrap()
            .write_all(jsonline(json!({ "type": "assistant" })).as_bytes())
            .unwrap();
        result.record(watcher.scan());
        assert!(has(&result.updates, "agent-afa8678eb14a03831"));
    }
}
