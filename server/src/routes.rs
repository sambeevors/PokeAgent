//! The HTTP API, the WebSocket endpoint and — when a client directory is
//! configured — the client itself.

use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::{Method, StatusCode, Uri};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, post};
use serde_json::{Value, json};
use tower_http::cors::{AllowHeaders, AllowOrigin, CorsLayer};

use crate::hooks::{hook_status, install_hook, uninstall_hook};
use crate::types::WsEvent;
use crate::{Config, Shared, lock, static_files};

#[derive(Clone)]
struct App {
    shared: Shared,
    /// The URL we register in settings.json and receive hook events on.
    hook_url: Arc<str>,
    client_root: Option<Arc<PathBuf>>,
}

pub(crate) fn router(shared: Shared, config: &Config) -> Router {
    let app = App {
        shared,
        hook_url: format!("http://localhost:{}/api/hooks/claude", config.port).into(),
        client_root: config
            .client_dir
            .as_deref()
            .map(|dir| Arc::new(static_files::resolve_root(dir))),
    };

    // In LAN mode we reflect any origin (the client is served from the host's
    // LAN IP which we can't know in advance). Otherwise we stick to the
    // configured CLIENT_URL for a tight localhost-only default.
    let origin = match config.client_url.parse() {
        Ok(client_url) if !config.lan => AllowOrigin::exact(client_url),
        _ => AllowOrigin::mirror_request(),
    };
    let cors = CorsLayer::new()
        .allow_origin(origin)
        .allow_methods([
            Method::GET,
            Method::HEAD,
            Method::PUT,
            Method::POST,
            Method::DELETE,
            Method::PATCH,
        ])
        .allow_headers(AllowHeaders::mirror_request());

    Router::new()
        .route("/api/health", get(health))
        .route("/api/agents", get(agents))
        .route("/api/hooks/claude", post(claude_hook))
        .route("/api/hooks/status", get(hooks_status))
        .route("/api/hooks/install", post(hooks_install))
        .route("/api/hooks/uninstall", post(hooks_uninstall))
        .route("/ws", get(ws_upgrade))
        // Catch-all for the client, after every API route.
        .fallback(client)
        .layer(cors)
        .with_state(app)
}

async fn health(State(app): State<App>) -> Json<Value> {
    let core = lock(&app.shared);
    Json(json!({ "status": "ok", "agents": core.state.len(), "clients": core.hub.client_count() }))
}

async fn agents(State(app): State<App>) -> Json<Value> {
    Json(json!(lock(&app.shared).state.get_all()))
}

// The optional Claude Code lifecycle-hook integration (Claude-only — Codex has
// no hooks). Provides authoritative, low-latency turn-end signals and an
// opt-in installer that writes the hook into each Claude settings.json on
// request:
//   - POST /api/hooks/claude      receives `Stop` events → authoritative turn-end
//   - GET  /api/hooks/status      reports whether our hook is installed per dir
//   - POST /api/hooks/install     writes our `Stop` hook into each settings.json
//   - POST /api/hooks/uninstall   removes it again
//
// The integration is entirely opt-in: with no hook installed the app keeps
// working off file-watching, so existing installs are unaffected.

async fn claude_hook(State(app): State<App>, body: Bytes) -> Response {
    let body = match serde_json::from_slice::<Value>(&body) {
        Ok(body) if body.is_object() || body.is_array() => body,
        _ => return (StatusCode::BAD_REQUEST, Json(json!({ "ok": false }))).into_response(),
    };
    let field = |key: &str| body.get(key).and_then(Value::as_str).unwrap_or("");

    // Only the main-agent `Stop` event drives state. SubagentStop (and anything
    // else) is accepted with 200 but ignored: subagents never notify, and the
    // file watcher already manages their lifecycle.
    let session_id = field("session_id");
    if field("hook_event_name") == "Stop" && !session_id.is_empty() {
        let mut core = lock(&app.shared);
        if core.state.mark_turn_end(session_id) {
            core.broadcast_agent_update(session_id);
        }
    }
    Json(json!({ "ok": true })).into_response()
}

fn claude_dirs(app: &App) -> Vec<String> {
    lock(&app.shared).claude_dirs.clone()
}

/// Run blocking settings.json IO off the async workers.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, StatusCode> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

async fn hooks_status(State(app): State<App>) -> Result<Json<Value>, StatusCode> {
    let config_dirs = claude_dirs(&app);
    let entries = {
        let config_dirs = config_dirs.clone();
        blocking(move || hook_status(&config_dirs)).await?
    };
    Ok(Json(json!({
        "hookUrl": &*app.hook_url,
        "configDirs": config_dirs,
        // "Installed" only when every Claude dir has it; "partial" when some do.
        "installed": !entries.is_empty() && entries.iter().all(|e| e.installed),
        "anyInstalled": entries.iter().any(|e| e.installed),
        "entries": entries,
    })))
}

async fn hooks_install(State(app): State<App>) -> Result<Json<Value>, StatusCode> {
    let config_dirs = claude_dirs(&app);
    let hook_url = app.hook_url.clone();
    let results = blocking(move || install_hook(&config_dirs, &hook_url)).await?;
    Ok(Json(
        json!({ "ok": results.iter().all(|r| r.error.is_none()), "results": results }),
    ))
}

async fn hooks_uninstall(State(app): State<App>) -> Result<Json<Value>, StatusCode> {
    let config_dirs = claude_dirs(&app);
    let results = blocking(move || uninstall_hook(&config_dirs)).await?;
    Ok(Json(
        json!({ "ok": results.iter().all(|r| r.error.is_none()), "results": results }),
    ))
}

async fn client(State(app): State<App>, method: Method, uri: Uri) -> Response {
    match &app.client_root {
        Some(root) => static_files::serve_client(root, &method, &uri).await,
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn ws_upgrade(State(app): State<App>, upgrade: WebSocketUpgrade) -> Response {
    upgrade.on_upgrade(move |socket| ws_client(socket, app.shared))
}

/// One dashboard: the snapshot, then every broadcast until it goes away.
async fn ws_client(mut socket: WebSocket, shared: Shared) {
    let (id, mut outbox) = {
        let mut guard = lock(&shared);
        let core = &mut *guard;
        core.record_ledger();
        let snapshot = WsEvent::Snapshot {
            agents: &core.state.get_all(),
            config_dirs: &core.config_dirs,
            ledger: core.ledger.all(),
        };
        core.hub.connect(&snapshot)
    };

    loop {
        tokio::select! {
            outgoing = outbox.recv() => match outgoing {
                Some(data) => {
                    if socket.send(Message::Text(data)).await.is_err() {
                        break;
                    }
                }
                // The hub dropped us: the server is shutting down.
                None => break,
            },
            // Client-to-server messages aren't needed; only the close matters.
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => {}
            },
        }
    }

    lock(&shared).hub.disconnect(id);
}
