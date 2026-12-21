//! Hermetic stand-in for the platform Cello node, for tests only.
//!
//! [`FakeNode`] speaks the two surfaces the runner's source plane dials:
//! the Artifacts host control API (JSON: create/info/refs/delete/
//! import-bundle) and smart-HTTP (`/git/...`, delegated to the real
//! `git http-backend` against bare repos under a temp dir). Control reads
//! derive from real git state (`for-each-ref`), and pushes/fetches move
//! real objects, so tests exercise the true transports with hermetic
//! state — no Cello binary, no network.
//!
//! Auth is presence-checked, never value-checked: any non-empty Bearer (or
//! Basic password) passes, and the `X-Artifacts-Push-Policy` value of each
//! smart-HTTP call is recorded for tests to assert. Policy *enforcement*
//! is the real node's job (covered by the `CELLO_BIN` real-node tests).
//!
//! Repo layout mirrors the runner's identity: `<dir>/<ns>/<name>.git`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::{
    body::Bytes,
    extract::{Path as AxumPath, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};

#[derive(Clone)]
struct FakeState {
    dir: PathBuf,
    seen_policies: Arc<Mutex<Vec<(String, String)>>>,
}

/// One hermetic platform node. Hold it for the whole test: dropping it
/// aborts the server task.
pub struct FakeNode {
    dir: PathBuf,
    port: u16,
    seen_policies: Arc<Mutex<Vec<(String, String)>>>,
    _server: tokio::task::JoinHandle<()>,
}

impl FakeNode {
    /// Spawn the fake on a loopback port. The server task lives as long as
    /// the handle (dropping aborts it).
    pub async fn spawn() -> Self {
        let dir = std::env::temp_dir().join(format!("noite-fakenode-{}", crate::models::new_id()));
        std::fs::create_dir_all(&dir).expect("fake node dir");
        let seen_policies = Arc::new(Mutex::new(Vec::new()));
        let state = FakeState {
            dir: dir.clone(),
            seen_policies: seen_policies.clone(),
        };
        let app = Router::new()
            .route(
                "/_cello/artifacts/v1/namespaces/{ns}/repos",
                post(create_repo),
            )
            .route(
                "/_cello/artifacts/v1/namespaces/{ns}/repos/{name}",
                get(repo_info).delete(delete_repo),
            )
            .route(
                "/_cello/artifacts/v1/namespaces/{ns}/repos/{name}/refs",
                get(list_refs),
            )
            .route(
                "/_cello/artifacts/v1/namespaces/{ns}/repos/{name}/import-bundle",
                post(import_bundle),
            )
            .route("/git/{*path}", get(smart_http).post(smart_http))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("fake node bind");
        let port = listener.local_addr().expect("port").port();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("fake node serves");
        });
        Self {
            dir,
            port,
            seen_policies,
            _server: server,
        }
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Base URL for both listeners.
    pub fn base(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Bare repo dir for one project repo (created by create/import/seed).
    pub fn repo_dir(&self, ns: &str, name: &str) -> PathBuf {
        self.dir.join(ns).join(format!("{name}.git"))
    }

    /// Live refs of one repo, read with `for-each-ref` like the control
    /// route does (empty when the repo is missing or has no refs).
    pub fn refs(&self, ns: &str, name: &str) -> BTreeMap<String, String> {
        let bare = self.repo_dir(ns, name);
        if !bare.join("HEAD").exists() {
            return BTreeMap::new();
        }
        let out = std::process::Command::new("git")
            .arg("--git-dir")
            .arg(&bare)
            .args(["for-each-ref", "--format=%(refname)%00%(objectname)", "refs/"])
            .output()
            .expect("for-each-ref");
        if !out.status.success() {
            return BTreeMap::new();
        }
        let mut refs = BTreeMap::new();
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            if let Some((name, sha)) = line.split_once('\0') {
                if !name.is_empty() && !sha.is_empty() {
                    refs.insert(name.to_string(), sha.to_string());
                }
            }
        }
        refs
    }

    /// `(path, push-policy)` of every smart-HTTP call so far, in order.
    pub fn seen_policies(&self) -> Vec<(String, String)> {
        self.seen_policies.lock().expect("policies").clone()
    }

}
impl Drop for FakeNode {
    fn drop(&mut self) {
        self._server.abort();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn init_bare(dir: &Path, ns: &str, name: &str, default_branch: &str) {
    let bare = dir.join(ns).join(format!("{name}.git"));
    if bare.join("HEAD").exists() {
        return;
    }
    std::fs::create_dir_all(&bare).expect("fake bare");
    let init = std::process::Command::new("git")
        .args(["init", "--bare", "-q"])
        .arg(&bare)
        .output()
        .expect("init bare");
    assert!(init.status.success(), "fake init bare");
    std::fs::write(bare.join("noite-default-branch"), default_branch).expect("default");
    let out = std::process::Command::new("git")
        .args(["--git-dir"])
        .arg(&bare)
        .args(["config", "http.receivepack", "true"])
        .output()
        .expect("receivepack");
    assert!(out.status.success(), "fake receivepack");
}

fn authed(headers: &HeaderMap) -> bool {
    if let Some(bearer) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        // Operator token as Bearer, or HTTP Basic with the token as the
        // password — the same two spellings the real node accepts.
        if let Some(token) = bearer.strip_prefix("Bearer ") {
            return !token.trim().is_empty();
        }
        if bearer.starts_with("Basic ") {
            return true;
        }
        return false;
    }
    false
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(serde_json::json!({"error": {"code": "AUTH", "message": "missing auth"}})),
    )
        .into_response()
}

fn contract_error(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        Json(serde_json::json!({"error": {"code": code, "message": message, "numericCode": status.as_u16()}})),
    )
        .into_response()
}

fn default_branch_path(bare: &Path) -> PathBuf {
    bare.join("noite-default-branch")
}

fn read_default_branch(bare: &Path) -> String {
    std::fs::read_to_string(default_branch_path(bare))
        .unwrap_or_else(|_| "main".to_string())
        .trim()
        .to_string()
}

async fn create_repo(
    State(state): State<FakeState>,
    AxumPath((ns,)): AxumPath<(String,)>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> Response {
    if !authed(&headers) {
        return unauthorized();
    }
    let Some(name) = body.get("name").and_then(|n| n.as_str()) else {
        return contract_error(StatusCode::BAD_REQUEST, "INVALID_INPUT", "missing name");
    };
    let bare = state.dir.join(&ns).join(format!("{name}.git"));
    if bare.join("HEAD").exists() {
        return contract_error(StatusCode::CONFLICT, "ALREADY_EXISTS", "repo exists");
    }
    let default = body
        .get("defaultBranch")
        .and_then(|b| b.as_str())
        .unwrap_or("main")
        .to_string();
    init_bare(&state.dir, &ns, name, &default);
    (
        StatusCode::CREATED,
        Json(serde_json::json!({
            "id": format!("repo-{}", name),
            "name": name,
            "remote": format!("/git/{ns}/{name}.git"),
        })),
    )
        .into_response()
}

async fn repo_info(
    State(state): State<FakeState>,
    AxumPath((ns, name)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    if !authed(&headers) {
        return unauthorized();
    }
    let bare = state.dir.join(&ns).join(format!("{name}.git"));
    if !bare.join("HEAD").exists() {
        return contract_error(StatusCode::NOT_FOUND, "NOT_FOUND", "unknown repo");
    }
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "id": format!("repo-{}", name),
            "name": name,
            "defaultBranch": read_default_branch(&bare),
        })),
    )
        .into_response()
}

async fn delete_repo(
    State(state): State<FakeState>,
    AxumPath((ns, name)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    if !authed(&headers) {
        return unauthorized();
    }
    let bare = state.dir.join(&ns).join(format!("{name}.git"));
    if !bare.join("HEAD").exists() {
        return Json(false).into_response();
    }
    std::fs::remove_dir_all(&bare).unwrap();
    Json(true).into_response()
}

async fn list_refs(
    State(state): State<FakeState>,
    AxumPath((ns, name)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    if !authed(&headers) {
        return unauthorized();
    }
    let bare = state.dir.join(&ns).join(format!("{name}.git"));
    if !bare.join("HEAD").exists() {
        return contract_error(StatusCode::NOT_FOUND, "NOT_FOUND", "unknown repo");
    }
    let out = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(&bare)
        .args(["for-each-ref", "--format=%(refname)%00%(objectname)%00%(objecttype)", "refs/"])
        .output()
        .expect("for-each-ref");
    if !out.status.success() {
        return contract_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "INTERNAL_ERROR",
            "refs failed",
        );
    }
    let mut refs = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let mut parts = line.split('\0');
        if let (Some(name), Some(hash), Some(kind)) = (parts.next(), parts.next(), parts.next()) {
            let kind = if kind == "tag" { "tag" } else { "branch" };
            refs.push(serde_json::json!({"name": name, "hash": hash, "kind": kind}));
        }
    }
    (StatusCode::OK, Json(serde_json::json!({"refs": refs}))).into_response()
}

async fn import_bundle(
    State(state): State<FakeState>,
    AxumPath((ns, name)): AxumPath<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !authed(&headers) {
        return unauthorized();
    }
    let bare = state.dir.join(&ns).join(format!("{name}.git"));
    if !bare.join("HEAD").exists() {
        return contract_error(StatusCode::NOT_FOUND, "NOT_FOUND", "unknown repo");
    }
    // A repo that already holds commits refuses, like the real node (the
    // runner checks convergence itself before treating this as success).
    let has_commits = std::process::Command::new("git")
        .args(["--git-dir"])
        .arg(&bare)
        .args(["for-each-ref", "--format=%(objectname)", "refs/"])
        .output()
        .map(|o| !o.stdout.is_empty())
        .unwrap_or(false);
    if has_commits {
        return contract_error(StatusCode::CONFLICT, "ALREADY_EXISTS", "repo has commits");
    }
    let tmp = state.dir.join(format!("import-{name}.bundle"));
    std::fs::write(&tmp, &body).unwrap();
    let fetch = std::process::Command::new("git")
        .args(["--git-dir"])
        .arg(&bare)
        .args(["fetch", "--quiet", tmp.to_str().unwrap(), "+refs/*:refs/*"])
        .output()
        .expect("bundle fetch");
    let _ = std::fs::remove_file(&tmp);
    if !fetch.status.success() {
        return contract_error(
            StatusCode::BAD_REQUEST,
            "INVALID_INPUT",
            &String::from_utf8_lossy(&fetch.stderr).into_owned(),
        );
    }
    (StatusCode::OK, Json(serde_json::json!({"imported": name}))).into_response()
}

/// Smart-HTTP: record the push policy, then serve from the real
/// `git http-backend` against the fake's repo dir.
async fn smart_http(
    State(state): State<FakeState>,
    AxumPath(path): AxumPath<String>,
    Query(query): Query<Vec<(String, String)>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !authed(&headers) {
        return unauthorized();
    }
    let policy = headers
        .get("X-Artifacts-Push-Policy")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    state
        .seen_policies
        .lock()
        .expect("policies")
        .push((format!("/git/{path}"), policy));
    let path_info = format!("/{path}");
    let query_string = query
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");
    let method = if body.is_empty() { "GET" } else { "POST" };
    let content_type = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let out = std::process::Command::new("git")
        .arg("http-backend")
        .env("GIT_PROJECT_ROOT", &state.dir)
        .env("PATH_INFO", &path_info)
        .env("QUERY_STRING", &query_string)
        .env("REQUEST_METHOD", method)
        .env("CONTENT_TYPE", &content_type)
        .env("CONTENT_LENGTH", body.len().to_string())
        .env("GIT_HTTP_EXPORT_ALL", "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .and_then(|mut child| {
            use std::io::Write;
            if !body.is_empty() {
                let _ = child
                    .stdin
                    .as_mut()
                    .expect("stdin")
                    .write_all(&body);
            }
            child.wait_with_output()
        })
        .expect("http-backend");
    if !out.status.success() {
        return contract_error(
            StatusCode::BAD_GATEWAY,
            "UPSTREAM_UNAVAILABLE",
            "http-backend failed",
        );
    }
    let raw = out.stdout;
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| (i, 4))
        .or_else(|| raw.windows(2).position(|w| w == b"\n\n").map(|i| (i, 2)));
    let Some((at, len)) = split else {
        return contract_error(
            StatusCode::BAD_GATEWAY,
            "UPSTREAM_UNAVAILABLE",
            "http-backend answered without headers",
        );
    };
    let (head, body) = (&raw[..at], raw[at + len..].to_vec());
    let mut status = StatusCode::OK;
    let mut content_type_out = "application/octet-stream".to_string();
    for line in String::from_utf8_lossy(head).lines() {
        if let Some(rest) = line.strip_prefix("Status:") {
            let code: u16 = rest.trim().split_whitespace().next().unwrap_or("200").parse().unwrap_or(200);
            status = StatusCode::from_u16(code).unwrap_or(StatusCode::OK);
        } else if let Some(rest) = line.strip_prefix("Content-Type:") {
            content_type_out = rest.trim().to_string();
        }
    }
    (
        status,
        [(axum::http::header::CONTENT_TYPE, content_type_out)],
        body,
    )
        .into_response()
}
