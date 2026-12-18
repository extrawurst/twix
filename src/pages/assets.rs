use axum::{
    extract::Path,
    http::{StatusCode, Uri, header},
    response::{IntoResponse, Response},
};

const CSS: &[u8] = include_bytes!("../../static/app.css");
const JS: &[u8] = include_bytes!("../../static/app.js");

/// Content hashes for `app.css?v=…`/`app.js?v=…`, so a deploy busts browser caches immediately.
pub const CSS_VERSION: u64 = fnv1a(CSS);
pub const JS_VERSION: u64 = fnv1a(JS);

pub const fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    let mut i = 0;
    while i < bytes.len() {
        hash = (hash ^ bytes[i] as u64).wrapping_mul(0x0100_0000_01b3);
        i += 1;
    }
    hash
}

// Embedded so the image stays a single binary.
const FILES: &[(&str, &str, &[u8])] = &[
    ("app.css", "text/css", CSS),
    ("app.js", "text/javascript", JS),
    (
        "logo.png",
        "image/png",
        include_bytes!("../../static/logo.png"),
    ),
];

pub async fn serve(Path(path): Path<String>, uri: Uri) -> Response {
    // Versioned URLs never change content; unversioned ones must be revalidated.
    let cache = if uri.query().is_some_and(|q| q.starts_with("v=")) {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    match FILES.iter().find(|(p, ..)| *p == path) {
        Some((_, mime, body)) => (
            [
                (header::CONTENT_TYPE, *mime),
                (header::CACHE_CONTROL, cache),
            ],
            *body,
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}
