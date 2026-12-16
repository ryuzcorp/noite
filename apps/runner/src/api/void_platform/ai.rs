//! `POST /ai/*` for `void dev` on a linked project (`__VOID_TOKEN` +
//! `__VOID_PROXY_URL`): the developer-server HTTP backend authenticates with
//! the project bearer and sends no `aiToken` (that credential only rides the
//! deployed app's in-fleet service binding). The runner validates the bearer
//! and project scope, then forwards to the same TypeScript handlers the
//! cohosted proxy uses, through a loopback Bun bridge bound to the runner
//! with a per-request secret.

use std::process::Stdio;
use std::time::Duration;

use axum::{
    body::Body,
    extract::{Extension, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use bytes::Bytes;
use futures::StreamExt;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::{Child, Command};

use crate::{
    authority::{Access, Scope},
    config::VoidProxyConfig,
    AppState,
};

use super::projects::app_scoped_any;

const AI_SCOPES: &[Scope] = &[
    Scope::ProjectRead,
    Scope::ProjectDeploy,
    Scope::ProjectDataWrite,
];

#[cfg(test)]
pub(crate) const TEST_BRIDGE_TOKEN: &str = "test-bridge-token";

#[cfg(test)]
static TEST_BRIDGE_URL: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

#[cfg(test)]
pub(crate) fn set_test_bridge_url(url: Option<String>) {
    if let Ok(mut slot) = TEST_BRIDGE_URL.lock() {
        *slot = url;
    }
}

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

struct BridgeChild {
    _child: Child,
    port: u16,
    token: String,
}

async fn launch_bridge(config: &VoidProxyConfig) -> Result<BridgeChild, String> {
    let token = crate::host::void_deploy::mint_proxy_token();
    let dir = std::env::temp_dir().join(format!("noite-ai-bridge-{}", crate::models::new_id()));
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|error| format!("create ai bridge dir: {error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = tokio::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).await;
    }
    for source in crate::host::void_proxy::PROXY_SCRIPT.sources {
        let path = dir.join(source.path);
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|error| format!("create ai bridge source dir: {error}"))?;
        }
        tokio::fs::write(&path, source.contents)
            .await
            .map_err(|error| format!("write ai bridge source: {error}"))?;
    }

    let mut command = Command::new("bun");
    command
        .current_dir(&dir)
        .arg("src/bridge.ts")
        .env_clear()
        .env(
            "PATH",
            std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into()),
        )
        .env("HOME", dir.as_os_str())
        .env("NOITE_AI_BRIDGE_TOKEN", &token)
        .env("NOITE_AI_BASE_URL", &config.ai_base_url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if !config.ai_api_key.is_empty() {
        command.env("NOITE_AI_API_KEY", &config.ai_api_key);
    }
    if !config.ai_models.is_empty() {
        command.env("NOITE_AI_MODELS", &config.ai_models);
    }

    let mut child = command
        .spawn()
        .map_err(|error| format!("spawn ai bridge: {error}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "ai bridge stdout unavailable".to_string())?;
    let mut lines = BufReader::new(stdout).lines();
    let started = tokio::time::timeout(Duration::from_secs(10), async {
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some(raw) = line.strip_prefix("NOITE_AI_BRIDGE_PORT=") {
                if let Ok(port) = raw.trim().parse::<u16>() {
                    return Some(port);
                }
            }
        }
        None
    })
    .await;
    let port = match started {
        Ok(Some(port)) => port,
        other => {
            let _ = child.start_kill();
            let mut detail = String::new();
            if let Some(stderr) = child.stderr.take() {
                let mut buf = Vec::new();
                let _ = stderr.take(8192).read_to_end(&mut buf).await;
                detail = String::from_utf8_lossy(&buf).trim().to_string();
            }
            let _ = tokio::fs::remove_dir_all(&dir).await;
            let reason = match other {
                Ok(_) => "closed before reporting a port".to_string(),
                Err(_) => "timed out waiting for a port".to_string(),
            };
            return Err(if detail.is_empty() {
                format!("ai bridge {reason}")
            } else {
                format!("ai bridge {reason}: {detail}")
            });
        }
    };

    tokio::spawn(async move { while lines.next_line().await.is_ok() {} });
    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(async move {
            let mut buf = Vec::new();
            let _ = stderr.take(8192).read_to_end(&mut buf).await;
            if !buf.is_empty() {
                let detail = String::from_utf8_lossy(&buf).trim().to_string();
                tracing::warn!(error = %detail, "void ai bridge stderr");
            }
        });
    }
    let _ = tokio::fs::remove_dir_all(&dir).await;

    Ok(BridgeChild {
        _child: child,
        port,
        token,
    })
}

fn bridge_response(response: reqwest::Response, child: Option<BridgeChild>) -> Response {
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

    let chunks = response.bytes_stream();
    let stream = futures::stream::unfold((chunks, child), |(mut chunks, child)| async move {
        match chunks.next().await {
            Some(Ok(chunk)) => Some((Ok::<Bytes, std::io::Error>(chunk), (chunks, child))),
            Some(Err(error)) => Some((Err(std::io::Error::other(error)), (chunks, child))),
            None => {
                drop(child);
                None
            }
        }
    });

    let mut builder = Response::builder().status(status);
    for (name, value) in &headers {
        builder = builder.header(name, value);
    }
    builder
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| json_error(StatusCode::BAD_GATEWAY, "ai proxy unavailable"))
}

async fn send_via_bridge(state: &AppState, action: &str, body: &Bytes) -> Result<Response, String> {
    #[cfg(test)]
    {
        let override_url = TEST_BRIDGE_URL.lock().ok().and_then(|slot| slot.clone());
        if let Some(base) = override_url {
            let response = reqwest::Client::new()
                .post(format!("{base}/ai/{action}"))
                .header("content-type", "application/json")
                .header("x-noite-ai-bridge", TEST_BRIDGE_TOKEN)
                .body(body.to_vec())
                .send()
                .await
                .map_err(|error| format!("ai bridge request: {error}"))?;
            return Ok(bridge_response(response, None));
        }
    }

    let bridge = launch_bridge(&state.config.void_proxy).await?;
    let response = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{}/ai/{action}", bridge.port))
        .header("content-type", "application/json")
        .header("x-noite-ai-bridge", &bridge.token)
        .body(body.to_vec())
        .send()
        .await
        .map_err(|error| format!("ai bridge request: {error}"))?;

    Ok(bridge_response(response, Some(bridge)))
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

    match send_via_bridge(&state, action, &body).await {
        Ok(response) => response,
        Err(error) => {
            tracing::warn!(%error, action, "void ai bridge unavailable");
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
