//! What an update may change, and what guards the last administrator.

use crate::types::Role;

/// The columns an account update changes. A `None` leaves its column as
/// stored, so a concurrent write to that column survives this one.
///
/// Username and OIDC link are fixed at creation: nothing changes them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserChanges {
    /// `Some(None)` clears the display name.
    pub display_name: Option<Option<String>>,
    pub password_hash: Option<String>,
    pub role: Option<Role>,
    pub all_cameras: Option<bool>,
    pub disabled: Option<bool>,
}

/// What a write that must keep an active admin did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdminGuarded<T = ()> {
    /// The row was written; an update carries the row as written.
    Written(T),
    /// Refused: the row is the only active admin and the write would leave
    /// none. Nothing was written.
    LastAdmin,
}
