//! `POST /ai/*` for `void dev` on a linked project (`__VOID_TOKEN` +
//! `__VOID_PROXY_URL`): the developer-server HTTP backend authenticates with
//! the project bearer and sends no `aiToken` (that credential only rides the
//! deployed app's in-fleet service binding). The runner validates the bearer
//! and project scope, then forwards to the platform node's cohosted
//! void-proxy Worker over its loopback public listener. The forward carries
//! the runner-minted platform proxy token as `aiToken` (platform mode: the
//! worker trusts the runner's forward and its project attribution), and the
//! proxy's answer — status, content type, cache and retry headers, SSE
//! bytes — streams back untouched.

use axum::{
    body::Body,
    extract::{Extension, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use bytes::Bytes;
use serde_json::{json, Value};

use crate::{
    authority::{Access, Scope},
    AppState,
};

use super::projects::app_scoped_any;

const AI_SCOPES: &[Scope] = &[
    Scope::ProjectRead,
    Scope::ProjectDeploy,
    Scope::ProjectDataWrite,
];

fn capability_unavailable() -> Response {
    (
        StatusCode::NOT_IMPLEMENTED,
        Json(json!({
            "error": "platform capability unavailable",
            "capability": "ai",
            "message": "This Void platform does not enable Workers AI.",
        })),
    )
        .into_response()
}

fn json_error(status: StatusCode, error: &str) -> Response {
    (status, Json(json!({ "error": error }))).into_response()
}

/// Answer a proxied AI response the way `void dev` expects: the worker's
/// status and payload headers pass through, and the body streams without
/// buffering or re-chunking, so SSE frames arrive as the proxy emits them.
/// A mid-stream upstream failure ends the stream where it broke — the
/// worker, not the runner, owns the terminal `void:error` event.
fn proxied_response(response: reqwest::Response) -> Response {
    let status =
        StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut headers = HeaderMap::new();
    for name in [
        header::CONTENT_TYPE,
        header::CACHE_CONTROL,
        header::RETRY_AFTER,
    ] {
        if let Some(value) = response.headers().get(&name) {
            if let Ok(value) = HeaderValue::from_bytes(value.as_bytes()) {
                headers.insert(name, value);
            }
        }
    }

    let mut builder = Response::builder().status(status);
    for (name, value) in &headers {
        builder = builder.header(name, value);
    }
    builder
        .body(Body::from_stream(response.bytes_stream()))
        .unwrap_or_else(|_| json_error(StatusCode::BAD_GATEWAY, "ai proxy unavailable"))
}

async fn send_via_platform(
    state: &AppState,
    action: &str,
    body: &serde_json::Map<String, Value>,
) -> Result<Response, String> {
    let token = crate::source::platform_proxy::platform_proxy_token(&state.pool, &state.config)
        .await
        .map_err(|error| format!("ai platform token: {error:#}"))?;
    let mut forwarded = body.clone();
    forwarded.insert("aiToken".to_string(), Value::String(token));
    let response = reqwest::Client::new()
        .post(format!(
            "{}/ai/{action}",
            crate::source::platform::public_base(&state.config)
        ))
        .header("content-type", "application/json")
        .body(serde_json::to_vec(&forwarded).map_err(|error| format!("ai forward body: {error}"))?)
        .send()
        .await
        .map_err(|error| format!("ai proxy request: {error}"))?;

    Ok(proxied_response(response))
}

async fn forward(state: AppState, access: Access, action: &'static str, body: Bytes) -> Response {
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => return json_error(StatusCode::BAD_REQUEST, "invalid JSON body"),
    };
    let Some(obj) = parsed.as_object() else {
        return json_error(StatusCode::BAD_REQUEST, "invalid JSON body");
    };
    let project_id = obj
        .get("projectId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty());
    let Some(project_id) = project_id else {
        return json_error(StatusCode::BAD_REQUEST, "projectId required");
    };

    if let Err(response) = app_scoped_any(&state.pool, &access, AI_SCOPES, project_id).await {
        return response;
    }

    if !state.config.void_proxy.ai_enabled() {
        return capability_unavailable();
    }

    match send_via_platform(&state, action, obj).await {
        Ok(response) => response,
        Err(error) => {
            tracing::warn!(%error, action, "void ai platform proxy unavailable");
            json_error(StatusCode::BAD_GATEWAY, "ai proxy unavailable")
        }
    }
}

pub async fn run_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    body: Bytes,
) -> Response {
    forward(state, access, "run", body).await
}

pub async fn models_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    body: Bytes,
) -> Response {
    forward(state, access, "models", body).await
}

pub async fn to_markdown_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    body: Bytes,
) -> Response {
    forward(state, access, "toMarkdown", body).await
}

pub async fn provider_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    body: Bytes,
) -> Response {
    forward(state, access, "provider", body).await
}
