use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
};
use thiserror::Error;

/// HTTP-facing runner errors. The message is what the client sees, so it must
/// never carry store internals (bucket, prefixes, work-dir paths, stderr, a
/// presigned URL): a path that would (create/delete) builds it with
/// `service::projects::step_failure`, which logs the full chain under a short `ref`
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
    /// A 409 with a machine-stable `code` the client matches on, rendered
    /// as `{code, message}` JSON (which the transport edge passes through
    /// untouched, unlike plain-text bodies). For conflicts the client must
    /// tell apart — a reused idempotency key vs a taken slug.
    #[error("{message}")]
    ConflictCode { code: String, message: String },
    /// A 400 with a machine-stable `code` the client matches on, rendered
    /// as `{code, message}` JSON (which the transport edge passes through
    /// untouched, unlike plain-text bodies). For input refusals whose
    /// detail the caller acts on — the commits API's edit/patch errors name
    /// paths, line numbers and the closest matching text, and the agent
    /// retries from them — where a bare 400 would arrive scrubbed to a
    /// generic word.
    #[error("{message}")]
    BadCode { code: String, message: String },
    /// A 404 with a machine-stable `code` the client matches on, rendered
    /// as `{code, message}` JSON (which the transport edge passes through
    /// untouched, unlike plain-text bodies). For names the caller must fix —
    /// the commits API's missing base file, where the path is the fix.
    #[error("{message}")]
    NotFoundCode { code: String, message: String },
    /// A 410 with a machine-stable `code`: the resource existed but its
    /// documented receipt horizon passed (`build_receipt_expired`).
    #[error("{message}")]
    GoneCode { code: String, message: String },
    #[error("{0}")]
    Internal(String),
    /// A 500 with a fixed, audited-safe body (a `&'static str` the call
    /// site chose, never interpolated input or an upstream chain):
    /// renders verbatim, so contracted words like the D1 reader's
    /// `"data store unavailable"` survive. Anything dynamic goes through
    /// [`Self::Internal`], which renders the generic word.
    #[error("{0}")]
    InternalFixed(&'static str),
    /// The runner is healthy but momentarily out of transfer or mutation
    /// slots: retry shortly (`Retry-After: 5`). Renders `{code, message}`
    /// JSON.
    #[error("{message}")]
    Busy { code: String, message: String },
    /// Over a per-principal budget for this endpoint: slow down and retry
    /// after `Retry-After`. Renders `{code, message}` JSON like [`Self::Busy`]
    /// with the caller's wait attached.
    #[error("{message}")]
    RateLimited {
        code: String,
        message: String,
        retry_after_secs: u64,
    },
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
    /// A 409 the client tells apart by `code` (e.g.
    /// `idempotency_key_mismatch` vs a taken slug).
    pub fn conflict_code(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::ConflictCode {
            code: code.into(),
            message: message.into(),
        }
    }
    /// A 400 the client tells apart by `code` (e.g. `invalid_argument` vs
    /// `not_found`): the message keeps the refusal detail the caller acts
    /// on, and the transport edge passes it through untouched.
    pub fn bad_code(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::BadCode {
            code: code.into(),
            message: message.into(),
        }
    }
    /// A 404 the client tells apart by `code`: the message names the
    /// missing thing, and the transport edge passes it through untouched.
    pub fn not_found_code(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::NotFoundCode {
            code: code.into(),
            message: message.into(),
        }
    }
    /// A 410 the client tells apart by `code`: the receipt existed but is
    /// past its documented read horizon.
    pub fn gone_code(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::GoneCode {
            code: code.into(),
            message: message.into(),
        }
    }
    pub fn internal(msg: impl Into<String>) -> Self {
        Self::Internal(msg.into())
    }
    /// A 500 with a fixed body: only for words with no input in them (the
    /// D1 reader's store error, the DNS renderer's refusal). Anything
    /// built from a chain, upstream text, or caller input uses
    /// [`Self::internal`], which renders the generic word.
    pub fn internal_fixed(msg: &'static str) -> Self {
        Self::InternalFixed(msg)
    }
    /// Shed load with 503: the transfer or mutation lane is exhausted.
    pub fn busy(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Busy {
            code: code.into(),
            message: message.into(),
        }
    }
    /// Refuse with 429: the caller spent its per-principal budget for this
    /// endpoint. The code word is stable for clients to match on.
    pub fn rate_limited(retry_after_secs: u64) -> Self {
        Self::RateLimited {
            code: "rate_limited".to_string(),
            message: "too many requests; slow down and retry".to_string(),
            retry_after_secs,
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
            Self::BadCode { .. } => StatusCode::BAD_REQUEST,
            Self::NotFoundCode { .. } => StatusCode::NOT_FOUND,
            Self::Forbidden(_) => StatusCode::FORBIDDEN,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::Conflict(_) => StatusCode::CONFLICT,
            Self::ConflictCode { .. } => StatusCode::CONFLICT,
            Self::GoneCode { .. } => StatusCode::GONE,
            Self::Busy { .. } => StatusCode::SERVICE_UNAVAILABLE,
            Self::RateLimited { .. } => StatusCode::TOO_MANY_REQUESTS,
            Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
            Self::InternalFixed(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        if let Self::ConflictCode { code, message } = &self {
            return (
                status,
                axum::Json(serde_json::json!({ "code": code, "message": message })),
            )
                .into_response();
        }
        if let Self::BadCode { code, message } = &self {
            return (
                status,
                axum::Json(serde_json::json!({ "code": code, "message": message })),
            )
                .into_response();
        }
        if let Self::NotFoundCode { code, message } = &self {
            return (
                status,
                axum::Json(serde_json::json!({ "code": code, "message": message })),
            )
                .into_response();
        }
        if let Self::GoneCode { code, message } = &self {
            return (
                status,
                axum::Json(serde_json::json!({ "code": code, "message": message })),
            )
                .into_response();
        }
        if let Self::Busy { code, message } = &self {
            return (
                status,
                [(axum::http::header::RETRY_AFTER, "5")],
                axum::Json(serde_json::json!({ "code": code, "message": message })),
            )
                .into_response();
        }
        if let Self::RateLimited {
            code,
            message,
            retry_after_secs,
        } = &self
        {
            return (
                status,
                [(
                    axum::http::header::RETRY_AFTER,
                    axum::http::HeaderValue::from_str(&(*retry_after_secs).max(1).to_string())
                        .unwrap_or(axum::http::HeaderValue::from_static("60")),
                )],
                axum::Json(serde_json::json!({ "code": code, "message": message })),
            )
                .into_response();
        }
        // Internal chains can carry bucket names, paths, build stderr, or
        // upstream API text (Cloudflare/R2/deploy): the 500 body is the
        // generic word and the chain goes to the operator log — the same
        // contract the per-route `scrub` helpers already enforce. Fixed,
        // audited-safe words (`InternalFixed`: no input in them) render
        // verbatim, as do operator-authored 4xx refusals, whose strings
        // are built from fixed words plus caller input the route vetted.
        if let Self::Internal(chain) = &self {
            tracing::warn!("request failed: {chain}");
            return (status, "runner could not complete the request").into_response();
        }
        (status, self.to_string()).into_response()
    }
}
