//! The in-process API every integration test drives: a fresh in-memory
//! database, the real router, and a [`TestClient`] that checks each
//! response against the OpenAPI description.
//!
//! Three accounts are seeded, each with a bearer session whose token is a
//! constant: [`ADMIN`], [`OPERATOR`] and [`VIEWER`]. The operator and the
//! viewer see every camera, so a test about something else need not grant
//! cameras; [`Harness::account`] makes a narrower one.

#![allow(dead_code, unreachable_pub, clippy::unwrap_used)]

pub mod exports;
pub mod faces;
pub mod photos;
pub mod push;

use std::collections::HashMap;
use std::sync::Arc;

use bytes::Bytes;
use falcon_api::{
    Api, ApiContext, AuthSettings, Authn, CameraChecker, CameraLifecycle, DiscoveryBackend,
    EventSearcher, JournalFeed, NoCameraCheck, NoDiscovery, NoopCameraLifecycle, SettingsLifecycle,
    SnapshotSource, StorageDisks, Talkback, TokenVerifier, secret_digest,
};
use falcon_core::{CameraId, PortError, ReviewItemId, SessionId, StillRow, StillStore, UserId};
use falcon_db::{CameraRepo, Role, Session, SessionTransport, User};
use jiff::{SignedDuration, Timestamp};
use kynos::test::TestClient;
use testkit::TestInfra;
use tokio_util::sync::CancellationToken;
use url::Url;

/// A session token for the seeded admin, `alice`.
pub const ADMIN: &str = "falcon_s_admin";
/// A session token for the seeded operator, `olivia`.
pub const OPERATOR: &str = "falcon_s_operator";
/// A session token for the seeded viewer, `victor`.
pub const VIEWER: &str = "falcon_s_viewer";
/// The password of every account the harness makes.
pub const PASSWORD: &str = "correct horse battery";

/// What a test may swap out of the context.
pub struct Options {
    pub lifecycle: Arc<dyn CameraLifecycle>,
    pub settings_lifecycle: Arc<dyn SettingsLifecycle>,
    pub discovery: Arc<dyn DiscoveryBackend>,
    pub camera_checker: Arc<dyn CameraChecker>,
    /// The master key camera credentials are sealed under; `None` is a
    /// deployment without one.
    pub master_key: Option<[u8; 32]>,
    /// A key vault that replaces `master_key`'s, for a test that acts when
    /// the key is read.
    pub key_vault: Option<Arc<dyn falcon_storage::KeyVault>>,
    /// The OIDC verifier; `None` is a local-accounts-only deployment.
    pub oidc: Option<Arc<dyn TokenVerifier>>,
    /// The client people sign in through at the issuer, if any.
    pub sign_in: Option<falcon_api::OidcSignIn>,
    pub settings: AuthSettings,
    /// Seed [`ADMIN`], [`OPERATOR`] and [`VIEWER`]; `false` leaves the
    /// database without accounts, for first-run setup.
    pub seed: bool,
    pub exports: Arc<exports::FakeExports>,
    /// Wraps the camera repository the API writes through, for a test that
    /// acts when the API reaches the store; `infra.repos.cameras` stays the
    /// plain one, so a test inspects what was really stored.
    pub cameras: Option<CameraRepoWrapper>,
    pub stills: Arc<dyn StillStore>,
    pub snapshots: Arc<dyn SnapshotSource>,
    pub talkback: Arc<dyn Talkback>,
    /// Searches events in words; `None` is a server with search off.
    pub event_search: Option<Arc<dyn EventSearcher>>,
    /// Embeds enrolled photos; `None` is a server without face recognition.
    pub enroller: Option<Arc<falcon_vision::FaceEnroller>>,
    /// The disks footage is on; `None` is an object-storage deployment.
    pub disks: Option<StorageDisks>,
}

/// The JPEGs of stills, by storage key.
#[derive(Default)]
pub struct MemoryStills(parking_lot::Mutex<HashMap<String, Bytes>>);

#[async_trait::async_trait]
impl StillStore for MemoryStills {
    async fn put(&self, still: &StillRow, jpeg: Bytes) -> Result<(), PortError> {
        self.0.lock().insert(still.storage_key.clone(), jpeg);
        Ok(())
    }
    async fn open(&self, still: &StillRow) -> Result<Option<Bytes>, PortError> {
        Ok(self.0.lock().get(&still.storage_key).cloned())
    }
}

/// Descriptions stored in the clear.
struct PlainDescriptions(Arc<dyn falcon_db::DescriptionRepo>);

#[async_trait::async_trait]
impl falcon_core::EventDescriptions for PlainDescriptions {
    async fn of(&self, items: &[ReviewItemId]) -> Result<HashMap<ReviewItemId, String>, PortError> {
        let rows = self.0.for_items(items).await.map_err(PortError::new)?;
        Ok(rows
            .into_iter()
            .map(|d| (d.review_item_id, String::from_utf8(d.description).unwrap()))
            .collect())
    }
}

/// Builds the camera repository the API sees from the real one.
pub type CameraRepoWrapper = Box<dyn FnOnce(Arc<dyn CameraRepo>) -> Arc<dyn CameraRepo> + Send>;

impl Default for Options {
    fn default() -> Self {
        Self {
            lifecycle: Arc::new(NoopCameraLifecycle),
            settings_lifecycle: Arc::new(NoopCameraLifecycle),
            discovery: Arc::new(NoDiscovery),
            camera_checker: Arc::new(NoCameraCheck),
            master_key: Some([7; 32]),
            key_vault: None,
            oidc: None,
            sign_in: None,
            settings: AuthSettings::default(),
            seed: true,
            exports: Arc::default(),
            cameras: None,
            stills: Arc::new(MemoryStills::default()),
            snapshots: Arc::new(NoopCameraLifecycle),
            talkback: Arc::new(NoopCameraLifecycle),
            event_search: None,
            enroller: Some(photos::enroller(&[])),
            disks: None,
        }
    }
}

/// The API over a fresh database.
pub struct Harness {
    pub infra: TestInfra,
    pub api: Api,
    pub client: TestClient<Api>,
    pub admin_id: Option<UserId>,
    pub exports: Arc<exports::FakeExports>,
    /// The sealer the API seals camera credentials with: its data keys
    /// live in memory, so only it opens what the API sealed.
    pub credentials: falcon_storage::CredentialSealer,
}

impl Harness {
    pub async fn new() -> Self {
        Self::with(Options::default()).await
    }

    pub async fn with(options: Options) -> Self {
        let infra = TestInfra::new().await.unwrap();
        let auth = Authn::new(
            infra.repos.clone(),
            options.settings,
            options.oidc,
            options.sign_in,
        );
        let credentials = match options.key_vault {
            Some(vault) => {
                falcon_storage::CredentialSealer::new(Arc::new(falcon_storage::Envelope::new(
                    vault,
                    Arc::new(falcon_storage::MemoryDekStore::default()),
                )))
            }
            None => testkit::credential_sealer(options.master_key),
        };
        let mut repositories = infra.repos.clone();
        if let Some(wrap) = options.cameras {
            repositories.cameras = wrap(repositories.cameras);
        }
        let context = ApiContext {
            repositories,
            public_origin: Url::parse("https://nvr.example").unwrap(),
            matcher: Arc::new(falcon_vision::CosineFaceMatcher::new(
                Arc::new(infra.repos.clone()),
                falcon_vision::MatchRules::default(),
            )),
            enroller: options.enroller,
            face_memory: Arc::new(faces::PlainFaces(infra.repos.unassigned_faces.clone())),
            camera_lifecycle: options.lifecycle,
            settings_lifecycle: options.settings_lifecycle,
            credentials: credentials.clone(),
            discovery: options.discovery,
            camera_checker: options.camera_checker,
            feed: JournalFeed::default(),
            exports: options.exports.clone(),
            // The real engine over the harness's database and bus; nothing
            // drains its outbox.
            alerts: Arc::new(falcon_alerts::AlertEngine::new(
                Arc::new(infra.repos.clone()),
                infra.bus.clone(),
                falcon_core::WallClock::shared(),
                Arc::new(tokio::sync::Notify::new()),
            )),
            push: Arc::new(push::FakePush),
            camera_stats: falcon_core::CameraStats::new(),
            copies: falcon_api::Copies::default(),
            stills: options.stills,
            snapshots: options.snapshots,
            talkback: options.talkback,
            descriptions: Arc::new(PlainDescriptions(infra.repos.descriptions.clone())),
            event_search: options.event_search,
            disks: options.disks,
            shutdown: CancellationToken::new(),
            auth,
        };
        let api = Api::new(context);
        let client = TestClient::new(falcon_api::service(api.clone()).unwrap());
        let mut h = Self {
            infra,
            api,
            client,
            admin_id: None,
            exports: options.exports,
            credentials,
        };
        if options.seed {
            h.admin_id = Some(h.account_with("alice", Role::Admin, true, ADMIN).await);
            h.account_with("olivia", Role::Operator, true, OPERATOR)
                .await;
            h.account_with("victor", Role::Viewer, true, VIEWER).await;
        }
        h
    }

    /// Insert a camera row directly, bypassing the API.
    pub async fn camera(&self, name: &str) -> CameraId {
        self.infra.insert_camera(name).await.unwrap()
    }

    /// An account that sees only the cameras granted to it, with a bearer
    /// session; returns its id and session token.
    pub async fn account(&self, name: &str, role: Role) -> (UserId, String) {
        let token = format!("falcon_s_{name}");
        let id = self.account_with(name, role, false, &token).await;
        (id, token)
    }

    /// Grant `user` exactly `cameras`.
    pub async fn grant(&self, user: UserId, cameras: &[CameraId]) {
        self.infra
            .repos
            .grants
            .replace(user, cameras)
            .await
            .unwrap();
    }

    async fn account_with(&self, name: &str, role: Role, all: bool, token: &str) -> UserId {
        let now = Timestamp::now();
        let user = User {
            id: UserId::new(),
            username: name.into(),
            display_name: None,
            password_hash: Some(falcon_api::hash_password_blocking(PASSWORD).unwrap()),
            role,
            all_cameras: all,
            disabled: false,
            oidc: None,
            created_at: now,
            updated_at: now,
        };
        self.infra.repos.users.create(&user).await.unwrap();
        let session = Session {
            id: SessionId::new(),
            token_hash: secret_digest(token),
            user_id: user.id,
            transport: SessionTransport::Bearer,
            created_at: now,
            expires_at: now + SignedDuration::from_hours(1),
        };
        self.infra.repos.sessions.create(&session).await.unwrap();
        user.id
    }
}
