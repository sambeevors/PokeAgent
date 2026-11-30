//! Serves the built client (`client/dist`) from the API server, so a single
//! process on :4444 is the whole app. The desktop shell relies on this — it
//! has no Vite dev server — and loading the UI from the API's own origin means
//! `config.ts` resolves the server to itself with no build-time URL baked in.
//!
//! Opt-in via `POKEAGENT_CLIENT_DIR`; `bun start` keeps using Vite on :4445.
//!
//! A missing `/assets/...` file is a real 404 rather than the index page, for
//! the same reason `strictAssets404` exists in the Vite config: Phaser would
//! otherwise accept HTML as a loaded texture and render a map without tiles.

use std::path::{Component, Path, PathBuf};

use axum::Router;
use axum::body::Body;
use axum::http::{Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};

/// A router whose every unmatched GET is answered from `client_dir`.
pub fn client_router(client_dir: impl Into<PathBuf>) -> Router {
    let root = resolve_root(&client_dir.into());
    Router::new().fallback(move |method: Method, uri: Uri| {
        let root = root.clone();
        async move { serve_client(&root, &method, &uri).await }
    })
}

/// The client directory as an absolute, normalised path.
pub fn resolve_root(client_dir: &Path) -> PathBuf {
    normalize(&std::path::absolute(client_dir).unwrap_or_else(|_| client_dir.to_path_buf()))
}

/// Answer one request from the client directory `root` (as `resolve_root` gives it).
pub async fn serve_client(root: &Path, method: &Method, uri: &Uri) -> Response {
    if method != Method::GET && method != Method::HEAD {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(pathname) = percent_decode(uri.path()) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if pathname.starts_with("/api/") {
        return StatusCode::NOT_FOUND.into_response();
    }

    let target = normalize(&root.join(pathname.trim_start_matches('/')));
    // Refuse anything that resolves outside the client directory (`..`).
    if !target.starts_with(root) {
        return StatusCode::NOT_FOUND.into_response();
    }

    if pathname != "/"
        && tokio::fs::metadata(&target)
            .await
            .is_ok_and(|m| m.is_file())
    {
        return serve(&target).await;
    }
    if pathname.starts_with("/assets/") {
        return StatusCode::NOT_FOUND.into_response();
    }
    serve(&root.join("index.html")).await
}

async fn serve(path: &Path) -> Response {
    let Ok(bytes) = tokio::fs::read(path).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    (
        [(header::CONTENT_TYPE, content_type(path))],
        Body::from(bytes),
    )
        .into_response()
}

/// The browser refuses to run a module script without a MIME type, so every
/// response carries one.
fn content_type(path: &Path) -> String {
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    if mime.type_() == "text" || mime.essence_str() == "application/json" {
        format!("{}; charset=utf-8", mime.essence_str())
    } else {
        mime.essence_str().to_string()
    }
}

/// Resolve `.` and `..` without touching the filesystem.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// Decode `%XX` escapes. `None` for a malformed escape or bytes that aren't UTF-8.
fn percent_decode(path: &str) -> Option<String> {
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}
