//! Error types for `falcon-api`.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use falcon_db::DbError;

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("unauthorized: {0}")]
    Unauthorized(String),

    #[error("forbidden: {0}")]
    Forbidden(String),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("bad request: {0}")]
    BadRequest(String),

    #[error("conflict: {0}")]
    Conflict(String),

    #[error("internal: {0}")]
    Internal(#[source] Box<dyn std::error::Error + Send + Sync>),

    #[error("database: {0}")]
    Database(#[from] DbError),

    #[error("storage: {0}")]
    Storage(#[from] falcon_storage::StorageError),

    #[error("cv: {0}")]
    Cv(#[from] falcon_vision::CvError),

    #[error("stream: {0}")]
    Stream(#[from] falcon_media::StreamError),
}

impl ApiError {
    #[must_use]
    pub fn status(&self) -> StatusCode {
        match self {
            Self::Unauthorized(_) => StatusCode::UNAUTHORIZED,
            Self::Forbidden(_) => StatusCode::FORBIDDEN,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::Conflict(_) => StatusCode::CONFLICT,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = self.status();
        let body = serde_json::json!({
            "error": self.to_string(),
            "code": status.as_u16(),
        });
        (status, axum::Json(body)).into_response()
    }
}

// `async_graphql::Error` has a blanket `From<E: std::error::Error>` impl that
// already covers `ApiError`, so we don't add our own. Resolvers avoid that
// path for the machine-classifiable outcomes below: the blanket conversion
// carries no `extensions.code` and prefixes the Display text (`bad request:
// …`), while the GraphQL error contract (api/graphql.md) pins coded errors
// with exact messages.

use async_graphql::ErrorExtensions as _;

/// `BAD_REQUEST`-coded GraphQL field error carrying the pinned message
/// verbatim (api/graphql.md error contract) — no Display prefix; clients
/// classify on `extensions.code`, not on message shapes.
pub(crate) fn bad_request(msg: impl Into<String>) -> async_graphql::Error {
    async_graphql::Error::new(msg.into()).extend_with(|_, e| e.set("code", "BAD_REQUEST"))
}

/// `NOT_FOUND`-coded field error, the shape every missing-entity path uses.
pub(crate) fn not_found(msg: impl Into<String>) -> async_graphql::Error {
    async_graphql::Error::new(msg.into()).extend_with(|_, e| e.set("code", "NOT_FOUND"))
}

/// GraphQL-facing conversion for repository errors (api/graphql.md error
/// contract). `NotFound` and `Conflict` describe the caller's entity and
/// stay specific, with their codes; every internal-class variant (`Sqlx`,
/// `Connect`, …) surfaces as an opaque `"internal error"` — raw sqlx text
/// (SQL fragments, file paths) must never reach an authenticated client.
/// The detail is logged server-side instead.
pub(crate) fn graphql_db_error(e: DbError) -> async_graphql::Error {
    match &e {
        DbError::NotFound { .. } => not_found(e.to_string()),
        DbError::Conflict { .. } => async_graphql::Error::new(e.to_string())
            .extend_with(|_, ext| ext.set("code", "CONFLICT")),
        _ => {
            tracing::error!(error = %e, "database error during GraphQL execution");
            async_graphql::Error::new("internal error")
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn code(err: &async_graphql::Error) -> Option<String> {
        err.extensions
            .as_ref()
            .and_then(|ext| ext.get("code"))
            .map(|v| format!("{v}").trim_matches('"').to_string())
    }

    /// The opacity rule (api/graphql.md error contract): internal-class DB
    /// errors reach GraphQL clients as an opaque `internal error` — never
    /// the raw detail text (SQL fragments, file paths).
    #[test]
    fn internal_db_errors_are_opaque_over_graphql() {
        let detail = "/var/lib/falcon/falcon.sqlite page 7 corrupt";
        let err = graphql_db_error(DbError::IntegrityCheck {
            detail: detail.into(),
        });
        assert_eq!(err.message, "internal error");
        assert!(!err.message.contains(detail));
        assert!(err.extensions.is_none());
    }

    /// `NotFound`/`Conflict` describe the caller's entity: they keep their
    /// specific messages and carry their codes.
    #[test]
    fn not_found_and_conflict_stay_specific_and_coded() {
        let err = graphql_db_error(DbError::NotFound {
            entity: "camera",
            id: "abc".into(),
        });
        assert_eq!(err.message, "not found: camera abc");
        assert_eq!(code(&err).as_deref(), Some("NOT_FOUND"));

        let err = graphql_db_error(DbError::Conflict {
            entity: "camera",
            key: "front".into(),
        });
        assert!(err.message.contains("already exists"), "{}", err.message);
        assert_eq!(code(&err).as_deref(), Some("CONFLICT"));
    }

    /// The coded-error helpers carry the message verbatim — no Display
    /// prefix — plus their pinned `extensions.code`.
    #[test]
    fn coded_helpers_pin_code_and_verbatim_message() {
        let err = bad_request("zones: polygon out of range");
        assert_eq!(err.message, "zones: polygon out of range");
        assert_eq!(code(&err).as_deref(), Some("BAD_REQUEST"));

        let err = not_found("camera not found");
        assert_eq!(err.message, "camera not found");
        assert_eq!(code(&err).as_deref(), Some("NOT_FOUND"));
    }
}
