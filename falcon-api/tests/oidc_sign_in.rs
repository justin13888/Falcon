//! Signing in at an OIDC issuer (adr/0103), from the first redirect to the
//! session, against an issuer that checks what FAPI 2.0 has it check and
//! answers `invalid_client` or `invalid_grant` to anything less.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use falcon_api::{AuthSettings, OidcSignIn, OidcVerifier};
use falcon_core::{AuthConfig, SecretSource};
use jiff::Timestamp;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use support::{ADMIN, Harness, Options};
use testkit::{ED_PRIVATE_KEY_PEM, ED_X, TokenBuilder};
use url::Url;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const CLIENT: &str = "falcon";
/// One that a header can only carry encoded.
const SECRET: &str = "p%ss:w+rd &";
const CALLBACK: &str = "https://nvr.example/api/auth/oidc/callback";

type Form = HashMap<String, String>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Client {
    /// `private_key_jwt`, PAR and DPoP, all required.
    Key,
    /// A secret, and nothing of those unless the document says so.
    Secret,
}

/// What the issuer does wrong, for Falcon to notice.
#[derive(Default)]
struct Wrong {
    /// Claims of the ID token in place of the right ones.
    claims: Map<String, Value>,
    token_type: Option<&'static str>,
    down: bool,
    /// Sends every `POST` on to here.
    redirect: Option<&'static str>,
}

struct Pending {
    request: Form,
    claims: Map<String, Value>,
}

struct State {
    issuer: String,
    client: Client,
    /// What the discovery document says in place of the usual; `null` is
    /// left out.
    document: Map<String, Value>,
    /// Assertions and proofs are good once.
    used: HashSet<String>,
    pushed: HashMap<String, Form>,
    codes: HashMap<String, Pending>,
    /// The nonce a proof must repeat, once set.
    dpop_nonce: Option<String>,
    refused: Vec<String>,
    wrong: Wrong,
    count: u32,
}

#[derive(Clone)]
struct Issuer {
    state: Arc<Mutex<State>>,
    server: Arc<MockServer>,
}

type Answer = Result<ResponseTemplate, String>;
type Handler = fn(&mut State, &Request) -> Answer;
struct Endpoint(Arc<Mutex<State>>, Handler);

impl Respond for Endpoint {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let mut state = self.0.lock();
        if state.wrong.down {
            return ResponseTemplate::new(503);
        }
        if let Some(to) = state.wrong.redirect
            && request.method.as_str() == "POST"
        {
            return ResponseTemplate::new(307).insert_header("Location", to);
        }
        match (self.1)(&mut state, request) {
            Ok(answer) => answer,
            Err(why) => {
                state.refused.push(why.clone());
                ResponseTemplate::new(400)
                    .set_body_json(json!({ "error": "invalid_request", "error_description": why }))
            }
        }
    }
}

fn form(request: &Request) -> Form {
    url::form_urlencoded::parse(&request.body)
        .into_owned()
        .collect()
}

fn need(holds: bool, what: &str) -> Result<(), String> {
    if holds { Ok(()) } else { Err(what.to_owned()) }
}

fn verified(token: &str, x: &str) -> Result<Value, String> {
    let key = DecodingKey::from_ed_components(x).map_err(|e| e.to_string())?;
    let mut validation = Validation::new(Algorithm::EdDSA);
    validation.validate_aud = false;
    validation.required_spec_claims.clear();
    Ok(decode::<Value>(token, &key, &validation)
        .map_err(|e| e.to_string())?
        .claims)
}

impl State {
    fn next(&mut self, what: &str) -> String {
        self.count += 1;
        format!("{what}-{}", self.count)
    }

    fn once(&mut self, claims: &Value) -> Result<(), String> {
        let jti = claims["jti"].as_str().ok_or("no jti")?.to_owned();
        need(self.used.insert(jti), "used before")
    }

    fn discovery(&mut self, _: &Request) -> Answer {
        let at = |path: &str| format!("{}{path}", self.issuer);
        let mut document = json!({
            "issuer": self.issuer,
            "jwks_uri": at("/jwks"),
            "authorization_endpoint": at("/authorize"),
            "token_endpoint": at("/token"),
        });
        if self.client == Client::Key {
            for (name, value) in [
                ("pushed_authorization_request_endpoint", json!(at("/par"))),
                ("require_pushed_authorization_requests", json!(true)),
                (
                    "token_endpoint_auth_methods_supported",
                    json!(["private_key_jwt"]),
                ),
                (
                    "token_endpoint_auth_signing_alg_values_supported",
                    json!(["EdDSA"]),
                ),
                ("dpop_signing_alg_values_supported", json!(["EdDSA"])),
                (
                    "authorization_response_iss_parameter_supported",
                    json!(true),
                ),
            ] {
                document[name] = value;
            }
        }
        for (name, value) in &self.document {
            document[name] = value.clone();
        }
        if let Value::Object(document) = &mut document {
            document.retain(|_, value| !value.is_null());
        }
        Ok(ResponseTemplate::new(200).set_body_json(document))
    }

    fn says(&self, name: &str, value: &Value) -> bool {
        self.document.get(name) == Some(value)
    }

    /// Whether authorization requests have to be pushed.
    fn pushes(&self) -> bool {
        self.client == Client::Key
            || self.says("require_pushed_authorization_requests", &json!(true))
    }

    fn authenticate(&mut self, request: &Request, form: &Form) -> Result<(), String> {
        let sent = url::form_urlencoded::parse(&request.body).count();
        need(sent == form.len(), "a parameter sent twice")?;
        if self.says(
            "token_endpoint_auth_methods_supported",
            &json!(["client_secret_post"]),
        ) {
            let is = |name: &str, value: &str| form.get(name).is_some_and(|v| v == value);
            need(!request.headers.contains_key("authorization"), "a header")?;
            return need(
                is("client_id", CLIENT) && is("client_secret", SECRET),
                "wrong secret",
            );
        }
        if self.client == Client::Secret {
            need(!form.contains_key("client_secret"), "a secret in the form")?;
            let encode =
                |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
            let pair = STANDARD.encode(format!("{}:{}", encode(CLIENT), encode(SECRET)));
            let sent = request.headers.get("authorization");
            return need(
                sent.is_some_and(|sent| sent == format!("Basic {pair}").as_str()),
                "wrong secret",
            );
        }
        need(
            form.get("client_assertion_type").map(String::as_str)
                == Some("urn:ietf:params:oauth:client-assertion-type:jwt-bearer"),
            "assertion type",
        )?;
        let claims = verified(form.get("client_assertion").ok_or("no assertion")?, ED_X)?;
        need(claims["aud"] == *self.issuer, "assertion aud")?;
        need(
            claims["iss"] == CLIENT && claims["sub"] == CLIENT,
            "assertion iss and sub",
        )?;
        let left = claims["exp"].as_i64().ok_or("no exp")? - Timestamp::now().as_second();
        need((1..=600).contains(&left), "assertion exp")?;
        self.once(&claims)
    }

    fn push(&mut self, request: &Request) -> Answer {
        let form = form(request);
        self.authenticate(request, &form)?;
        self.accept(&form)?;
        need(
            form.contains_key("dpop_jkt") == (self.client == Client::Key),
            "dpop_jkt",
        )?;
        let uri = self.next("urn:ietf:params:oauth:request_uri:r");
        self.pushed.insert(uri.clone(), form);
        Ok(ResponseTemplate::new(201)
            .set_body_json(json!({ "request_uri": uri, "expires_in": 60 })))
    }

    /// Check an authorization request, however it came.
    fn accept(&self, form: &Form) -> Result<(), String> {
        for (name, value) in [
            ("client_id", CLIENT),
            ("response_type", "code"),
            ("redirect_uri", CALLBACK),
            ("scope", "openid profile email"),
            ("code_challenge_method", "S256"),
        ] {
            need(form.get(name).map(String::as_str) == Some(value), name)?;
        }
        for name in ["state", "nonce", "code_challenge"] {
            need(form.get(name).is_some_and(|v| v.len() == 43), name)?;
        }
        Ok(())
    }

    /// The thumbprint of the key the proof is signed with.
    fn proof(&mut self, request: &Request) -> Result<String, String> {
        let proof = request.headers.get("dpop").ok_or("no proof")?;
        let proof = proof.to_str().map_err(|e| e.to_string())?;
        let header = decode_header(proof).map_err(|e| e.to_string())?;
        need(header.typ.as_deref() == Some("dpop+jwt"), "proof typ")?;
        let encoded = proof.split('.').next().unwrap_or_default();
        let header: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(encoded).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        let jwk = &header["jwk"];
        need(jwk["d"].is_null(), "a private key in the proof")?;
        let x = jwk["x"].as_str().ok_or("no jwk")?;
        let claims = verified(proof, x)?;
        need(
            claims["htm"] == "POST" && claims["htu"] == format!("{}/token", self.issuer),
            "proof request",
        )?;
        let age = Timestamp::now().as_second() - claims["iat"].as_i64().ok_or("no iat")?;
        need((-30..60).contains(&age), "proof iat")?;
        self.once(&claims)?;
        if let Some(nonce) = &self.dpop_nonce {
            need(claims["nonce"] == **nonce, "nonce wanted")?;
        }
        let canonical = format!(r#"{{"crv":"Ed25519","kty":"OKP","x":"{x}"}}"#);
        Ok(URL_SAFE_NO_PAD.encode(Sha256::digest(canonical)))
    }

    fn token(&mut self, request: &Request) -> Answer {
        let form = form(request);
        self.authenticate(request, &form)?;
        let bound = match (self.client, self.proof(request)) {
            (Client::Key, Err(why)) if why == "nonce wanted" => {
                return Ok(ResponseTemplate::new(400)
                    .insert_header("DPoP-Nonce", self.dpop_nonce.as_deref().unwrap_or_default())
                    .set_body_json(json!({ "error": "use_dpop_nonce" })));
            }
            (Client::Key, proof) => Some(proof?),
            (Client::Secret, _) => None,
        };
        let sent = |name: &str| form.get(name).cloned().unwrap_or_default();
        let pending = self.codes.remove(&sent("code")).ok_or("unknown code")?;
        let asked = &pending.request;
        need(sent("grant_type") == "authorization_code", "grant_type")?;
        need(
            sent("redirect_uri") == asked["redirect_uri"],
            "redirect_uri",
        )?;
        need(
            URL_SAFE_NO_PAD.encode(Sha256::digest(sent("code_verifier")))
                == asked["code_challenge"],
            "code_verifier",
        )?;
        need(bound.as_ref() == asked.get("dpop_jkt"), "another key")?;
        let mut token = TokenBuilder::new(&self.issuer, CLIENT)
            .eddsa()
            .claim("nonce", asked["nonce"].as_str());
        for (name, value) in pending.claims.iter().chain(&self.wrong.claims) {
            token = token.claim(name, value.clone());
        }
        let right = if bound.is_some() { "DPoP" } else { "Bearer" };
        Ok(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "opaque",
            "token_type": self.wrong.token_type.unwrap_or(right),
            "expires_in": 600,
            "id_token": token.sign(),
        })))
    }
}

impl Issuer {
    async fn start(client: Client) -> Self {
        let server = MockServer::start().await;
        let state = Arc::new(Mutex::new(State {
            issuer: server.uri(),
            client,
            document: Map::new(),
            used: HashSet::new(),
            pushed: HashMap::new(),
            codes: HashMap::new(),
            dpop_nonce: None,
            refused: Vec::new(),
            wrong: Wrong::default(),
            count: 0,
        }));
        let endpoints: [(&str, &str, Handler); 4] = [
            ("GET", "/.well-known/openid-configuration", State::discovery),
            ("GET", "/jwks", |_, _| {
                Ok(ResponseTemplate::new(200).set_body_json(testkit::jwks()))
            }),
            ("POST", "/par", State::push),
            ("POST", "/token", State::token),
        ];
        for (verb, at, answer) in endpoints {
            Mock::given(method(verb))
                .and(path(at))
                .respond_with(Endpoint(Arc::clone(&state), answer))
                .mount(&server)
                .await;
        }
        Self {
            state,
            server: Arc::new(server),
        }
    }

    fn url(&self) -> String {
        self.server.uri()
    }

    /// Have the discovery document say `these` in place of the usual.
    fn say(&self, these: Value) {
        let Value::Object(these) = these else {
            panic!("a document is an object")
        };
        self.state.lock().document = these;
    }

    /// What somebody at the issuer's page does: `claims` is who they are.
    /// Returns the query the browser goes back with.
    fn approve(&self, authorize: &str, claims: Value) -> Vec<(String, String)> {
        let url = Url::parse(authorize).unwrap();
        assert_eq!(url.path(), "/authorize");
        let sent: Form = url.query_pairs().into_owned().collect();
        let mut state = self.state.lock();
        let request = if state.pushes() {
            let names: HashSet<&str> = sent.keys().map(String::as_str).collect();
            assert_eq!(names, HashSet::from(["client_id", "request_uri"]));
            state.pushed.remove(&sent["request_uri"]).unwrap()
        } else {
            state.accept(&sent).unwrap();
            sent
        };
        let code = state.next("code");
        let mut back = vec![
            ("code".to_owned(), code.clone()),
            ("state".to_owned(), request["state"].clone()),
        ];
        if state.client == Client::Key {
            back.push(("iss".to_owned(), state.issuer.clone()));
        }
        let Value::Object(claims) = claims else {
            panic!("claims are an object")
        };
        state.codes.insert(code, Pending { request, claims });
        back
    }
}

struct Server {
    h: Harness,
    issuer: Issuer,
}

/// A browser's way through: what the last answer said.
struct Landed {
    to: String,
    session: Option<String>,
}

impl Landed {
    fn error(&self) -> &str {
        assert!(self.session.is_none(), "a failure opens no session");
        self.to
            .strip_prefix("/ui?sign_in_error=")
            .unwrap_or_else(|| panic!("not a failure: {}", self.to))
    }
}

fn credential(dir: &tempfile::TempDir, text: &str) -> Option<SecretSource> {
    let path = dir.path().join("credential");
    std::fs::write(&path, text).unwrap();
    Some(SecretSource::File { path })
}

/// Falcon as `client` of `issuer`, which it has not yet asked anything.
fn client_of(issuer: &Issuer, client: Client) -> (OidcVerifier, OidcSignIn) {
    let dir = tempfile::tempdir().unwrap();
    let mut config = AuthConfig {
        issuer: Some(Url::parse(&issuer.url()).unwrap()),
        client_id: Some(CLIENT.to_owned()),
        roles_claim: "groups".to_owned(),
        clock_skew: Duration::from_secs(5),
        ..AuthConfig::default()
    };
    match client {
        Client::Key => config.client_key = credential(&dir, ED_PRIVATE_KEY_PEM),
        Client::Secret => config.client_secret = credential(&dir, SECRET),
    }
    let verifier = OidcVerifier::from_config(&config).unwrap();
    let origin = Url::parse("https://nvr.example").unwrap();
    let sign_in = OidcSignIn::from_config(&config, &verifier, &origin).unwrap();
    (verifier, sign_in.unwrap())
}

impl Server {
    async fn start(client: Client, settings: AuthSettings) -> Self {
        let issuer = Issuer::start(client).await;
        let h = Self::over(&issuer, client, settings).await;
        Self { h, issuer }
    }

    async fn over(issuer: &Issuer, client: Client, settings: AuthSettings) -> Harness {
        let (verifier, sign_in) = client_of(issuer, client);
        Harness::with(Options {
            oidc: Some(Arc::new(verifier)),
            sign_in: Some(sign_in),
            settings,
            ..Options::default()
        })
        .await
    }

    /// Follow the sign-in button: where to, and the `state` cookie.
    async fn begin(&self, query: &str) -> (String, Option<String>) {
        let res = self
            .h
            .client
            .get(&format!("/api/auth/oidc/login{query}"))
            .send()
            .await;
        res.assert_status(303);
        let to = res.headers("location")[0].to_owned();
        let state = res
            .cookies()
            .into_iter()
            .find(|c| c.0 == "falcon_oidc_state")
            .map(|c| c.1.to_owned());
        if state.is_some() {
            let set = res.headers("set-cookie").join("\n");
            for part in ["HttpOnly", "SameSite=Lax", "Secure", "Path=/api/auth/oidc"] {
                assert!(set.contains(part), "{part} missing from {set}");
            }
        }
        (to, state)
    }

    async fn come_back(&self, query: &[(String, String)], state: Option<&str>) -> Landed {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(query)
            .finish();
        let mut request = self
            .h
            .client
            .get(&format!("/api/auth/oidc/callback?{query}"));
        if let Some(state) = state {
            request = request.cookie("falcon_oidc_state", state);
        }
        let res = request.send().await;
        res.assert_status(303);
        let session = res
            .cookies()
            .into_iter()
            .find(|c| c.0 == "falcon_session")
            .map(|c| c.1.to_owned());
        if session.is_some() {
            let set = res.headers("set-cookie").join("\n");
            for part in ["Max-Age=86400", "SameSite=Strict", "HttpOnly", "Secure"] {
                assert!(set.contains(part), "{part} missing from {set}");
            }
            assert!(set.contains("Max-Age=0"), "the state is forgotten: {set}");
        }
        Landed {
            to: res.headers("location")[0].to_owned(),
            session,
        }
    }

    /// All of it, as somebody with `claims`.
    async fn sign_in(&self, claims: Value) -> Landed {
        let (to, state) = self.begin("").await;
        let back = self.issuer.approve(&to, claims);
        self.come_back(&back, state.as_deref()).await
    }

    async fn me(&self, session: &str) -> Value {
        let res = self
            .h
            .client
            .get("/api/me")
            .cookie("falcon_session", session)
            .send()
            .await;
        res.assert_status(200);
        res.json()
    }
}

/// With a key or with a secret, somebody who signed in at the issuer has a
/// session like any other, and their groups give the role, each time anew.
#[tokio::test]
async fn a_sign_in_ends_in_a_session_with_the_role_of_the_groups() {
    for client in [Client::Key, Client::Secret] {
        let s = Server::start(client, AuthSettings::default()).await;
        for role in ["viewer", "admin", "operator"] {
            let who = json!({ "sub": "7", "preferred_username": "nadia", "groups": ["x", role] });
            let landed = s.sign_in(who).await;
            assert_eq!(landed.to, "/ui", "{:?}", s.issuer.state.lock().refused);
            let me = s.me(&landed.session.unwrap()).await;
            assert_eq!(
                (&me["username"], &me["role"]),
                (&"nadia".into(), &role.into())
            );
            assert_eq!(me["credential"], "session");
        }
        assert_eq!(s.issuer.state.lock().refused, Vec::<String>::new());
        s.h.client.assert_conformance();
    }
}

/// The other ways a client with a secret is asked to prove itself.
#[tokio::test]
async fn a_secret_goes_the_way_the_issuer_takes_it() {
    let post = json!(["client_secret_post"]);
    let both = json!(["client_secret_post", "client_secret_basic"]);
    for (methods, pushed) in [
        (post.clone(), false),
        (post, true),
        (both, false),
        (Value::Null, true),
    ] {
        let s = Server::start(Client::Secret, AuthSettings::default()).await;
        let mut says = json!({ "token_endpoint_auth_methods_supported": methods });
        if pushed {
            says["pushed_authorization_request_endpoint"] =
                format!("{}/par", s.issuer.url()).into();
            says["require_pushed_authorization_requests"] = true.into();
        }
        s.issuer.say(says);
        let landed = s.sign_in(json!({ "sub": "7" })).await;
        let refused = s.issuer.state.lock().refused.clone();
        assert_eq!(refused, Vec::<String>::new(), "{methods} {pushed}");
        assert!(landed.session.is_some(), "{methods} {pushed}");
    }
}

/// A key asks for all of FAPI 2.0. An issuer that leaves a part out, or
/// lists only other ways, is refused with the name of what is missing, and
/// is sent nothing.
#[tokio::test]
async fn an_issuer_that_lacks_what_a_key_needs_is_refused_by_name() {
    let others = json!(["client_secret_basic", "ES256"]);
    for (field, wrong, missing) in [
        (
            "pushed_authorization_request_endpoint",
            vec![Value::Null],
            "pushed authorization requests",
        ),
        (
            "token_endpoint_auth_methods_supported",
            vec![Value::Null, others.clone()],
            "private_key_jwt",
        ),
        (
            "token_endpoint_auth_signing_alg_values_supported",
            vec![Value::Null, others.clone()],
            "client assertions signed with EdDSA",
        ),
        (
            "dpop_signing_alg_values_supported",
            vec![Value::Null, others],
            "DPoP with EdDSA",
        ),
    ] {
        for value in wrong {
            let issuer = Issuer::start(Client::Key).await;
            issuer.say(json!({ field: value }));
            let (_, sign_in) = client_of(&issuer, Client::Key);
            let Err(refused) = sign_in.begin().await else {
                panic!("accepted without {missing}")
            };
            assert_eq!(
                refused.to_string(),
                format!(
                    "the issuer does not say it supports {missing}, which auth.client_key \
                     needs; auth.client_secret works without"
                )
            );
            let requests = issuer.server.received_requests().await.unwrap();
            assert!(requests.iter().all(|r| r.method.as_str() == "GET"));
        }
    }

    let s = Server::start(Client::Key, AuthSettings::default()).await;
    s.issuer
        .say(json!({ "dpop_signing_alg_values_supported": null }));
    assert_eq!(s.begin("").await.0, "/ui?sign_in_error=failed");
}

/// A redirect takes no credential along.
#[tokio::test]
async fn a_request_with_a_credential_follows_no_redirect() {
    let s = Server::start(Client::Key, AuthSettings::default()).await;
    s.issuer.state.lock().wrong.redirect = Some("/elsewhere");
    assert_eq!(s.begin("").await.0, "/ui?sign_in_error=failed");
    let requests = s.issuer.server.received_requests().await.unwrap();
    assert!(requests.iter().any(|r| r.url.path() == "/par"));
    assert!(requests.iter().all(|r| r.url.path() != "/elsewhere"));
}

/// The way in for the CLI where nobody has a password: a session from the
/// issuer makes API tokens, which outlive it.
#[tokio::test]
async fn somebody_from_the_issuer_can_make_an_api_token() {
    let settings = AuthSettings {
        local_accounts: false,
        ..AuthSettings::default()
    };
    let s = Server::start(Client::Key, settings).await;
    let landed = s.sign_in(json!({ "sub": "7", "groups": ["admin"] })).await;
    let created: Value =
        s.h.client
            .post("/api/me/tokens")
            .cookie("falcon_session", &landed.session.unwrap())
            .header("X-Falcon-CSRF", "1")
            .json(&json!({ "name": "cli", "scopes": ["view"] }))
            .send()
            .await
            .json();
    s.h.client
        .get("/api/me")
        .bearer(created["token"].as_str().unwrap())
        .send()
        .await
        .assert_status(200);
}

#[tokio::test]
async fn the_browser_ends_at_the_page_it_came_from() {
    let s = Server::start(Client::Key, AuthSettings::default()).await;
    for (asked, ends) in [
        (
            "?return_to=/ui/exports%3Fcamera%3D1",
            "/ui/exports?camera=1",
        ),
        ("?return_to=https://evil.example/ui", "/ui"),
        ("?return_to=//evil.example", "/ui"),
    ] {
        let (to, state) = s.begin(asked).await;
        let back = s.issuer.approve(&to, json!({ "sub": "7" }));
        assert_eq!(s.come_back(&back, state.as_deref()).await.to, ends);
    }
}

/// An issuer that wants its nonce in the proof gets it, with a new
/// assertion, since the first is used up.
#[tokio::test]
async fn a_proof_is_repeated_with_the_nonce_the_issuer_asks_for() {
    let s = Server::start(Client::Key, AuthSettings::default()).await;
    s.issuer.state.lock().dpop_nonce = Some("fresh".to_owned());
    assert!(s.sign_in(json!({ "sub": "7" })).await.session.is_some());
}

/// Nothing an issuer, or somebody in its place, gets wrong opens a session.
#[tokio::test]
async fn an_answer_that_does_not_hold_is_refused() {
    let s = Server::start(Client::Key, AuthSettings::default()).await;
    let now = Timestamp::now().as_second();
    for wrong in [
        json!({ "nonce": "another" }),
        json!({ "nonce": null }),
        json!({ "aud": "another" }),
        json!({ "aud": null }),
        json!({ "aud": [CLIENT, "another"] }),
        json!({ "aud": [CLIENT, "another"], "azp": "another" }),
        json!({ "azp": "another" }),
        json!({ "azp": 7 }),
        json!({ "iss": "https://evil.example" }),
        json!({ "iss": null }),
        json!({ "exp": now - 60 }),
        json!({ "exp": null }),
        json!({ "iat": now + 60 }),
        json!({ "iat": null }),
        json!({ "iat": "now" }),
        json!({ "nbf": now + 60 }),
        json!({ "sub": null }),
    ] {
        let Value::Object(claims) = wrong.clone() else {
            unreachable!()
        };
        s.issuer.state.lock().wrong.claims = claims;
        let landed = s.sign_in(json!({ "sub": "7", "groups": ["admin"] })).await;
        assert_eq!(landed.error(), "failed", "{wrong}");
    }
    s.issuer.state.lock().wrong = Wrong {
        token_type: Some("Bearer"),
        ..Wrong::default()
    };
    let landed = s.sign_in(json!({ "sub": "7" })).await;
    assert_eq!(landed.error(), "failed", "a token bound to no key");

    s.issuer.state.lock().wrong = Wrong::default();
    // An issuer that names several clients, and this one as who asked.
    let both = json!({ "sub": "7", "aud": [CLIENT, "another"], "azp": CLIENT });
    assert!(s.sign_in(both).await.session.is_some());
    // Times may be fractions (RFC 7519, section 2).
    let fraction = json!({ "sub": "7", "iat": 1_700_000_000.5 });
    assert!(s.sign_in(fraction).await.session.is_some());
}

/// `iss` says whose answer it is (RFC 9207): with a key it has to be there,
/// and it is never another issuer's.
#[tokio::test]
async fn an_answer_of_another_issuer_is_refused_before_its_code_is_used() {
    for (client, without) in [(Client::Key, "failed"), (Client::Secret, "")] {
        let s = Server::start(client, AuthSettings::default()).await;
        for iss in [Some("https://evil.example"), None] {
            let (to, state) = s.begin("").await;
            let mut back = s.issuer.approve(&to, json!({ "sub": "7" }));
            back.retain(|(name, _)| name != "iss");
            back.extend(iss.map(|iss| ("iss".to_owned(), iss.to_owned())));
            let landed = s.come_back(&back, state.as_deref()).await;
            if iss.is_none() && without.is_empty() {
                assert!(landed.session.is_some());
            } else {
                assert_eq!(landed.error(), "failed");
                assert!(s.issuer.state.lock().codes.contains_key(&back[0].1));
                s.issuer.state.lock().codes.clear();
            }
        }
    }
}

/// A sign-in ends once, and in the browser it began in: a link that somebody
/// else's sign-in is behind signs nobody in, and does not use it up.
#[tokio::test]
async fn a_sign_in_ends_once_and_where_it_began() {
    let s = Server::start(Client::Key, AuthSettings::default()).await;
    let (to, mine) = s.begin("").await;
    let back = s.issuer.approve(&to, json!({ "sub": "7" }));
    let (_, theirs) = s.begin("").await;
    for state in [None, Some("x"), theirs.as_deref()] {
        assert_eq!(s.come_back(&back, state).await.error(), "expired");
    }
    assert!(s.come_back(&back, mine.as_deref()).await.session.is_some());
    assert_eq!(s.come_back(&back, mine.as_deref()).await.error(), "expired");
}

#[tokio::test]
async fn a_refusal_at_the_issuer_is_told() {
    let s = Server::start(Client::Key, AuthSettings::default()).await;
    for (error, told) in [("access_denied", "denied"), ("server_error", "failed")] {
        let (to, state) = s.begin("").await;
        let mut back = s.issuer.approve(&to, json!({ "sub": "7" }));
        back.retain(|(name, _)| name != "code");
        back.push(("error".to_owned(), error.to_owned()));
        let landed = s.come_back(&back, state.as_deref()).await;
        assert_eq!(landed.error(), told);
    }
}

/// An issuer that is down stops new sign-ins and nothing else, and they
/// work again once it is back, without a restart.
#[tokio::test]
async fn only_new_sign_ins_wait_for_an_issuer_that_is_down() {
    let issuer = Issuer::start(Client::Key).await;
    issuer.state.lock().wrong.down = true;
    let h = Server::over(&issuer, Client::Key, AuthSettings::default()).await;
    let s = Server { h, issuer };
    let (to, state) = s.begin("").await;
    assert_eq!(to, "/ui?sign_in_error=issuer_unavailable");
    assert!(state.is_none());
    s.h.client
        .get("/api/me")
        .bearer(ADMIN)
        .send()
        .await
        .assert_status(200);

    s.issuer.state.lock().wrong.down = false;
    // A failure is remembered for a second.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let session = s.sign_in(json!({ "sub": "7" })).await.session.unwrap();

    s.issuer.state.lock().wrong.down = true;
    s.me(&session).await;
}

/// Anybody may begin a sign-in, and each costs a row and a request to the
/// issuer, so one client cannot begin them without end.
#[tokio::test]
async fn sign_ins_begun_by_one_client_are_limited() {
    let s = Server::start(Client::Key, AuthSettings::default()).await;
    for _ in 0..100 {
        assert!(s.begin("").await.1.is_some());
    }
    assert_eq!(s.begin("").await.0, "/ui?sign_in_error=throttled");
}

/// Somebody whose account is disabled here stays out, whatever the issuer
/// says.
#[tokio::test]
async fn a_disabled_account_gets_no_session() {
    let s = Server::start(Client::Key, AuthSettings::default()).await;
    let landed = s.sign_in(json!({ "sub": "7" })).await;
    let me = s.me(&landed.session.unwrap()).await;
    s.h.client
        .patch(&format!("/api/users/{}", me["id"].as_str().unwrap()))
        .bearer(ADMIN)
        .json(&json!({ "disabled": true }))
        .send()
        .await
        .assert_status(200);
    let landed = s.sign_in(json!({ "sub": "7" })).await;
    assert_eq!(landed.error(), "disabled");
}

/// With local accounts off no password, session or token of theirs works,
/// and nobody can set the server up.
#[tokio::test]
async fn local_accounts_can_be_off() {
    let settings = AuthSettings {
        local_accounts: false,
        ..AuthSettings::default()
    };
    let s = Server::start(Client::Key, settings.clone()).await;
    s.h.client
        .get("/api/me")
        .bearer(ADMIN)
        .send()
        .await
        .assert_status(401);
    s.h.client
        .post("/api/auth/login")
        .json(&json!({ "username": "alice", "password": "a password", "transport": "bearer" }))
        .send()
        .await
        .assert_status(403);
    assert!(s.sign_in(json!({ "sub": "7" })).await.session.is_some());
    s.h.client.assert_conformance();

    let empty = Harness::with(Options {
        settings,
        seed: false,
        ..Options::default()
    })
    .await;
    let setup: Value = empty.client.get("/api/setup").send().await.json();
    assert_eq!(setup["required"], false);
    let auth = &empty.api.context().auth;
    assert!(auth.issue_setup_token().await.unwrap().is_none());
    empty
        .client
        .post("/api/setup")
        .json(&json!({ "setup_token": "x", "username": "root", "password": "correct horse" }))
        .send()
        .await
        .assert_status(409);
}

#[tokio::test]
async fn there_is_nothing_to_sign_in_at_without_a_client() {
    let h = Harness::new().await;
    for path in ["/api/auth/oidc/login", "/api/auth/oidc/callback"] {
        h.client.get(path).send().await.assert_status(404);
    }
    h.client.assert_conformance();
}

/// Sign-ins are audited under the account, and failures too; neither entry
/// has a code or a token in it.
#[tokio::test]
async fn sign_ins_are_audited() {
    let s = Server::start(Client::Key, AuthSettings::default()).await;
    let session = s.sign_in(json!({ "sub": "7" })).await.session.unwrap();
    s.issuer.state.lock().wrong.claims = Map::from_iter([("nonce".to_owned(), json!("x"))]);
    s.sign_in(json!({ "sub": "7" })).await;
    let rows = s.h.infra.repos.audit.list(None, None, 10, 0).await.unwrap();
    let find = |action: &str| rows.iter().find(|row| row.action == action).unwrap();
    assert!(find("auth.login").actor.starts_with("user:"));
    let failed = find("auth.login_failed");
    assert_eq!(
        failed.details.as_ref().unwrap(),
        &json!({ "via": "oidc", "reason": "failed" })
    );
    let text = format!("{rows:?}");
    assert!(
        !text.contains(&session) && !text.contains("code-"),
        "{text}"
    );
}

/// A credential that is missing or is none is found at startup.
#[test]
fn a_credential_that_is_none_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let config = AuthConfig {
        issuer: Some(Url::parse("https://idp.example").unwrap()),
        client_id: Some(CLIENT.to_owned()),
        ..AuthConfig::default()
    };
    let origin = Url::parse("https://nvr.example").unwrap();
    let verifier = OidcVerifier::from_config(&config).unwrap();
    let absent = Some(SecretSource::File {
        path: dir.path().join("absent"),
    });
    for key in [None, absent, credential(&dir, "no key")] {
        let config = AuthConfig {
            client_key: key,
            ..config.clone()
        };
        let refused = OidcSignIn::from_config(&config, &verifier, &origin).unwrap_err();
        assert!(refused.to_string().contains("auth.client_key"), "{refused}");
    }
}
