//! Rejected-credential telemetry: the pinned `reason` taxonomy, one WARN and
//! one counter increment per rejection, and never any credential material.

use std::net::IpAddr;

use tracing::warn;

/// Why a presented credential was rejected — the pinned `reason` taxonomy,
/// shared by the auth-failure WARN log and the
/// `falcon_auth_failures_total{reason}` label. Internal telemetry only: the
/// client always receives the same opaque 401, because a discriminating
/// error message is a probing oracle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthFailureReason {
    /// The credential is not in any form Falcon issues or accepts: a string
    /// that is no stream token, a JWT
    /// whose header does not decode, or a bearer token that is neither a
    /// Falcon secret nor a JWT while OIDC is configured.
    Malformed,
    /// No `kid` in the token header.
    MissingKid,
    /// `kid` not in the cached JWKS.
    UnknownKid,
    /// The JWK could not become a decoding key (`kty` none of RSA, EC and Ed25519's
    /// OKP).
    UnsupportedKey,
    /// Signature verification failed — also the fallback for any
    /// verification error without a more specific mapping, and a stream
    /// token for another camera.
    BadSignature,
    /// A JWT's `exp`, or a session's, an API token's or a stream token's
    /// expiry, has passed.
    Expired,
    /// `nbf`, or an ID token's `iat`, is in the future.
    NotYetValid,
    /// `aud` ≠ `auth.audience`, or an ID token is not for `auth.client_id`.
    BadAudience,
    /// `iss` ≠ the configured issuer.
    BadIssuer,
    /// An ID token does not repeat the `nonce` of the sign-in it came from.
    BadNonce,
    /// Decode succeeded but a required claim is absent.
    MissingClaim,
    /// The JWKS could not be fetched or refreshed — an availability failure,
    /// not an attack.
    JwksUnavailable,
    /// A Falcon session or API token secret that matches nothing stored:
    /// never issued, signed out, or revoked. Also a JWT presented while OIDC
    /// is not configured.
    UnknownToken,
    /// The credential is valid but its account is disabled.
    DisabledAccount,
    /// A session cookie on an unsafe request without the `X-Falcon-CSRF`
    /// header: what a cross-site form post looks like.
    MissingCsrf,
}

impl AuthFailureReason {
    /// The pinned label value.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Malformed => "malformed",
            Self::MissingKid => "missing_kid",
            Self::UnknownKid => "unknown_kid",
            Self::UnsupportedKey => "unsupported_key",
            Self::BadSignature => "bad_signature",
            Self::Expired => "expired",
            Self::NotYetValid => "not_yet_valid",
            Self::BadAudience => "bad_audience",
            Self::BadIssuer => "bad_issuer",
            Self::BadNonce => "bad_nonce",
            Self::MissingClaim => "missing_claim",
            Self::JwksUnavailable => "jwks_unavailable",
            Self::UnknownToken => "unknown_token",
            Self::DisabledAccount => "disabled_account",
            Self::MissingCsrf => "missing_csrf",
        }
    }
}

/// How a rejected credential arrived — the pinned `transport` label of
/// `falcon_auth_failures_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthTransport {
    /// An `Authorization: Bearer` header.
    Http,
    /// The session cookie.
    Cookie,
    /// A stream token in a media URL (adr/0068).
    StreamToken,
    /// An ID token a sign-in at the OIDC issuer ended with (adr/0103).
    IdToken,
}

impl AuthTransport {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Cookie => "cookie",
            Self::StreamToken => "stream_token",
            Self::IdToken => "id_token",
        }
    }
}

/// A classified rejection. Deliberately carries **no credential material**:
/// no raw token, no prefix, no signature, no claim values. `kid` is the one
/// header field exempted — a public key name whose presence makes a
/// key-rotation incident diagnosable.
#[derive(Debug)]
pub struct AuthRejection {
    pub reason: AuthFailureReason,
    /// The token header's `kid`, when one was present.
    pub kid: Option<String>,
}

impl AuthRejection {
    #[must_use]
    pub fn new(reason: AuthFailureReason, kid: Option<String>) -> Self {
        Self { reason, kid }
    }

    /// A rejection that carries no `kid`.
    #[must_use]
    pub fn because(reason: AuthFailureReason) -> Self {
        Self::new(reason, None)
    }
}

/// Emit the telemetry for one rejected credential: exactly one structured WARN
/// — `client_ip`, `reason`, `kid`, `transport`, `route`, and no credential
/// material — and one increment of `falcon_auth_failures_total{reason,
/// transport}`. `client_ip` is a log field only, never a metric label
/// (unbounded cardinality).
pub fn record_auth_failure(
    rejection: &AuthRejection,
    client_ip: Option<IpAddr>,
    transport: AuthTransport,
    route: &str,
) {
    let client_ip = client_ip.map(|ip| ip.to_string());
    warn!(
        client_ip = client_ip.as_deref(),
        reason = rejection.reason.as_str(),
        kid = rejection.kid.as_deref(),
        transport = transport.as_str(),
        route,
        "rejected credential"
    );
    metrics::counter!(
        "falcon_auth_failures_total",
        "reason" => rejection.reason.as_str(),
        "transport" => transport.as_str()
    )
    .increment(1);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reason_labels_match_the_pinned_taxonomy() {
        // The pinned `reason` values. A drift here silently breaks alerting.
        let expected = [
            (AuthFailureReason::Malformed, "malformed"),
            (AuthFailureReason::MissingKid, "missing_kid"),
            (AuthFailureReason::UnknownKid, "unknown_kid"),
            (AuthFailureReason::UnsupportedKey, "unsupported_key"),
            (AuthFailureReason::BadSignature, "bad_signature"),
            (AuthFailureReason::Expired, "expired"),
            (AuthFailureReason::NotYetValid, "not_yet_valid"),
            (AuthFailureReason::BadAudience, "bad_audience"),
            (AuthFailureReason::BadIssuer, "bad_issuer"),
            (AuthFailureReason::BadNonce, "bad_nonce"),
            (AuthFailureReason::MissingClaim, "missing_claim"),
            (AuthFailureReason::JwksUnavailable, "jwks_unavailable"),
            (AuthFailureReason::UnknownToken, "unknown_token"),
            (AuthFailureReason::DisabledAccount, "disabled_account"),
            (AuthFailureReason::MissingCsrf, "missing_csrf"),
        ];
        for (reason, label) in expected {
            assert_eq!(reason.as_str(), label);
        }
        assert_eq!(AuthTransport::Http.as_str(), "http");
        assert_eq!(AuthTransport::Cookie.as_str(), "cookie");
        assert_eq!(AuthTransport::StreamToken.as_str(), "stream_token");
        assert_eq!(AuthTransport::IdToken.as_str(), "id_token");
    }
}
