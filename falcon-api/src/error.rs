//! The API's failures, as RFC 9457 problems.
//!
//! Every handler returns `Result<_, ApiError>`, so every operation declares
//! these statuses in the OpenAPI document and answers them as
//! `application/problem+json`. A client branches on the `type` URI; the
//! `detail` is prose that may be reworded.

use falcon_db::DbError;
use kynos::prelude::*;

/// Prefix of every problem `type` this API publishes.
pub const PROBLEM_BASE: &str = "https://falcon.justinchung.net/problems/";

/// What an API operation can fail with.
///
/// Internal-class failures are opaque on the wire: their `detail` is always
/// `internal error`, and the cause is logged server-side where it was
/// caught. Raw database or storage text (SQL fragments, file paths) never
/// reaches a client.
#[derive(Debug, thiserror::Error, ApiError)]
#[problem(base = "https://falcon.justinchung.net/problems/")]
pub enum ApiError {
    /// The request is well formed but asks for something invalid: a bad
    /// zone polygon, an inverted time window, an unsupported camera URL.
    #[error("{0}")]
    #[problem(status = 400, title = "Invalid request")]
    BadRequest(String),

    /// The caller is authenticated and holds the permission, but not for
    /// this request: an identity's matches across cameras it is not
    /// granted, or a credential that cannot do this (an API token minting
    /// tokens).
    #[error("{0}")]
    #[problem(status = 403, title = "Forbidden")]
    Forbidden(String),

    /// The named resource does not exist.
    #[error("{0}")]
    #[problem(status = 404, title = "Not found")]
    NotFound(String),

    /// The write collides with an existing resource, such as a camera name
    /// already in use.
    #[error("{0}")]
    #[problem(status = 409, title = "Conflict")]
    Conflict(String),

    /// The request is valid, but the server could not run what it asks
    /// for, such as settings naming a model that does not load or a photo
    /// without a face. Nothing it asked for stays in effect.
    #[error("{0}")]
    #[problem(status = 422, title = "Unprocessable")]
    Unprocessable(String),

    /// Something failed that the caller cannot act on. Opaque by design.
    #[error("internal error")]
    #[problem(status = 500, title = "Internal error")]
    Internal,

    /// A capability this deployment does not offer, or a dependency that is
    /// down, such as network discovery on a server that cannot probe.
    #[error("{0}")]
    #[problem(status = 503, title = "Unavailable")]
    Unavailable(String),
}

impl ApiError {
    /// An internal failure whose cause is logged here and withheld from the
    /// client.
    pub(crate) fn internal(context: &str, cause: &dyn std::fmt::Display) -> Self {
        tracing::error!(error = %cause, context, "internal error serving an API request");
        Self::Internal
    }
}

/// `NotFound`, `Conflict`, `NameTaken` and `Held` describe the caller's own entity and
/// keep their messages; every other repository failure is internal and opaque.
impl From<DbError> for ApiError {
    fn from(e: DbError) -> Self {
        match &e {
            DbError::NotFound { .. } => Self::NotFound(e.to_string()),
            DbError::Conflict { .. } | DbError::NameTaken { .. } | DbError::Held { .. } => {
                Self::Conflict(e.to_string())
            }
            _ => Self::internal("database", &e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Raw database detail (paths, SQL) must never reach a client.
    #[test]
    fn internal_db_errors_are_opaque() {
        let detail = "/var/lib/falcon/falcon.sqlite page 7 corrupt";
        let err = ApiError::from(DbError::IntegrityCheck {
            detail: detail.into(),
        });
        assert!(matches!(err, ApiError::Internal));
        assert_eq!(err.to_string(), "internal error");
    }

    /// `NotFound` and `Conflict` keep their specific messages.
    #[test]
    fn not_found_and_conflict_stay_specific() {
        let err = ApiError::from(DbError::NotFound {
            entity: "camera",
            id: "abc".into(),
        });
        assert!(matches!(&err, ApiError::NotFound(m) if m == "not found: camera abc"));

        let err = ApiError::from(DbError::Conflict {
            entity: "camera",
            key: "front".into(),
        });
        assert!(matches!(&err, ApiError::Conflict(m) if m.contains("already exists")));
    }
}
