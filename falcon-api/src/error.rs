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
    Cv(#[from] falcon_cv::CvError),

    #[error("stream: {0}")]
    Stream(#[from] falcon_stream::StreamError),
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
// already covers `ApiError`, so we don't add our own.
