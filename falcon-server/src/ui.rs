//! Web frontend: the Vite + Svelte + TypeScript bundle, embedded
//! ([server/ops-ui](../../docs/server/ops-ui.md), adr/0022).
//!
//! With the `embed-ui` feature the production build under
//! `falcon-server/ui/dist/` is compiled into the binary, so the runtime does
//! no file reads. That build is not committed: `mise run ui:build` makes it,
//! and the image builds it in a stage of its own. Without the feature `/ui`
//! serves a stub that says so, and a Rust build needs no node toolchain.
//! Served under `/ui`, mounted by the composition root only when
//! `server.enable_ui` (404 when disabled, api/http.md D3).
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
//!   `blob:` workers, media and images, and the configured OIDC issuer for
//!   the token exchange and the silent-renew iframe.

use std::borrow::Cow;
use std::sync::Arc;

use axum::Router;
use axum::extract::Path;
use axum::http::{HeaderName, HeaderValue, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use falcon_core::{AuthConfig, BuildInfo};

/// What `/ui` serves: the app shell, and the files beside it.
struct Bundle {
    shell: Cow<'static, str>,
    /// The file at a path under `/ui/`.
    file: fn(&str) -> Option<&'static [u8]>,
}

/// The production build (docs/server/ops-ui.md "Build and embedding").
#[cfg(feature = "embed-ui")]
mod embedded {
    use include_dir::{Dir, include_dir};

    /// `vendor/hls.min.js` — hls.js 1.6.16, SHA-256 pinned in ops-ui.md — is
    /// copied into it byte-identical by the build.
    pub(super) static DIST: Dir<'static> = include_dir!("$CARGO_MANIFEST_DIR/ui/dist");

    /// The raw app shell. Embedded via `include_str!` (not looked up in
    /// [`DIST`]), so a missing build is a compile error rather than a
    /// runtime panic, and cargo rebuilds when a new one names new assets.
    ///
    /// "couldn't read ui/dist/index.html" means the app is not built:
    /// `mise run ui:build`, or build without the `embed-ui` feature.
    pub(super) const SHELL: &str = include_str!("../ui/dist/index.html");

    pub(super) fn bundle() -> super::Bundle {
        super::Bundle {
            shell: SHELL.into(),
            file: |path| DIST.get_file(path).map(include_dir::File::contents),
        }
    }
}

#[cfg(feature = "embed-ui")]
use embedded::bundle;

/// The stub. It carries the source offer as the app does: AGPL-3.0 section
/// 13 owes it to every network user, whatever this build left out.
#[cfg(not(feature = "embed-ui"))]
fn bundle() -> Bundle {
    let build = BuildInfo::current();
    let shell = format!(
        r#"<!doctype html>
<html lang="en">
  <head>
    <meta charset="utf-8" />
    <meta name="viewport" content="width=device-width, initial-scale=1" />
    <title>Falcon</title>
  </head>
  <body>
    <h1>Falcon</h1>
    <p>This build has no web app: it was compiled without the <code>embed-ui</code> feature.</p>
    <p>
      The API is served as usual. The container image and the released binaries include the app;
      to add it to a build of your own, run <code>mise run ui:build</code> and then
      <code>cargo build --features falcon-server/embed-ui</code>.
    </p>
    <p>
      Falcon {version} &mdash; {license}.
      <a href="{source}" rel="license noopener noreferrer">Source code</a>
    </p>
  </body>
</html>
"#,
        version = escape_attribute(build.version),
        license = escape_attribute(build.license),
        source = escape_attribute(build.source_url),
    );
    Bundle {
        shell: shell.into(),
        file: |_| None,
    }
}

/// Placeholder in the shell's `falcon-config` meta tag, substituted at
/// router construction.
const CONFIG_PLACEHOLDER: &str = "__FALCON_UI_CONFIG__";

/// Rendered shell + response headers, computed once (config is immutable for
/// the process lifetime).
struct Shell {
    html: String,
    csp: String,
    file: fn(&str) -> Option<&'static [u8]>,
}

/// Router for the `/ui` surface. Stateless beyond the pre-rendered shell;
/// assets are compiled in.
pub(crate) fn ui_router(auth: &AuthConfig) -> Router {
    router(&bundle(), auth)
}

fn router(bundle: &Bundle, auth: &AuthConfig) -> Router {
    let shell = Arc::new(Shell {
        html: render_shell(&bundle.shell, auth),
        csp: content_security_policy(auth),
        file: bundle.file,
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
    match (shell.file)(path) {
        Some(contents) => {
            // Hashed bundle assets are immutable by construction; the
            // version-pinned (but unhashed) vendored player only changes with
            // a binary release, so a day of browser caching is safe. The
            // service worker is checked on every load, or an upgraded server
            // would go on being shown through the old one.
            let cache = if path.starts_with("assets/") {
                "max-age=31536000, immutable"
            } else if path == "hls.min.js" {
                "max-age=86400"
            } else {
                "no-cache"
            };
            let mut response = (
                [
                    (header::CONTENT_TYPE, content_type_for(path)),
                    (header::CACHE_CONTROL, cache),
                ],
                contents,
            )
                .into_response();
            if path == "sw.js" {
                // A worker's scope ends at its own directory, `/ui/`, unless
                // the server says otherwise, and the app opens at `/ui`.
                response.headers_mut().insert(
                    HeaderName::from_static("service-worker-allowed"),
                    HeaderValue::from_static("/ui"),
                );
            }
            response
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
/// - `img-src blob:`: signed in with OIDC the app holds a bearer token, which
///   an `<img>` cannot send, so it fetches stills itself.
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
        "default-src 'self'; script-src 'self'; style-src 'self'; \
         img-src 'self' data: blob:; \
         media-src 'self' blob:; worker-src 'self' blob:; connect-src 'self'{issuer}; \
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
        Some("json" | "map") => "application/json",
        Some("webmanifest") => "application/manifest+json",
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

    /// A stand-in for the app's build, so what is served is tested in a build
    /// without one.
    fn app_router(auth: &AuthConfig) -> Router {
        let bundle = Bundle {
            shell: r#"<meta name="falcon-config" content="__FALCON_UI_CONFIG__" />"#.into(),
            file: |path| match path {
                "index.html" => Some(b"__FALCON_UI_CONFIG__"),
                "assets/index-abc.js" | "sw.js" | "hls.min.js" => Some(b"js"),
                "assets/index-abc.css" => Some(b"css"),
                "manifest.webmanifest" => Some(b"{}"),
                _ => None,
            },
        };
        router(&bundle, auth)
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
        let router = app_router(&auth_config(true, Some("https://idp.example/realm")));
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
            csp.contains("connect-src 'self' https://idp.example;"),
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
        let router = app_router(&auth_config(false, None));
        let (status, headers, body) = get_response(router, "/ui").await;
        assert_eq!(status, StatusCode::OK);
        let body = String::from_utf8(body).unwrap();
        assert!(body.contains("&quot;authEnabled&quot;:false"), "{body}");
        let csp = header(&headers, header::CONTENT_SECURITY_POLICY);
        assert!(csp.contains("connect-src 'self';"), "{csp}");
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
            let router = app_router(&auth_config(false, None));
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
    async fn files_are_served_with_their_type_and_how_long_they_keep() {
        for (path, content_type, cache) in [
            (
                "assets/index-abc.js",
                "text/javascript",
                "max-age=31536000, immutable",
            ),
            (
                "assets/index-abc.css",
                "text/css",
                "max-age=31536000, immutable",
            ),
            ("hls.min.js", "text/javascript", "max-age=86400"),
            ("sw.js", "text/javascript", "no-cache"),
            (
                "manifest.webmanifest",
                "application/manifest+json",
                "no-cache",
            ),
        ] {
            let router = app_router(&auth_config(false, None));
            let (status, headers, body) = get_response(router, &format!("/ui/{path}")).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert_eq!(header(&headers, header::CONTENT_TYPE), content_type);
            assert_eq!(header(&headers, header::CACHE_CONTROL), cache, "{path}");
            assert!(body.len() <= 3, "{path}");
            // The app opens at `/ui`, above the worker's own directory.
            let scope = headers.get("service-worker-allowed");
            assert_eq!(scope.is_some_and(|s| s == "/ui"), path == "sw.js");
        }
    }

    #[tokio::test]
    async fn raw_index_html_is_never_served_with_placeholder() {
        let router = app_router(&auth_config(false, None));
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
        assert_eq!(content_type_for("icons/icon-192.png"), "image/png");
        assert_eq!(content_type_for("unknown.bin"), "application/octet-stream");
    }

    /// Without the feature every path says how to get the app, and offers
    /// the source (AGPL-3.0 section 13).
    #[cfg(not(feature = "embed-ui"))]
    #[tokio::test]
    async fn a_build_without_the_app_serves_a_stub() {
        for path in ["/ui", "/ui/", "/ui/cameras", "/ui/sw.js"] {
            let router = ui_router(&auth_config(true, None));
            let (status, headers, body) = get_response(router, path).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert_eq!(
                header(&headers, header::CONTENT_TYPE),
                "text/html; charset=utf-8"
            );
            let body = String::from_utf8(body).unwrap();
            assert!(body.contains("embed-ui"), "{body}");
            assert!(body.contains(BuildInfo::current().source_url), "{body}");
        }
    }

    /// The embedded build is Vite's, wired for `/ui`: hashed assets, the
    /// vendored player byte for byte, and what makes the app installable.
    #[cfg(feature = "embed-ui")]
    #[tokio::test]
    async fn the_app_is_embedded_whole() {
        let shell = embedded::SHELL;
        assert!(shell.contains(CONFIG_PLACEHOLDER));
        assert!(!shell.contains("/src/main.ts"), "not a production build");
        let referenced: Vec<&str> = shell
            .split('"')
            .filter(|s| s.starts_with("/ui/") && s.contains('.'))
            .collect();
        for part in ["/ui/assets/", "/ui/hls.min.js", "/ui/manifest.webmanifest"] {
            assert!(referenced.iter().any(|r| r.contains(part)), "{part}");
        }
        for path in referenced.into_iter().chain(["/ui/sw.js"]) {
            let router = ui_router(&auth_config(false, None));
            let (_, headers, _) = get_response(router, path).await;
            let content_type = header(&headers, header::CONTENT_TYPE);
            assert_ne!(content_type, "text/html; charset=utf-8", "{path}");
        }
        let router = ui_router(&auth_config(false, None));
        let (_, _, player) = get_response(router, "/ui/hls.min.js").await;
        assert_eq!(player, include_bytes!("../ui/vendor/hls.min.js"));
    }
}
