//! Time each agent spends at each station, the ledger behind the town's items
//! and XP.
//!
//! Driven by event timestamps alone: the gap between two events is credited to
//! whatever the agent was doing after the first. Nothing here reads the clock,
//! so replaying a session's JSONL (the server re-reads the last 3h on every
//! start) rebuilds exactly the same totals — the ledger can merge them by max
//! and never count a minute twice. The lifecycle timers that force an agent
//! idle have no timestamp evidence behind them and deliberately don't touch it.
//!
//! Kept in sync with `client/src/progress/accrual.ts`, which projects the open
//! segment between pushes with the same caps.

use crate::types::{ActivityMs, AgentActivity, Segment};

/// The longest single gap credited to an activity. A silence longer than this
/// means the agent wasn't really doing it — a session left on a Read overnight
/// must not come back with eight hours of reading. Idle gets longer: it is the
/// wait for the user, which is genuinely that long.
pub const WORK_CAP_MS: i64 = 5 * 60_000;
pub const IDLE_CAP_MS: i64 = 30 * 60_000;

pub fn cap_for(activity: AgentActivity) -> i64 {
    if activity == AgentActivity::Idle {
        IDLE_CAP_MS
    } else {
        WORK_CAP_MS
    }
}

/// Close the open segment at `t` and open the next one there. Out-of-order
/// events (`t` before the segment opened) credit nothing and leave it open.
pub fn accrue(
    activity_ms: &mut ActivityMs,
    segment: Segment,
    t: i64,
    next: AgentActivity,
) -> Segment {
    if t < segment.since {
        return segment;
    }
    let gap = (t - segment.since).min(cap_for(segment.activity));
    if gap > 0 {
        activity_ms.add(segment.activity, gap);
    }
    Segment {
        activity: next,
        since: t,
    }
}

/// The open segment's time so far, capped as it would be on close.
pub fn open_ms(segment: Segment, now: i64) -> i64 {
    (now - segment.since).min(cap_for(segment.activity)).max(0)
}
