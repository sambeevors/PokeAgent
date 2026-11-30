//! The agent lifecycle (`state`).
//!
//! Scenes that no event sequence produces (an agent whose last event is
//! minutes old, a busy flag cleared without a turn end) are set directly
//! through `AgentStateManager::get_agent_mut`.

use std::sync::{Arc, Mutex};

use pokeagent_server::parsers::session_parser::{EventKind, ParsedEvent};
use pokeagent_server::state::{
    AgentStateManager, AgentStateManagerOptions, ProcessResult, SessionLivenessOracle,
};
use pokeagent_server::time::now_ms;
use pokeagent_server::types::{
    AgentActivity, AgentSource, AgentState, AgentStatus, HeroClass, HeroColor, TokenUsage, ToolCall,
};
use serde_json::json;

const MIN: i64 = 60_000;
const SUB_ID: &str = "agent-aside_question-43e8a1e24296c9a5";

fn tool_call(id: &str, name: &str, input: serde_json::Value) -> ToolCall {
    ToolCall {
        id: id.to_string(),
        name: name.to_string(),
        timestamp: now_ms(),
        input,
    }
}

fn make_event() -> ParsedEvent {
    ParsedEvent {
        session_id: "sess-1".to_string(),
        slug: Some("bubbly-waddling-cat".to_string()),
        timestamp: now_ms(),
        activity: AgentActivity::Reading,
        tool_calls: vec![tool_call("tc-1", "Read", json!({ "file_path": "/foo.ts" }))],
        file: Some("/foo.ts".to_string()),
        command: None,
        cwd: Some("/project".to_string()),
        ..ParsedEvent::default()
    }
}

/// `make_event` for another session, at another time.
fn event_for(session_id: &str, timestamp: i64) -> ParsedEvent {
    ParsedEvent {
        session_id: session_id.to_string(),
        timestamp,
        ..make_event()
    }
}

/// A prompt event, as the parser emits for a user message.
fn task_event(timestamp: i64, activity: AgentActivity, task: &str) -> ParsedEvent {
    ParsedEvent {
        session_id: "sess-1".to_string(),
        timestamp,
        activity,
        kind: EventKind::Task,
        current_task: Some(task.to_string()),
        ..ParsedEvent::default()
    }
}

fn turn_end(session_id: &str, timestamp: i64) -> ParsedEvent {
    ParsedEvent {
        session_id: session_id.to_string(),
        timestamp,
        is_turn_end: true,
        tool_calls: Vec::new(),
        file: None,
        ..make_event()
    }
}

/// `process_event` for a Claude session with no config dir and no name override.
fn process<'a>(mgr: &'a mut AgentStateManager, event: &ParsedEvent) -> Option<ProcessResult<'a>> {
    mgr.process_event(event, "", AgentSource::Claude, None)
}

fn agent<'a>(mgr: &'a AgentStateManager, id: &str) -> &'a AgentState {
    mgr.get_agent(id)
        .unwrap_or_else(|| panic!("agent {id} should exist"))
}

fn agent_mut<'a>(mgr: &'a mut AgentStateManager, id: &str) -> &'a mut AgentState {
    mgr.get_agent_mut(id)
        .unwrap_or_else(|| panic!("agent {id} should exist"))
}

fn status(mgr: &AgentStateManager, id: &str) -> AgentStatus {
    agent(mgr, id).status
}

fn has(ids: &[String], id: &str) -> bool {
    ids.iter().any(|x| x == id)
}

fn usage(input: u64, output: u64, cache_read: u64, cache_write: u64) -> TokenUsage {
    TokenUsage {
        input,
        output,
        cache_read,
        cache_write,
    }
}

fn usage_event(model: Option<&str>, tokens: TokenUsage, message_id: &str) -> ParsedEvent {
    ParsedEvent {
        model: model.map(str::to_string),
        usage: Some(tokens),
        usage_message_id: Some(message_id.to_string()),
        ..make_event()
    }
}

fn assert_close(actual: f64, expected: f64) {
    // bun's `toBeCloseTo(expected, 6)`.
    assert!(
        (actual - expected).abs() < 0.5e-6,
        "expected {actual} to be close to {expected}"
    );
}

/// A liveness oracle over a list the test can rewrite.
struct ListOracle(Mutex<Vec<String>>);

impl ListOracle {
    fn new(live: &[&str]) -> Arc<Self> {
        Arc::new(Self(Mutex::new(
            live.iter().map(|s| s.to_string()).collect(),
        )))
    }

    fn set(&self, live: &[&str]) {
        *self.0.lock().unwrap() = live.iter().map(|s| s.to_string()).collect();
    }
}

impl SessionLivenessOracle for ListOracle {
    fn has_any_live(&self) -> bool {
        !self.0.lock().unwrap().is_empty()
    }

    fn is_live(&self, session_id: &str) -> bool {
        self.0.lock().unwrap().iter().any(|s| s == session_id)
    }
}

/// An oracle with fixed answers.
struct FixedOracle {
    any_live: bool,
    live: bool,
}

impl SessionLivenessOracle for FixedOracle {
    fn has_any_live(&self) -> bool {
        self.any_live
    }

    fn is_live(&self, _session_id: &str) -> bool {
        self.live
    }
}

fn with_oracle(oracle: Arc<dyn SessionLivenessOracle>) -> AgentStateManager {
    AgentStateManager::new(AgentStateManagerOptions {
        liveness_oracle: Some(oracle),
        ..Default::default()
    })
}

// ---------------------------------------------------------------------------
// AgentStateManager
// ---------------------------------------------------------------------------

#[test]
fn creates_new_agent_on_first_event() {
    let mut mgr = AgentStateManager::default();
    let result = process(&mut mgr, &make_event()).unwrap();

    assert!(result.is_new);
    assert_eq!(result.agent.id, "sess-1");
    assert_eq!(result.agent.name, "bubbly-waddling-cat");
    assert_eq!(result.agent.status, AgentStatus::Active);
    assert_eq!(result.agent.current_activity, AgentActivity::Reading);
}

#[test]
fn derives_idle_status_when_last_event_is_older_than_idle_threshold() {
    let mut mgr = AgentStateManager::new(AgentStateManagerOptions {
        idle_threshold_ms: 5 * MIN,
        completed_threshold_ms: 30 * MIN,
        ..Default::default()
    });
    let old_ts = now_ms() - 10 * MIN; // 10 min ago
    let result = process(&mut mgr, &event_for("sess-1", old_ts)).unwrap();

    assert_eq!(result.agent.status, AgentStatus::Idle);
    assert_eq!(result.agent.current_activity, AgentActivity::Idle);
}

#[test]
fn derives_completed_status_when_last_event_is_older_than_completed_threshold() {
    let mut mgr = AgentStateManager::new(AgentStateManagerOptions {
        idle_threshold_ms: 5 * MIN,
        completed_threshold_ms: 30 * MIN,
        ..Default::default()
    });
    let very_old_ts = now_ms() - 60 * MIN; // 1 hour ago
    let result = process(&mut mgr, &event_for("sess-1", very_old_ts)).unwrap();

    assert_eq!(result.agent.status, AgentStatus::Completed);
}

#[test]
fn is_turn_end_event_sets_status_to_waiting_and_activity_to_idle() {
    let mut mgr = AgentStateManager::default();
    process(&mut mgr, &make_event());
    let result = process(
        &mut mgr,
        &ParsedEvent {
            is_turn_end: true,
            activity: AgentActivity::Thinking,
            tool_calls: Vec::new(),
            file: None,
            ..make_event()
        },
    )
    .unwrap();

    assert_eq!(result.agent.status, AgentStatus::Waiting);
    // Activity must drop to 'idle' so the hero relocates to the tavern,
    // not stay in the Wizard Tower (the building mapped to 'thinking').
    assert_eq!(result.agent.current_activity, AgentActivity::Idle);
}

#[test]
fn has_error_event_records_last_error_at() {
    let mut mgr = AgentStateManager::default();
    process(&mut mgr, &make_event());
    let err_ts = now_ms();
    process(
        &mut mgr,
        &ParsedEvent {
            has_error: true,
            timestamp: err_ts,
            activity: AgentActivity::Debugging,
            tool_calls: Vec::new(),
            file: None,
            ..make_event()
        },
    );

    assert_eq!(agent(&mgr, "sess-1").last_error_at, Some(err_ts));
}

#[test]
fn busy_agent_does_not_flip_to_idle_within_busy_grace_window() {
    let mut mgr = AgentStateManager::new(AgentStateManagerOptions {
        idle_threshold_ms: 5 * MIN,
        completed_threshold_ms: 30 * MIN,
        busy_idle_grace_ms: 20 * MIN,
        ..Default::default()
    });
    let old = now_ms() - 10 * MIN; // 10 min ago — past idle threshold
    // task event marks busy
    process(
        &mut mgr,
        &ParsedEvent {
            slug: Some("x".to_string()),
            cwd: Some("/p".to_string()),
            ..task_event(old, AgentActivity::Idle, "do stuff")
        },
    );
    // assistant tool_use, not turn end
    process(
        &mut mgr,
        &ParsedEvent {
            is_turn_end: false,
            ..event_for("sess-1", old)
        },
    );

    let a = agent(&mgr, "sess-1");
    assert!(a.busy);
    assert_eq!(a.status, AgentStatus::Active); // 10min < 20min grace
}

#[test]
fn busy_agent_flips_to_idle_once_busy_grace_exceeded() {
    let mut mgr = AgentStateManager::new(AgentStateManagerOptions {
        idle_threshold_ms: 5 * MIN,
        completed_threshold_ms: 30 * MIN,
        busy_idle_grace_ms: 20 * MIN,
        ..Default::default()
    });
    let very_old = now_ms() - 25 * MIN;
    process(
        &mut mgr,
        &ParsedEvent {
            slug: Some("x".to_string()),
            cwd: Some("/p".to_string()),
            ..task_event(very_old, AgentActivity::Idle, "do stuff")
        },
    );
    process(
        &mut mgr,
        &ParsedEvent {
            is_turn_end: false,
            ..event_for("sess-1", very_old)
        },
    );

    assert_eq!(status(&mgr, "sess-1"), AgentStatus::Idle); // past 20min grace
}

#[test]
fn user_prompt_task_event_on_idle_agent_transitions_current_activity_to_thinking() {
    let mut mgr = AgentStateManager::default();
    process(&mut mgr, &event_for("sess-1", now_ms()));
    let a = agent_mut(&mut mgr, "sess-1");
    // Simulate the agent having just finished a turn — sitting at the Tavern.
    a.current_activity = AgentActivity::Idle;
    a.status = AgentStatus::Waiting;
    a.busy = false;

    // Parser emits 'thinking' for a fresh user-typed prompt.
    process(
        &mut mgr,
        &ParsedEvent {
            cwd: Some("/p".to_string()),
            ..task_event(now_ms(), AgentActivity::Thinking, "fresh follow-up")
        },
    );

    let after = agent(&mgr, "sess-1");
    assert_eq!(after.current_activity, AgentActivity::Thinking);
    assert_eq!(after.status, AgentStatus::Active);
    assert!(after.busy);
    assert_eq!(after.current_task.as_deref(), Some("fresh follow-up"));
}

#[test]
fn task_event_does_not_override_a_non_idle_current_activity() {
    let mut mgr = AgentStateManager::default();
    process(
        &mut mgr,
        &ParsedEvent {
            activity: AgentActivity::Reading,
            file: Some("/foo.ts".to_string()),
            ..make_event()
        },
    );

    // last-prompt events come with activity='idle' and must not teleport the hero.
    process(
        &mut mgr,
        &task_event(now_ms(), AgentActivity::Idle, "repeated prompt"),
    );

    assert_eq!(
        agent(&mgr, "sess-1").current_activity,
        AgentActivity::Reading
    );
}

#[test]
fn task_event_revives_a_completed_agent_to_active() {
    let mut mgr = AgentStateManager::default();
    process(&mut mgr, &event_for("sess-1", now_ms() - 60 * MIN));
    assert_eq!(status(&mgr, "sess-1"), AgentStatus::Completed);

    // User submits a fresh prompt (last-prompt event)
    process(
        &mut mgr,
        &task_event(now_ms(), AgentActivity::Idle, "a fresh question"),
    );

    let a = agent(&mgr, "sess-1");
    assert_eq!(a.status, AgentStatus::Active);
    assert_eq!(a.current_task.as_deref(), Some("a fresh question"));
}

#[test]
fn is_turn_end_clears_busy_flag() {
    let mut mgr = AgentStateManager::default();
    process(
        &mut mgr,
        &ParsedEvent {
            slug: Some("x".to_string()),
            cwd: Some("/p".to_string()),
            ..task_event(now_ms(), AgentActivity::Idle, "t")
        },
    );
    process(
        &mut mgr,
        &ParsedEvent {
            is_turn_end: false,
            ..make_event()
        },
    );
    assert!(agent(&mgr, "sess-1").busy);
    process(&mut mgr, &turn_end("sess-1", now_ms()));
    assert!(!agent(&mgr, "sess-1").busy);
}

#[test]
fn check_idle_agents_respects_busy_grace() {
    let mut mgr = AgentStateManager::new(AgentStateManagerOptions {
        idle_threshold_ms: 5 * MIN,
        completed_threshold_ms: 30 * MIN,
        busy_idle_grace_ms: 20 * MIN,
        ..Default::default()
    });
    process(&mut mgr, &event_for("sess-1", now_ms()));
    let a = agent_mut(&mut mgr, "sess-1");
    a.busy = true;
    a.last_event = now_ms() - 10 * MIN; // past idle but within busy grace

    mgr.check_idle_agents(5 * MIN);
    assert_eq!(status(&mgr, "sess-1"), AgentStatus::Active); // skipped because busy
}

#[test]
fn replay_of_fresh_events_ends_in_active_status() {
    let mut mgr = AgentStateManager::new(AgentStateManagerOptions {
        idle_threshold_ms: 5 * MIN,
        completed_threshold_ms: 30 * MIN,
        ..Default::default()
    });
    let old_ts = now_ms() - 60 * MIN;
    let recent_ts = now_ms() - 10_000;
    process(&mut mgr, &event_for("sess-1", old_ts));
    let result = process(
        &mut mgr,
        &ParsedEvent {
            timestamp: recent_ts,
            activity: AgentActivity::Editing,
            file: Some("/x.ts".to_string()),
            ..make_event()
        },
    )
    .unwrap();

    assert_eq!(result.agent.status, AgentStatus::Active);
    assert_eq!(result.agent.current_activity, AgentActivity::Editing);
}

#[test]
fn updates_existing_agent_on_subsequent_events() {
    let mut mgr = AgentStateManager::default();
    process(&mut mgr, &make_event());

    let result = process(
        &mut mgr,
        &ParsedEvent {
            activity: AgentActivity::Editing,
            file: Some("/bar.ts".to_string()),
            ..make_event()
        },
    )
    .unwrap();
    assert!(!result.is_new);
    assert_eq!(result.agent.current_activity, AgentActivity::Editing);
    assert_eq!(result.agent.current_file.as_deref(), Some("/bar.ts"));
}

#[test]
fn subagent_session_id_with_descriptor_extracts_descriptor_as_name() {
    let mut mgr = AgentStateManager::default();
    let result = process(
        &mut mgr,
        &ParsedEvent {
            session_id: SUB_ID.to_string(),
            slug: Some("wobbly-wishing-stallman".to_string()), // parent's slug — must NOT be used for subagent
            cwd: Some("/home/user/projects/example".to_string()),
            ..make_event()
        },
    )
    .unwrap();
    assert_eq!(result.agent.name, "aside_question");
}

#[test]
fn subagent_session_id_without_descriptor_uses_hex_prefix_as_name() {
    let mut mgr = AgentStateManager::default();
    let result = process(
        &mut mgr,
        &ParsedEvent {
            session_id: "agent-aeebbf05e75792fa1".to_string(),
            slug: Some("wobbly-wishing-stallman".to_string()),
            cwd: Some("/home/user/projects/example".to_string()),
            ..make_event()
        },
    )
    .unwrap();
    assert!(
        result.agent.name.starts_with("aeebbf05"),
        "name was {}",
        result.agent.name
    );
}

#[test]
fn subagent_name_is_not_overwritten_by_parent_slug_on_update() {
    let mut mgr = AgentStateManager::default();
    // First event: create subagent, derived name = 'aside_question'
    process(
        &mut mgr,
        &ParsedEvent {
            session_id: SUB_ID.to_string(),
            slug: Some("wobbly-wishing-stallman".to_string()),
            ..make_event()
        },
    );
    // Subsequent event still carries the parent slug
    process(
        &mut mgr,
        &ParsedEvent {
            session_id: SUB_ID.to_string(),
            slug: Some("wobbly-wishing-stallman".to_string()),
            activity: AgentActivity::Editing,
            ..make_event()
        },
    );
    assert_eq!(agent(&mgr, SUB_ID).name, "aside_question");
}

#[test]
fn busy_subagent_stays_active_during_a_long_silent_tool_run_no_premature_idle() {
    let mut mgr = AgentStateManager::new(AgentStateManagerOptions {
        idle_threshold_ms: 5 * MIN,
        busy_idle_grace_ms: 20 * MIN,
        subagent_idle_threshold_ms: 120_000,
        subagent_completed_threshold_ms: 5 * MIN,
        subagent_busy_completed_threshold_ms: 15 * MIN,
        ..Default::default()
    });
    process(&mut mgr, &event_for(SUB_ID, now_ms()));
    let a = agent_mut(&mut mgr, SUB_ID);
    // Busy subagent silent for 10 minutes (long Opus turn / slow MCP call).
    a.busy = true;
    a.last_event = now_ms() - 10 * MIN;

    mgr.check_idle_agents(5 * MIN);
    assert_eq!(status(&mgr, SUB_ID), AgentStatus::Active);
    let completed = mgr.check_completed_agents(30 * MIN);
    assert!(!has(&completed, SUB_ID));
    assert_eq!(status(&mgr, SUB_ID), AgentStatus::Active);
}

#[test]
fn busy_subagent_silent_past_the_crash_timeout_is_force_completed() {
    let mut mgr = AgentStateManager::new(AgentStateManagerOptions {
        subagent_idle_threshold_ms: 120_000,
        subagent_completed_threshold_ms: 5 * MIN,
        subagent_busy_completed_threshold_ms: 15 * MIN,
        ..Default::default()
    });
    process(&mut mgr, &event_for(SUB_ID, now_ms()));
    let a = agent_mut(&mut mgr, SUB_ID);
    // Busy for 16 minutes — past the 15-min crash timeout: presumed dead.
    a.busy = true;
    a.last_event = now_ms() - 16 * MIN;

    let completed = mgr.check_completed_agents(30 * MIN);
    assert!(has(&completed, SUB_ID));
    assert_eq!(status(&mgr, SUB_ID), AgentStatus::Completed);
    assert!(!agent(&mgr, SUB_ID).busy);
}

#[test]
fn subagent_stays_active_within_its_idle_threshold() {
    let mut mgr = AgentStateManager::new(AgentStateManagerOptions {
        subagent_idle_threshold_ms: 120_000,
        subagent_completed_threshold_ms: 5 * MIN,
        ..Default::default()
    });
    process(&mut mgr, &event_for(SUB_ID, now_ms()));
    let a = agent_mut(&mut mgr, SUB_ID);
    a.busy = false;
    a.last_event = now_ms() - 30_000; // 30s ago

    mgr.check_idle_agents(5 * MIN);
    assert_eq!(status(&mgr, SUB_ID), AgentStatus::Active);
}

#[test]
fn non_busy_subagent_transitions_idle_to_completed_after_its_shorter_threshold_5_min() {
    let mut mgr = AgentStateManager::new(AgentStateManagerOptions {
        subagent_idle_threshold_ms: 120_000,
        subagent_completed_threshold_ms: 5 * MIN,
        subagent_busy_completed_threshold_ms: 15 * MIN,
        ..Default::default()
    });
    process(&mut mgr, &event_for(SUB_ID, now_ms()));
    // Simulate a subagent that finished its turn (busy=false) and went silent.
    agent_mut(&mut mgr, SUB_ID).busy = false;
    agent_mut(&mut mgr, SUB_ID).last_event = now_ms() - 6 * MIN;

    mgr.check_idle_agents(5 * MIN);
    assert_eq!(status(&mgr, SUB_ID), AgentStatus::Idle);

    let completed = mgr.check_completed_agents(30 * MIN);
    assert!(has(&completed, SUB_ID));
    assert_eq!(status(&mgr, SUB_ID), AgentStatus::Completed);
}

#[test]
fn subagent_idle_is_resurrected_by_a_fresh_tool_event() {
    let mut mgr = AgentStateManager::new(AgentStateManagerOptions {
        subagent_idle_threshold_ms: 120_000,
        subagent_completed_threshold_ms: 5 * MIN,
        ..Default::default()
    });
    // Seed at -4min so checkIdleAgents flips it to idle.
    process(&mut mgr, &event_for(SUB_ID, now_ms() - 4 * MIN));
    mgr.check_idle_agents(5 * MIN);
    assert_eq!(status(&mgr, SUB_ID), AgentStatus::Idle);

    // Fresh tool event must revive the subagent.
    let result = process(
        &mut mgr,
        &ParsedEvent {
            activity: AgentActivity::Editing,
            file: Some("/bar.ts".to_string()),
            ..event_for(SUB_ID, now_ms())
        },
    )
    .unwrap();
    assert_eq!(result.agent.status, AgentStatus::Active);
    assert_eq!(result.agent.current_activity, AgentActivity::Editing);
}

#[test]
fn subagent_created_with_stale_timestamp_gets_correct_derived_status() {
    let mut mgr = AgentStateManager::new(AgentStateManagerOptions {
        subagent_idle_threshold_ms: 120_000,
        subagent_completed_threshold_ms: 5 * MIN,
        ..Default::default()
    });
    // First event for this subagent is already 10 min old — applyDerivedStatus
    // must demote it past 'active' immediately, not park a ghost at active.
    let result = process(&mut mgr, &event_for(SUB_ID, now_ms() - 10 * MIN)).unwrap();
    assert_eq!(result.agent.status, AgentStatus::Completed);
    assert_eq!(result.agent.current_activity, AgentActivity::Idle);
}

#[test]
fn parent_agent_still_uses_its_30_min_completed_threshold_subagent_thresholds_do_not_leak() {
    let mut mgr = AgentStateManager::new(AgentStateManagerOptions {
        idle_threshold_ms: 5 * MIN,
        completed_threshold_ms: 30 * MIN,
        subagent_idle_threshold_ms: 120_000,
        subagent_completed_threshold_ms: 5 * MIN,
        ..Default::default()
    });
    process(&mut mgr, &event_for("sess-1", now_ms()));
    // 10 min of silence — subagent would be completed, parent should just be idle.
    agent_mut(&mut mgr, "sess-1").last_event = now_ms() - 10 * MIN;
    agent_mut(&mut mgr, "sess-1").busy = false;

    mgr.check_idle_agents(5 * MIN);
    assert_eq!(status(&mgr, "sess-1"), AgentStatus::Idle);

    let completed = mgr.check_completed_agents(30 * MIN);
    assert!(!has(&completed, "sess-1"));
    assert_eq!(status(&mgr, "sess-1"), AgentStatus::Idle);
}

#[test]
fn assigns_hero_classes_and_colors_cyclically() {
    let mut mgr = AgentStateManager::default();
    let mut looks = Vec::new();
    for (id, slug) in [
        ("sess-1", "bubbly-waddling-cat"),
        ("sess-2", "another-slug"),
        ("sess-3", "third-slug"),
    ] {
        let result = process(
            &mut mgr,
            &ParsedEvent {
                session_id: id.to_string(),
                slug: Some(slug.to_string()),
                ..make_event()
            },
        )
        .unwrap();
        looks.push((result.agent.hero_class, result.agent.hero_color));
    }

    assert_eq!(looks[0].0, HeroClass::Warrior);
    assert_eq!(looks[1].0, HeroClass::Archer);
    assert_eq!(looks[2].0, HeroClass::Pawn);

    assert_eq!(looks[0].1, HeroColor::Blue);
    assert_eq!(looks[1].1, HeroColor::Yellow);
    assert_eq!(looks[2].1, HeroColor::Red);
}

#[test]
fn tracks_files_modified_from_edit_write_tool_calls() {
    let mut mgr = AgentStateManager::default();
    process(
        &mut mgr,
        &ParsedEvent {
            activity: AgentActivity::Editing,
            tool_calls: vec![tool_call(
                "tc-1",
                "Edit",
                json!({ "file_path": "/src/a.ts" }),
            )],
            file: Some("/src/a.ts".to_string()),
            ..make_event()
        },
    );
    process(
        &mut mgr,
        &ParsedEvent {
            activity: AgentActivity::Editing,
            tool_calls: vec![tool_call(
                "tc-2",
                "Write",
                json!({ "file_path": "/src/b.ts" }),
            )],
            file: Some("/src/b.ts".to_string()),
            ..make_event()
        },
    );

    let a = agent(&mgr, "sess-1");
    assert!(has(&a.files_modified, "/src/a.ts"));
    assert!(has(&a.files_modified, "/src/b.ts"));
}

#[test]
fn accumulates_tool_calls() {
    let mut mgr = AgentStateManager::default();
    process(&mut mgr, &make_event());
    process(
        &mut mgr,
        &ParsedEvent {
            tool_calls: vec![tool_call("tc-2", "Bash", json!({ "command": "npm test" }))],
            activity: AgentActivity::Bash,
            ..make_event()
        },
    );

    assert_eq!(agent(&mgr, "sess-1").tool_calls.len(), 2);
}

#[test]
fn get_all_returns_all_agents() {
    let mut mgr = AgentStateManager::default();
    process(
        &mut mgr,
        &ParsedEvent {
            session_id: "sess-1".to_string(),
            ..make_event()
        },
    );
    process(
        &mut mgr,
        &ParsedEvent {
            session_id: "sess-2".to_string(),
            slug: Some("other".to_string()),
            ..make_event()
        },
    );

    assert_eq!(mgr.get_all().len(), 2);
}

#[test]
fn mark_completed_sets_status_to_completed() {
    let mut mgr = AgentStateManager::default();
    process(&mut mgr, &make_event());
    mgr.mark_completed("sess-1");

    let a = agent(&mgr, "sess-1");
    assert_eq!(a.status, AgentStatus::Completed);
    assert_eq!(a.current_activity, AgentActivity::Idle);
}

#[test]
fn sets_idle_after_inactivity_threshold() {
    let mut mgr = AgentStateManager::default();
    let old_timestamp = now_ms() - 120_000; // 2 minutes ago
    process(&mut mgr, &event_for("sess-1", old_timestamp));
    // Simulate a finished turn (otherwise the busy grace would keep it active)
    agent_mut(&mut mgr, "sess-1").busy = false;

    mgr.check_idle_agents(60_000); // 60s threshold
    let a = agent(&mgr, "sess-1");
    assert_eq!(a.status, AgentStatus::Idle);
    assert_eq!(a.current_activity, AgentActivity::Idle);
}

#[test]
fn check_completed_agents_transitions_idle_to_completed() {
    let mut mgr = AgentStateManager::default();
    process(&mut mgr, &event_for("sess-1", now_ms()));
    // Simulate the agent going silent: rewind lastEvent to 40 min ago.
    agent_mut(&mut mgr, "sess-1").last_event = now_ms() - 40 * MIN;

    // First make it idle
    mgr.check_idle_agents(5 * MIN);
    assert_eq!(status(&mgr, "sess-1"), AgentStatus::Idle);

    // Then transition to completed after 30 min
    let completed = mgr.check_completed_agents(30 * MIN);
    assert!(has(&completed, "sess-1"));
    assert_eq!(status(&mgr, "sess-1"), AgentStatus::Completed);
}

#[test]
fn check_completed_agents_does_not_touch_active_agents() {
    let mut mgr = AgentStateManager::default();
    process(&mut mgr, &event_for("sess-1", now_ms()));

    // Agent is still 'active' — checkCompletedAgents should skip it
    let completed = mgr.check_completed_agents(30 * MIN);
    assert_eq!(completed.len(), 0);
    assert_eq!(status(&mgr, "sess-1"), AgentStatus::Active);
}

#[test]
fn cleanup_stale_agents_removes_completed_agents_past_threshold() {
    let mut mgr = AgentStateManager::default();
    let stale_timestamp = now_ms() - 3 * 60 * MIN; // 3 hours ago
    process(&mut mgr, &event_for("stale-1", stale_timestamp));
    process(&mut mgr, &event_for("fresh-1", now_ms()));

    // Full lifecycle for stale agent: active → idle → completed
    mgr.check_idle_agents(5 * MIN);
    mgr.check_completed_agents(30 * MIN);

    // Cleanup agents completed for more than 2 hours (minKeep=1 for this test)
    let removed = mgr.cleanup_stale_agents(2 * 60 * MIN, 1);

    assert!(has(&removed, "stale-1"));
    assert!(!has(&removed, "fresh-1"));
    assert!(mgr.get_agent("stale-1").is_none());
    assert!(mgr.get_agent("fresh-1").is_some());
}

#[test]
fn cleanup_stale_agents_does_not_remove_active_or_idle_agents() {
    let mut mgr = AgentStateManager::default();
    let old_timestamp = now_ms() - 3 * 60 * MIN;
    process(&mut mgr, &event_for("active-old", old_timestamp));
    process(
        &mut mgr,
        &ParsedEvent {
            slug: Some("idle-slug".to_string()),
            ..event_for("idle-old", old_timestamp)
        },
    );

    // Make one idle but NOT completed
    mgr.check_idle_agents(5 * MIN);
    // active-old was also made idle — let's re-activate it
    process(&mut mgr, &event_for("active-old", now_ms()));

    let removed = mgr.cleanup_stale_agents(2 * 60 * MIN, 5);
    assert_eq!(removed.len(), 0);
}

#[test]
fn cleanup_stale_agents_keeps_at_least_min_keep_agents() {
    let mut mgr = AgentStateManager::default();
    let very_old = now_ms() - 5 * 60 * MIN; // 5 hours ago

    // Create 3 agents, all very old and completed
    for i in 1..=3 {
        let id = format!("old-{i}");
        process(
            &mut mgr,
            // slightly different timestamps
            &ParsedEvent {
                slug: Some(id.clone()),
                ..event_for(&id, very_old + i * 1000)
            },
        );
    }
    mgr.check_idle_agents(5 * MIN);
    mgr.check_completed_agents(30 * MIN);

    // With minKeep=5, we have only 3 agents — none should be removed
    let removed = mgr.cleanup_stale_agents(2 * 60 * MIN, 5);
    assert_eq!(removed.len(), 0);
    assert_eq!(mgr.get_all().len(), 3);
}

#[test]
fn cleanup_stale_agents_respects_min_keep_with_mixed_agents() {
    let mut mgr = AgentStateManager::default();
    let very_old = now_ms() - 5 * 60 * MIN;

    // 3 fresh active agents + 4 old completed agents = 7 total
    for i in 1..=3 {
        let id = format!("fresh-{i}");
        process(
            &mut mgr,
            &ParsedEvent {
                slug: Some(id.clone()),
                ..event_for(&id, now_ms())
            },
        );
    }
    for i in 1..=4 {
        let id = format!("old-{i}");
        process(
            &mut mgr,
            &ParsedEvent {
                slug: Some(id.clone()),
                ..event_for(&id, very_old + i * 1000)
            },
        );
    }
    mgr.check_idle_agents(5 * MIN);
    mgr.check_completed_agents(30 * MIN);

    // minKeep=5: 3 fresh + need 2 more = keep 2 of the 4 old ones, remove 2
    let removed = mgr.cleanup_stale_agents(2 * 60 * MIN, 5);
    assert_eq!(removed.len(), 2);
    assert_eq!(mgr.get_all().len(), 5);
}

mod resume_hint_events {
    use super::*;

    fn resume_hint(session_id: &str) -> ParsedEvent {
        ParsedEvent {
            session_id: session_id.to_string(),
            timestamp: 0,
            activity: AgentActivity::Idle,
            kind: EventKind::Task,
            current_task: Some("resumed prompt".to_string()),
            is_resume_hint: true,
            ..ParsedEvent::default()
        }
    }

    #[test]
    fn does_not_create_a_new_agent_from_a_resume_hint() {
        let mut mgr = AgentStateManager::default();
        let result = process(&mut mgr, &resume_hint("ghost-1"));
        assert!(result.is_none());
        assert!(mgr.get_agent("ghost-1").is_none());
    }

    #[test]
    fn updates_current_task_on_existing_agent_without_advancing_last_event_or_busy() {
        let mut mgr = AgentStateManager::default();
        let created_at = now_ms() - 60 * MIN; // 1h ago — would be `completed`
        process(&mut mgr, &event_for("sess-1", created_at));
        let before = agent_mut(&mut mgr, "sess-1");
        let before_last_event = before.last_event;
        let before_status = before.status;
        before.busy = false;

        process(&mut mgr, &resume_hint("sess-1"));
        let after = agent(&mgr, "sess-1");
        assert_eq!(after.current_task.as_deref(), Some("resumed prompt"));
        assert_eq!(after.last_event, before_last_event);
        assert!(!after.busy);
        assert_eq!(after.status, before_status); // still completed, not resurrected
    }
}

mod liveness_oracle_integration {
    use super::*;

    #[test]
    fn forces_non_live_uuid_session_id_to_completed() {
        let mut mgr = with_oracle(ListOracle::new(&["other-live-sid"]));
        let result = process(&mut mgr, &event_for("dead-sid", now_ms())).unwrap();

        assert_eq!(result.agent.status, AgentStatus::Completed);
        assert_eq!(result.agent.current_activity, AgentActivity::Idle);
        assert!(!result.agent.busy);
    }

    #[test]
    fn preserves_lifecycle_for_live_session_id() {
        let mut mgr = with_oracle(ListOracle::new(&["live-sid"]));
        let result = process(&mut mgr, &event_for("live-sid", now_ms())).unwrap();

        assert_eq!(result.agent.status, AgentStatus::Active);
    }

    #[test]
    fn falls_back_to_jsonl_lifecycle_when_oracle_has_no_data_yet() {
        let mut mgr = with_oracle(Arc::new(FixedOracle {
            any_live: false,
            live: false,
        }));
        let result = process(&mut mgr, &event_for("sess-1", now_ms())).unwrap();

        assert_eq!(result.agent.status, AgentStatus::Active);
    }

    #[test]
    fn bypasses_oracle_for_subagent_session_ids_no_pid_file_ever_exists_for_them() {
        let mut mgr = with_oracle(ListOracle::new(&["some-other-sid"]));
        let result = process(&mut mgr, &event_for(SUB_ID, now_ms())).unwrap();

        assert_eq!(result.agent.status, AgentStatus::Active);
    }

    #[test]
    fn refresh_all_demotes_an_agent_whose_pid_just_died_while_others_stay_live() {
        // Keep one session live the whole time so `hasAnyLive()` stays true — this
        // mirrors the real scenario where the dashboard has N sessions and one of
        // them exits. The degenerate "every pid dies at once" case is handled by
        // falling back to JSONL lifecycle (see 'falls back…' test above).
        let oracle = ListOracle::new(&["sess-1", "anchor"]);
        let mut mgr = with_oracle(oracle.clone());
        process(&mut mgr, &event_for("sess-1", now_ms()));
        process(
            &mut mgr,
            &ParsedEvent {
                slug: Some("anchor-slug".to_string()),
                ..event_for("anchor", now_ms())
            },
        );
        assert_eq!(status(&mgr, "sess-1"), AgentStatus::Active);

        oracle.set(&["anchor"]); // sess-1's pid died
        let changed = mgr.refresh_all();
        assert!(has(&changed, "sess-1"));
        assert!(!has(&changed, "anchor"));
        assert_eq!(status(&mgr, "sess-1"), AgentStatus::Completed);
        assert_eq!(status(&mgr, "anchor"), AgentStatus::Active);
    }
}

#[test]
fn get_all_returns_agents_sorted_by_last_event_descending() {
    let mut mgr = AgentStateManager::default();
    let t1 = now_ms() - 10_000;
    let t2 = now_ms() - 5_000;
    let t3 = now_ms();

    process(
        &mut mgr,
        &ParsedEvent {
            slug: Some("oldest".to_string()),
            ..event_for("oldest", t1)
        },
    );
    process(
        &mut mgr,
        &ParsedEvent {
            slug: Some("middle".to_string()),
            ..event_for("middle", t2)
        },
    );
    process(
        &mut mgr,
        &ParsedEvent {
            slug: Some("newest".to_string()),
            ..event_for("newest", t3)
        },
    );

    let all = mgr.get_all();
    assert_eq!(all[0].id, "newest");
    assert_eq!(all[1].id, "middle");
    assert_eq!(all[2].id, "oldest");
}

#[test]
fn apply_liveness_override_skips_non_claude_sources() {
    let mut m = with_oracle(Arc::new(FixedOracle {
        any_live: true,
        live: false,
    }));
    let ev = ParsedEvent {
        session_id: "codex-thread-1".to_string(),
        slug: None,
        timestamp: now_ms(),
        activity: AgentActivity::Thinking,
        tool_calls: Vec::new(),
        file: None,
        command: None,
        cwd: Some("/tmp/proj".to_string()),
        kind: EventKind::Tool,
        is_turn_end: false,
        ..ParsedEvent::default()
    };
    let res = m.process_event(&ev, "/home/x/.codex", AgentSource::Codex, None);
    let res = res.expect("a codex event is processed");
    assert_eq!(res.agent.source, AgentSource::Codex);
    assert_eq!(res.agent.status, AgentStatus::Active); // NOT completed despite oracle saying "not live"
}

mod is_subagent_flag {
    use super::*;

    #[test]
    fn is_false_for_a_regular_session() {
        let mut mgr = AgentStateManager::default();
        let r = process(&mut mgr, &event_for("sess-1", now_ms())).unwrap();
        assert!(!r.agent.is_subagent);
    }

    #[test]
    fn is_true_for_an_agent_session_id() {
        let mut mgr = AgentStateManager::default();
        let r = process(
            &mut mgr,
            &event_for("agent-explore-43e8a1e24296c9a5", now_ms()),
        )
        .unwrap();
        assert!(r.agent.is_subagent);
    }
}

mod mark_turn_end_stop_hook {
    use super::*;

    #[test]
    fn promotes_an_active_agent_to_waiting_and_reports_the_change() {
        let mut mgr = AgentStateManager::default();
        process(&mut mgr, &make_event());
        assert!(mgr.mark_turn_end("sess-1"));
        let a = agent(&mgr, "sess-1");
        assert_eq!(a.status, AgentStatus::Waiting);
        assert_eq!(a.current_activity, AgentActivity::Idle);
        assert!(!a.busy);
    }

    #[test]
    fn is_a_no_op_false_when_already_waiting() {
        let mut mgr = AgentStateManager::default();
        process(&mut mgr, &make_event());
        mgr.mark_turn_end("sess-1");
        assert!(!mgr.mark_turn_end("sess-1"));
    }

    #[test]
    fn does_not_resurrect_an_idle_completed_agent() {
        let mut mgr = AgentStateManager::new(AgentStateManagerOptions {
            idle_threshold_ms: 5 * MIN,
            completed_threshold_ms: 30 * MIN,
            ..Default::default()
        });
        process(&mut mgr, &event_for("sess-1", now_ms() - 10 * MIN)); // idle
        assert_eq!(status(&mgr, "sess-1"), AgentStatus::Idle);
        assert!(!mgr.mark_turn_end("sess-1"));
        assert_eq!(status(&mgr, "sess-1"), AgentStatus::Idle);
    }

    #[test]
    fn ignores_subagents_and_unknown_ids() {
        let mut mgr = AgentStateManager::default();
        process(&mut mgr, &event_for("agent-x-43e8a1e24296c9a5", now_ms()));
        assert!(!mgr.mark_turn_end("agent-x-43e8a1e24296c9a5"));
        assert!(!mgr.mark_turn_end("does-not-exist"));
    }
}

mod sticky_waiting {
    use super::*;

    #[test]
    fn refresh_all_does_not_revert_a_freshly_waiting_agent_back_to_active() {
        let mut mgr = AgentStateManager::default();
        process(&mut mgr, &make_event());
        mgr.mark_turn_end("sess-1");
        assert_eq!(status(&mgr, "sess-1"), AgentStatus::Waiting);
        // refreshAll re-derives status from lastEvent age (recent) — must keep waiting.
        mgr.refresh_all();
        assert_eq!(status(&mgr, "sess-1"), AgentStatus::Waiting);
    }

    #[test]
    fn a_waiting_agent_still_ages_into_idle_after_the_idle_threshold() {
        let mut mgr = AgentStateManager::new(AgentStateManagerOptions {
            idle_threshold_ms: 5 * MIN,
            completed_threshold_ms: 30 * MIN,
            ..Default::default()
        });
        process(&mut mgr, &make_event());
        mgr.mark_turn_end("sess-1");
        agent_mut(&mut mgr, "sess-1").last_event = now_ms() - 10 * MIN; // silent 10 min
        mgr.refresh_all();
        assert_eq!(status(&mgr, "sess-1"), AgentStatus::Idle);
    }

    #[test]
    fn genuine_new_activity_moves_a_waiting_agent_back_to_active() {
        let mut mgr = AgentStateManager::default();
        process(&mut mgr, &make_event());
        mgr.mark_turn_end("sess-1");
        assert_eq!(status(&mgr, "sess-1"), AgentStatus::Waiting);
        process(
            &mut mgr,
            &ParsedEvent {
                activity: AgentActivity::Editing,
                file: Some("/x.ts".to_string()),
                ..make_event()
            },
        );
        assert_eq!(status(&mgr, "sess-1"), AgentStatus::Active);
    }
}

mod token_usage_accumulation_deduped_by_message_id {
    use super::*;

    #[test]
    fn counts_a_messages_usage_once_even_when_its_lines_repeat() {
        let mut mgr = AgentStateManager::default();
        process(&mut mgr, &usage_event(None, usage(10, 20, 30, 40), "m1")); // creates agent
        process(&mut mgr, &usage_event(None, usage(10, 20, 30, 40), "m1")); // same message id again (another content block)
        assert_eq!(agent(&mgr, "sess-1").token_usage, usage(10, 20, 30, 40));
    }

    #[test]
    fn accumulates_across_distinct_message_ids() {
        let mut mgr = AgentStateManager::default();
        process(&mut mgr, &usage_event(None, usage(10, 20, 30, 40), "m1"));
        process(&mut mgr, &usage_event(None, usage(1, 2, 3, 4), "m2"));
        assert_eq!(agent(&mgr, "sess-1").token_usage, usage(11, 22, 33, 44));
    }

    #[test]
    fn events_without_usage_leave_totals_untouched() {
        let mut mgr = AgentStateManager::default();
        process(&mut mgr, &usage_event(None, usage(5, 5, 5, 5), "m1"));
        process(
            &mut mgr,
            &ParsedEvent {
                activity: AgentActivity::Reading,
                ..make_event()
            },
        ); // no usage
        assert_eq!(agent(&mgr, "sess-1").token_usage, usage(5, 5, 5, 5));
    }
}

mod cost_accumulation {
    use super::*;

    #[test]
    fn prices_usage_against_the_model_on_the_event() {
        let mut mgr = AgentStateManager::default();
        // 1M input on Opus = $5.
        process(
            &mut mgr,
            &usage_event(Some("claude-opus-5"), usage(1_000_000, 0, 0, 0), "m1"),
        );
        let a = agent(&mgr, "sess-1");
        assert_close(a.cost, 5.0);
        assert!(a.cost_known);
    }

    #[test]
    fn bills_each_turn_at_the_model_that_produced_it_across_a_mid_session_switch() {
        let mut mgr = AgentStateManager::default();
        process(
            &mut mgr,
            &usage_event(Some("claude-opus-5"), usage(1_000_000, 0, 0, 0), "m1"),
        );
        process(
            &mut mgr,
            &usage_event(Some("claude-haiku-4-5"), usage(1_000_000, 0, 0, 0), "m2"),
        );
        // $5 on Opus + $1 on Haiku — not 2× either rate.
        assert_close(agent(&mgr, "sess-1").cost, 6.0);
    }

    #[test]
    fn does_not_double_count_cost_for_repeated_lines_of_one_message() {
        let mut mgr = AgentStateManager::default();
        process(
            &mut mgr,
            &usage_event(Some("claude-opus-5"), usage(1_000_000, 0, 0, 0), "m1"),
        );
        process(
            &mut mgr,
            &usage_event(Some("claude-opus-5"), usage(1_000_000, 0, 0, 0), "m1"),
        );
        assert_close(agent(&mgr, "sess-1").cost, 5.0);
    }

    #[test]
    fn marks_cost_unknown_when_a_model_has_no_published_rate() {
        let mut mgr = AgentStateManager::default();
        process(
            &mut mgr,
            &usage_event(Some("some-unlisted-model"), usage(1_000_000, 0, 0, 0), "m1"),
        );
        let a = agent(&mgr, "sess-1");
        assert!(!a.cost_known);
        // Unpriced usage contributes nothing rather than being silently zero-rated.
        assert_eq!(a.cost, 0.0);
    }

    #[test]
    fn a_session_with_no_usage_at_all_has_a_known_cost_of_zero() {
        let mut mgr = AgentStateManager::default();
        process(&mut mgr, &make_event());
        assert_eq!(agent(&mgr, "sess-1").cost, 0.0);
        assert!(agent(&mgr, "sess-1").cost_known);
    }
}

mod waiting_to_completed_correctness {
    use super::*;

    fn five_and_thirty() -> AgentStateManager {
        AgentStateManager::new(AgentStateManagerOptions {
            idle_threshold_ms: 5 * MIN,
            completed_threshold_ms: 30 * MIN,
            ..Default::default()
        })
    }

    #[test]
    fn a_waiting_agent_ages_to_completed_past_the_completed_threshold_refresh_all() {
        let mut mgr = five_and_thirty();
        process(&mut mgr, &make_event());
        mgr.mark_turn_end("sess-1");
        assert_eq!(status(&mgr, "sess-1"), AgentStatus::Waiting);
        agent_mut(&mut mgr, "sess-1").last_event = now_ms() - 31 * MIN; // silent 31 min
        let changed = mgr.refresh_all();
        assert!(has(&changed, "sess-1"));
        assert_eq!(status(&mgr, "sess-1"), AgentStatus::Completed);
    }

    #[test]
    fn waiting_agents_are_aged_by_refresh_all_not_the_30s_active_idle_sweep() {
        let mut mgr = five_and_thirty();
        process(&mut mgr, &make_event());
        mgr.mark_turn_end("sess-1");
        agent_mut(&mut mgr, "sess-1").last_event = now_ms() - 40 * MIN;
        // checkIdleAgents/checkCompletedAgents only act on active/idle — a waiting
        // agent is deliberately left untouched by them...
        mgr.check_idle_agents(5 * MIN);
        mgr.check_completed_agents(30 * MIN);
        assert_eq!(status(&mgr, "sess-1"), AgentStatus::Waiting);
        // ...it's refreshAll (the 10s re-derive) that ages it to completed.
        mgr.refresh_all();
        assert_eq!(status(&mgr, "sess-1"), AgentStatus::Completed);
    }

    #[test]
    fn a_waiting_agent_whose_pid_died_is_forced_to_completed_immediately() {
        let oracle = ListOracle::new(&["sess-1", "anchor"]);
        let mut mgr = with_oracle(oracle.clone());
        process(&mut mgr, &event_for("sess-1", now_ms()));
        process(
            &mut mgr,
            &ParsedEvent {
                slug: Some("anchor".to_string()),
                ..event_for("anchor", now_ms())
            },
        );
        mgr.mark_turn_end("sess-1");
        assert_eq!(status(&mgr, "sess-1"), AgentStatus::Waiting);

        oracle.set(&["anchor"]); // sess-1's process exited while it was waiting
        let changed = mgr.refresh_all();
        assert!(has(&changed, "sess-1"));
        assert_eq!(status(&mgr, "sess-1"), AgentStatus::Completed);
    }

    #[test]
    fn completed_agent_is_not_revived_to_waiting_by_a_stray_stop_hook() {
        let mut mgr = AgentStateManager::new(AgentStateManagerOptions {
            completed_threshold_ms: 30 * MIN,
            ..Default::default()
        });
        process(&mut mgr, &event_for("sess-1", now_ms() - 60 * MIN)); // completed
        assert_eq!(status(&mgr, "sess-1"), AgentStatus::Completed);
        assert!(!mgr.mark_turn_end("sess-1"));
        assert_eq!(status(&mgr, "sess-1"), AgentStatus::Completed);
    }
}
