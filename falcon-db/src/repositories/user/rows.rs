//! Decoding user rows, and the errors a write to them maps to.

use falcon_core::UserId;
use uuid::Uuid;

use crate::error::DbError;
use crate::row::DbRow;
use crate::time::SqlTimestamp;
use crate::types::{OidcLink, Role, User};

pub(super) fn not_found(id: UserId) -> DbError {
    DbError::NotFound {
        entity: "user",
        id: id.to_string(),
    }
}

fn invalid(what: &str, e: impl std::fmt::Display) -> DbError {
    DbError::InvalidRow {
        entity: "user",
        source: format!("invalid {what}: {e}").into(),
    }
}

pub(super) fn row_to_user(row: &impl DbRow) -> Result<User, DbError> {
    let id: String = row.column("id")?;
    let role: String = row.column("role")?;
    let issuer: Option<String> = row.column("oidc_issuer")?;
    let subject: Option<String> = row.column("oidc_subject")?;
    let oidc = match (issuer, subject) {
        (Some(issuer), Some(subject)) => Some(OidcLink { issuer, subject }),
        (None, None) => None,
        _ => return Err(invalid("oidc link", "issuer and subject must both be set")),
    };
    Ok(User {
        id: UserId::from_uuid(Uuid::parse_str(&id).map_err(|e| invalid("id", e))?),
        username: row.column("username")?,
        display_name: row.column("display_name")?,
        password_hash: row.column("password_hash")?,
        role: Role::parse(&role).ok_or_else(|| invalid("role", &role))?,
        all_cameras: row.column("all_cameras")?,
        disabled: row.column("disabled")?,
        oidc,
        created_at: row.column::<SqlTimestamp>("created_at")?.0,
        updated_at: row.column::<SqlTimestamp>("updated_at")?.0,
    })
}
