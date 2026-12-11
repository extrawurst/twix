//! A GitHub API stand-in for tests: serves on a free local port and records every request.

use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

#[derive(Debug, Clone)]
pub struct Request {
    pub method: Method,
    pub path: String,
    pub query: Option<String>,
    pub auth: Option<String>,
    pub body: Option<Value>,
}

pub type Log = Arc<Mutex<Vec<Request>>>;

/// Serves `app` and returns its base URL.
pub async fn listen(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// Answers with `respond(request, n)`, where n counts calls to this method and path from 1.
pub async fn serve(
    respond: impl Fn(&Request, usize) -> Response + Send + Sync + 'static,
) -> (String, Log) {
    let log = Log::default();
    let respond = Arc::new(respond);
    let handler = {
        let log = log.clone();
        move |method: Method, uri: Uri, headers: HeaderMap, body: String| async move {
            let r = Request {
                method,
                path: uri.path().to_string(),
                query: uri.query().map(str::to_string),
                auth: headers
                    .get("authorization")
                    .map(|v| v.to_str().unwrap().to_string()),
                body: serde_json::from_str(&body).ok(),
            };
            let n = {
                let mut log = log.lock().unwrap();
                log.push(r.clone());
                log.iter()
                    .filter(|l| l.method == r.method && l.path == r.path)
                    .count()
            };
            respond(&r, n)
        }
    };
    (listen(Router::new().fallback(handler)).await, log)
}

pub fn not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "message": "Not Found" })),
    )
        .into_response()
}

pub fn writes(log: &[Request]) -> Vec<&Request> {
    log.iter().filter(|r| r.method != Method::GET).collect()
}

/// An open PR in the TWIR repo, as GitHub answers it.
pub fn pr(number: i32) -> Value {
    json!({
        "number": number,
        "title": "Add my post",
        "html_url": format!("https://github.com/rust-lang/this-week-in-rust/pull/{number}"),
        "state": "open",
        "user": { "login": "alice" },
        "created_at": "2026-12-01T08:00:00Z",
        "merged_at": null,
        "head": { "sha": "0123456789abcdef0123456789abcdef01234567", "ref": "patch-1", "repo": null },
        "base": { "repo": { "full_name": "rust-lang/this-week-in-rust" } },
    })
}
