//! Auth-failure telemetry (docs/api/auth.md, S58): the pinned `reason`
//! classification produced by `OidcVerifier::verify_classified`, the
//! `falcon_auth_failures_total{reason, transport}` counter, the structured
//! WARN record with client IP, and the no-token-material guarantee — plus the
//! trusted-proxy client-IP resolution seen end-to-end through the router.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use falcon_api::{
    ApiState, AuthFailureReason, AuthRejection, AuthTransport, OidcVerifier, TokenVerifier, User,
    api_router, build_schema, record_auth_failure, resolve_client_ip,
};
use falcon_core::AuthConfig;
use ipnet::IpNet;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use metrics::{Counter, Gauge, Histogram, Key, KeyName, Metadata, Recorder, SharedString, Unit};
use testkit::{MockIssuer, TokenBuilder};
use url::Url;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

// ---------------------------------------------------------------------------
// Harness: a counter-capturing recorder and a log-capturing writer
// ---------------------------------------------------------------------------

/// Minimal `metrics::Recorder` capturing counter increments keyed by
/// `name{label=value,…}`, for asserting per-label increments without a global
/// Prometheus recorder (which cannot be installed twice in one process).
#[derive(Clone, Default, Debug)]
struct CounterRecorder {
    counts: Arc<Mutex<BTreeMap<String, u64>>>,
}

impl CounterRecorder {
    fn format_key(key: &Key) -> String {
        let mut labels: Vec<String> = key
            .labels()
            .map(|l| format!("{}={}", l.key(), l.value()))
            .collect();
        labels.sort();
        format!("{}{{{}}}", key.name(), labels.join(","))
    }

    fn get(&self, formatted: &str) -> u64 {
        self.counts
            .lock()
            .unwrap()
            .get(formatted)
            .copied()
            .unwrap_or(0)
    }
}

#[derive(Debug)]
struct CapturedCounter {
    key: String,
    counts: Arc<Mutex<BTreeMap<String, u64>>>,
}

impl metrics::CounterFn for CapturedCounter {
    fn increment(&self, value: u64) {
        *self
            .counts
            .lock()
            .unwrap()
            .entry(self.key.clone())
            .or_insert(0) += value;
    }
    fn absolute(&self, value: u64) {
        self.counts.lock().unwrap().insert(self.key.clone(), value);
    }
}

impl Recorder for CounterRecorder {
    fn describe_counter(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
    fn describe_gauge(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
    fn describe_histogram(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
    fn register_counter(&self, key: &Key, _: &Metadata<'_>) -> Counter {
        Counter::from_arc(Arc::new(CapturedCounter {
            key: Self::format_key(key),
            counts: self.counts.clone(),
        }))
    }
    fn register_gauge(&self, _: &Key, _: &Metadata<'_>) -> Gauge {
        Gauge::noop()
    }
    fn register_histogram(&self, _: &Key, _: &Metadata<'_>) -> Histogram {
        Histogram::noop()
    }
}

/// `MakeWriter` capturing formatted log lines into a shared buffer.
#[derive(Clone, Default, Debug)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl LogBuffer {
    fn contents(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

impl std::io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuffer {
    type Writer = LogBuffer;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

fn log_subscriber(buffer: &LogBuffer) -> impl tracing::Subscriber + Send + Sync {
    tracing_subscriber::fmt()
        .with_writer(buffer.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .finish()
}

// ---------------------------------------------------------------------------
// Reason classification through the real OIDC verifier
// ---------------------------------------------------------------------------

fn auth_config(issuer: &str) -> AuthConfig {
    AuthConfig {
        enabled: true,
        issuer: Some(Url::parse(issuer).expect("issuer url")),
        audience: Some("falcon".to_string()),
        jwks_cache_ttl: Duration::from_secs(600),
        clock_skew: Duration::ZERO,
        ..AuthConfig::default()
    }
}

async fn verifier_for(issuer: &str) -> OidcVerifier {
    OidcVerifier::from_config(&auth_config(issuer))
        .await
        .expect("verifier must build against the mock issuer")
}

async fn reason_of(verifier: &OidcVerifier, token: &str) -> AuthFailureReason {
    verifier
        .verify_classified(token)
        .await
        .expect_err("token must be rejected")
        .reason
}

#[tokio::test]
async fn garbage_token_classifies_as_malformed() {
    let issuer = MockIssuer::start().await;
    let verifier = verifier_for(&issuer.issuer_url()).await;
    assert_eq!(
        reason_of(&verifier, "not-a-jwt").await,
        AuthFailureReason::Malformed
    );
}

#[tokio::test]
async fn token_without_kid_classifies_as_missing_kid() {
    let issuer = MockIssuer::start().await;
    let verifier = verifier_for(&issuer.issuer_url()).await;
    let token = TokenBuilder::new(issuer.issuer_url(), "falcon")
        .kid(None)
        .sign();
    assert_eq!(
        reason_of(&verifier, &token).await,
        AuthFailureReason::MissingKid
    );
}

#[tokio::test]
async fn unknown_kid_classifies_and_carries_the_kid() {
    let issuer = MockIssuer::start().await;
    let verifier = verifier_for(&issuer.issuer_url()).await;
    let token = TokenBuilder::new(issuer.issuer_url(), "falcon")
        .kid(Some("no-such-key".to_string()))
        .sign();
    let rejection = verifier.verify_classified(&token).await.unwrap_err();
    assert_eq!(rejection.reason, AuthFailureReason::UnknownKid);
    // `kid` is the one header field the telemetry may carry — a public key
    // name, what makes a rotation incident diagnosable.
    assert_eq!(rejection.kid.as_deref(), Some("no-such-key"));
}

#[tokio::test]
async fn expired_token_classifies_as_expired() {
    let issuer = MockIssuer::start().await;
    let verifier = verifier_for(&issuer.issuer_url()).await;
    let token = TokenBuilder::new(issuer.issuer_url(), "falcon")
        .expired(600)
        .sign();
    assert_eq!(
        reason_of(&verifier, &token).await,
        AuthFailureReason::Expired
    );
}

#[tokio::test]
async fn wrong_audience_classifies_as_bad_audience() {
    let issuer = MockIssuer::start().await;
    let verifier = verifier_for(&issuer.issuer_url()).await;
    let token = TokenBuilder::new(issuer.issuer_url(), "someone-else").sign();
    assert_eq!(
        reason_of(&verifier, &token).await,
        AuthFailureReason::BadAudience
    );
}

#[tokio::test]
async fn wrong_issuer_classifies_as_bad_issuer() {
    let issuer = MockIssuer::start().await;
    let verifier = verifier_for(&issuer.issuer_url()).await;
    let token = TokenBuilder::new("https://evil.example", "falcon").sign();
    assert_eq!(
        reason_of(&verifier, &token).await,
        AuthFailureReason::BadIssuer
    );
}

#[tokio::test]
async fn tampered_signature_classifies_as_bad_signature() {
    let issuer = MockIssuer::start().await;
    let verifier = verifier_for(&issuer.issuer_url()).await;
    let mut token = TokenBuilder::new(issuer.issuer_url(), "falcon").sign();
    // Flip the last signature character to a different base64url character.
    let tampered = if token.ends_with('A') { 'B' } else { 'A' };
    token.pop();
    token.push(tampered);
    assert_eq!(
        reason_of(&verifier, &token).await,
        AuthFailureReason::BadSignature
    );
}

#[tokio::test]
async fn token_without_sub_classifies_as_missing_claim() {
    #[derive(serde::Serialize)]
    struct NoSubClaims {
        iss: String,
        aud: String,
        exp: i64,
        iat: i64,
    }
    let issuer = MockIssuer::start().await;
    let verifier = verifier_for(&issuer.issuer_url()).await;
    let now = jiff::Timestamp::now().as_second();
    let claims = NoSubClaims {
        iss: issuer.issuer_url(),
        aud: "falcon".to_string(),
        exp: now + 3600,
        iat: now,
    };
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some(testkit::KID.to_string());
    let key = EncodingKey::from_rsa_pem(testkit::RSA_PRIVATE_KEY_PEM.as_bytes()).unwrap();
    let token = jsonwebtoken::encode(&header, &claims, &key).unwrap();
    assert_eq!(
        reason_of(&verifier, &token).await,
        AuthFailureReason::MissingClaim
    );
}

#[tokio::test]
async fn non_rsa_ec_jwk_classifies_as_unsupported_key() {
    // Bespoke issuer whose JWKS publishes a symmetric (oct) key: the kid
    // resolves but the JWK cannot become a decoding key.
    let server = MockServer::start().await;
    let issuer = server.uri();
    let jwks_uri = format!("{issuer}/jwks.json");
    Mock::given(method("GET"))
        .and(path("/.well-known/openid-configuration"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "issuer": issuer,
            "jwks_uri": jwks_uri,
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/jwks.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "keys": [{ "kty": "oct", "kid": testkit::KID, "k": "c2VjcmV0" }]
        })))
        .mount(&server)
        .await;

    let verifier = verifier_for(&issuer).await;
    let token = TokenBuilder::new(&issuer, "falcon").sign();
    assert_eq!(
        reason_of(&verifier, &token).await,
        AuthFailureReason::UnsupportedKey
    );
}

#[tokio::test]
async fn jwks_fetch_failure_classifies_as_jwks_unavailable() {
    // Discovery succeeds; every JWKS fetch 500s — an availability failure,
    // not an attack.
    let server = MockServer::start().await;
    let issuer = server.uri();
    let jwks_uri = format!("{issuer}/jwks.json");
    Mock::given(method("GET"))
        .and(path("/.well-known/openid-configuration"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "issuer": issuer,
            "jwks_uri": jwks_uri,
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/jwks.json"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let verifier = verifier_for(&issuer).await;
    let token = TokenBuilder::new(&issuer, "falcon").sign();
    assert_eq!(
        reason_of(&verifier, &token).await,
        AuthFailureReason::JwksUnavailable
    );
}

// ---------------------------------------------------------------------------
// Counter: every reason increments its own {reason, transport} series
// ---------------------------------------------------------------------------

#[test]
fn each_reason_increments_its_own_label_pair() {
    let recorder = CounterRecorder::default();
    let reasons = [
        AuthFailureReason::Malformed,
        AuthFailureReason::MissingKid,
        AuthFailureReason::UnknownKid,
        AuthFailureReason::UnsupportedKey,
        AuthFailureReason::BadSignature,
        AuthFailureReason::Expired,
        AuthFailureReason::BadAudience,
        AuthFailureReason::BadIssuer,
        AuthFailureReason::MissingClaim,
        AuthFailureReason::JwksUnavailable,
    ];
    metrics::with_local_recorder(&recorder, || {
        for reason in reasons {
            record_auth_failure(
                &AuthRejection::new(reason, None),
                None,
                AuthTransport::Http,
                "/graphql",
            );
        }
        // The transport label separates HTTP from WebSocket series.
        record_auth_failure(
            &AuthRejection::new(AuthFailureReason::Expired, None),
            None,
            AuthTransport::Websocket,
            "/graphql",
        );
    });
    for reason in reasons {
        let key = format!(
            "falcon_auth_failures_total{{reason={},transport=http}}",
            reason.as_str()
        );
        assert_eq!(recorder.get(&key), 1, "series {key} must be 1");
    }
    assert_eq!(
        recorder.get("falcon_auth_failures_total{reason=expired,transport=websocket}"),
        1
    );
    // Ten HTTP series + one WebSocket series and nothing else.
    assert_eq!(recorder.counts.lock().unwrap().len(), 11);
}

// ---------------------------------------------------------------------------
// End-to-end through the router: client IP in the WARN record, counter
// increment, and no token material in captured logs
// ---------------------------------------------------------------------------

/// Verifier that rejects every token, classified `expired`, so the HTTP path
/// exercises `record_auth_failure` deterministically.
#[derive(Debug)]
struct RejectAllVerifier;

#[async_trait::async_trait]
impl TokenVerifier for RejectAllVerifier {
    async fn verify(&self, token: &str) -> Result<User, falcon_api::ApiError> {
        self.verify_classified(token)
            .await
            .map_err(falcon_api::ApiError::from)
    }
    async fn verify_classified(&self, _token: &str) -> Result<User, AuthRejection> {
        Err(AuthRejection::new(
            AuthFailureReason::Expired,
            Some("test-kid".to_string()),
        ))
    }
    fn name(&self) -> &'static str {
        "reject-all"
    }
}

fn trusted(entries: &[&str]) -> Arc<Vec<IpNet>> {
    Arc::new(
        entries
            .iter()
            .map(|e| {
                e.parse::<IpNet>()
                    .or_else(|_| e.parse::<std::net::IpAddr>().map(IpNet::from))
                    .unwrap()
            })
            .collect(),
    )
}

/// POST an unauthorized GraphQL request through the full router — client-IP
/// middleware included — from `peer`, optionally carrying an
/// `X-Forwarded-For`. Returns (response status, captured WARN logs, counter
/// snapshot).
fn post_rejected_graphql(
    peer: SocketAddr,
    xff: Option<&str>,
    trusted_proxies: Arc<Vec<IpNet>>,
    token: &str,
) -> (u16, String, CounterRecorder) {
    use tower::ServiceExt as _;

    let recorder = CounterRecorder::default();
    let logs = LogBuffer::default();
    let subscriber = log_subscriber(&logs);

    let status = metrics::with_local_recorder(&recorder, || {
        tracing::subscriber::with_default(subscriber, || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let state = ApiState {
                    schema: build_schema().finish(),
                    verifier: Arc::new(RejectAllVerifier),
                    metrics: None,
                    enable_playground: false,
                    dev_noauth: false,
                    readiness: None,
                };
                let app = api_router(state).layer(axum::middleware::from_fn_with_state(
                    trusted_proxies,
                    resolve_client_ip,
                ));
                let mut builder = axum::http::Request::builder()
                    .method("POST")
                    .uri("/graphql")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {token}"));
                if let Some(value) = xff {
                    builder = builder.header("x-forwarded-for", value);
                }
                let mut req = builder
                    .body(axum::body::Body::from(r#"{"query":"{ me { sub } }"}"#))
                    .unwrap();
                // The connect info axum's serve loop would provide; the
                // client-IP middleware resolves from it.
                req.extensions_mut()
                    .insert(axum::extract::ConnectInfo(peer));
                app.oneshot(req).await.unwrap().status().as_u16()
            })
        })
    });
    (status, logs.contents(), recorder)
}

#[test]
fn spoofed_xff_from_untrusted_peer_logs_the_peer_address() {
    let peer = SocketAddr::from(([203, 0, 113, 7], 50000));
    let token = testkit::signed_token("https://issuer.test", "falcon", "mallory", &[]);
    let (status, logs, recorder) =
        post_rejected_graphql(peer, Some("10.9.9.9"), trusted(&["127.0.0.1/32"]), &token);
    assert_eq!(status, 401);
    // The spoofed header is ignored: the WARN carries the real peer address,
    // and the forged one appears nowhere.
    assert!(
        logs.contains(r#"client_ip="203.0.113.7""#),
        "expected peer address in logs, got: {logs}"
    );
    assert!(!logs.contains("10.9.9.9"), "spoofed IP must not be logged");
    assert_eq!(
        recorder.get("falcon_auth_failures_total{reason=expired,transport=http}"),
        1
    );
}

#[test]
fn trusted_peer_logs_the_rightmost_untrusted_hop() {
    let peer = SocketAddr::from(([127, 0, 0, 1], 50000));
    let token = testkit::signed_token("https://issuer.test", "falcon", "mallory", &[]);
    let (status, logs, _) = post_rejected_graphql(
        peer,
        // Attacker-prepended spoof, then the real client appended by the
        // trusted proxy: the rightmost untrusted hop wins.
        Some("10.9.9.9, 198.51.100.4"),
        trusted(&["127.0.0.1/32"]),
        &token,
    );
    assert_eq!(status, 401);
    assert!(
        logs.contains(r#"client_ip="198.51.100.4""#),
        "expected the rightmost untrusted hop in logs, got: {logs}"
    );
    assert!(!logs.contains("10.9.9.9"), "spoofed IP must not be logged");
}

#[test]
fn rejected_token_never_reaches_the_logs() {
    let peer = SocketAddr::from(([203, 0, 113, 7], 50000));
    // A realistic three-part JWT; the rejection telemetry must carry none of
    // it — not the whole token, not any of its segments.
    let token = testkit::signed_token("https://issuer.test", "falcon", "mallory", &["admin"]);
    let (status, logs, _) = post_rejected_graphql(peer, None, trusted(&[]), &token);
    assert_eq!(status, 401);
    assert!(logs.contains("rejected bearer token"), "logs: {logs}");
    assert!(logs.contains(r#"reason="expired""#), "logs: {logs}");
    assert!(logs.contains(r#"transport="http""#), "logs: {logs}");
    assert!(logs.contains(r#"route="/graphql""#), "logs: {logs}");
    assert!(
        logs.contains(r#"kid="test-kid""#),
        "kid is the one exempt field"
    );
    assert!(!logs.contains(&token), "raw token in logs");
    for part in token.split('.') {
        assert!(
            !logs.contains(part),
            "token segment leaked into logs: {part}"
        );
    }
}
