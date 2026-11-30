//! The Codex session provider (`providers::codex`).

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use pokeagent_server::providers::codex::{CodexProvider, CodexProviderOptions};
use pokeagent_server::providers::{ProviderHandlers, SessionEventsPayload, SessionStartPayload};
use pokeagent_server::types::AgentSource;
use serde_json::json;
use tempfile::TempDir;

#[derive(Default)]
struct Recorder {
    starts: Vec<SessionStartPayload>,
    updates: Vec<SessionEventsPayload>,
}

impl ProviderHandlers for Recorder {
    fn on_session_start(&mut self, payload: SessionStartPayload) {
        self.starts.push(payload);
    }
    fn on_session_events(&mut self, payload: SessionEventsPayload) {
        self.updates.push(payload);
    }
}

fn make_session_meta(id: &str, cwd: &str) -> String {
    json!({
        "timestamp": "2026-04-23T18:00:00Z",
        "type": "session_meta",
        "payload": {
            "id": id,
            "timestamp": "2026-04-23T18:00:00Z",
            "cwd": cwd,
            "originator": "Codex",
            "cli_version": "0.x",
            "source": "vscode",
            "model_provider": "openai",
        },
    })
    .to_string()
}

fn make_user_message(text: &str) -> String {
    json!({
        "timestamp": "2026-04-23T18:00:01Z",
        "type": "event_msg",
        "payload": { "type": "user_message", "message": text },
    })
    .to_string()
}

fn make_task_complete() -> String {
    json!({
        "timestamp": "2026-04-23T18:00:02Z",
        "type": "event_msg",
        "payload": { "type": "task_complete", "last_agent_message": "done" },
    })
    .to_string()
}

/// A codex root with `sessions/2026/04/23/<name>` holding `contents`.
fn make_root(name: &str, contents: &str) -> (TempDir, PathBuf) {
    let root = tempfile::Builder::new()
        .prefix("codex-test-")
        .tempdir()
        .unwrap();
    let day = root
        .path()
        .join("sessions")
        .join("2026")
        .join("04")
        .join("23");
    fs::create_dir_all(&day).unwrap();
    let file = day.join(name);
    fs::write(&file, contents).unwrap();
    (root, file)
}

fn append(file: &Path, text: &str) {
    OpenOptions::new()
        .append(true)
        .open(file)
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
}

/// Backdate a file's mtime by five hours.
fn backdate(file: &Path) {
    let old = SystemTime::now() - Duration::from_secs(5 * 3600);
    File::options()
        .write(true)
        .open(file)
        .unwrap()
        .set_modified(old)
        .unwrap();
}

fn provider(root: &TempDir, max_age_ms: Option<i64>) -> CodexProvider {
    CodexProvider::new(CodexProviderOptions {
        codex_root: Some(root.path().to_path_buf()),
        max_age_ms,
    })
}

#[test]
fn codex_provider_identifies_as_codex() {
    assert_eq!(CodexProvider::SOURCE, AgentSource::Codex);
}

#[test]
fn codex_provider_discovers_rollout_files_emits_session_start_and_events() {
    let (root, file) = make_root(
        "rollout-2026-04-23T18-00-00-thread-abc.jsonl",
        &format!(
            "{}\n{}\n",
            make_session_meta("thread-abc", "/proj"),
            make_user_message("hello")
        ),
    );

    let mut rec = Recorder::default();
    let mut p = provider(&root, None);
    p.start(&mut rec);

    assert_eq!(rec.starts.len(), 1);
    let first = &rec.starts[0];
    assert_eq!(first.session_id, "thread-abc");
    assert_eq!(first.events.len(), 1); // one user_message

    // Append more events
    append(&file, &format!("{}\n", make_task_complete()));

    // Trigger another scan
    p.scan(&mut rec);
    assert_eq!(rec.updates.len(), 1);
    let upd = &rec.updates[0];
    assert_eq!(upd.session_id, "thread-abc");
    assert_eq!(upd.events.len(), 1);
}

#[test]
fn codex_provider_skips_files_older_than_max_age_ms() {
    let (root, file) = make_root(
        "rollout-old.jsonl",
        &format!("{}\n", make_session_meta("old-thread", "/proj")),
    );

    // Backdate the file
    backdate(&file);

    let mut rec = Recorder::default();
    let mut p = provider(&root, Some(3 * 3_600_000));
    p.start(&mut rec);

    assert_eq!(rec.starts.len(), 0);
}

#[test]
fn codex_provider_get_config_dirs_returns_empty_when_codex_root_does_not_exist() {
    let mut p = CodexProvider::new(CodexProviderOptions {
        codex_root: Some(PathBuf::from(
            "/tmp/definitely-not-a-real-path-codex-xyz-9999",
        )),
        max_age_ms: None,
    });

    let mut rec = Recorder::default();
    p.start(&mut rec);

    // Missing install must NOT be advertised as a configured dir, or the UI's
    // "no install" banner gets suppressed on a machine that has nothing running.
    assert_eq!(p.config_dirs(), Vec::<String>::new());
}

#[test]
fn codex_provider_picks_up_a_stale_on_first_sight_file_that_resumes_writing() {
    let (root, file) = make_root(
        "rollout-resumed.jsonl",
        &format!("{}\n", make_session_meta("resumed-thread", "/proj")),
    );

    // Backdate the file so first-sight classifies it as stale.
    backdate(&file);

    let mut rec = Recorder::default();
    let mut p = provider(&root, Some(3 * 3_600_000));
    p.start(&mut rec);

    // First scan ignores the stale file.
    assert_eq!(rec.starts.len(), 0);

    // The thread wakes up and writes a user message. Append also bumps mtime
    // back to "now", but the sentinel stored on first sight must not lock the
    // file out — the provider should treat the growth as a resumed session.
    append(&file, &format!("{}\n", make_user_message("resumed")));

    p.scan(&mut rec);

    assert_eq!(rec.starts.len(), 1);
    let first = &rec.starts[0];
    assert_eq!(first.session_id, "resumed-thread");
    // Full file is re-parsed → both the session_meta (dropped as noise) and the
    // user_message land.
    assert_eq!(first.events.len(), 1);
}

#[test]
fn repeat_scans_never_emit_a_duplicate_session_start() {
    let (root, _file) = make_root(
        "rollout-race.jsonl",
        &format!(
            "{}\n{}\n",
            make_session_meta("race-thread", "/proj"),
            make_user_message("hi")
        ),
    );

    let mut rec = Recorder::default();
    let mut p = provider(&root, None);
    p.start(&mut rec);

    // start() already ran one scan; run two more. A scan takes `&mut self`, so
    // two can never overlap — what there is to pin is that repeat scans never
    // emit a duplicate session start.
    p.scan(&mut rec);
    p.scan(&mut rec);

    assert_eq!(rec.starts.len(), 1);
}

#[test]
fn codex_provider_holds_back_partial_trailing_line_until_it_is_completed() {
    let (root, file) = make_root(
        "rollout-partial.jsonl",
        &format!(
            "{}\n{}\n",
            make_session_meta("partial-thread", "/proj"),
            make_user_message("first")
        ),
    );

    let mut rec = Recorder::default();
    let mut p = provider(&root, None);
    p.start(&mut rec);

    // Poll #1: write a COMPLETE event then a partial trailing fragment (no final '\n').
    let full_event = make_task_complete();
    // no closing brace, no newline
    let partial = r#"{"timestamp":"2026-04-23T18:00:05Z","type":"event_msg","payload":{"type":"user_message","message":"par"#;
    append(&file, &format!("{full_event}\n{partial}"));

    p.scan(&mut rec);

    // The complete event should have been emitted; the partial one must NOT
    // have been dropped as malformed (which would advance size past it and
    // permanently lose it).
    assert_eq!(rec.updates.len(), 1);
    assert_eq!(rec.updates[0].events.len(), 1);

    // Poll #2: complete the partial line by appending its tail and a newline.
    append(&file, "tial\"}}\n");

    p.scan(&mut rec);

    // Now the previously partial event must have been picked up.
    assert_eq!(rec.updates.len(), 2);
    assert_eq!(rec.updates[1].events.len(), 1);
}
