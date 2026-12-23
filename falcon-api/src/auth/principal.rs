//! Who a request acts as, and what that lets it do (adr/0005).
//!
//! Every credential resolves to a [`Principal`]: an account, the
//! [`Permission`]s its credential carries, and the cameras it may see.
//! Permissions are the operations' scopes; camera access is checked by the
//! handlers, which know which camera a request names.

use std::collections::BTreeSet;

use falcon_core::{ApiTokenId, CameraId, SessionId, UserId};
use falcon_db::Role;
use kynos::security::Scope;

/// What an operation demands and a credential carries. Each role holds the
/// permissions of the roles below it, plus its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Permission {
    /// Read cameras, footage, events and review items.
    View,
    /// Acknowledge, bookmark and mark events and review items.
    Operate,
    /// Configure cameras and faces, manage accounts and read the audit log.
    Admin,
}

impl Permission {
    /// Every permission, lowest first.
    pub const ALL: [Self; 3] = [Self::View, Self::Operate, Self::Admin];

    /// The scope name, as API tokens store and requests send it.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::View => "view",
            Self::Operate => "operate",
            Self::Admin => "admin",
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.as_str() == s)
    }

    /// The permissions `role` holds.
    #[must_use]
    pub fn of_role(role: Role) -> BTreeSet<Self> {
        let top = match role {
            Role::Viewer => Self::View,
            Role::Operator => Self::Operate,
            Role::Admin => Self::Admin,
        };
        Self::ALL.into_iter().filter(|p| *p <= top).collect()
    }
}

impl Scope for Permission {
    fn name(&self) -> &'static str {
        self.as_str()
    }
}

/// The cameras a principal may see.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CameraAccess {
    /// Every camera, present and future: admins, and accounts with
    /// `all_cameras`.
    All,
    /// Only these: the account's per-camera grants.
    Only(BTreeSet<CameraId>),
}

impl CameraAccess {
    #[must_use]
    pub fn allows(&self, camera: CameraId) -> bool {
        match self {
            Self::All => true,
            Self::Only(set) => set.contains(&camera),
        }
    }

    /// The set a repository filter takes: `None` for every camera.
    #[must_use]
    pub fn filter(&self) -> Option<Vec<CameraId>> {
        match self {
            Self::All => None,
            Self::Only(set) => Some(set.iter().copied().collect()),
        }
    }
}

/// The credential a request presented.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialKind {
    /// A login session, by cookie or bearer token.
    Session(SessionId),
    /// A scoped API token.
    ApiToken(ApiTokenId),
    /// An OIDC token from the configured issuer.
    Oidc,
    /// Any credential, under `auth.enabled = false` with `dev-noauth`.
    Development,
}

/// The authenticated caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    /// `None` only for the development principal, which has no account.
    pub user_id: Option<UserId>,
    pub username: String,
    pub role: Role,
    /// What this credential may do: the role's permissions, narrowed by an
    /// API token's scopes.
    pub permissions: BTreeSet<Permission>,
    pub cameras: CameraAccess,
    pub credential: CredentialKind,
}

impl Principal {
    /// The synthetic admin every credential becomes under
    /// `auth.enabled = false` (the `dev-noauth` feature).
    #[must_use]
    pub fn development() -> Self {
        Self {
            user_id: None,
            username: "dev".into(),
            role: Role::Admin,
            permissions: Permission::of_role(Role::Admin),
            cameras: CameraAccess::All,
            credential: CredentialKind::Development,
        }
    }

    #[must_use]
    pub fn has(&self, permission: Permission) -> bool {
        self.permissions.contains(&permission)
    }

    /// The `actor` an audit entry names: `user:<id>`, or `user:dev`.
    #[must_use]
    pub fn actor(&self) -> String {
        match self.user_id {
            Some(id) => format!("user:{id}"),
            None => format!("user:{}", self.username),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_hold_every_permission_below_their_own() {
        use Permission::*;
        let set = |v: &[Permission]| v.iter().copied().collect::<BTreeSet<_>>();
        assert_eq!(Permission::of_role(Role::Viewer), set(&[View]));
        assert_eq!(Permission::of_role(Role::Operator), set(&[View, Operate]));
        assert_eq!(
            Permission::of_role(Role::Admin),
            set(&[View, Operate, Admin])
        );
        for p in Permission::ALL {
            assert_eq!(Permission::parse(p.as_str()), Some(p));
        }
        assert_eq!(Permission::parse("root"), None);
    }

    #[test]
    fn camera_access_allows_and_filters() {
        let (a, b) = (CameraId::new(), CameraId::new());
        let only = CameraAccess::Only([a].into_iter().collect());
        assert!(only.allows(a) && !only.allows(b));
        assert_eq!(only.filter(), Some(vec![a]));
        assert!(CameraAccess::All.allows(b));
        assert_eq!(CameraAccess::All.filter(), None);
    }
}
