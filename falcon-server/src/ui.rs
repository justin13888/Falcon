//! Ops UI: the minimal first-party status/live-view/diagnostics page
//! ([server/ops-ui](../../docs/server/ops-ui.md), architecture.md D8).
//!
//! Four embedded assets, zero build step: the page is vanilla JS plus a
//! vendored, version-pinned `hls.min.js` (no CDN — surveillance servers are
//! often LAN-only or air-gapped). Served under `/ui`, mounted by the
//! composition root only when `server.enable_ui` (404 when disabled,
//! api/http.md D3).

use axum::Router;
use axum::http::header;
use axum::response::IntoResponse;
use axum::routing::get;

const INDEX_HTML: &str = include_str!("../ui/index.html");
const APP_JS: &str = include_str!("../ui/app.js");
const STYLE_CSS: &str = include_str!("../ui/style.css");
/// hls.js 1.6.16 minified build, vendored (provenance pinned in
/// docs/server/ops-ui.md: version, source URL, SHA-256).
const HLS_JS: &[u8] = include_bytes!("../ui/hls.min.js");

/// Router for the `/ui` surface. Stateless; assets are compiled in.
pub(crate) fn ui_router() -> Router {
    Router::new()
        .route(
            "/ui",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                    INDEX_HTML,
                )
            }),
        )
        .route(
            "/ui/app.js",
            get(|| async { ([(header::CONTENT_TYPE, "text/javascript")], APP_JS) }),
        )
        .route(
            "/ui/style.css",
            get(|| async { ([(header::CONTENT_TYPE, "text/css")], STYLE_CSS) }),
        )
        .route(
            "/ui/hls.min.js",
            get(|| async {
                (
                    [
                        (header::CONTENT_TYPE, "text/javascript"),
                        // The vendored player only changes with a binary
                        // release; let browsers cache it for a day.
                        (header::CACHE_CONTROL, "max-age=86400"),
                    ],
                    HLS_JS,
                )
                    .into_response()
            }),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assets_are_embedded_and_reference_each_other() {
        assert!(INDEX_HTML.contains("/ui/app.js"));
        assert!(INDEX_HTML.contains("/ui/style.css"));
        assert!(INDEX_HTML.contains("/ui/hls.min.js"));
        assert!(!HLS_JS.is_empty());
    }

    #[test]
    fn router_builds() {
        let _ = ui_router();
    }
}
