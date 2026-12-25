//! Users, their sessions and tokens, and the audit log.

use falcon_core::{ApiTokenId, EventId, SessionId, UserId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuditLogEntry {
    pub id: EventId,
    pub occurred_at: Timestamp,
    pub actor: String,
    pub action: String,
    pub resource: String,
    pub resource_id: Option<String>,
    pub details: Option<serde_json::Value>,
}

/// What an account may do (adr/0005): each role holds every permission of
/// the one before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Watches live and recorded footage and reads events.
    Viewer,
    /// A viewer who also acknowledges, bookmarks and marks events.
    Operator,
    /// Configures cameras, faces, accounts and tokens, and reads the audit
    /// log; sees every camera.
    Admin,
}

impl Role {
    /// The pinned `users.role` value.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Operator => "operator",
            Self::Admin => "admin",
        }
    }

    /// Parse a `users.role` value; `None` outside the pinned set.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "viewer" => Self::Viewer,
            "operator" => Self::Operator,
            "admin" => Self::Admin,
            _ => return None,
        })
    }
}

/// An account (`users` row).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    pub id: UserId,
    /// Lowercased; unique.
    pub username: String,
    pub display_name: Option<String>,
    /// argon2id PHC string; `None` for an account that only signs in
    /// through OIDC.
    pub password_hash: Option<String>,
    pub role: Role,
    /// Sees every camera, present and future, without per-camera grants.
    /// An admin sees every camera whatever this says.
    pub all_cameras: bool,
    /// A disabled account authenticates nothing: its sessions and tokens
    /// stay stored but are refused.
    pub disabled: bool,
    /// The OIDC issuer and `sub` this account is linked to, if any.
    pub oidc: Option<OidcLink>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

/// The OIDC identity an account is linked to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OidcLink {
    pub issuer: String,
    pub subject: String,
}

/// How a session's secret travels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionTransport {
    /// An HttpOnly cookie, for the web client.
    Cookie,
    /// An `Authorization: Bearer` token, for apps and the CLI.
    Bearer,
}

impl SessionTransport {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cookie => "cookie",
            Self::Bearer => "bearer",
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "cookie" => Self::Cookie,
            "bearer" => Self::Bearer,
            _ => return None,
        })
    }
}

/// A server-side login session (`sessions` row).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub id: SessionId,
    /// Hex SHA-256 of the secret the client holds.
    pub token_hash: String,
    pub user_id: UserId,
    pub transport: SessionTransport,
    pub created_at: Timestamp,
    pub expires_at: Timestamp,
}

/// A scoped API token (`api_tokens` row).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiToken {
    pub id: ApiTokenId,
    /// Hex SHA-256 of the secret the client holds.
    pub token_hash: String,
    pub user_id: UserId,
    pub name: String,
    /// Scope names, as the API defines them.
    pub scopes: Vec<String>,
    pub created_at: Timestamp,
    /// `None` never expires.
    pub expires_at: Option<Timestamp>,
}
