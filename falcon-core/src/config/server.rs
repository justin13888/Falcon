//! `[server]` and `[observability]`: listeners, trusted proxies, logging.

use ipnet::IpNet;
use serde::{Deserialize, Serialize};
use url::Url;
use validator::{Validate, ValidationError};

#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
#[serde(deny_unknown_fields, default)]
#[validate(schema(function = "validate_server_config"))]
pub struct ServerConfig {
    /// `host:port` to bind the HTTP server (API, streams, web app). This
    /// machine alone unless set (adr/0100).
    #[validate(length(min = 3))]
    pub bind: String,
    /// `host:port` of the operations listener (adr/0076): `/metrics`, served
    /// nowhere else, and the `/livez`, `/readyz` and `/startupz` probes. It
    /// binds before anything else is wired, so a startup probe can watch a
    /// slow boot. Unauthenticated by design: scope it with network policy.
    #[validate(length(min = 3))]
    pub ops_bind: String,
    /// Origin (`https://…`) used when materializing absolute URLs (HLS
    /// playlists, share links). Falls back to the bind
    /// address if unset.
    pub public_origin: Option<Url>,
    /// Comma-separated CORS origins; empty means same-origin only.
    pub cors_allow_origins: Vec<Url>,
    /// Whether to expose the ops UI at `/ui` (status, live view, diagnostics).
    /// Disabled ⇒ 404.
    pub enable_ui: bool,
    /// Trusted reverse-proxy allowlist: CIDR strings (IPv4 or IPv6; a bare
    /// address means `/32` / `/128`) naming the proxies whose
    /// `X-Forwarded-For` is honored when resolving the client IP. The empty
    /// default is deliberate — honoring the
    /// header unconditionally lets any direct client forge its own address —
    /// so trust is opt-in per deployment. An entry that fails to parse is a
    /// **startup** validation error, never a silently-dropped rule.
    #[validate(custom(function = "validate_trusted_proxies"))]
    pub trusted_proxies: Vec<String>,
}

impl ServerConfig {
    /// The parsed `trusted_proxies` allowlist. Fails on the first entry that
    /// is neither a CIDR nor a bare IP address — the same check load-time
    /// validation enforces, so on a validated config this cannot fail.
    pub fn trusted_proxy_networks(&self) -> Result<Vec<IpNet>, ValidationError> {
        parse_trusted_proxies(&self.trusted_proxies)
    }
}

/// The ops listener is separate by definition (adr/0076): naming the main
/// bind again would only fail later, at bind time, with "address in use".
/// Port `0` asks the OS for a fresh port on each bind, so it never collides.
fn validate_server_config(cfg: &ServerConfig) -> Result<(), ValidationError> {
    let ephemeral = cfg
        .bind
        .rsplit_once(':')
        .is_some_and(|(_, port)| port == "0");
    if cfg.ops_bind == cfg.bind && !ephemeral {
        return Err(ValidationError::new("ops_bind").with_message(
            format!(
                "server.ops_bind must differ from server.bind (`{}`): /metrics and the \
                 probes are served on their own listener",
                cfg.bind
            )
            .into(),
        ));
    }
    Ok(())
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1:3000".to_string(),
            ops_bind: "127.0.0.1:9464".to_string(),
            public_origin: None,
            cors_allow_origins: Vec::new(),
            enable_ui: true,
            trusted_proxies: Vec::new(),
        }
    }
}

/// Parse a `server.trusted_proxies` allowlist: each entry is a CIDR
/// (`"10.0.0.0/8"`, `"fd00::/8"`) or a bare address meaning a host network
/// (`/32` for IPv4, `/128` for IPv6). The first unparseable entry is an
/// error naming the offending value.
pub fn parse_trusted_proxies(entries: &[String]) -> Result<Vec<IpNet>, ValidationError> {
    entries
        .iter()
        .map(|entry| {
            entry
                .parse::<IpNet>()
                .or_else(|_| entry.parse::<std::net::IpAddr>().map(IpNet::from))
                .map_err(|_| {
                    ValidationError::new("trusted_proxies").with_message(
                        format!(
                            "server.trusted_proxies entry `{entry}` is neither a CIDR \
                             (e.g. `10.0.0.0/8`, `fd00::/8`) nor a bare IP address"
                        )
                        .into(),
                    )
                })
        })
        .collect()
}

fn validate_trusted_proxies(entries: &[String]) -> Result<(), ValidationError> {
    parse_trusted_proxies(entries).map(|_| ())
}

#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
#[serde(deny_unknown_fields, default)]
pub struct ObservabilityConfig {
    /// `tracing-subscriber` env filter (e.g. `falcon=debug,info`).
    #[validate(length(min = 1))]
    pub log_filter: String,
    /// Emit logs as line-delimited JSON. `false` = pretty fmt for terminals.
    pub log_json: bool,
    /// Optional OTLP gRPC endpoint, e.g. `http://localhost:4317`.
    pub otlp_endpoint: Option<Url>,
    /// `service.name` resource attribute for exported spans/metrics.
    #[validate(length(min = 1))]
    pub service_name: String,
    /// Sample fraction in `[0.0, 1.0]` for span export. 1.0 = always.
    #[validate(range(min = 0.0, max = 1.0))]
    pub trace_sample_ratio: f64,
}

impl Default for ObservabilityConfig {
    fn default() -> Self {
        Self {
            log_filter: "info,falcon=debug".to_string(),
            log_json: false,
            otlp_endpoint: None,
            service_name: "falcon".to_string(),
            trace_sample_ratio: 1.0,
        }
    }
}
