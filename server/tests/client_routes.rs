//! Serving the built client from the API server (`static_files`).

use std::fs;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use axum::routing::get;
use axum::{Json, Router};
use http_body_util::BodyExt;
use pokeagent_server::static_files::client_router;
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

/// A client dir with an index page and one asset, a file
/// just outside it, and an app with an API route registered ahead of the
/// client routes.
fn setup() -> (TempDir, Router) {
    let outer = tempfile::Builder::new()
        .prefix("aq-client-")
        .tempdir()
        .unwrap();
    let dir = outer.path().join("client");
    fs::create_dir_all(dir.join("assets").join("ui")).unwrap();
    fs::write(dir.join("index.html"), "<html>village</html>").unwrap();
    fs::write(dir.join("assets").join("ui").join("box one.png"), "png").unwrap();
    // One level above the client dir, where `/../aq-outside.txt` would land.
    fs::write(outer.path().join("aq-outside.txt"), "secret").unwrap();
    let app = Router::new()
        .route(
            "/api/health",
            get(|| async { Json(json!({ "status": "ok" })) }),
        )
        .merge(client_router(dir));
    (outer, app)
}

async fn fetch(app: Router, path: &str) -> Response {
    let request = Request::builder()
        .uri(format!("http://localhost{path}"))
        .body(Body::empty())
        .unwrap();
    app.oneshot(request).await.unwrap()
}

async fn text(res: Response) -> String {
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn content_type(res: &Response) -> String {
    res.headers()
        .get(header::CONTENT_TYPE)
        .expect("a content-type")
        .to_str()
        .unwrap()
        .to_string()
}

mod register_client_routes {
    use super::*;

    #[tokio::test]
    async fn serves_index_html_at_the_root() {
        let (_outer, app) = setup();
        let res = fetch(app, "/").await;
        assert_eq!(res.status(), StatusCode::OK);
        assert!(content_type(&res).starts_with("text/html"));
        assert_eq!(text(res).await, "<html>village</html>");
    }

    #[tokio::test]
    async fn serves_files_with_percent_encoded_names() {
        let (_outer, app) = setup();
        let res = fetch(app, "/assets/ui/box%20one.png").await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(content_type(&res), "image/png");
        assert_eq!(text(res).await, "png");
    }

    #[tokio::test]
    async fn a_missing_asset_is_a_real_404_not_the_index_page() {
        let (_outer, app) = setup();
        assert_eq!(
            fetch(app, "/assets/ui/missing.png").await.status(),
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn api_routes_registered_first_still_win() {
        let (_outer, app) = setup();
        let body: Value =
            serde_json::from_str(&text(fetch(app, "/api/health").await).await).unwrap();
        assert_eq!(body, json!({ "status": "ok" }));
    }

    #[tokio::test]
    async fn an_unknown_api_path_is_not_answered_with_the_index_page() {
        let (_outer, app) = setup();
        assert_eq!(
            fetch(app, "/api/nope").await.status(),
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn refuses_to_escape_the_client_directory() {
        let (_outer, app) = setup();
        let res = fetch(app, "/..%2Faq-outside.txt").await;
        assert_ne!(text(res).await, "secret");
    }
}
