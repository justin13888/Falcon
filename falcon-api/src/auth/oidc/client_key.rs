//! The Ed25519 key Falcon signs in to an issuer with, and the two JWTs that
//! prove it: the client assertion (RFC 7523) and the DPoP proof (RFC 9449).

use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair as _};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit as _, Mac as _};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

/// How long an assertion lasts, in seconds.
const ASSERTION_LIFETIME: i64 = 60;

/// The client's key, and the one its codes and tokens are bound to.
pub(super) struct ClientKey {
    client: Ed25519KeyPair,
    /// Derived from `client`, so every server that has the one has the
    /// other, and finishes a sign-in that another began.
    dpop: Ed25519KeyPair,
}

impl ClientKey {
    /// A PKCS#8 private key, as PEM or as the base64 a PEM holds.
    pub(super) fn parse(text: &str) -> Result<Self, &'static str> {
        const WRONG: &str = "not an Ed25519 private key in PKCS#8, as PEM or base64 \
                             (`openssl genpkey -algorithm ed25519` makes one)";
        let encoded: String = text
            .lines()
            .filter(|line| !line.starts_with("-----"))
            .flat_map(str::split_whitespace)
            .collect();
        let der = STANDARD.decode(encoded).map_err(|_| WRONG)?;
        // "Maybe unchecked": the form openssl writes has no public key to
        // check the private one against.
        let client = Ed25519KeyPair::from_pkcs8_maybe_unchecked(&der).map_err(|_| WRONG)?;
        let seed = client.seed().map_err(|_| WRONG)?;
        let seed = aws_lc_rs::encoding::AsBigEndian::<
            aws_lc_rs::encoding::Curve25519SeedBin<'static>,
        >::as_be_bytes(&seed)
        .map_err(|_| WRONG)?;
        let mut mac = Hmac::<Sha256>::new_from_slice(seed.as_ref()).map_err(|_| WRONG)?;
        mac.update(b"falcon-oidc-dpop-key-v1");
        let dpop =
            Ed25519KeyPair::from_seed_unchecked(&mac.finalize().into_bytes()).map_err(|_| WRONG)?;
        Ok(Self { client, dpop })
    }

    /// The public half, to register at the issuer.
    pub(super) fn public_jwk(&self) -> Value {
        jwk(&self.client)
    }

    /// The JWK thumbprint (RFC 7638) of the key codes are bound to.
    pub(super) fn dpop_thumbprint(&self) -> String {
        // serde_json writes an object's members sorted, as the thumbprint
        // needs them.
        URL_SAFE_NO_PAD.encode(Sha256::digest(jwk(&self.dpop).to_string()))
    }

    /// Who the client is, said to `issuer` alone (FAPI 2.0, 5.3.3.1).
    pub(super) fn assertion(&self, client_id: &str, issuer: &str, now: i64) -> String {
        sign(
            &self.client,
            &json!({ "alg": "EdDSA", "typ": "JWT" }),
            &json!({
                "iss": client_id,
                "sub": client_id,
                "aud": issuer,
                "jti": super::random(),
                "iat": now,
                "exp": now + ASSERTION_LIFETIME,
            }),
        )
    }

    /// That whoever sends this `POST` to `url` holds the key.
    pub(super) fn proof(&self, url: &str, nonce: Option<&str>, now: i64) -> String {
        let mut claims = json!({
            "jti": super::random(),
            "htm": "POST",
            "htu": url.split(['?', '#']).next().unwrap_or(url),
            "iat": now,
        });
        if let (Some(nonce), Some(claims)) = (nonce, claims.as_object_mut()) {
            claims.insert("nonce".into(), nonce.into());
        }
        let header = json!({ "alg": "EdDSA", "typ": "dpop+jwt", "jwk": jwk(&self.dpop) });
        sign(&self.dpop, &header, &claims)
    }
}

fn jwk(key: &Ed25519KeyPair) -> Value {
    json!({
        "crv": "Ed25519",
        "kty": "OKP",
        "x": URL_SAFE_NO_PAD.encode(key.public_key()),
    })
}

/// A compact JWS (RFC 7515) of `claims`.
fn sign(key: &Ed25519KeyPair, header: &Value, claims: &Value) -> String {
    let part = |value: &Value| URL_SAFE_NO_PAD.encode(value.to_string());
    let signed = format!("{}.{}", part(header), part(claims));
    let signature = URL_SAFE_NO_PAD.encode(key.sign(signed.as_bytes()));
    format!("{signed}.{signature}")
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};

    use super::*;

    /// The key of RFC 8037, appendix A, as `openssl` writes it.
    const PEM: &str = "-----BEGIN PRIVATE KEY-----\n\
        MC4CAQAwBQYDK2VwBCIEIJ1hsZ3v/VpguoRK9JLsLMREScVpezJpGXA7rAMcrn9g\n\
        -----END PRIVATE KEY-----\n";

    fn verified(token: &str, jwk: &Value) -> Value {
        let key = DecodingKey::from_ed_components(jwk["x"].as_str().unwrap()).unwrap();
        let mut validation = Validation::new(Algorithm::EdDSA);
        validation.validate_aud = false;
        validation.required_spec_claims.clear();
        decode::<Value>(token, &key, &validation).unwrap().claims
    }

    #[test]
    fn the_public_key_and_thumbprint_match_rfc_8037() {
        let key = ClientKey::parse(PEM).unwrap();
        assert_eq!(
            key.public_jwk()["x"],
            "11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo"
        );
        let thumbprint = Sha256::digest(key.public_jwk().to_string());
        assert_eq!(
            URL_SAFE_NO_PAD.encode(thumbprint),
            "kPrK_qmxVWaYVA9wwBF6Iuo3vVzz7TxHCTwXBygrS4k"
        );
    }

    #[test]
    fn a_key_is_read_as_pem_or_as_its_base64_and_nothing_else_is() {
        let line = PEM.lines().nth(1).unwrap();
        let (pem, line) = (
            ClientKey::parse(PEM).unwrap(),
            ClientKey::parse(line).unwrap(),
        );
        assert_eq!(pem.public_jwk(), line.public_jwk());
        // Every server derives the same key to bind to, and not the client's.
        assert_eq!(pem.dpop_thumbprint(), line.dpop_thumbprint());
        assert_ne!(jwk(&pem.dpop), pem.public_jwk());
        for wrong in ["", "secret", testkit::RSA_PRIVATE_KEY_PEM] {
            assert!(ClientKey::parse(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn an_assertion_names_the_issuer_alone_and_is_never_the_same_twice() {
        let key = ClientKey::parse(PEM).unwrap();
        let now = jiff::Timestamp::now().as_second();
        let assertion = || key.assertion("falcon", "https://idp.example", now);
        let (one, two) = (
            verified(&assertion(), &key.public_jwk()),
            verified(&assertion(), &key.public_jwk()),
        );
        assert_eq!(one["aud"], "https://idp.example");
        assert_eq!(
            (&one["iss"], &one["sub"]),
            (&"falcon".into(), &"falcon".into())
        );
        assert_eq!(one["exp"], now + 60);
        assert_ne!(one["jti"], two["jti"]);
    }

    #[test]
    fn a_proof_names_the_request_and_carries_its_own_key() {
        let key = ClientKey::parse(PEM).unwrap();
        let proof = key.proof("https://idp.example/token?a=b", Some("n"), 7);
        let header = decode_header(&proof).unwrap();
        assert_eq!(header.typ.as_deref(), Some("dpop+jwt"));
        let claims = verified(&proof, &jwk(&key.dpop));
        assert_eq!(claims["htu"], "https://idp.example/token");
        assert_eq!(
            (&claims["htm"], &claims["nonce"]),
            (&"POST".into(), &"n".into())
        );
        assert!(
            verified(
                &key.proof("https://idp.example/token", None, 7),
                &jwk(&key.dpop)
            )["nonce"]
                .is_null()
        );
    }
}
