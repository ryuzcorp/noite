use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
};
use thiserror::Error;

/// HTTP-facing runner errors. The message is what the client sees, so it must
/// never carry store internals (bucket, prefixes, work-dir paths, stderr, a
/// presigned URL): a path that would (create/delete) builds it with
/// `service::apps::step_failure`, which logs the full chain under a short `ref`
/// and returns the step plus a failure class.
#[derive(Debug, Error)]
pub enum ApiError {
    #[error("{0}")]
    BadRequest(String),
    #[error("{0}")]
    Forbidden(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    Internal(String),
    /// A data route refused a grant or target that cannot be served from
    /// isolated storage: preview targets share production storage until
    /// per-target fleets land, so only production addresses are servable.
    /// Renders its own `{code, message}` JSON (the v2 edge policy passes
    /// JSON error bodies through untouched).
    #[error(
        "preview targets share production storage; a production-scoped data grant is required"
    )]
    PreviewDataShared,
    /// The runner is healthy but momentarily out of transfer or mutation
    /// slots: retry shortly (`Retry-After: 5`). Renders `{code, message}`
    /// JSON like [`Self::PreviewDataShared`].
    #[error("{message}")]
    Busy { code: String, message: String },
}

impl ApiError {
    pub fn bad(msg: impl Into<String>) -> Self {
        Self::BadRequest(msg.into())
    }
    /// Authenticated, but the caller's app role does not allow this. The role
    /// is resolved by the control UI and re-checked here.
    pub fn forbidden(msg: impl Into<String>) -> Self {
        Self::Forbidden(msg.into())
    }
    pub fn not_found(msg: impl Into<String>) -> Self {
        Self::NotFound(msg.into())
    }
    pub fn conflict(msg: impl Into<String>) -> Self {
        Self::Conflict(msg.into())
    }
    pub fn internal(msg: impl Into<String>) -> Self {
        Self::Internal(msg.into())
    }
    /// Refuse a data address that would serve production bytes to a grant
    /// (or target parameter) that cannot be proven production-only.
    pub fn preview_data_shared() -> Self {
        Self::PreviewDataShared
    }
    /// Shed load with 503: the transfer or mutation lane is exhausted.
    pub fn busy(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Busy {
            code: code.into(),
            message: message.into(),
        }
    }
    pub fn from_anyhow(e: anyhow::Error) -> Self {
        Self::Internal(format!("{e:#}"))
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = match &self {
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::Forbidden(_) => StatusCode::FORBIDDEN,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::Conflict(_) => StatusCode::CONFLICT,
            Self::PreviewDataShared => StatusCode::FORBIDDEN,
            Self::Busy { .. } => StatusCode::SERVICE_UNAVAILABLE,
            Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        if let Self::Busy { code, message } = &self {
            return (
                status,
                [(axum::http::header::RETRY_AFTER, "5")],
                axum::Json(serde_json::json!({ "code": code, "message": message })),
            )
                .into_response();
        }
        if matches!(self, Self::PreviewDataShared) {
            return (
                status,
                axum::Json(serde_json::json!({
                    "code": "preview_data_shared",
                    "message": self.to_string(),
                })),
            )
                .into_response();
        }
        (status, self.to_string()).into_response()
    }
}
