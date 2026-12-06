//! Accounts, sign-in, sessions and API tokens (adr/0005).

use jiff::Timestamp;
use kynos::prelude::*;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::auth::{CameraAccess, CredentialKind, Permission, Principal};

/// What an account may do. Each role holds every permission of the one
/// before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Schema)]
#[serde(rename_all = "snake_case")]
pub enum AccountRole {
    /// Watches live and recorded footage and reads events.
    Viewer,
    /// A viewer who also acknowledges, bookmarks and marks events.
    Operator,
    /// Configures cameras, faces and accounts, reads the audit log, and
    /// sees every camera.
    Admin,
}

impl From<falcon_db::Role> for AccountRole {
    fn from(r: falcon_db::Role) -> Self {
        match r {
            falcon_db::Role::Viewer => Self::Viewer,
            falcon_db::Role::Operator => Self::Operator,
            falcon_db::Role::Admin => Self::Admin,
        }
    }
}

impl From<AccountRole> for falcon_db::Role {
    fn from(r: AccountRole) -> Self {
        match r {
            AccountRole::Viewer => Self::Viewer,
            AccountRole::Operator => Self::Operator,
            AccountRole::Admin => Self::Admin,
        }
    }
}

/// A permission an API token may carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Schema)]
#[serde(rename_all = "snake_case")]
pub enum TokenScope {
    /// Read cameras, footage, events and review items.
    View,
    /// Acknowledge, bookmark and mark events and review items.
    Operate,
    /// Administrative operations.
    Admin,
}

impl From<TokenScope> for Permission {
    fn from(s: TokenScope) -> Self {
        match s {
            TokenScope::View => Self::View,
            TokenScope::Operate => Self::Operate,
            TokenScope::Admin => Self::Admin,
        }
    }
}

impl From<Permission> for TokenScope {
    fn from(p: Permission) -> Self {
        match p {
            Permission::View => Self::View,
            Permission::Operate => Self::Operate,
            Permission::Admin => Self::Admin,
        }
    }
}

/// How the caller authenticated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Schema)]
#[serde(rename_all = "snake_case")]
pub enum CredentialType {
    Session,
    ApiToken,
    Oidc,
    /// `auth.enabled = false`: every request is the development admin.
    Development,
}

/// The authenticated caller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct Me {
    /// The account's id; absent for the development principal.
    pub id: Option<Uuid>,
    pub username: String,
    pub role: AccountRole,
    /// What this credential may do: the role's permissions, narrowed by an
    /// API token's scopes.
    pub permissions: Vec<TokenScope>,
    /// Whether the account sees every camera; when `false`, `cameras` lists
    /// the ones it may.
    pub all_cameras: bool,
    pub cameras: Vec<Uuid>,
    pub credential: CredentialType,
}

impl From<Principal> for Me {
    fn from(p: Principal) -> Self {
        let (all_cameras, cameras) = match p.cameras {
            CameraAccess::All => (true, Vec::new()),
            CameraAccess::Only(set) => (false, set.into_iter().map(|c| c.as_uuid()).collect()),
        };
        Self {
            id: p.user_id.map(|u| u.as_uuid()),
            username: p.username,
            role: p.role.into(),
            permissions: p.permissions.into_iter().map(TokenScope::from).collect(),
            all_cameras,
            cameras,
            credential: match p.credential {
                CredentialKind::Session(_) => CredentialType::Session,
                CredentialKind::ApiToken(_) => CredentialType::ApiToken,
                CredentialKind::Oidc => CredentialType::Oidc,
                CredentialKind::Development => CredentialType::Development,
            },
        }
    }
}

/// Where a login's session secret is delivered.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, Schema)]
#[serde(rename_all = "snake_case")]
pub enum LoginTransport {
    /// An HttpOnly `falcon_session` cookie, for the web client.
    #[default]
    Cookie,
    /// A session token in the response body, sent back as
    /// `Authorization: Bearer`, for apps and the CLI.
    Bearer,
}

/// A sign-in with a local account's password.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct Login {
    pub username: String,
    pub password: String,
    /// `cookie` when absent.
    pub transport: Option<LoginTransport>,
}

/// A session a login opened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct LoginSession {
    pub session_id: Uuid,
    pub expires_at: Timestamp,
    /// The bearer token, for a `bearer` login only; a cookie login sets the
    /// cookie instead and this is absent.
    pub token: Option<String>,
    pub user: Account,
}

/// Whether first-run setup is still open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct SetupStatus {
    /// No account exists: `POST /api/setup` creates the first admin with
    /// the one-time token the server logged at startup.
    pub required: bool,
}

/// The first admin account, created with the setup token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct Setup {
    /// The one-time token the server logged at startup.
    pub setup_token: String,
    pub username: String,
    pub password: String,
}

/// An account, as an admin or its owner sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct Account {
    pub id: Uuid,
    pub username: String,
    pub display_name: Option<String>,
    pub role: AccountRole,
    /// Sees every camera; otherwise only its grants. Admins always do.
    pub all_cameras: bool,
    pub disabled: bool,
    /// Signs in with a password; `false` for an OIDC-only account.
    pub has_password: bool,
    /// The OIDC issuer the account is linked to, if any.
    pub oidc_issuer: Option<String>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

impl From<falcon_db::User> for Account {
    fn from(u: falcon_db::User) -> Self {
        Self {
            id: u.id.as_uuid(),
            username: u.username,
            display_name: u.display_name,
            role: u.role.into(),
            all_cameras: u.all_cameras,
            disabled: u.disabled,
            has_password: u.password_hash.is_some(),
            oidc_issuer: u.oidc.map(|o| o.issuer),
            created_at: u.created_at,
            updated_at: u.updated_at,
        }
    }
}

/// A new local account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct CreateAccount {
    /// Lowercased; 1 to 64 of `a-z`, `0-9`, `.`, `_`, `-` and `@`.
    pub username: String,
    pub password: String,
    pub role: AccountRole,
    pub display_name: Option<String>,
    /// `false` when absent: the account sees only cameras granted to it.
    pub all_cameras: Option<bool>,
}

/// Changes to an account. Absent fields are left as they are.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct UpdateAccount {
    pub display_name: Option<String>,
    pub role: Option<AccountRole>,
    pub all_cameras: Option<bool>,
    /// Disabling signs the account out everywhere.
    pub disabled: Option<bool>,
    /// A new password; setting one signs the account out everywhere.
    pub password: Option<String>,
}

/// The cameras a non-admin account may see, replacing its grants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct CameraGrants {
    pub camera_ids: Vec<Uuid>,
}

/// A change of the caller's own password.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct ChangePassword {
    pub current_password: String,
    pub new_password: String,
}

/// A login session, without its secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct SessionInfo {
    pub id: Uuid,
    pub transport: LoginTransport,
    pub created_at: Timestamp,
    pub expires_at: Timestamp,
    /// The session this request was made with.
    pub current: bool,
}

/// A scoped API token, without its secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct ApiTokenInfo {
    pub id: Uuid,
    pub name: String,
    /// What the token may do, never more than its owner's role holds.
    pub scopes: Vec<TokenScope>,
    pub created_at: Timestamp,
    /// Absent: the token does not expire.
    pub expires_at: Option<Timestamp>,
}

impl From<falcon_db::ApiToken> for ApiTokenInfo {
    fn from(t: falcon_db::ApiToken) -> Self {
        let mut scopes: Vec<TokenScope> = t
            .scopes
            .iter()
            .filter_map(|s| Permission::parse(s))
            .map(TokenScope::from)
            .collect();
        scopes.sort();
        Self {
            id: t.id.as_uuid(),
            name: t.name,
            scopes,
            created_at: t.created_at,
            expires_at: t.expires_at,
        }
    }
}

/// A new API token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct CreateApiToken {
    /// What the token is for, 1 to 64 characters.
    pub name: String,
    /// At least one; each must be a permission the caller's role holds.
    pub scopes: Vec<TokenScope>,
    /// Absent: the token does not expire.
    pub expires_at: Option<Timestamp>,
}

/// A token just minted. `token` is shown once and never again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct CreatedApiToken {
    pub token: String,
    pub api_token: ApiTokenInfo,
}
