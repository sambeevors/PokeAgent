//! PokéAgent's server.
//!
//! Two providers poll the session logs Claude Code and Codex write
//! (`~/.claude*/projects/**/*.jsonl`, `~/.codex/sessions/**/rollout-*.jsonl`),
//! parse them into events, and fold those into one `AgentState` per session.
//! Every change is pushed to the connected dashboards over a WebSocket; an
//! HTTP API sits beside it, and — when given a client directory — the built
//! client itself, so one process on :4444 is the whole app.
//!
//! `Server::bind` then `Server::serve` runs it. The `pokeagent-server` binary
//! does that from the environment; the desktop shell does it in-process.

pub mod hooks;
pub mod parsers;
pub mod pricing;
pub mod progress;
pub mod providers;
mod routes;
pub mod session_registry;
pub mod state;
pub mod static_files;
pub mod time;
pub mod types;
pub mod watcher;
pub mod ws;

use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use std::{env, thread};

use parsers::session_parser::{EventKind, ParsedEvent};
use progress::ledger::{Ledger, default_ledger_path};
use providers::claude::{ClaudeProvider, ClaudeProviderOptions};
use providers::codex::{CodexProvider, CodexProviderOptions};
use providers::{ProviderHandlers, SessionEventsPayload, SessionStartPayload};
use session_registry::SessionRegistry;
use state::{AgentStateManager, AgentStateManagerOptions};
use time::now_ms;
use types::WsEvent;
use ws::WsHub;

pub const DEFAULT_PORT: u16 = 4444;

const IDLE_THRESHOLD_MS: i64 = 5 * 60_000; // 5 minutes without events → idle
const COMPLETED_THRESHOLD_MS: i64 = 30 * 60_000; // 30 minutes idle → completed
const STALE_THRESHOLD_MS: i64 = 2 * 60 * 60_000; // 2 hours completed → remove (keep min 5)
const SESSION_MAX_AGE_MS: i64 = 3 * 60 * 60_000; // skip JSONL files older than 3h on startup
const MIN_VISIBLE_AGENTS: usize = 5; // always keep at least 5 agents visible
// Subagents have no pidfile, so we lean on the `busy` flag (set by JSONL tool
// events, cleared by turn-end) to decide between "still working" and "finished".
// Busy subagents stay active up to the crash timeout; non-busy ones get a
// tight idle/completed sweep so the dashboard doesn't accumulate ghosts.
const SUBAGENT_IDLE_THRESHOLD_MS: i64 = 120_000; // 2 min silent, post turn-end → idle
const SUBAGENT_COMPLETED_THRESHOLD_MS: i64 = 5 * 60_000; // 5 min idle → completed
const SUBAGENT_BUSY_COMPLETED_THRESHOLD_MS: i64 = 15 * 60_000; // 15 min busy silent → presumed crashed

const LIFECYCLE_INTERVAL: Duration = Duration::from_secs(30);
const REGISTRY_INTERVAL: Duration = Duration::from_secs(10);
const LEDGER_RECORD_INTERVAL: Duration = Duration::from_secs(5); // fold station time into the ledger + broadcast
const LEDGER_SAVE_INTERVAL: Duration = Duration::from_secs(10); // write the ledger to disk if it grew

/// How the server is set up. `from_env` reads what the binary honours.
#[derive(Debug, Clone)]
pub struct Config {
    pub port: u16,
    /// The origin the dashboard is served from, allowed by CORS.
    pub client_url: String,
    /// LAN mode: listen on every interface and allow any origin, so another
    /// device can open the dashboard. Off, the server is localhost-only.
    pub lan: bool,
    /// The built client to serve from `/`, if any (`POKEAGENT_CLIENT_DIR`).
    pub client_dir: Option<PathBuf>,
    pub ledger_path: PathBuf,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            client_url: "http://localhost:4445".to_string(),
            lan: false,
            client_dir: None,
            ledger_path: default_ledger_path(),
        }
    }
}

impl Config {
    /// `PORT`, `CLIENT_URL`, `POKEAGENT_LAN`, `POKEAGENT_CLIENT_DIR` and
    /// `POKEAGENT_DATA_DIR`, each falling back to its default.
    pub fn from_env() -> Self {
        // AGENT_QUEST_LAN is the pre-rename name, still honoured so existing .env files keep working.
        let lan = env::var("POKEAGENT_LAN")
            .or_else(|_| env::var("AGENT_QUEST_LAN"))
            .unwrap_or_default();
        let defaults = Self::default();
        Self {
            port: env::var("PORT")
                .ok()
                .and_then(|p| p.parse().ok())
                .filter(|&p| p != 0)
                .unwrap_or(defaults.port),
            client_url: env::var("CLIENT_URL").unwrap_or(defaults.client_url),
            lan: matches!(lan.to_lowercase().as_str(), "1" | "true" | "yes" | "on"),
            client_dir: env::var_os("POKEAGENT_CLIENT_DIR").map(PathBuf::from),
            ledger_path: defaults.ledger_path,
        }
    }
}

/// Everything the request handlers, the providers and the timers share.
pub(crate) struct Core {
    pub state: AgentStateManager,
    pub ledger: Ledger,
    pub hub: WsHub,
    /// Every directory being watched, Claude's then Codex's (for the WS snapshot).
    pub config_dirs: Vec<String>,
    pub claude_dirs: Vec<String>,
}

pub(crate) type Shared = Arc<Mutex<Core>>;

/// A panic while the lock was held leaves the state as it was mid-update,
/// which is still the best picture of the sessions we have — keep serving it.
pub(crate) fn lock(shared: &Shared) -> MutexGuard<'_, Core> {
    shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Core {
    fn broadcast_agent_update(&self, session_id: &str) {
        if let Some(agent) = self.state.get_agent(session_id) {
            self.hub.broadcast(&WsEvent::AgentUpdate { agent });
        }
    }

    /// The activity-feed rows an event produces.
    fn broadcast_event_side_effects(&self, event: &ParsedEvent) {
        let log = |action: &str, detail: &str, timestamp: i64| {
            self.hub.broadcast(&WsEvent::ActivityLog {
                agent_id: &event.session_id,
                action,
                detail,
                timestamp,
            });
        };

        // One row per tool call.
        for tc in &event.tool_calls {
            let detail = event
                .file
                .as_deref()
                .or(event.command.as_deref())
                .unwrap_or("");
            log(&tc.name, detail, tc.timestamp);
        }

        // User prompts: the feed shows the message that kicked off the turn.
        // Skip resume hints (historical last-prompt dumps) and subagents (their
        // "prompt" is the parent's tool_use input, already visible as a Task row).
        if event.kind == EventKind::Task
            && !event.is_resume_hint
            && !event.session_id.starts_with("agent-")
            && let Some(task) = &event.current_task
        {
            log("Prompt", &ellipsize(task, 500), event.timestamp);
        }

        // The agent's text reply at turn-end. The full message lives on
        // AgentState (the Detail Panel lets the user expand it), but the feed
        // row stays compact — cap it here so scrolling the feed doesn't render
        // walls of text.
        if event.is_turn_end
            && let Some(message) = &event.last_message
        {
            log("Reply", &ellipsize(message, 300), event.timestamp);
        }
    }

    fn record_ledger(&mut self) -> Vec<types::LedgerEntry> {
        self.ledger.record(self.state.get_all(), now_ms())
    }
}

/// `text`, cut to `max` characters with an ellipsis when longer.
fn ellipsize(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text.to_string(),
    }
}

/// The shared logic every provider feeds into.
struct CoreHandlers(Shared);

impl ProviderHandlers for CoreHandlers {
    fn on_session_start(&mut self, mut payload: SessionStartPayload) {
        log::info!(
            "[Server] new session: {} ({}, {})",
            payload.session_id,
            payload.source.as_str(),
            payload.config_dir
        );
        let mut guard = lock(&self.0);
        let core = &mut *guard;
        for event in &mut payload.events {
            // Subagent JSONL lines carry the PARENT's sessionId — rekey on the
            // filename-derived id so each subagent becomes its own trainer
            // instead of being folded into the parent agent.
            event.session_id.clone_from(&payload.session_id);
            let result = core.state.process_event(
                event,
                &payload.config_dir,
                payload.source,
                payload.name_override.as_deref(),
            );
            if let Some(result) = result
                && result.is_new
            {
                core.hub.broadcast(&WsEvent::AgentNew {
                    agent: result.agent,
                });
            }
        }
        // Broadcast the final state after processing all events.
        core.broadcast_agent_update(&payload.session_id);
    }

    fn on_session_events(&mut self, mut payload: SessionEventsPayload) {
        let mut guard = lock(&self.0);
        let core = &mut *guard;
        for event in &mut payload.events {
            // See the note in `on_session_start`: rekey to the filename-derived id for subagents.
            event.session_id.clone_from(&payload.session_id);
            // `None` is a resume-hint dump: no state change.
            let Some(result) =
                core.state
                    .process_event(event, &payload.config_dir, payload.source, None)
            else {
                continue;
            };
            if result.is_new {
                core.hub.broadcast(&WsEvent::AgentNew {
                    agent: result.agent,
                });
            } else {
                core.hub.broadcast(&WsEvent::AgentUpdate {
                    agent: result.agent,
                });
            }
            core.broadcast_event_side_effects(event);
        }
    }
}

/// A server holding its port, ready to `serve`.
pub struct Server {
    config: Config,
    listeners: Vec<TcpListener>,
}

impl Server {
    /// Take the port. Fails with `AddrInUse` when something is already
    /// answering there — almost always another PokéAgent server.
    pub fn bind(config: Config) -> io::Result<Self> {
        // Something listening on every interface doesn't stop us binding
        // localhost on macOS, and we would quietly take its traffic. Ask first.
        let probe = SocketAddr::from((Ipv4Addr::LOCALHOST, config.port));
        if TcpStream::connect_timeout(&probe, Duration::from_millis(500)).is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("port {} is already in use", config.port),
            ));
        }

        let primary: IpAddr = if config.lan {
            Ipv4Addr::UNSPECIFIED.into()
        } else {
            Ipv4Addr::LOCALHOST.into()
        };
        let mut listeners = vec![TcpListener::bind((primary, config.port))?];
        // `localhost` resolves to ::1 first for some clients; answer there too
        // when the machine has IPv6.
        if let Ok(v6) = TcpListener::bind((Ipv6Addr::LOCALHOST, config.port)) {
            listeners.push(v6);
        }
        for listener in &listeners {
            listener.set_nonblocking(true)?;
        }
        Ok(Self { config, listeners })
    }

    pub fn port(&self) -> u16 {
        self.config.port
    }

    /// Replay the sessions on disk, then serve until `shutdown` resolves. The
    /// ledger is written before this returns.
    pub async fn serve(self, shutdown: impl Future<Output = ()>) -> io::Result<()> {
        let Self { config, listeners } = self;
        let port = config.port;

        let registry = Arc::new(SessionRegistry::new(Vec::new()));
        let mut ledger = Ledger::new(config.ledger_path.clone());
        ledger.load();
        let shared: Shared = Arc::new(Mutex::new(Core {
            state: AgentStateManager::new(AgentStateManagerOptions {
                idle_threshold_ms: IDLE_THRESHOLD_MS,
                completed_threshold_ms: COMPLETED_THRESHOLD_MS,
                subagent_idle_threshold_ms: SUBAGENT_IDLE_THRESHOLD_MS,
                subagent_completed_threshold_ms: SUBAGENT_COMPLETED_THRESHOLD_MS,
                subagent_busy_completed_threshold_ms: SUBAGENT_BUSY_COMPLETED_THRESHOLD_MS,
                liveness_oracle: Some(registry.clone()),
                ..AgentStateManagerOptions::default()
            }),
            ledger,
            hub: WsHub::default(),
            config_dirs: Vec::new(),
            claude_dirs: Vec::new(),
        }));

        log::info!(
            "[Server] CORS config {{ LAN_ENABLED: {}, CLIENT_URL: {} }}",
            config.lan,
            config.client_url
        );

        // Start both providers before accepting connections, so the very first
        // client's snapshot already carries the discovered config dirs (instead
        // of racing the discovery and incorrectly reporting "no agent CLI
        // install"). Connections made meanwhile wait in the listen backlog.
        let (claude, codex) = {
            let shared = shared.clone();
            let registry = registry.clone();
            tokio::task::spawn_blocking(move || prime(&shared, &registry))
                .await
                .map_err(io::Error::other)?
        };

        let stop = Arc::new(AtomicBool::new(false));
        spawn_provider_loops(claude, codex, shared.clone(), stop.clone());
        let timers = spawn_timers(shared.clone(), registry);

        log::info!("[Server] PokéAgent server running on http://localhost:{port}");
        log::info!("[Server] WebSocket endpoint: ws://localhost:{port}/ws");
        log::info!("[Server] Health check: http://localhost:{port}/api/health");
        if config.lan {
            log_lan_addresses(port);
        }

        let router = routes::router(shared.clone(), &config);
        let mut servers = tokio::task::JoinSet::new();
        for listener in listeners {
            let listener = tokio::net::TcpListener::from_std(listener)?;
            let router = router.clone();
            servers.spawn(async move { axum::serve(listener, router).await });
        }

        tokio::select! {
            () = shutdown => {}
            Some(ended) = servers.join_next() => {
                log::error!("[Server] listener stopped: {ended:?}");
            }
        }

        stop.store(true, Ordering::Relaxed);
        servers.abort_all();
        for timer in timers {
            timer.abort();
        }
        let mut core = lock(&shared);
        core.hub.disconnect_all();
        core.record_ledger();
        core.ledger.save();
        log::info!("[Server] stopped");
        Ok(())
    }
}

/// Discover the installs, replay what is on disk, and settle every session's
/// status against the live pids.
fn prime(shared: &Shared, registry: &SessionRegistry) -> (ClaudeProvider, CodexProvider) {
    let mut handlers = CoreHandlers(shared.clone());
    let mut claude = ClaudeProvider::new(ClaudeProviderOptions {
        claude_dirs: Vec::new(),
        max_age_ms: Some(SESSION_MAX_AGE_MS),
    });
    let mut codex = CodexProvider::new(CodexProviderOptions {
        codex_root: None,
        max_age_ms: Some(SESSION_MAX_AGE_MS),
    });
    claude.start(&mut handlers);
    codex.start(&mut handlers);

    let claude_dirs = claude.config_dirs().to_vec();
    let config_dirs: Vec<String> = claude_dirs
        .iter()
        .cloned()
        .chain(codex.config_dirs())
        .collect();
    // If neither provider found anything on disk, emit a single aggregated
    // warning so the user sees one clear diagnostic line instead of
    // per-provider chatter. The client banner shows the equivalent message.
    if config_dirs.is_empty() {
        log::warn!(
            "[Server] WARNING: no Claude Code or Codex install detected. Start a session with either to see heroes here."
        );
    }

    // Seed the liveness registry with the config dirs the watcher just
    // discovered, and scan before the first WS snapshot so it can already
    // filter out phantom sessions.
    registry.set_config_dirs(&claude_dirs);
    registry.scan();
    log::info!(
        "[SessionRegistry] live session ids: {}",
        registry.snapshot().len()
    );

    let mut core = lock(shared);
    core.claude_dirs = claude_dirs;
    core.config_dirs = config_dirs;
    // The replay above ran before the registry knew which pids are alive, so
    // sessions whose process is gone still read as waiting. Settle them now —
    // before the ledger's first record, which would otherwise credit those
    // dead sessions an open segment of idle time they never spent.
    core.state.refresh_all();
    drop(core);

    (claude, codex)
}

/// Each provider polls on a thread of its own: a scan is all blocking file IO.
fn spawn_provider_loops(
    mut claude: ClaudeProvider,
    mut codex: CodexProvider,
    shared: Shared,
    stop: Arc<AtomicBool>,
) {
    let poll =
        |name: &str, interval_ms: u64, stop: Arc<AtomicBool>, mut scan: Box<dyn FnMut() + Send>| {
            let spawned = thread::Builder::new()
                .name(name.to_string())
                .spawn(move || {
                    loop {
                        thread::sleep(Duration::from_millis(interval_ms));
                        if stop.load(Ordering::Relaxed) {
                            return;
                        }
                        scan();
                    }
                });
            if let Err(err) = spawned {
                log::error!("[Server] could not start {name}: {err}");
            }
        };

    let mut handlers = CoreHandlers(shared.clone());
    poll(
        "claude-provider",
        ClaudeProvider::POLL_INTERVAL_MS,
        stop.clone(),
        Box::new(move || claude.scan(&mut handlers)),
    );
    let mut handlers = CoreHandlers(shared);
    poll(
        "codex-provider",
        CodexProvider::SCAN_INTERVAL_MS,
        stop,
        Box::new(move || codex.scan(&mut handlers)),
    );
}

fn spawn_timers(
    shared: Shared,
    registry: Arc<SessionRegistry>,
) -> Vec<tokio::task::JoinHandle<()>> {
    /// Run `tick` every `period`, starting one period from now.
    fn every(
        period: Duration,
        mut tick: impl FnMut() + Send + 'static,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut interval =
                tokio::time::interval_at(tokio::time::Instant::now() + period, period);
            loop {
                interval.tick().await;
                tick();
            }
        })
    }

    // Lifecycle: active → idle (5m) → completed (30m) → removed (2h, keep min 5).
    let lifecycle = every(LIFECYCLE_INTERVAL, {
        let shared = shared.clone();
        move || {
            let mut guard = lock(&shared);
            let core = &mut *guard;
            // Phase 1: active → idle (5 min without events)
            for session_id in core.state.check_idle_agents(IDLE_THRESHOLD_MS) {
                core.broadcast_agent_update(&session_id);
            }
            // Phase 2: idle → completed (30 min without events)
            for session_id in core.state.check_completed_agents(COMPLETED_THRESHOLD_MS) {
                core.broadcast_agent_update(&session_id);
            }
            // Phase 3: remove completed agents older than 2h (always keep at least 5)
            let removed = core
                .state
                .cleanup_stale_agents(STALE_THRESHOLD_MS, MIN_VISIBLE_AGENTS);
            for session_id in &removed {
                core.hub
                    .broadcast(&WsEvent::AgentComplete { id: session_id });
            }
            if !removed.is_empty() {
                log::info!("[Server] cleaned up {} stale agent(s)", removed.len());
            }
        }
    });

    // Every time the registry refreshes, re-derive every agent's status so
    // that sessions that just died get demoted to `completed`, and resumed
    // pids come back into view without waiting for the next JSONL event.
    let liveness = {
        let shared = shared.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval_at(
                tokio::time::Instant::now() + REGISTRY_INTERVAL,
                REGISTRY_INTERVAL,
            );
            loop {
                interval.tick().await;
                let registry = registry.clone();
                if let Err(err) = tokio::task::spawn_blocking(move || registry.scan()).await {
                    log::error!("[SessionRegistry] scan error: {err}");
                }
                let mut guard = lock(&shared);
                let core = &mut *guard;
                for session_id in core.state.refresh_all() {
                    core.broadcast_agent_update(&session_id);
                }
            }
        })
    };

    // Station ledger: the town's item and XP tallies, kept past each session.
    // Recording on a timer rather than per event keeps a burst of tool calls
    // from flooding the socket; a client projects the open segment between pushes.
    let record = every(LEDGER_RECORD_INTERVAL, {
        let shared = shared.clone();
        move || {
            let mut core = lock(&shared);
            let changed = core.record_ledger();
            if !changed.is_empty() {
                core.hub
                    .broadcast(&WsEvent::LedgerUpdate { entries: &changed });
            }
        }
    });
    let save = every(LEDGER_SAVE_INTERVAL, move || lock(&shared).ledger.save());

    vec![lifecycle, liveness, record, save]
}

/// IPv4 addresses bound to non-loopback, non-link-local interfaces.
fn lan_addresses() -> Vec<Ipv4Addr> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|iface| match iface.ip() {
            IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_link_local() => Some(ip),
            _ => None,
        })
        .collect()
}

fn log_lan_addresses(port: u16) {
    let ips = lan_addresses();
    if ips.is_empty() {
        log::info!("[Server] LAN mode enabled but no non-internal IPv4 interfaces found.");
        return;
    }
    log::info!("[Server] LAN mode enabled — reachable from other devices at:");
    for ip in ips {
        log::info!("[Server]   http://{ip}:{port} (API)  |  http://{ip}:4445 (UI)");
    }
    log::info!(
        "[Server] If this is the first time, macOS will prompt to allow incoming connections — click Allow."
    );
}
