//! JWT / JWKS fixtures for OIDC verifier tests: fixed test keypairs, the
//! matching JWKS document, a signed-token builder, and a `wiremock`-backed
//! issuer that serves OIDC discovery + JWKS. These let `OidcVerifier` tests
//! (discovery, JWKS caching, kid/aud/iss/exp rejection) run against a localhost
//! endpoint with tokens whose signature actually verifies against the served
//! keys.

use jiff::Timestamp;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde::Serialize;
use serde_json::{Value, json};

/// PKCS#8 PEM of the fixture RSA-2048 private key. The public half is published
/// as JWKS by [`jwks`] / [`MockIssuer`]; tokens signed here verify against it.
pub const RSA_PRIVATE_KEY_PEM: &str = "\
-----BEGIN PRIVATE KEY-----
MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQCTHP0Q8HPx7YLl
2ulrwcX+9GSN+nNWRSWDQDQHr/LJVCRrnUGj63XBKv5VEJWt0O+G6JnmPqrIN0gb
NS9Zw8Zprr8PQvLSO0vyZHN6wBa2tZ+41A3U4+GhrkdXVH2Eb3UELW9YwS4jKu4G
h013MwNan2lgvxJ2nx7sQ2yyII9x6+UNeOFjENr1O5LYoIC42AlpNkw4G/HCyPj3
Ba8S5Oj7MZW0zig5kfrHhjzabWY1MVtsDHI+YIzAoRgCxNoGQ7eZlJ4LvJfGwkUy
X6j8DwG+N0ULpAgvZ6xMY/8eAU3G6tGUTXsMQUpujAIG1aK9CY5FZ8LQZ172Lek2
DG992pR5AgMBAAECggEAJhT5+ZmVGgpWuTOq+wcFPxN6uDoeAzYRGOHU1iyY178d
UnI53LoGGIQNpG2PoZgVeUHbHPwZ74xH8SsaX81LHm5q7QNyojNRXKTeM+dnudJY
T1stXW/EJ7taomOvvkmv6+3rBfmz/MyPI0eBKRsegiYD/FRZ7jUQpy5pA89j8qQu
dKu0Z8cuQUD16m9X+0f0hr7u/69irJPg/utvx9E+d0bqXASyog25VFEYn6Tjki0E
0ZJUmbmuvlJaRfb98u4Qp0d3TJDQFUZzg9dXbFGpfwueGLq3CsfJhy5WSVLZerqQ
6II3EJYTNA/n6AVrPbN6RyRcMTh885sZ3eOiTBL/RQKBgQDJFdnoiXb2SDwOmSub
tGcy+BYLnIKUkEflz3XyLJuB9D0I0ba/DNnWrPegoxdSn52hGathGz0eXKS5oo9w
3QqThmm2Fz6lZbKqlouKfoAt3xPvL699dfmhadXIin9xrixBm8DcegsmSuJ2ujmG
jpbCdjNT+NQRz+zqmZClSWQfLwKBgQC7Sd+hkBMIzzvbx0MASlpqv/a2uN4fjj4N
TX2uCD0VtwiQpTy0Bjg33vIRjx8ZzONAaq/Nq2VWN2yF2J8471aSjs/3Nd/yIumn
8ZoIvGfxmmbgJx7uzuAKv+lCL3ltbwrz8Lc9XXSCx/G8EiWLe4/f6jTCiXW4+vms
ML/P8Yjc1wKBgQCOQFEJOcXYcD1cLms1GSgwXGRsDmop4u+Z2WucyIWyJy/OP11C
RjsMrQv4radgId6HCvu8FGLmSa+WSzOiKhzDREEgOc1tgEYme513egn/aWJWwKsq
2/yefZpo5eFGcGqKdz62OfgNPMh8KT1svQ5VvvyMmOidOTRmugAjjYmwrQKBgARy
WJDpbspCwVUSghC7szHdpOnpsbxmECsYr+c14t1lHxrwEWTk0OjirjSkhUSDjNG2
tr3XV+yYHEeBQSaE6DVKlr1z1gFVut516gZTEtS1qcOgqidZWhBnRg6AOg3TGRt5
l6ApW97PCHpCpAmPwXa7hM0pnlXp/4uLDMLPJUS5AoGAJ0ZLqaaDcV74z2yeyFIF
SAQVZdW2hjccTyyLCfRIaZvk+HPaNRtiwUROegvMUpgEf+WIQbTX29ZTnxCnpBte
nGRXOH+xZKKn5JX8kHivoH7eQ0dpnScfJJaw5Xj2cAPuh0r33tNlolTrGuiDEqSv
fB1z9nIc0T4OEZrQAVadITo=
-----END PRIVATE KEY-----";

/// RSA modulus (`n`) of the fixture key, base64url, matching the private key.
pub const JWKS_N: &str = "kxz9EPBz8e2C5drpa8HF_vRkjfpzVkUlg0A0B6_yyVQka51Bo-t1wSr-VRCVrdDvhuiZ5j6qyDdIGzUvWcPGaa6_D0Ly0jtL8mRzesAWtrWfuNQN1OPhoa5HV1R9hG91BC1vWMEuIyruBodNdzMDWp9pYL8Sdp8e7ENssiCPcevlDXjhYxDa9TuS2KCAuNgJaTZMOBvxwsj49wWvEuTo-zGVtM4oOZH6x4Y82m1mNTFbbAxyPmCMwKEYAsTaBkO3mZSeC7yXxsJFMl-o_A8BvjdFC6QIL2esTGP_HgFNxurRlE17DEFKbowCBtWivQmORWfC0Gde9i3pNgxvfdqUeQ";
/// RSA public exponent (`e`) of the fixture key, base64url (65537 / `AQAB`).
pub const JWKS_E: &str = "AQAB";
/// The `kid` published in the JWKS and stamped into RSA-signed tokens.
pub const KID: &str = "falcon-test-key-1";

/// PKCS#8 PEM of the fixture EC P-256 private key. Its public coordinates are
/// published as the second JWKS key ([`EC_X`] / [`EC_Y`]); ES256 tokens signed
/// with it verify against that key. Exercises `OidcVerifier`'s EC branch.
pub const EC_PRIVATE_KEY_PEM: &str = "\
-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgavtnwsokL0rTiOEd
IwnYfz78TKtHrOzzrkqMUfaetX+hRANCAAS6avC++pwNcoV53CRN7rwXdZt8an2x
EZYx7lDKrLFa3U6qVwT2kIUT+iT3TMwUQhzI1p+zmp+8KNpD6k9f6Jrw
-----END PRIVATE KEY-----";

/// EC curve of the fixture EC key.
pub const EC_CRV: &str = "P-256";
/// EC `x` coordinate of the fixture EC key, base64url.
pub const EC_X: &str = "umrwvvqcDXKFedwkTe68F3WbfGp9sRGWMe5QyqyxWt0";
/// EC `y` coordinate of the fixture EC key, base64url.
pub const EC_Y: &str = "TqpXBPaQhRP6JPdMzBRCHMjWn7Oan7wo2kPqT1_omvA";
/// The `kid` published for the EC key and stamped into ES256-signed tokens.
pub const EC_KID: &str = "falcon-test-ec-1";

/// PKCS#8 PEM of the fixture Ed25519 private key, the one of RFC 8037,
/// appendix A, as `openssl genpkey` writes such a key.
pub const ED_PRIVATE_KEY_PEM: &str = "\
-----BEGIN PRIVATE KEY-----
MC4CAQAwBQYDK2VwBCIEIJ1hsZ3v/VpguoRK9JLsLMREScVpezJpGXA7rAMcrn9g
-----END PRIVATE KEY-----";
/// The public half of the fixture Ed25519 key, base64url.
pub const ED_X: &str = "11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo";
/// The `kid` published for it and stamped into `EdDSA`-signed tokens.
pub const ED_KID: &str = "falcon-test-ed-1";

/// The JWKS document (`{ "keys": [ … ] }`) publishing the fixture public keys:
/// the RSA-2048 signing key ([`KID`]), the EC P-256 key ([`EC_KID`]) and the
/// Ed25519 key ([`ED_KID`]).
#[must_use]
pub fn jwks() -> Value {
    json!({
        "keys": [
            {
                "kty": "RSA",
                "use": "sig",
                "alg": "RS256",
                "kid": KID,
                "n": JWKS_N,
                "e": JWKS_E,
            },
            {
                "kty": "EC",
                "use": "sig",
                "alg": "ES256",
                "kid": EC_KID,
                "crv": EC_CRV,
                "x": EC_X,
                "y": EC_Y,
            },
            {
                "kty": "OKP",
                "use": "sig",
                "alg": "EdDSA",
                "kid": ED_KID,
                "crv": "Ed25519",
                "x": ED_X,
            }
        ]
    })
}

#[derive(Debug, Serialize)]
struct Claims {
    iss: String,
    sub: String,
    aud: String,
    exp: i64,
    iat: i64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    roles: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
}

/// Builder for a signed RS256 JWT whose signature verifies against [`jwks`].
///
/// Defaults: `sub = "test-user"`, no roles, `iat = now`, `exp = now + 1h`,
/// `kid = KID`. A test overrides issuer / audience (which the verifier checks),
/// pushes roles, or sets a past `exp` to exercise rejection paths.
#[derive(Debug, Clone)]
pub struct TokenBuilder {
    issuer: String,
    audience: String,
    subject: String,
    roles: Vec<String>,
    email: Option<String>,
    name: Option<String>,
    iat: i64,
    exp: i64,
    kid: Option<String>,
    algorithm: Algorithm,
    others: serde_json::Map<String, Value>,
}

impl TokenBuilder {
    /// A builder for a token from `issuer` addressed to `audience`.
    #[must_use]
    pub fn new(issuer: impl Into<String>, audience: impl Into<String>) -> Self {
        let now = Timestamp::now().as_second();
        Self {
            issuer: issuer.into(),
            audience: audience.into(),
            subject: "test-user".to_string(),
            roles: Vec::new(),
            email: None,
            name: None,
            iat: now,
            exp: now + 3600,
            kid: Some(KID.to_string()),
            algorithm: Algorithm::RS256,
            others: serde_json::Map::new(),
        }
    }

    /// Set the `sub` claim.
    #[must_use]
    pub fn subject(mut self, sub: impl Into<String>) -> Self {
        self.subject = sub.into();
        self
    }

    /// Set the `roles` claim.
    #[must_use]
    pub fn roles<I, S>(mut self, roles: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.roles = roles.into_iter().map(Into::into).collect();
        self
    }

    /// Set the `email` claim.
    #[must_use]
    pub fn email(mut self, email: impl Into<String>) -> Self {
        self.email = Some(email.into());
        self
    }

    /// Set the `name` claim.
    #[must_use]
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Set an explicit `exp` (unix seconds). Use a past value for an expired
    /// token.
    #[must_use]
    pub fn expires_at(mut self, exp_unix: i64) -> Self {
        self.exp = exp_unix;
        self
    }

    /// Make the token already expired by `secs_ago` seconds.
    #[must_use]
    pub fn expired(mut self, secs_ago: i64) -> Self {
        let now = Timestamp::now().as_second();
        self.iat = now - secs_ago - 3600;
        self.exp = now - secs_ago;
        self
    }

    /// Override the header `kid` (e.g. `None` for a missing-kid token, or a
    /// bogus value for an unknown-kid rejection test).
    #[must_use]
    pub fn kid(mut self, kid: Option<String>) -> Self {
        self.kid = kid;
        self
    }

    /// Sign with ES256 using the fixture EC key instead of RS256. Switches the
    /// header `kid` to [`EC_KID`] so the token resolves to the EC JWKS entry.
    #[must_use]
    pub fn es256(mut self) -> Self {
        self.algorithm = Algorithm::ES256;
        self.kid = Some(EC_KID.to_string());
        self
    }

    /// Sign with the fixture Ed25519 key, under [`ED_KID`].
    #[must_use]
    pub fn eddsa(mut self) -> Self {
        self.algorithm = Algorithm::EdDSA;
        self.kid = Some(ED_KID.to_string());
        self
    }

    /// Set any claim, in place of the builder's own of that name; `null`
    /// leaves it out.
    #[must_use]
    pub fn claim(mut self, name: &str, value: impl Into<Value>) -> Self {
        self.others.insert(name.to_owned(), value.into());
        self
    }

    /// Sign and return the compact JWT string.
    ///
    /// # Panics
    /// Panics if the fixture key fails to load or signing fails — both are
    /// bugs in the fixture, not the code under test.
    #[must_use]
    pub fn sign(&self) -> String {
        let claims = Claims {
            iss: self.issuer.clone(),
            sub: self.subject.clone(),
            aud: self.audience.clone(),
            exp: self.exp,
            iat: self.iat,
            roles: self.roles.clone(),
            email: self.email.clone(),
            name: self.name.clone(),
        };
        let mut claims = serde_json::to_value(claims).expect("claims are JSON");
        for (name, value) in &self.others {
            claims[name] = value.clone();
        }
        if let Value::Object(claims) = &mut claims {
            claims.retain(|_, value| !value.is_null());
        }
        let mut header = Header::new(self.algorithm);
        header.kid = self.kid.clone();
        let key = match self.algorithm {
            Algorithm::ES256 | Algorithm::ES384 => {
                EncodingKey::from_ec_pem(EC_PRIVATE_KEY_PEM.as_bytes())
                    .expect("fixture EC private key must parse")
            }
            Algorithm::EdDSA => EncodingKey::from_ed_pem(ED_PRIVATE_KEY_PEM.as_bytes())
                .expect("fixture Ed25519 private key must parse"),
            _ => EncodingKey::from_rsa_pem(RSA_PRIVATE_KEY_PEM.as_bytes())
                .expect("fixture RSA private key must parse"),
        };
        jsonwebtoken::encode(&header, &claims, &key)
            .expect("signing the fixture token must succeed")
    }
}

/// Convenience: a valid signed token for `issuer` / `audience` with the given
/// subject and roles.
#[must_use]
pub fn signed_token(issuer: &str, audience: &str, subject: &str, roles: &[&str]) -> String {
    TokenBuilder::new(issuer, audience)
        .subject(subject)
        .roles(roles.iter().copied())
        .sign()
}

pub use issuer::MockIssuer;

mod issuer {
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// A `wiremock`-backed OIDC issuer serving discovery + JWKS, so
    /// `OidcVerifier::from_config` can resolve `jwks_uri` and fetch keys over
    /// HTTP against a localhost endpoint. Keep it alive for the duration of the
    /// test — dropping it shuts the server down.
    #[derive(Debug)]
    pub struct MockIssuer {
        server: MockServer,
    }

    impl MockIssuer {
        /// Start an issuer serving `/.well-known/openid-configuration` and a
        /// JWKS endpoint publishing the fixture public key.
        pub async fn start() -> Self {
            let server = MockServer::start().await;
            let issuer = server.uri();
            let jwks_uri = format!("{issuer}/jwks.json");

            Mock::given(method("GET"))
                .and(path("/.well-known/openid-configuration"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "issuer": issuer,
                    "jwks_uri": jwks_uri,
                    "authorization_endpoint": format!("{issuer}/authorize"),
                    "token_endpoint": format!("{issuer}/token"),
                    "response_types_supported": ["code"],
                    "subject_types_supported": ["public"],
                    "id_token_signing_alg_values_supported": ["RS256"],
                })))
                .mount(&server)
                .await;

            Mock::given(method("GET"))
                .and(path("/jwks.json"))
                .respond_with(ResponseTemplate::new(200).set_body_json(super::jwks()))
                .mount(&server)
                .await;

            Self { server }
        }

        /// The issuer URL — use it as `auth.issuer` and as the `iss` claim.
        #[must_use]
        pub fn issuer_url(&self) -> String {
            self.server.uri()
        }

        /// How many times the JWKS endpoint has been fetched. Lets a test assert
        /// the verifier's JWKS cache is honored (one fetch across several
        /// verifies within TTL) or refreshed (a fetch per verify past TTL).
        pub async fn jwks_fetch_count(&self) -> usize {
            self.server
                .received_requests()
                .await
                .map(|reqs| reqs.iter().filter(|r| r.url.path() == "/jwks.json").count())
                .unwrap_or(0)
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use jsonwebtoken::{DecodingKey, Validation, decode};
    use serde::Deserialize;

    #[derive(Debug, Deserialize)]
    struct Decoded {
        sub: String,
        iss: String,
        #[serde(default)]
        roles: Vec<String>,
    }

    #[test]
    fn signed_token_verifies_against_the_published_jwks() {
        let token = signed_token("https://issuer.test", "falcon", "alice", &["admin"]);

        // Build a decoding key from the JWKS n/e — exactly what OidcVerifier
        // does — and verify the signature + claims round-trip.
        let key = DecodingKey::from_rsa_components(JWKS_N, JWKS_E).unwrap();
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_audience(&["falcon"]);
        validation.set_issuer(&["https://issuer.test"]);

        let data = decode::<Decoded>(&token, &key, &validation).unwrap();
        assert_eq!(data.claims.sub, "alice");
        assert_eq!(data.claims.iss, "https://issuer.test");
        assert_eq!(data.claims.roles, vec!["admin".to_string()]);
    }

    #[test]
    fn expired_token_is_rejected_by_verification() {
        let token = TokenBuilder::new("https://issuer.test", "falcon")
            .expired(600)
            .sign();
        let key = DecodingKey::from_rsa_components(JWKS_N, JWKS_E).unwrap();
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_audience(&["falcon"]);
        validation.set_issuer(&["https://issuer.test"]);
        validation.leeway = 0;
        assert!(decode::<Decoded>(&token, &key, &validation).is_err());
    }

    #[test]
    fn jwks_document_publishes_every_sig_key() {
        let doc = jwks();
        let keys = doc["keys"].as_array().unwrap();
        assert_eq!(keys.len(), 3);
        assert_eq!(keys[0]["kty"], "RSA");
        assert_eq!(keys[0]["kid"], KID);
        assert_eq!(keys[1]["kty"], "EC");
        assert_eq!(keys[1]["kid"], EC_KID);
        assert_eq!(keys[1]["crv"], EC_CRV);
        assert_eq!(keys[2]["kty"], "OKP");
        assert_eq!(keys[2]["kid"], ED_KID);
    }

    #[test]
    fn es256_token_verifies_against_the_published_ec_jwks() {
        let token = TokenBuilder::new("https://issuer.test", "falcon")
            .subject("bob")
            .es256()
            .sign();
        let key = DecodingKey::from_ec_components(EC_X, EC_Y).unwrap();
        let mut validation = Validation::new(Algorithm::ES256);
        validation.set_audience(&["falcon"]);
        validation.set_issuer(&["https://issuer.test"]);
        let data = decode::<Decoded>(&token, &key, &validation).unwrap();
        assert_eq!(data.claims.sub, "bob");
    }

    #[tokio::test]
    async fn mock_issuer_starts_and_exposes_an_issuer_url() {
        let issuer = MockIssuer::start().await;
        let url = issuer.issuer_url();
        assert!(url.starts_with("http://"), "issuer url was {url}");
    }
}
