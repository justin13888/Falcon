//! `OidcVerifier` integration tests against a `wiremock`-served OIDC issuer.
//!
//! These exercise the real HTTP path: discovery resolution, JWKS fetch +
//! caching, and the accept/reject decisions `OidcVerifier::verify` makes for
//! RSA (RS256) and EC (ES256) tokens. The signing keys come from `testkit`'s
//! JWT fixtures, whose public halves the issuer publishes as JWKS, so token
//! signatures actually verify against the served keys.
//!
//! Standard cases use `testkit::MockIssuer` (discovery + JWKS for both fixture
//! keys). The discovery-failure and JWKS-rotation cases stand up a bespoke
//! `wiremock` server directly to control the responses fetch-by-fetch.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use assert_matches::assert_matches;
use falcon_api::{AuthFailureReason, AuthRejection, OidcVerifier, TokenVerifier};
use falcon_core::AuthConfig;
use testkit::{MockIssuer, TokenBuilder};
use url::Url;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// An `AuthConfig` pointed at `issuer` with the given cache TTL and skew.
fn auth_config(issuer: &str, audience: &str, ttl: Duration, skew: Duration) -> AuthConfig {
    AuthConfig {
        enabled: true,
        issuer: Some(Url::parse(issuer).expect("issuer url")),
        audience: Some(audience.to_string()),
        jwks_cache_ttl: ttl,
        clock_skew: skew,
        ..AuthConfig::default()
    }
}

/// A verifier wired to `issuer` with a long TTL and no skew unless overridden.
fn verifier_for(issuer: &str, audience: &str) -> OidcVerifier {
    let cfg = auth_config(issuer, audience, Duration::from_secs(600), Duration::ZERO);
    OidcVerifier::from_config(&cfg).expect("verifier must build against the mock issuer")
}

#[tokio::test]
async fn discovery_then_rsa_token_round_trips() {
    let issuer = MockIssuer::start().await;
    let verifier = verifier_for(&issuer.issuer_url(), "falcon");

    let token = TokenBuilder::new(issuer.issuer_url(), "falcon")
        .subject("alice")
        .roles(["admin", "viewer"])
        .email("alice@example.com")
        .sign();

    let user = verifier.verify(&token).await.expect("valid RSA token");
    assert_eq!(user.sub, "alice");
    assert_eq!(user.email.as_deref(), Some("alice@example.com"));
    assert_eq!(user.roles, ["admin", "viewer"]);
}

#[tokio::test]
async fn es256_ec_token_round_trips() {
    let issuer = MockIssuer::start().await;
    let verifier = verifier_for(&issuer.issuer_url(), "falcon");

    // Signed with the fixture EC key (ES256, EC kid) — exercises the verifier's
    // EC branch and the second JWKS key.
    let token = TokenBuilder::new(issuer.issuer_url(), "falcon")
        .subject("bob")
        .es256()
        .sign();

    let user = verifier.verify(&token).await.expect("valid EC token");
    assert_eq!(user.sub, "bob");
}

#[tokio::test]
async fn wrong_audience_is_rejected() {
    let issuer = MockIssuer::start().await;
    let verifier = verifier_for(&issuer.issuer_url(), "falcon");

    let token = TokenBuilder::new(issuer.issuer_url(), "someone-else").sign();
    assert_matches!(verifier.verify(&token).await, Err(AuthRejection { .. }));
}

/// A token that says nothing of who it is for is for nobody.
#[tokio::test]
async fn a_token_without_an_audience_is_rejected() {
    let issuer = MockIssuer::start().await;
    let verifier = verifier_for(&issuer.issuer_url(), "falcon");
    let token = TokenBuilder::new(issuer.issuer_url(), "falcon")
        .claim("aud", serde_json::Value::Null)
        .sign();
    let refused = verifier.verify(&token).await.unwrap_err();
    assert_eq!(refused.reason, AuthFailureReason::MissingClaim);
}

/// A bearer token is checked for what makes it ours and in date. Of the
/// claims only a sign-in reads, no form of theirs matters; `iat` may be a
/// fraction as `exp` may (RFC 7519, section 2).
#[tokio::test]
async fn claims_a_bearer_token_is_not_checked_for_refuse_none() {
    let issuer = MockIssuer::start().await;
    let verifier = verifier_for(&issuer.issuer_url(), "falcon");
    for (name, value) in [
        ("iat", serde_json::json!(1_700_000_000.5)),
        ("iat", serde_json::json!("yesterday")),
        ("nonce", serde_json::json!(7)),
        ("azp", serde_json::json!(["falcon"])),
    ] {
        let token = TokenBuilder::new(issuer.issuer_url(), "falcon")
            .claim(name, value.clone())
            .sign();
        let verified = verifier.verify(&token).await;
        assert!(verified.is_ok(), "{name}: {value}: {verified:?}");
    }
}

/// An issuer may publish its documents behind a redirect.
#[tokio::test]
async fn what_the_issuer_publishes_may_be_behind_a_redirect() {
    let moved = MockIssuer::start().await;
    let server = MockServer::start().await;
    let issuer = server.uri();
    let discovery = "/.well-known/openid-configuration";
    for (from, to) in [
        (discovery, format!("{issuer}/moved")),
        ("/keys", format!("{}/jwks.json", moved.issuer_url())),
    ] {
        Mock::given(method("GET"))
            .and(path(from))
            .respond_with(ResponseTemplate::new(302).insert_header("Location", to))
            .mount(&server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/moved"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "issuer": issuer,
            "jwks_uri": format!("{issuer}/keys"),
        })))
        .mount(&server)
        .await;
    let verifier = verifier_for(&issuer, "falcon");
    let token = TokenBuilder::new(&issuer, "falcon").subject("eve").sign();
    assert_eq!(verifier.verify(&token).await.unwrap().sub, "eve");
}

#[tokio::test]
async fn wrong_issuer_is_rejected() {
    let issuer = MockIssuer::start().await;
    let verifier = verifier_for(&issuer.issuer_url(), "falcon");

    // Signature is valid (fixture key, real kid) but the `iss` claim differs.
    let token = TokenBuilder::new("https://evil.example", "falcon").sign();
    assert_matches!(verifier.verify(&token).await, Err(AuthRejection { .. }));
}

#[tokio::test]
async fn expired_token_is_rejected_without_skew() {
    let issuer = MockIssuer::start().await;
    let verifier = verifier_for(&issuer.issuer_url(), "falcon");

    let token = TokenBuilder::new(issuer.issuer_url(), "falcon")
        .expired(120)
        .sign();
    assert_matches!(verifier.verify(&token).await, Err(AuthRejection { .. }));
}

#[tokio::test]
async fn clock_skew_tolerates_a_recently_expired_token() {
    let issuer = MockIssuer::start().await;
    // 60s of allowed skew; token expired 10s ago — inside the leeway.
    let cfg = auth_config(
        &issuer.issuer_url(),
        "falcon",
        Duration::from_secs(600),
        Duration::from_secs(60),
    );
    let verifier = OidcVerifier::from_config(&cfg).unwrap();

    let token = TokenBuilder::new(issuer.issuer_url(), "falcon")
        .expired(10)
        .subject("carol")
        .sign();
    let user = verifier
        .verify(&token)
        .await
        .expect("token within skew must verify");
    assert_eq!(user.sub, "carol");
}

#[tokio::test]
async fn unknown_kid_is_rejected() {
    let issuer = MockIssuer::start().await;
    let verifier = verifier_for(&issuer.issuer_url(), "falcon");

    let token = TokenBuilder::new(issuer.issuer_url(), "falcon")
        .kid(Some("no-such-key".to_string()))
        .sign();
    assert_matches!(verifier.verify(&token).await, Err(AuthRejection { .. }));
}

#[tokio::test]
async fn missing_kid_is_rejected() {
    let issuer = MockIssuer::start().await;
    let verifier = verifier_for(&issuer.issuer_url(), "falcon");

    let token = TokenBuilder::new(issuer.issuer_url(), "falcon")
        .kid(None)
        .sign();
    assert_matches!(verifier.verify(&token).await, Err(AuthRejection { .. }));
}

#[tokio::test]
async fn jwks_is_cached_within_ttl() {
    let issuer = MockIssuer::start().await;
    // Large TTL: the JWKS must be fetched once and reused across verifies.
    let verifier = verifier_for(&issuer.issuer_url(), "falcon");

    for _ in 0..3 {
        let token = TokenBuilder::new(issuer.issuer_url(), "falcon").sign();
        verifier.verify(&token).await.expect("valid token");
    }
    assert_eq!(
        issuer.jwks_fetch_count().await,
        1,
        "JWKS should be fetched once and served from cache thereafter"
    );
}

#[tokio::test]
async fn jwks_is_refetched_after_ttl_expiry() {
    let issuer = MockIssuer::start().await;
    // Zero TTL: every verify sees an expired cache and refetches the JWKS.
    let cfg = auth_config(
        &issuer.issuer_url(),
        "falcon",
        Duration::ZERO,
        Duration::ZERO,
    );
    let verifier = OidcVerifier::from_config(&cfg).unwrap();

    for _ in 0..3 {
        let token = TokenBuilder::new(issuer.issuer_url(), "falcon").sign();
        verifier.verify(&token).await.expect("valid token");
    }
    assert_eq!(
        issuer.jwks_fetch_count().await,
        3,
        "an expired cache must refetch the JWKS on every verify"
    );
}

/// An issuer that is down when Falcon starts costs its tokens, and only
/// until it is back.
#[tokio::test]
async fn an_issuer_that_was_down_is_asked_again() {
    let server = MockServer::start().await;
    let issuer = server.uri();
    Mock::given(method("GET"))
        .and(path("/.well-known/openid-configuration"))
        .respond_with(ResponseTemplate::new(500))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/.well-known/openid-configuration"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "issuer": issuer,
            "jwks_uri": format!("{issuer}/jwks.json"),
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/jwks.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(testkit::jwks()))
        .mount(&server)
        .await;

    let verifier = verifier_for(&issuer, "falcon");
    let token = TokenBuilder::new(&issuer, "falcon").subject("erin").sign();
    let refused = verifier.verify(&token).await.unwrap_err();
    assert_eq!(refused.reason, AuthFailureReason::JwksUnavailable);
    // The background task keeps asking, and returns once it answers.
    tokio::time::timeout(Duration::from_secs(20), verifier.discover())
        .await
        .expect("discovery must succeed once the issuer is back");
    assert_eq!(verifier.verify(&token).await.unwrap().sub, "erin");
}

/// A discovery document that speaks for another issuer is not believed.
#[tokio::test]
async fn a_document_of_another_issuer_is_refused() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/.well-known/openid-configuration"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "issuer": "https://evil.example",
            "jwks_uri": format!("{}/jwks.json", server.uri()),
        })))
        .mount(&server)
        .await;
    let token = TokenBuilder::new("https://evil.example", "falcon").sign();
    let refused = verifier_for(&server.uri(), "falcon")
        .verify(&token)
        .await
        .unwrap_err();
    assert_eq!(refused.reason, AuthFailureReason::JwksUnavailable);
}

#[tokio::test]
async fn ed25519_token_round_trips() {
    let issuer = MockIssuer::start().await;
    let verifier = verifier_for(&issuer.issuer_url(), "falcon");
    let token = TokenBuilder::new(issuer.issuer_url(), "falcon")
        .subject("finn")
        .eddsa()
        .sign();
    assert_eq!(verifier.verify(&token).await.unwrap().sub, "finn");
}

/// An issuer whose first answer for its keys is `first`, and every later one
/// the real JWKS.
async fn rotating_issuer(first: serde_json::Value) -> MockServer {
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

    // One-shot responder mounted first (wiremock matches in insertion order):
    // `first` served exactly once. Once exhausted, requests fall
    // through to the real JWKS mounted below.
    Mock::given(method("GET"))
        .and(path("/jwks.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(first))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    // Permanent responder: the real JWKS (the fallback after rotation).
    Mock::given(method("GET"))
        .and(path("/jwks.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(testkit::jwks()))
        .mount(&server)
        .await;
    server
}

/// A key the issuer changed to is fetched when a token first names it, long
/// before the cache runs out, but not while the keys are only just fetched.
#[tokio::test]
async fn an_unknown_kid_asks_for_the_keys_again_within_the_ttl() {
    let mut before = testkit::jwks();
    let keys = before.get_mut("keys").and_then(|keys| keys.as_array_mut());
    keys.unwrap()
        .retain(|key| key.get("kid").is_some_and(|kid| kid == testkit::EC_KID));
    let server = rotating_issuer(before).await;
    let verifier = verifier_for(&server.uri(), "falcon");
    let old = TokenBuilder::new(server.uri(), "falcon").es256().sign();
    let new = TokenBuilder::new(server.uri(), "falcon").sign();
    let fetches = async || {
        let requests = server.received_requests().await.unwrap();
        let of_keys = |r: &&wiremock::Request| r.url.path() == "/jwks.json";
        requests.iter().filter(of_keys).count()
    };

    verifier.verify(&old).await.expect("a key it has");
    let refused = verifier.verify(&new).await.unwrap_err();
    assert_eq!(refused.reason, AuthFailureReason::UnknownKid);
    assert_eq!(fetches().await, 1);

    // Paused for no longer than this, as real requests need a real clock.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(10)).await;
    tokio::time::resume();
    verifier.verify(&old).await.expect("a key it has");
    assert_eq!(fetches().await, 1);
    verifier.verify(&new).await.expect("the key it changed to");
    assert_eq!(fetches().await, 2);
}

#[tokio::test]
async fn rotated_jwks_is_picked_up_on_the_next_fetch() {
    // The first fetch serves an empty key set (so a valid RSA token has no
    // matching kid), the next the real JWKS. With a zero TTL the verifier
    // refetches, so the same token is rejected, then accepted after the key
    // "rotates" in.
    let server = rotating_issuer(serde_json::json!({ "keys": [] })).await;
    let issuer = server.uri();
    let cfg = auth_config(&issuer, "falcon", Duration::ZERO, Duration::ZERO);
    let verifier = OidcVerifier::from_config(&cfg).unwrap();

    let token = TokenBuilder::new(&issuer, "falcon").subject("dave").sign();

    // First verify: empty JWKS ⇒ kid not found ⇒ rejected.
    assert_matches!(verifier.verify(&token).await, Err(AuthRejection { .. }));
    // Second verify: key has rotated in ⇒ accepted.
    let user = verifier
        .verify(&token)
        .await
        .expect("token verifies once the key rotates in");
    assert_eq!(user.sub, "dave");
}
