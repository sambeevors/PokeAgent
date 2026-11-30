//! The station-time ledger (`progress::ledger`).

use std::fs;
use std::path::PathBuf;

use pokeagent_server::progress::ledger::{Ledger, merge_max, parse_ledger, station_time};
use pokeagent_server::progress::station_time::WORK_CAP_MS;
use pokeagent_server::types::{
    ActivityMs, AgentActivity, AgentSource, AgentState, AgentStatus, HeroClass, HeroColor,
    LedgerEntry, Segment, TokenUsage,
};
use tempfile::TempDir;

fn agent() -> AgentState {
    AgentState {
        id: "sess-1".to_string(),
        name: "n".to_string(),
        hero_class: HeroClass::Warrior,
        hero_color: HeroColor::Blue,
        status: AgentStatus::Active,
        current_activity: AgentActivity::Reading,
        current_file: None,
        current_command: None,
        token_usage: TokenUsage {
            input: 0,
            output: 0,
            cache_read: 0,
            cache_write: 0,
        },
        cost: 0.0,
        cost_known: true,
        session_start: 0,
        tool_calls: Vec::new(),
        errors: Vec::new(),
        files_modified: Vec::new(),
        last_event: 1_000,
        last_message: None,
        last_error_at: None,
        busy: false,
        current_task: None,
        cwd: "/p".to_string(),
        config_dir: "~/.claude".to_string(),
        source: AgentSource::Claude,
        model: None,
        is_subagent: false,
        activity_ms: ActivityMs::from_pairs(&[(AgentActivity::Reading, 60_000)]),
        segment: Segment {
            activity: AgentActivity::Editing,
            since: 1_000,
        },
    }
}

/// A ledger path under a directory that doesn't exist yet. The `TempDir` must
/// outlive the test's use of the path.
fn tmp_path() -> (TempDir, PathBuf) {
    let dir = tempfile::Builder::new()
        .prefix("pokeagent-ledger-")
        .tempdir()
        .expect("temp dir");
    let path = dir.path().join("nested").join("ledger.json");
    (dir, path)
}

fn ms(pairs: &[(AgentActivity, i64)]) -> ActivityMs {
    ActivityMs::from_pairs(pairs)
}

mod station_time_fn {
    use super::*;

    #[test]
    fn adds_the_open_segment_capped_for_a_live_agent() {
        assert_eq!(
            station_time(&agent(), 31_000),
            ms(&[
                (AgentActivity::Reading, 60_000),
                (AgentActivity::Editing, 30_000)
            ])
        );
        assert_eq!(
            station_time(&agent(), 99 * 60_000),
            ms(&[
                (AgentActivity::Reading, 60_000),
                (AgentActivity::Editing, WORK_CAP_MS)
            ])
        );
    }

    #[test]
    fn a_finished_session_gets_no_open_time() {
        let finished = AgentState {
            status: AgentStatus::Completed,
            ..agent()
        };
        assert_eq!(
            station_time(&finished, 31_000),
            ms(&[(AgentActivity::Reading, 60_000)])
        );
    }
}

mod merge_max_fn {
    use super::*;

    #[test]
    fn keeps_the_larger_figure_per_activity() {
        assert_eq!(
            merge_max(
                &ms(&[(AgentActivity::Reading, 5), (AgentActivity::Bash, 9)]),
                &ms(&[(AgentActivity::Reading, 7), (AgentActivity::Bash, 3)]),
            ),
            Some(ms(&[(AgentActivity::Reading, 7), (AgentActivity::Bash, 9)]))
        );
    }

    #[test]
    fn returns_null_when_nothing_grew() {
        assert_eq!(
            merge_max(
                &ms(&[(AgentActivity::Reading, 5)]),
                &ms(&[(AgentActivity::Reading, 5)])
            ),
            None
        );
        assert_eq!(
            merge_max(&ms(&[(AgentActivity::Reading, 5)]), &ActivityMs::new()),
            None
        );
    }
}

mod ledger {
    use super::*;

    #[test]
    fn recording_the_same_session_twice_does_not_double_it() {
        let (_dir, path) = tmp_path();
        let mut ledger = Ledger::new(path);
        assert_eq!(ledger.record([&agent()], 31_000).len(), 1);
        assert_eq!(ledger.record([&agent()], 31_000).len(), 0);
        assert_eq!(
            ledger.all()[0].activity_ms,
            ms(&[
                (AgentActivity::Reading, 60_000),
                (AgentActivity::Editing, 30_000)
            ])
        );
    }

    #[test]
    fn round_trips_through_disk() {
        let (_dir, path) = tmp_path();
        let mut a = Ledger::new(path.clone());
        a.record([&agent()], 31_000);
        a.save();
        let mut b = Ledger::new(path);
        b.load();
        assert_eq!(a.all().len(), 1);
        assert_eq!(b.all(), a.all());
    }

    #[test]
    fn a_missing_or_corrupt_file_starts_empty() {
        let (_dir, path) = tmp_path();
        let mut missing = Ledger::new(path);
        missing.load();
        assert_eq!(missing.all(), &[] as &[LedgerEntry]);

        let dir = tempfile::Builder::new()
            .prefix("pokeagent-ledger-")
            .tempdir()
            .expect("temp dir");
        let path = dir.path().join("ledger.json");
        fs::write(&path, "{not json").expect("write corrupt file");
        let mut corrupt = Ledger::new(path);
        corrupt.load();
        assert_eq!(corrupt.all(), &[] as &[LedgerEntry]);
    }

    #[test]
    fn save_is_a_no_op_until_something_changed() {
        let (_dir, path) = tmp_path();
        let mut ledger = Ledger::new(path.clone());
        ledger.save();
        assert!(fs::read(&path).is_err());
    }
}

mod parse_ledger_fn {
    use super::*;

    #[test]
    fn drops_malformed_entries_and_fields() {
        let raw = serde_json::json!({
            "entries": [
                { "id": "ok", "source": "codex", "activityMs": { "bash": 10, "bogus": 5, "idle": -1 }, "lastSeen": 3 },
                { "id": 7, "source": "claude", "activityMs": {} },
                { "id": "bad-source", "source": "gemini", "activityMs": {} },
            ],
        })
        .to_string();
        assert_eq!(
            parse_ledger(&raw),
            vec![LedgerEntry {
                id: "ok".to_string(),
                source: AgentSource::Codex,
                activity_ms: ms(&[(AgentActivity::Bash, 10)]),
                last_seen: 3,
            }]
        );
    }
}
