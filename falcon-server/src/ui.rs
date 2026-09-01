//! Web frontend: the Vite + Svelte + TypeScript bundle, embedded
//! ([server/ops-ui](../../docs/server/ops-ui.md), architecture.md D8).
//!
//! The committed production build under `falcon-server/ui/dist/` is compiled
//! into the binary (`include_dir!` for the asset tree, `include_str!` for the
//! app shell), so `cargo build` needs no node toolchain and the runtime does
//! no file reads — CI rebuilds the bundle and fails on drift. Served under
//! `/ui`, mounted by the composition root only when `server.enable_ui` (404
//! when disabled, api/http.md D3).
//!
//! Three properties are pinned here:
//!
//! - **SPA fallback**: any unmatched `GET /ui/*` returns the app shell with
//!   `200`, which is what lets client-side routes — critically
//!   `/ui/auth/callback`, the PKCE redirect target — resolve on a hard
//!   reload. No axum handler parses an authorization code; Falcon stays a
//!   pure resource server (api/auth.md D5).
//! - **Static frontend configuration**: the shell's `falcon-config` meta
//!   placeholder is substituted once at router construction with HTML-escaped
//!   JSON (`authEnabled`, `issuer`, `audience`, `clientId`) — the three
//!   pieces the browser PKCE flow needs, none of them secret.
//! - **Content-Security-Policy**: self-only plus exactly what the app needs —
//!   `blob:` workers/media for hls.js, same-origin websockets for GraphQL
//!   subscriptions, and the configured OIDC issuer for the token exchange and
//!   the silent-renew iframe.

use std::sync::Arc;

use axum::Router;
use axum::extract::Path;
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use falcon_core::{AuthConfig, BuildInfo};
use include_dir::{Dir, include_dir};

/// The committed Vite build output (docs/server/ops-ui.md "Build and
/// embedding"). `vendor/hls.min.js` — hls.js 1.6.16, SHA-256 pinned in
/// ops-ui.md — is copied into it byte-identical by the build.
static UI_DIST: Dir<'static> = include_dir!("$CARGO_MANIFEST_DIR/ui/dist");

/// The raw app shell. Embedded via `include_str!` (not looked up in
/// [`UI_DIST`]) so a dist tree missing its `index.html` is a compile error,
/// not a runtime panic.
const SHELL_TEMPLATE: &str = include_str!("../ui/dist/index.html");

/// Placeholder in the shell's `falcon-config` meta tag, substituted at
/// router construction.
const CONFIG_PLACEHOLDER: &str = "__FALCON_UI_CONFIG__";

/// Rendered shell + response headers, computed once (config is immutable for
/// the process lifetime).
struct Shell {
    html: String,
    csp: String,
}

/// Router for the `/ui` surface. Stateless beyond the pre-rendered shell;
/// assets are compiled in.
pub(crate) fn ui_router(auth: &AuthConfig) -> Router {
    let shell = Arc::new(Shell {
        html: render_shell(SHELL_TEMPLATE, auth),
        csp: content_security_policy(auth),
    });
    let root_shell = shell.clone();
    let slash_shell = shell.clone();
    Router::new()
        .route(
            "/ui",
            get(move || {
                let shell = root_shell.clone();
                async move { shell_response(&shell) }
            }),
        )
        // axum wildcards require a non-empty remainder, so `/ui/` needs its
        // own route to stay inside the "/ui and below" fallback contract.
        .route(
            "/ui/",
            get(move || {
                let shell = slash_shell.clone();
                async move { shell_response(&shell) }
            }),
        )
        .route(
            "/ui/{*path}",
            get(move |Path(path): Path<String>| {
                let shell = shell.clone();
                async move { serve_path(&path, &shell) }
            }),
        )
}

/// Serve one `/ui/{path}` request: a real embedded asset when the path names
/// one, the app shell for everything else (the SPA fallback, ops-ui.md).
fn serve_path(path: &str, shell: &Shell) -> Response {
    // `index.html` holds the unsubstituted placeholder — serve the rendered
    // shell for it, never the raw file.
    if path == "index.html" {
        return shell_response(shell);
    }
    match UI_DIST.get_file(path) {
        Some(file) => {
            // Hashed bundle assets are immutable by construction; the
            // version-pinned (but unhashed) vendored player only changes with
            // a binary release, so a day of browser caching is safe.
            let cache = if path.starts_with("assets/") {
                "max-age=31536000, immutable"
            } else if path == "hls.min.js" {
                "max-age=86400"
            } else {
                "no-cache"
            };
            (
                [
                    (header::CONTENT_TYPE, content_type_for(path)),
                    (header::CACHE_CONTROL, cache),
                ],
                file.contents(),
            )
                .into_response()
        }
        None => shell_response(shell),
    }
}

/// The app shell: `200`, no-cache (it embeds per-deployment config and
/// hashed asset URLs), with the Content-Security-Policy header.
fn shell_response(shell: &Shell) -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
            (header::CONTENT_SECURITY_POLICY, shell.csp.as_str()),
        ],
        shell.html.clone(),
    )
        .into_response()
}

/// Substitute the `falcon-config` placeholder with HTML-escaped JSON: the
/// static configuration the PKCE flow needs (ops-ui.md "Auth: browser
/// PKCE"), plus the build identity behind the footer's AGPL-3.0 source
/// offer. Under dev-noauth the frontend sees `authEnabled: false` and skips
/// login entirely.
///
/// The build identity is injected rather than fetched so the offer renders
/// on the very first paint, before any request could fail or be refused:
/// licence section 13 is owed to every network user, including one who
/// never authenticates.
fn render_shell(template: &str, auth: &AuthConfig) -> String {
    let build = BuildInfo::current();
    let config = serde_json::json!({
        "authEnabled": auth.enabled,
        "issuer": auth.issuer.as_ref().map(url::Url::as_str),
        "audience": auth.audience,
        "clientId": auth.browser_client_id,
        "version": build.version,
        "revision": build.revision,
        "license": build.license,
        "sourceUrl": build.source_url,
    });
    template.replace(CONFIG_PLACEHOLDER, &escape_attribute(&config.to_string()))
}

/// Minimal HTML attribute escaping for the injected JSON. The values are
/// operator configuration, not user input, but the shell must stay
/// well-formed for any legal URL/audience string.
fn escape_attribute(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// Build the UI's Content-Security-Policy (ops-ui.md "Serving").
///
/// Baseline is self-only — no CDN, no external host, matching the vendored
/// asset discipline. The additions, each load-bearing:
///
/// - `worker-src blob:` + `media-src blob:`: hls.js spawns its demuxer
///   worker from a blob URL and attaches MediaSource objects as blob: media
///   URLs.
/// - `connect-src ws: wss:`: the same-origin GraphQL WebSocket (scheme-only
///   sources — the host is same-origin by A1; older UAs do not cover ws
///   under 'self').
/// - the issuer origin in `connect-src` (discovery + token exchange from the
///   browser, auth.md flow §1/§5) and `frame-src` (the `prompt=none`
///   silent-renew iframe). Only present when auth is enabled and an issuer
///   is configured.
fn content_security_policy(auth: &AuthConfig) -> String {
    let issuer_origin = auth
        .enabled
        .then_some(auth.issuer.as_ref())
        .flatten()
        .map(|u| u.origin().ascii_serialization());
    let issuer = issuer_origin
        .as_deref()
        .map_or_else(String::new, |o| format!(" {o}"));
    format!(
        "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; \
         media-src 'self' blob:; worker-src 'self' blob:; connect-src 'self' ws: wss:{issuer}; \
         frame-src 'self'{issuer}; object-src 'none'; base-uri 'self'; form-action 'self'; \
         frame-ancestors 'self'"
    )
}

/// Content type by extension for the embedded asset tree. Only extensions
/// the Vite build can actually emit; anything unknown is served as bytes.
fn content_type_for(path: &str) -> &'static str {
    match path.rsplit_once('.').map(|(_, ext)| ext) {
        Some("html") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "text/javascript",
        Some("css") => "text/css",
        Some("json" | "map" | "webmanifest") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use axum::body::Body;
    use axum::http::{HeaderMap, Request, StatusCode};
    use tower::ServiceExt as _;

    use super::*;

    fn auth_config(enabled: bool, issuer: Option<&str>) -> AuthConfig {
        AuthConfig {
            enabled,
            issuer: issuer.map(|u| url::Url::parse(u).unwrap()),
            audience: enabled.then(|| "falcon".to_string()),
            ..AuthConfig::default()
        }
    }

    async fn get_response(router: Router, uri: &str) -> (StatusCode, HeaderMap, Vec<u8>) {
        let resp = router
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec();
        (status, headers, body)
    }

    fn header(headers: &HeaderMap, name: header::HeaderName) -> &str {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
    }

    #[tokio::test]
    async fn shell_served_at_ui_with_injected_config_and_csp() {
        let router = ui_router(&auth_config(true, Some("https://idp.example/realm")));
        let (status, headers, body) = get_response(router, "/ui").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            header(&headers, header::CONTENT_TYPE),
            "text/html; charset=utf-8"
        );
        assert_eq!(header(&headers, header::CACHE_CONTROL), "no-cache");
        let body = String::from_utf8(body).unwrap();
        // Placeholder substituted with the HTML-escaped static config.
        assert!(
            !body.contains(CONFIG_PLACEHOLDER),
            "placeholder must be substituted"
        );
        assert!(body.contains("&quot;authEnabled&quot;:true"), "{body}");
        assert!(body.contains("https://idp.example/realm"), "{body}");
        assert!(
            body.contains("&quot;clientId&quot;:&quot;falcon-web&quot;"),
            "{body}"
        );
        // CSP: self-only baseline plus the issuer origin for token exchange
        // and the silent-renew iframe.
        let csp = header(&headers, header::CONTENT_SECURITY_POLICY);
        assert!(csp.contains("default-src 'self'"), "{csp}");
        assert!(
            csp.contains("connect-src 'self' ws: wss: https://idp.example"),
            "{csp}"
        );
        assert!(
            csp.contains("frame-src 'self' https://idp.example"),
            "{csp}"
        );
        assert!(csp.contains("worker-src 'self' blob:"), "{csp}");
        assert!(csp.contains("media-src 'self' blob:"), "{csp}");
        assert!(!csp.contains("unsafe-inline"), "{csp}");
    }

    #[tokio::test]
    async fn dev_noauth_shell_has_no_issuer_and_self_only_csp() {
        let router = ui_router(&auth_config(false, None));
        let (status, headers, body) = get_response(router, "/ui").await;
        assert_eq!(status, StatusCode::OK);
        let body = String::from_utf8(body).unwrap();
        assert!(body.contains("&quot;authEnabled&quot;:false"), "{body}");
        let csp = header(&headers, header::CONTENT_SECURITY_POLICY);
        assert!(csp.contains("connect-src 'self' ws: wss:;"), "{csp}");
        assert!(csp.contains("frame-src 'self';"), "{csp}");
    }

    #[tokio::test]
    async fn spa_fallback_serves_shell_for_deep_links() {
        // Client-side routes — critically the PKCE callback — must resolve on
        // a hard reload (ops-ui.md V2 discharge; api/auth.md flow §4).
        for deep_link in [
            "/ui/",
            "/ui/auth/callback?code=abc&state=xyz",
            "/ui/cameras/0193a",
            "/ui/settings",
        ] {
            let router = ui_router(&auth_config(false, None));
            let (status, headers, body) = get_response(router, deep_link).await;
            assert_eq!(status, StatusCode::OK, "{deep_link}");
            assert_eq!(
                header(&headers, header::CONTENT_TYPE),
                "text/html; charset=utf-8",
                "{deep_link}"
            );
            assert!(
                String::from_utf8(body).unwrap().contains("falcon-config"),
                "{deep_link}"
            );
        }
    }

    #[tokio::test]
    async fn hashed_assets_served_with_content_type_and_immutable_cache() {
        // Discover the hashed bundle names from the embedded tree rather than
        // pinning them (they change with every rebuild).
        let assets = UI_DIST.get_dir("assets").expect("dist/assets embedded");
        let js = assets
            .files()
            .find(|f| f.path().extension().is_some_and(|e| e == "js"))
            .expect("a hashed .js asset");
        let css = assets
            .files()
            .find(|f| f.path().extension().is_some_and(|e| e == "css"))
            .expect("a hashed .css asset");
        for (file, content_type) in [(js, "text/javascript"), (css, "text/css")] {
            let router = ui_router(&auth_config(false, None));
            let uri = format!("/ui/{}", file.path().display());
            let (status, headers, body) = get_response(router, &uri).await;
            assert_eq!(status, StatusCode::OK, "{uri}");
            assert_eq!(
                header(&headers, header::CONTENT_TYPE),
                content_type,
                "{uri}"
            );
            assert_eq!(
                header(&headers, header::CACHE_CONTROL),
                "max-age=31536000, immutable",
                "{uri}"
            );
            assert_eq!(body, file.contents(), "{uri}");
        }
    }

    #[tokio::test]
    async fn vendored_hls_served_from_dist_root() {
        // hls.js 1.6.16, SHA-256-pinned in ops-ui.md; copied byte-identical
        // into dist/ by the Vite build (publicDir: vendor).
        let router = ui_router(&auth_config(false, None));
        let (status, headers, body) = get_response(router, "/ui/hls.min.js").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(header(&headers, header::CONTENT_TYPE), "text/javascript");
        assert_eq!(header(&headers, header::CACHE_CONTROL), "max-age=86400");
        assert_eq!(body, include_bytes!("../ui/vendor/hls.min.js"));
    }

    #[tokio::test]
    async fn raw_index_html_is_never_served_with_placeholder() {
        let router = ui_router(&auth_config(false, None));
        let (status, _, body) = get_response(router, "/ui/index.html").await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            !String::from_utf8(body)
                .unwrap()
                .contains(CONFIG_PLACEHOLDER)
        );
    }

    #[test]
    fn attribute_escaping_neutralizes_html_metacharacters() {
        assert_eq!(
            escape_attribute(r#"{"a":"<script>\"&'"}"#),
            "{&quot;a&quot;:&quot;&lt;script&gt;\\&quot;&amp;&#39;&quot;}"
        );
    }

    #[test]
    fn content_types_cover_the_vite_output() {
        assert_eq!(content_type_for("assets/index-abc.js"), "text/javascript");
        assert_eq!(content_type_for("assets/index-abc.css"), "text/css");
        assert_eq!(content_type_for("index.html"), "text/html; charset=utf-8");
        assert_eq!(content_type_for("hls.min.js"), "text/javascript");
        assert_eq!(content_type_for("favicon.svg"), "image/svg+xml");
        assert_eq!(content_type_for("unknown.bin"), "application/octet-stream");
    }

    #[test]
    fn shell_template_carries_the_placeholder_and_asset_refs() {
        // The committed dist must be the Vite output wired for /ui: hashed
        // assets and the vendored player, no dev-server script tag.
        assert!(SHELL_TEMPLATE.contains(CONFIG_PLACEHOLDER));
        assert!(SHELL_TEMPLATE.contains("/ui/assets/"));
        assert!(SHELL_TEMPLATE.contains("/ui/hls.min.js"));
        assert!(
            !SHELL_TEMPLATE.contains("/src/main.ts"),
            "dist must be a production build"
        );
    }
}
