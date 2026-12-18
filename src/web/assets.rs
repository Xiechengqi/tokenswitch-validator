//! Embedded static assets (PLAN §4.3: `include_bytes!` — one binary, no
//! asset directory). Content is immutable per binary version, and templates
//! stamp `?v={crate-version}` onto URLs, so responses carry an aggressive
//! cache lifetime plus a content-hash ETag for correctness.

use std::sync::OnceLock;

use axum::{
    extract::Path,
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};

fn content_hash(bytes: &[u8]) -> &'static str {
    static CACHE: OnceLock<std::sync::Mutex<std::collections::HashMap<Vec<u8>, String>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    if let Ok(mut map) = cache.lock() {
        if let Some(hit) = map.get(bytes) {
            // Leak the small string once: it is bounded by the handful of
            // embedded assets in the binary.
            return Box::leak(hit.clone().into_boxed_str());
        }
        let hash = crate::util::sha256_hex(bytes).chars().take(16).collect::<String>();
        map.insert(bytes.to_vec(), hash.clone());
        return Box::leak(hash.into_boxed_str());
    }
    ""
}

struct Asset {
    bytes: &'static [u8],
    content_type: &'static str,
}

fn lookup(path: &str) -> Option<Asset> {
    let path = path.trim_start_matches('/');
    let (bytes, content_type): (&[u8], &str) = match path {
        "style.css" => (
            include_bytes!("../../assets/style.css").as_slice(),
            "text/css; charset=utf-8",
        ),
        "app.js" => (
            include_bytes!("../../assets/app.js").as_slice(),
            "text/javascript; charset=utf-8",
        ),
        "htmx.min.js" => (
            include_bytes!("../../assets/htmx.min.js").as_slice(),
            "text/javascript; charset=utf-8",
        ),
        "favicon.svg" => (
            include_bytes!("../../assets/favicon.svg").as_slice(),
            "image/svg+xml",
        ),
        "icons/claude-code.svg" => (
            include_bytes!("../../assets/icons/claude-code.svg").as_slice(),
            "image/svg+xml",
        ),
        "icons/codebuddy.svg" => (
            include_bytes!("../../assets/icons/codebuddy.svg").as_slice(),
            "image/svg+xml",
        ),
        "icons/codex.svg" => (
            include_bytes!("../../assets/icons/codex.svg").as_slice(),
            "image/svg+xml",
        ),
        "icons/devin.svg" => (
            include_bytes!("../../assets/icons/devin.svg").as_slice(),
            "image/svg+xml",
        ),
        "icons/workbuddy.svg" => (
            include_bytes!("../../assets/icons/workbuddy.svg").as_slice(),
            "image/svg+xml",
        ),
        _ => return None,
    };
    Some(Asset { bytes, content_type })
}

fn asset_response(asset: Asset, request_headers: &HeaderMap) -> Response {
    let etag = format!("\"{}\"", content_hash(asset.bytes));
    let mut headers = vec![
        (header::CONTENT_TYPE, asset.content_type.to_string()),
        (header::CACHE_CONTROL, "public, max-age=3600".to_string()),
        (header::ETAG, etag.clone()),
    ];
    let not_modified = request_headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim() == etag)
        .unwrap_or(false);
    if not_modified {
        let mut response = StatusCode::NOT_MODIFIED.into_response();
        for (k, v) in headers {
            if let (Ok(name), Ok(value)) = (header::HeaderName::try_from(k.as_str()), HeaderValue::from_str(&v)) {
                response.headers_mut().insert(name, value);
            }
        }
        return response;
    }
    let mut response = asset.bytes.into_response();
    for (k, v) in headers.drain(..) {
        if let (Ok(name), Ok(value)) = (header::HeaderName::try_from(k.as_str()), HeaderValue::from_str(&v)) {
            response.headers_mut().insert(name, value);
        }
    }
    response
}

pub(crate) async fn serve(Path(path): Path<String>, headers: HeaderMap) -> Response {
    // No traversal possible: lookup is an exact-match table, never a join.
    match lookup(&path) {
        Some(asset) => asset_response(asset, &headers),
        None => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

pub(crate) async fn favicon(headers: HeaderMap) -> Response {
    match lookup("favicon.svg") {
        Some(asset) => asset_response(asset, &headers),
        None => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}
