//! Every tracked session's `AgentState`, and the lifecycle that moves it
//! between active, waiting, idle and completed.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};

use indexmap::IndexMap;
use regex::Regex;
use serde_json::Value;

use crate::parsers::session_parser::{EventKind, ParsedEvent};
use crate::pricing::cost_for;
use crate::progress::station_time::accrue;
use crate::time::now_ms;
use crate::types::{
    ActivityMs, AgentActivity, AgentSource, AgentState, AgentStatus, HERO_CLASSES, HERO_COLORS,
    HeroClass, HeroColor, Segment, TokenUsage,
};

const EDIT_TOOLS: [&str; 3] = ["Edit", "Write", "NotebookEdit"];

static SESSION_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^[a-f0-9]{8}$").expect("valid regex"));
static SUBAGENT_DESCRIPTOR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(.*?)-([a-f0-9]{16,})$").expect("valid regex"));

fn cwd_basename(cwd: &str) -> &str {
    cwd.split('/').rfind(|part| !part.is_empty()).unwrap_or(cwd)
}

fn looks_like_session_prefix(name: &str) -> bool {
    SESSION_PREFIX.is_match(name)
}

/// Subagents never get a pidfile; their session id is filename-derived with an `agent-` prefix.
fn is_subagent_id(session_id: &str) -> bool {
    session_id.starts_with("agent-")
}

/// Subagent filenames look like `agent-<descriptor?>-<16+ hex>`. We use the
/// descriptor when present, otherwise a short hex prefix — the parent session's
/// slug must NOT be used (it's propagated verbatim into subagent JSONL lines).
fn derive_subagent_name(session_id: &str) -> String {
    let rest = &session_id["agent-".len()..];
    match SUBAGENT_DESCRIPTOR.captures(rest).and_then(|m| m.get(1)) {
        Some(descriptor) if !descriptor.as_str().is_empty() => descriptor.as_str().to_string(),
        _ => rest.chars().take(12).collect(),
    }
}

fn derive_agent_name(slug: Option<&str>, cwd: Option<&str>, session_id: &str) -> String {
    if is_subagent_id(session_id) {
        return derive_subagent_name(session_id);
    }
    if let Some(slug) = slug {
        return slug.to_string();
    }
    match cwd {
        Some(cwd) if !cwd.is_empty() => cwd_basename(cwd).to_string(),
        _ => session_id.chars().take(8).collect(),
    }
}

pub struct ProcessResult<'a> {
    pub agent: &'a AgentState,
    pub is_new: bool,
}

/// Live-session oracle: tells the state manager whether a session id has a live Claude pid.
pub trait SessionLivenessOracle: Send + Sync {
    /// True once at least one live session has been found. When false the
    /// manager falls back to its JSONL-only lifecycle.
    fn has_any_live(&self) -> bool;
    /// True if the session id is present in a `<configDir>/sessions/<pid>.json` whose pid is alive.
    fn is_live(&self, session_id: &str) -> bool;
}

#[derive(Clone)]
pub struct AgentStateManagerOptions {
    /// Age above which an agent transitions from active → idle (ms). Default 5 min.
    pub idle_threshold_ms: i64,
    /// Age above which an agent transitions from idle → completed (ms). Default 30 min.
    pub completed_threshold_ms: i64,
    /// Grace window for busy agents — they stay active up to this age before going idle. Default 20 min.
    pub busy_idle_grace_ms: i64,
    /// Subagent idle threshold (ms), applied only when not busy (post turn-end).
    /// Busy subagents never flip to idle — they are considered still working. Default 120s.
    pub subagent_idle_threshold_ms: i64,
    /// Subagent idle → completed threshold (ms), applied only when not busy. Default 5 min.
    pub subagent_completed_threshold_ms: i64,
    /// Subagent crash timeout (ms): a busy subagent silent past this is
    /// presumed crashed and is force-completed. Covers long single tool runs
    /// (big Edit, slow MCP call, long Opus turn) without risking indefinite
    /// ghosts. Default 15 min.
    pub subagent_busy_completed_threshold_ms: i64,
    /// Optional oracle for cross-referencing sessions against live Claude pids.
    pub liveness_oracle: Option<Arc<dyn SessionLivenessOracle>>,
}

impl Default for AgentStateManagerOptions {
    fn default() -> Self {
        Self {
            idle_threshold_ms: 5 * 60_000,
            completed_threshold_ms: 30 * 60_000,
            busy_idle_grace_ms: 20 * 60_000,
            subagent_idle_threshold_ms: 120_000,
            subagent_completed_threshold_ms: 5 * 60_000,
            subagent_busy_completed_threshold_ms: 15 * 60_000,
            liveness_oracle: None,
        }
    }
}

/// The station an event puts the agent at, for time accounting. Mirrors what
/// the event does to `current_activity` — a turn end sends it to the Pokémon
/// Center, a prompt pulls an idle agent into thinking — but reads only the
/// event, never the clock-driven status, so a replay lands on the same answer.
fn station_after(prev: AgentActivity, event: &ParsedEvent) -> AgentActivity {
    if event.kind == EventKind::Task {
        return if prev == AgentActivity::Idle && event.activity == AgentActivity::Thinking {
            AgentActivity::Thinking
        } else {
            prev
        };
    }
    if event.is_turn_end {
        AgentActivity::Idle
    } else {
        event.activity
    }
}

fn extract_modified_files(event: &ParsedEvent) -> Vec<String> {
    event
        .tool_calls
        .iter()
        .filter(|tc| EDIT_TOOLS.contains(&tc.name.as_str()))
        .filter_map(|tc| tc.input.get("file_path").and_then(Value::as_str))
        .map(str::to_string)
        .collect()
}

/// The clock- and liveness-driven half of the lifecycle. Split from the agent
/// map so a rule can run on one agent while the map is borrowed.
struct Lifecycle {
    opts: AgentStateManagerOptions,
}

impl Lifecycle {
    /// Liveness override: when the oracle has at least one live session
    /// tracked, any regular (non-subagent) session id that doesn't match a live
    /// Claude pid is forced to `completed`. Subagents never get pid files of
    /// their own, so we trust the JSONL lifecycle for them. Returns true when
    /// the override applied and the caller should short-circuit further status
    /// changes.
    fn apply_liveness_override(&self, agent: &mut AgentState) -> bool {
        let Some(oracle) = &self.opts.liveness_oracle else {
            return false;
        };
        if oracle.has_any_live()
            && agent.source == AgentSource::Claude
            && !is_subagent_id(&agent.id)
            && !oracle.is_live(&agent.id)
        {
            agent.status = AgentStatus::Completed;
            agent.current_activity = AgentActivity::Idle;
            agent.busy = false;
            return true;
        }
        false
    }

    /// Derive status from the age of the agent's last tool event.
    fn apply_derived_status(&self, agent: &mut AgentState) {
        if self.apply_liveness_override(agent) {
            return;
        }
        let age = now_ms() - agent.last_event;

        if is_subagent_id(&agent.id) {
            // Busy subagents are mid-tool: a single long Edit / MCP call / Opus
            // turn can take many minutes without writing new JSONL lines. Keep
            // them active until the crash timeout, otherwise they flicker
            // completed→active when the trailing result line finally lands.
            if agent.busy {
                if age > self.opts.subagent_busy_completed_threshold_ms {
                    agent.status = AgentStatus::Completed;
                    agent.current_activity = AgentActivity::Idle;
                    agent.busy = false;
                } else {
                    agent.status = AgentStatus::Active;
                }
                return;
            }
            // Post turn-end: aggressive cleanup of finished subagents.
            if age > self.opts.subagent_completed_threshold_ms {
                agent.status = AgentStatus::Completed;
                agent.current_activity = AgentActivity::Idle;
            } else if age > self.opts.subagent_idle_threshold_ms {
                agent.status = AgentStatus::Idle;
                agent.current_activity = AgentActivity::Idle;
            } else {
                agent.status = AgentStatus::Active;
            }
            return;
        }

        // Parent session path.
        let idle_threshold = if agent.busy {
            self.opts.busy_idle_grace_ms
        } else {
            self.opts.idle_threshold_ms
        };
        if age > self.opts.completed_threshold_ms {
            agent.status = AgentStatus::Completed;
            agent.current_activity = AgentActivity::Idle;
        } else if age > idle_threshold {
            agent.status = AgentStatus::Idle;
            agent.current_activity = AgentActivity::Idle;
        } else if agent.status == AgentStatus::Waiting && !agent.busy {
            // Sticky 'waiting': a turn-end (inferred from JSONL or pushed by
            // the Stop hook) means "finished, your move". Without this, the
            // periodic refresh would recompute age < idle threshold and revert
            // it to 'active' within ~10s, so the dashboard would never actually
            // show that the agent is done. The `!busy` guard lets genuine new
            // activity (a user prompt sets busy via `apply_task_update`; tool
            // events set 'active' directly) pull the agent back out of waiting.
        } else {
            agent.status = AgentStatus::Active;
        }
    }
}

/// Overlay turn-end ('waiting') and error timestamps on top of derived status.
fn apply_turn_and_error(agent: &mut AgentState, event: &ParsedEvent) {
    if event.has_error {
        agent.last_error_at = Some(event.timestamp);
    }
    if event.is_turn_end {
        agent.busy = false;
        // Turn end only takes effect when the agent isn't already idle/completed.
        if matches!(agent.status, AgentStatus::Active | AgentStatus::Waiting) {
            agent.status = AgentStatus::Waiting;
            // Drop activity to 'idle' so the trainer walks to the Pokémon
            // Center, not the Badge House (which is mapped to 'thinking', the
            // parser's default).
            agent.current_activity = AgentActivity::Idle;
        }
    } else {
        // Any non-task non-turn-end event means the agent is mid-turn.
        agent.busy = true;
    }
}

fn apply_task_update(agent: &mut AgentState, event: &ParsedEvent) {
    if let Some(task) = &event.current_task {
        agent.current_task = Some(task.clone());
    }
    // A user prompt is real activity: bump last_event so the agent gets revived
    // out of idle/completed when the next derived-status pass runs.
    agent.last_event = event.timestamp;
    agent.busy = true;
    // If the trainer was parked at the Pokémon Center (idle) and the new task
    // event signals thinking, move it to the Badge House — without teleporting
    // trainers that are already mid-activity (reading/editing/bash/…).
    if agent.current_activity == AgentActivity::Idle && event.activity == AgentActivity::Thinking {
        agent.current_activity = AgentActivity::Thinking;
    }
}

fn update_agent(agent: &mut AgentState, event: &ParsedEvent) {
    agent.status = AgentStatus::Active;
    agent.current_activity = event.activity;
    agent.current_file = event.file.clone();
    agent.current_command = event.command.clone();
    agent.last_event = event.timestamp;
    if let Some(message) = &event.last_message {
        agent.last_message = Some(message.clone());
    }
    agent.tool_calls.extend(event.tool_calls.iter().cloned());
    if let Some(model) = &event.model {
        agent.model = Some(model.clone());
    }
    // Subagents keep their filename-derived name — the event's slug is the
    // parent session's slug (copied verbatim) and would be misleading.
    if !is_subagent_id(&agent.id) {
        if let Some(slug) = &event.slug {
            agent.name = slug.clone();
        } else if looks_like_session_prefix(&agent.name)
            && let Some(cwd) = &event.cwd
        {
            agent.name = cwd_basename(cwd).to_string();
        }
    }
    for file in extract_modified_files(event) {
        if !agent.files_modified.contains(&file) {
            agent.files_modified.push(file);
        }
    }
}

pub struct AgentStateManager {
    /// In the order sessions were first seen.
    agents: IndexMap<String, AgentState>,
    /// Per-agent set of assistant message ids whose usage has already been counted.
    counted_usage_ids: HashMap<String, HashSet<String>>,
    class_index: usize,
    color_index: usize,
    lifecycle: Lifecycle,
}

impl Default for AgentStateManager {
    fn default() -> Self {
        Self::new(AgentStateManagerOptions::default())
    }
}

impl AgentStateManager {
    pub fn new(opts: AgentStateManagerOptions) -> Self {
        Self {
            agents: IndexMap::new(),
            counted_usage_ids: HashMap::new(),
            class_index: 0,
            color_index: 0,
            lifecycle: Lifecycle { opts },
        }
    }

    pub fn set_liveness_oracle(&mut self, oracle: Option<Arc<dyn SessionLivenessOracle>>) {
        self.lifecycle.opts.liveness_oracle = oracle;
    }

    /// Fold one event into its session's state, creating the agent on first
    /// sight. `None` when the event changes nothing (a resume hint for a
    /// session we don't track).
    pub fn process_event(
        &mut self,
        event: &ParsedEvent,
        config_dir: &str,
        source: AgentSource,
        name_override: Option<&str>,
    ) -> Option<ProcessResult<'_>> {
        // Resume hints (last-prompt dumps) never create new agents and never
        // advance lifecycle timers — they would otherwise resurrect historical
        // sessions.
        if event.is_resume_hint {
            let agent = self.agents.get_mut(&event.session_id)?;
            if let Some(task) = &event.current_task {
                agent.current_task = Some(task.clone());
            }
            return Some(ProcessResult {
                agent,
                is_new: false,
            });
        }

        if !self.agents.contains_key(&event.session_id) {
            let agent = self.create_agent(event, config_dir, source, name_override);
            let agent = self.agents.entry(event.session_id.clone()).or_insert(agent);
            add_usage(&mut self.counted_usage_ids, agent, event);
            self.lifecycle.apply_derived_status(agent);
            apply_turn_and_error(agent, event);
            // Liveness wins over turn-end: a dead pid can't be mid-turn.
            self.lifecycle.apply_liveness_override(agent);
            return Some(ProcessResult {
                agent,
                is_new: true,
            });
        }

        let agent = self.agents.get_mut(&event.session_id)?;
        let next = station_after(agent.segment.activity, event);
        agent.segment = accrue(&mut agent.activity_ms, agent.segment, event.timestamp, next);

        if event.kind == EventKind::Task {
            apply_task_update(agent, event);
            self.lifecycle.apply_derived_status(agent);
        } else {
            update_agent(agent, event);
            add_usage(&mut self.counted_usage_ids, agent, event);
            self.lifecycle.apply_derived_status(agent);
            apply_turn_and_error(agent, event);
            self.lifecycle.apply_liveness_override(agent);
        }
        Some(ProcessResult {
            agent,
            is_new: false,
        })
    }

    /// Re-run derived status on every tracked agent. Call after the liveness
    /// oracle refreshes. Returns the ids whose status or activity changed.
    pub fn refresh_all(&mut self) -> Vec<String> {
        let mut changed = Vec::new();
        for agent in self.agents.values_mut() {
            let before = (agent.status, agent.current_activity);
            self.lifecycle.apply_derived_status(agent);
            if (agent.status, agent.current_activity) != before {
                changed.push(agent.id.clone());
            }
        }
        changed
    }

    pub fn get_agent(&self, session_id: &str) -> Option<&AgentState> {
        self.agents.get(session_id)
    }

    /// An agent to adjust in place. The lifecycle re-derives status and
    /// activity on its next pass, so this is for setting a scene, not for
    /// driving one.
    pub fn get_agent_mut(&mut self, session_id: &str) -> Option<&mut AgentState> {
        self.agents.get_mut(session_id)
    }

    pub fn len(&self) -> usize {
        self.agents.len()
    }

    pub fn is_empty(&self) -> bool {
        self.agents.is_empty()
    }

    pub fn mark_completed(&mut self, session_id: &str) {
        if let Some(agent) = self.agents.get_mut(session_id) {
            agent.status = AgentStatus::Completed;
            agent.current_activity = AgentActivity::Idle;
        }
    }

    /// Authoritative turn-end pushed by the Claude Code `Stop` hook: the main
    /// agent finished responding and is waiting for the user. Mirrors the JSONL
    /// turn-end path (only promotes an active/waiting agent, never resurrects
    /// an idle/completed one, and never touches subagents) but arrives
    /// immediately and without the inference's false positives. Does not bump
    /// `last_event` — the idle/completed timers still run off real activity.
    /// Returns true if the agent's visible state changed (so the caller can
    /// broadcast).
    pub fn mark_turn_end(&mut self, session_id: &str) -> bool {
        let Some(agent) = self.agents.get_mut(session_id) else {
            return false;
        };
        if is_subagent_id(&agent.id) {
            return false;
        }
        agent.busy = false;
        if !matches!(agent.status, AgentStatus::Active | AgentStatus::Waiting) {
            return false;
        }
        let changed =
            agent.status != AgentStatus::Waiting || agent.current_activity != AgentActivity::Idle;
        agent.status = AgentStatus::Waiting;
        agent.current_activity = AgentActivity::Idle;
        changed
    }

    /// Mark active agents as idle after the inactivity threshold. Busy agents get a longer grace.
    pub fn check_idle_agents(&mut self, threshold_ms: i64) -> Vec<String> {
        let now = now_ms();
        let opts = &self.lifecycle.opts;
        let mut idled = Vec::new();
        for agent in self.agents.values_mut() {
            if agent.status != AgentStatus::Active {
                continue;
            }
            let age = now - agent.last_event;
            if is_subagent_id(&agent.id) {
                // Subagent mid-work: stays active until the crash timeout
                // (`check_completed_agents` handles that path). No idle transition.
                if !agent.busy && age > opts.subagent_idle_threshold_ms {
                    agent.status = AgentStatus::Idle;
                    agent.current_activity = AgentActivity::Idle;
                    idled.push(agent.id.clone());
                }
                continue;
            }
            let threshold = if agent.busy {
                opts.busy_idle_grace_ms
            } else {
                threshold_ms
            };
            if age > threshold {
                agent.status = AgentStatus::Idle;
                agent.current_activity = AgentActivity::Idle;
                agent.busy = false;
                idled.push(agent.id.clone());
            }
        }
        idled
    }

    /// Transition idle agents to completed; also force-complete busy subagents past the crash timeout.
    pub fn check_completed_agents(&mut self, threshold_ms: i64) -> Vec<String> {
        let now = now_ms();
        let opts = &self.lifecycle.opts;
        let mut completed = Vec::new();
        for agent in self.agents.values_mut() {
            let age = now - agent.last_event;
            if is_subagent_id(&agent.id) {
                // Crash path: busy subagent silent past the crash timeout is presumed dead.
                if agent.status == AgentStatus::Active
                    && agent.busy
                    && age > opts.subagent_busy_completed_threshold_ms
                {
                    agent.status = AgentStatus::Completed;
                    agent.current_activity = AgentActivity::Idle;
                    agent.busy = false;
                    completed.push(agent.id.clone());
                } else if agent.status == AgentStatus::Idle
                    && age > opts.subagent_completed_threshold_ms
                {
                    agent.status = AgentStatus::Completed;
                    completed.push(agent.id.clone());
                }
                continue;
            }
            if agent.status == AgentStatus::Idle && age > threshold_ms {
                agent.status = AgentStatus::Completed;
                completed.push(agent.id.clone());
            }
        }
        completed
    }

    /// Remove completed agents older than `stale_threshold_ms`, but always
    /// keep at least `min_keep` agents (the most recent by `last_event`).
    pub fn cleanup_stale_agents(
        &mut self,
        stale_threshold_ms: i64,
        min_keep: usize,
    ) -> Vec<String> {
        let now = now_ms();
        // Candidates for removal: completed and old enough.
        let mut candidates: Vec<(String, i64)> = self
            .agents
            .values()
            .filter(|a| {
                a.status == AgentStatus::Completed && now - a.last_event > stale_threshold_ms
            })
            .map(|a| (a.id.clone(), a.last_event))
            .collect();
        if candidates.is_empty() {
            return Vec::new();
        }

        // Ensure we keep at least min_keep agents in total.
        if self.agents.len() - candidates.len() < min_keep {
            // Most recent first — those are the ones kept.
            candidates.sort_by_key(|&(_, last_event)| Reverse(last_event));
            let max_removable = self.agents.len().saturating_sub(min_keep);
            candidates.drain(..candidates.len() - max_removable);
        }

        let mut removed = Vec::new();
        for (id, _) in candidates {
            self.agents.shift_remove(&id);
            self.counted_usage_ids.remove(&id);
            removed.push(id);
        }
        removed
    }

    /// All agents, most recent `last_event` first.
    pub fn get_all(&self) -> Vec<&AgentState> {
        let mut all: Vec<&AgentState> = self.agents.values().collect();
        all.sort_by_key(|a| Reverse(a.last_event));
        all
    }

    fn next_hero_class(&mut self) -> HeroClass {
        let class = HERO_CLASSES[self.class_index % HERO_CLASSES.len()];
        self.class_index += 1;
        class
    }

    fn next_hero_color(&mut self) -> HeroColor {
        let color = HERO_COLORS[self.color_index % HERO_COLORS.len()];
        self.color_index += 1;
        color
    }

    /// Pick a color that no other currently-tracked agent with the same name
    /// owns. This keeps the name labels in the Activity Feed / Party Bar
    /// distinguishable when several Claude sessions run in the same project
    /// (they all derive the same name from slug/cwd). Falls back to the plain
    /// round-robin once every color is already in use for that name.
    fn pick_unused_color_for(&mut self, name: &str) -> HeroColor {
        let used: HashSet<HeroColor> = self
            .agents
            .values()
            .filter(|a| a.name == name)
            .map(|a| a.hero_color)
            .collect();
        for i in 0..HERO_COLORS.len() {
            let color = HERO_COLORS[(self.color_index + i) % HERO_COLORS.len()];
            if !used.contains(&color) {
                self.color_index += i + 1;
                return color;
            }
        }
        self.next_hero_color()
    }

    fn create_agent(
        &mut self,
        event: &ParsedEvent,
        config_dir: &str,
        source: AgentSource,
        name_override: Option<&str>,
    ) -> AgentState {
        let name = match name_override {
            Some(name) if !name.is_empty() => name.to_string(),
            _ => derive_agent_name(
                event.slug.as_deref(),
                event.cwd.as_deref(),
                &event.session_id,
            ),
        };
        AgentState {
            id: event.session_id.clone(),
            hero_class: self.next_hero_class(),
            hero_color: self.pick_unused_color_for(&name),
            name,
            status: AgentStatus::Active,
            current_activity: event.activity,
            current_file: event.file.clone(),
            current_command: event.command.clone(),
            token_usage: TokenUsage::default(),
            cost: 0.0,
            // Starts true and is only ever cleared: a session with no usage at
            // all has a legitimately-known cost of $0.
            cost_known: true,
            session_start: event.timestamp,
            tool_calls: event.tool_calls.clone(),
            errors: Vec::new(),
            files_modified: extract_modified_files(event),
            last_event: event.timestamp,
            last_message: event.last_message.clone(),
            last_error_at: None,
            busy: false,
            current_task: event.current_task.clone(),
            cwd: event.cwd.clone().unwrap_or_default(),
            config_dir: config_dir.to_string(),
            source,
            model: event.model.clone(),
            is_subagent: is_subagent_id(&event.session_id),
            activity_ms: ActivityMs::new(),
            segment: Segment {
                activity: station_after(AgentActivity::Idle, event),
                since: event.timestamp,
            },
        }
    }
}

/// Accumulate token usage, deduped by assistant message id. Claude writes one
/// logical assistant message as several JSONL lines (one per content block)
/// that all repeat the same `usage`; without this guard a message's tokens
/// would be counted 2-3× and the cost estimate would be wildly inflated.
fn add_usage(
    counted: &mut HashMap<String, HashSet<String>>,
    agent: &mut AgentState,
    event: &ParsedEvent,
) {
    let Some(usage) = &event.usage else {
        return;
    };
    if let Some(id) = &event.usage_message_id
        && !counted
            .entry(agent.id.clone())
            .or_default()
            .insert(id.clone())
    {
        return; // this message's usage already counted
    }
    agent.token_usage.input += usage.input;
    agent.token_usage.output += usage.output;
    agent.token_usage.cache_read += usage.cache_read;
    agent.token_usage.cache_write += usage.cache_write;

    // Price the record against the model that produced IT, not the agent's
    // current model — a session that switches mid-run (Opus → Sonnet) must bill
    // each turn at the rate that actually applied. Fall back to the agent's
    // last-known model for lines whose JSONL predates `message.model`.
    let model = event.model.as_deref().or(agent.model.as_deref());
    match cost_for(model, usage, now_ms()) {
        // An unpriced model makes the whole session total a lower bound; the
        // UI marks it so a partial figure is never read as complete.
        None => agent.cost_known = false,
        Some(cost) => agent.cost += cost,
    }
}
