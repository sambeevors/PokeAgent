//! Station time from event timestamps (`progress::station_time`, and the state manager that drives it).

use pokeagent_server::parsers::session_parser::{EventKind, ParsedEvent};
use pokeagent_server::progress::station_time::{IDLE_CAP_MS, WORK_CAP_MS, accrue, open_ms};
use pokeagent_server::state::AgentStateManager;
use pokeagent_server::types::{ActivityMs, AgentActivity, AgentSource, Segment};

const T0: i64 = 1_700_000_000_000;

fn make_event(at: i64, activity: AgentActivity) -> ParsedEvent {
    ParsedEvent {
        session_id: "sess-1".to_string(),
        slug: Some("bubbly-waddling-cat".to_string()),
        timestamp: T0 + at,
        activity,
        tool_calls: Vec::new(),
        file: None,
        command: None,
        cwd: Some("/project".to_string()),
        ..ParsedEvent::default()
    }
}

fn feed(mgr: &mut AgentStateManager, event: &ParsedEvent) {
    mgr.process_event(event, "", AgentSource::Claude, None);
}

fn replay(events: &[ParsedEvent]) -> ActivityMs {
    let mut mgr = AgentStateManager::default();
    for event in events {
        feed(&mut mgr, event);
    }
    mgr.get_agent("sess-1").expect("sess-1 exists").activity_ms
}

mod accrue_fn {
    use super::*;

    #[test]
    fn credits_the_gap_to_the_activity_that_was_open() {
        let mut ms = ActivityMs::new();
        let seg = accrue(
            &mut ms,
            Segment {
                activity: AgentActivity::Reading,
                since: 0,
            },
            40_000,
            AgentActivity::Editing,
        );
        assert_eq!(
            ms,
            ActivityMs::from_pairs(&[(AgentActivity::Reading, 40_000)])
        );
        assert_eq!(
            seg,
            Segment {
                activity: AgentActivity::Editing,
                since: 40_000
            }
        );
    }

    #[test]
    fn caps_a_long_silence() {
        let mut ms = ActivityMs::new();
        accrue(
            &mut ms,
            Segment {
                activity: AgentActivity::Thinking,
                since: 0,
            },
            3_600_000,
            AgentActivity::Idle,
        );
        accrue(
            &mut ms,
            Segment {
                activity: AgentActivity::Idle,
                since: 0,
            },
            3_600_000,
            AgentActivity::Reading,
        );
        assert_eq!(
            ms,
            ActivityMs::from_pairs(&[
                (AgentActivity::Thinking, WORK_CAP_MS),
                (AgentActivity::Idle, IDLE_CAP_MS)
            ])
        );
    }

    #[test]
    fn an_out_of_order_event_credits_nothing_and_leaves_the_segment_open() {
        let mut ms = ActivityMs::new();
        let seg = Segment {
            activity: AgentActivity::Bash,
            since: 10_000,
        };
        assert_eq!(accrue(&mut ms, seg, 5_000, AgentActivity::Reading), seg);
        assert_eq!(ms, ActivityMs::new());
    }

    #[test]
    fn open_ms_is_capped_and_never_negative() {
        assert_eq!(
            open_ms(
                Segment {
                    activity: AgentActivity::Bash,
                    since: 0
                },
                30_000
            ),
            30_000
        );
        assert_eq!(
            open_ms(
                Segment {
                    activity: AgentActivity::Bash,
                    since: 0
                },
                99 * 60_000
            ),
            WORK_CAP_MS
        );
        assert_eq!(
            open_ms(
                Segment {
                    activity: AgentActivity::Bash,
                    since: 10
                },
                0
            ),
            0
        );
    }
}

mod station_time_in_agent_state_manager {
    use super::*;

    fn session() -> Vec<ParsedEvent> {
        vec![
            make_event(0, AgentActivity::Reading),
            make_event(60_000, AgentActivity::Editing),
            make_event(90_000, AgentActivity::Bash),
            ParsedEvent {
                is_turn_end: true,
                ..make_event(150_000, AgentActivity::Thinking)
            },
            ParsedEvent {
                kind: EventKind::Task,
                current_task: Some("more".to_string()),
                ..make_event(750_000, AgentActivity::Thinking)
            },
            make_event(780_000, AgentActivity::Reading),
        ]
    }

    #[test]
    fn splits_a_session_into_station_time_from_event_timestamps() {
        assert_eq!(
            replay(&session()),
            ActivityMs::from_pairs(&[
                (AgentActivity::Reading, 60_000),
                (AgentActivity::Editing, 30_000),
                (AgentActivity::Bash, 60_000),
                (AgentActivity::Idle, 600_000), // turn end → waiting at the Pokémon Center until the prompt
                (AgentActivity::Thinking, 30_000), // the prompt pulls it into thinking
            ])
        );
    }

    #[test]
    fn replaying_the_same_events_rebuilds_the_same_totals() {
        assert_eq!(replay(&session()), replay(&session()));
    }

    #[test]
    fn the_lifecycle_timers_never_touch_it() {
        let mut mgr = AgentStateManager::default();
        feed(&mut mgr, &make_event(0, AgentActivity::Reading));
        mgr.check_idle_agents(0);
        mgr.check_completed_agents(0);
        mgr.refresh_all();
        let agent = mgr.get_agent("sess-1").expect("sess-1 exists");
        assert_eq!(agent.activity_ms, ActivityMs::new());
        assert_eq!(
            agent.segment,
            Segment {
                activity: AgentActivity::Reading,
                since: T0
            }
        );
    }

    #[test]
    fn resume_hints_are_not_evidence() {
        let mut mgr = AgentStateManager::default();
        feed(&mut mgr, &make_event(0, AgentActivity::Reading));
        feed(
            &mut mgr,
            &ParsedEvent {
                kind: EventKind::Task,
                is_resume_hint: true,
                current_task: Some("x".to_string()),
                ..make_event(100_000, AgentActivity::Reading)
            },
        );
        assert_eq!(
            mgr.get_agent("sess-1").expect("sess-1 exists").activity_ms,
            ActivityMs::new()
        );
    }
}
