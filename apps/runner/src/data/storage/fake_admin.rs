//! Fake fleet admin node for tests: the `/_cello/admin/v1` surface over
//! scriptable in-memory KV/R2/cells state, with a bearer-token gate, a
//! request log, a hold gate (block one call mid-flight), and a fail-next
//! injector. Both the storage seam tests and the data handler tests drive
//! this instead of a fake `cello` binary.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use base64::Engine as _;
use serde_json::{json, Value};
use tokio::sync::Notify;

#[derive(Debug, Clone, Default)]
pub struct FakeKv {
    pub bytes: Vec<u8>,
    pub expiration: Option<i64>,
    pub metadata: Option<Value>,
}

#[derive(Debug, Clone, Default)]
pub struct FakeObj {
    pub bytes: Vec<u8>,
    pub content_type: Option<String>,
}

struct StateInner {
    token: String,
    log: Vec<String>,
    bodies: BTreeMap<String, Vec<String>>,
    kv: BTreeMap<(String, String), FakeKv>,
    r2: BTreeMap<(String, String), FakeObj>,
    hold: bool,
    hang_get: bool,
    fail_next: Option<(u16, String)>,
    cells: Vec<String>,
    d1_exec_rules: Vec<(String, (u16, Value))>,
    d1_batch: Option<(u16, Value)>,
    d1_export: Option<(u16, Value)>,
}

#[derive(Clone)]
struct AppState {
    state: Arc<Mutex<StateInner>>,
    entered: Arc<Notify>,
    released: Arc<Notify>,
}

/// A fake `/_cello/admin/v1` node on 127.0.0.1. Drop stops the server.
pub struct FakeAdmin {
    pub addr: SocketAddr,
    state: Arc<Mutex<StateInner>>,
    entered: Arc<Notify>,
    released: Arc<Notify>,
    _task: tokio::task::JoinHandle<()>,
}

impl FakeAdmin {
    pub fn new() -> Self {
        let state = Arc::new(Mutex::new(StateInner {
            token: "fake-operator-token".to_string(),
            log: Vec::new(),
            bodies: BTreeMap::new(),
            kv: BTreeMap::new(),
            r2: BTreeMap::new(),
            hold: false,
            hang_get: false,
            fail_next: None,
            cells: Vec::new(),
            d1_exec_rules: Vec::new(),
            d1_batch: None,
            d1_export: None,
        }));
        let app_state = AppState {
            state: state.clone(),
            entered: Arc::new(Notify::new()),
            released: Arc::new(Notify::new()),
        };
        let router = axum::Router::new()
            .route("/_cello/admin/v1/kv/get", post(kv_get))
            .route("/_cello/admin/v1/kv/put", post(kv_put))
            .route("/_cello/admin/v1/kv/delete", post(kv_delete))
            .route("/_cello/admin/v1/kv/list", post(kv_list))
            .route("/_cello/admin/v1/r2/get", get(r2_get))
            .route("/_cello/admin/v1/r2/head", get(r2_head))
            .route("/_cello/admin/v1/r2/put", put(r2_put))
            .route("/_cello/admin/v1/r2/delete", post(r2_delete))
            .route("/_cello/admin/v1/r2/list", post(r2_list))
            .route("/_cello/admin/v1/cells", get(cells))
            .route("/_cello/admin/v1/d1/query", post(d1_execute))
            .route("/_cello/admin/v1/d1/execute", post(d1_execute))
            .route("/_cello/admin/v1/d1/batch", post(d1_batch))
            .route("/_cello/admin/v1/d1/export", post(d1_export))
            .with_state(app_state.clone());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("fake admin bind");
        listener
            .set_nonblocking(true)
            .expect("fake admin nonblocking");
        let addr = listener.local_addr().expect("fake admin addr");
        let task = tokio::spawn(async move {
            axum::serve(
                tokio::net::TcpListener::from_std(listener).expect("fake admin listener"),
                router,
            )
            .await
            .expect("fake admin serve");
        });
        Self {
            addr,
            state,
            entered: app_state.entered,
            released: app_state.released,
            _task: task,
        }
    }

    pub fn token(&self) -> String {
        self.state.lock().expect("fake state").token.clone()
    }

    /// `METHOD path` lines in arrival order.
    pub fn log(&self) -> Vec<String> {
        self.state.lock().expect("fake state").log.clone()
    }

    /// Request bodies posted to `path`, in arrival order.
    pub fn bodies(&self, path: &str) -> Vec<String> {
        self.state
            .lock()
            .expect("fake state")
            .bodies
            .get(path)
            .cloned()
            .unwrap_or_default()
    }

    /// Answer `POST /d1/query|execute` calls whose `sql` contains `contains`
    /// with this status and document (first match wins; re-scripting the
    /// same key replaces it).
    pub fn d1_script_exec(&self, contains: &str, status: u16, body: Value) {
        let mut inner = self.state.lock().expect("fake state");
        inner.d1_exec_rules.retain(|(key, _)| key != contains);
        inner
            .d1_exec_rules
            .push((contains.to_string(), (status, body)));
    }

    /// Answer the next `POST /d1/batch` calls with this status and document.
    pub fn d1_script_batch(&self, status: u16, body: Value) {
        self.state.lock().expect("fake state").d1_batch = Some((status, body));
    }

    /// Answer `POST /d1/export` with this status and document (truthful
    /// content length; the declared-length gate is covered by a raw socket
    /// stub, since hyper will not send a mismatched length).
    pub fn d1_script_export(&self, status: u16, body: Value) {
        self.state.lock().expect("fake state").d1_export = Some((status, body));
    }

    pub fn kv_insert(
        &self,
        namespace: &str,
        key: &str,
        bytes: Vec<u8>,
        expiration: Option<i64>,
        metadata: Option<Value>,
    ) {
        self.state.lock().expect("fake state").kv.insert(
            (namespace.to_string(), key.to_string()),
            FakeKv {
                bytes,
                expiration,
                metadata,
            },
        );
    }

    pub fn r2_insert(&self, bucket: &str, key: &str, bytes: Vec<u8>, content_type: Option<&str>) {
        self.state.lock().expect("fake state").r2.insert(
            (bucket.to_string(), key.to_string()),
            FakeObj {
                bytes,
                content_type: content_type.map(str::to_string),
            },
        );
    }

    pub fn r2_get_bytes(&self, bucket: &str, key: &str) -> Option<Vec<u8>> {
        self.state
            .lock()
            .expect("fake state")
            .r2
            .get(&(bucket.to_string(), key.to_string()))
            .map(|obj| obj.bytes.clone())
    }

    pub fn set_cells(&self, scopes: Vec<String>) {
        self.state.lock().expect("fake state").cells = scopes;
    }

    /// Block the next PUT/DELETE mid-call until [`release`](Self::release).
    pub fn hold(&self) {
        self.state.lock().expect("fake state").hold = true;
    }

    /// Answer the next `GET /r2/get` with a body that never arrives, so a
    /// download stalls mid-stream.
    pub fn hang_get(&self) {
        self.state.lock().expect("fake state").hang_get = true;
    }

    /// The server entered a held call.
    pub async fn wait_held(&self) {
        self.entered.notified().await;
    }

    /// Let the held call proceed.
    pub fn release(&self) {
        self.state.lock().expect("fake state").hold = false;
        self.released.notify_waiters();
    }

    /// Fail the next mutating call with this status and message.
    pub fn fail_next(&self, status: u16, message: &str) {
        self.state.lock().expect("fake state").fail_next = Some((status, message.to_string()));
    }

    /// Point an app row's internal listener at this fake and cache its
    /// operator token, so the admin client dials here.
    pub async fn point_app(&self, pool: &sqlx::SqlitePool, app: &crate::models::App) {
        sqlx::query("UPDATE app SET internal_port = ? WHERE id = ?")
            .bind(self.addr.port() as i64)
            .bind(&app.id)
            .execute(pool)
            .await
            .expect("point app at fake admin");
        crate::credentials::cache_operator_token_for_test(
            &format!("app:{}", app.id),
            &self.token(),
        );
    }
}

impl Default for FakeAdmin {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for FakeAdmin {
    fn drop(&mut self) {
        self._task.abort();
    }
}

fn check_auth(headers: &HeaderMap, state: &StateInner) -> Result<(), StatusCode> {
    let authed = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == format!("Bearer {}", state.token));
    if authed {
        Ok(())
    } else {
        Err(StatusCode::UNAUTHORIZED)
    }
}

fn logged(state: &AppState, method: &str, path: &str, query: &str) {
    let line = if query.is_empty() {
        format!("{method} {path}")
    } else {
        format!("{method} {path}?{query}")
    };
    state.state.lock().expect("fake state").log.push(line);
}

/// Keep the request document for shape assertions.
fn record_body(state: &AppState, path: &str, body: &str) {
    state
        .state
        .lock()
        .expect("fake state")
        .bodies
        .entry(path.to_string())
        .or_default()
        .push(body.to_string());
}

/// Run the hold/fail gates for a mutating call. `Err` is the response to
/// send (the failure was injected); `Ok` means proceed.
// Test-only fake: the `Response` Err variant is large, but boxing it would
// only add noise at every call site — the handlers return it directly.
#[allow(clippy::result_large_err)]
async fn mutation_gate(
    state: &AppState,
    headers: &HeaderMap,
    method: &str,
    path: &str,
) -> Result<(), Response> {
    // Extract under one lock acquisition: std Mutex guards are not
    // reentrant, so no second lock may happen while one is live.
    let (authed, fail) = {
        let inner = state.state.lock().expect("fake state");
        (check_auth(headers, &inner).is_ok(), inner.fail_next.clone())
    };
    if !authed {
        return Err(StatusCode::UNAUTHORIZED.into_response());
    }
    if let Some((status, message)) = fail {
        // Consumed: one failure per arming.
        state.state.lock().expect("fake state").fail_next = None;
        let code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        return Err((code, message).into_response());
    }
    logged(state, method, path, "");
    if state.state.lock().expect("fake state").hold {
        state.entered.notify_one();
        state.released.notified().await;
    }
    Ok(())
}

#[allow(clippy::result_large_err)]
fn read_json(body: bytes::Bytes) -> Result<Value, Response> {
    serde_json::from_slice(&body).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            format!("invalid request body: {e}"),
        )
            .into_response()
    })
}

// ---- KV -----------------------------------------------------------------

fn kv_entry(name: &str, kv: &FakeKv) -> Value {
    let mut entry = json!({ "name": name });
    if let Some(expiration) = kv.expiration {
        entry["expiration"] = expiration.into();
    }
    if let Some(metadata) = kv.metadata.clone() {
        entry["metadata"] = metadata;
    }
    entry
}

async fn kv_get(State(state): State<AppState>, headers: HeaderMap, body: bytes::Bytes) -> Response {
    let inner = state.state.lock().expect("fake state");
    if let Err(status) = check_auth(&headers, &inner) {
        return status.into_response();
    }
    drop(inner);
    logged(&state, "POST", "/_cello/admin/v1/kv/get", "");
    let body = match read_json(body) {
        Ok(body) => body,
        Err(reply) => return reply,
    };
    let (Some(namespace), Some(key)) = (
        body.get("namespace").and_then(Value::as_str),
        body.get("key").and_then(Value::as_str),
    ) else {
        return (
            StatusCode::BAD_REQUEST,
            "\"namespace\" and \"key\" are required",
        )
            .into_response();
    };
    let inner = state.state.lock().expect("fake state");
    match inner.kv.get(&(namespace.to_string(), key.to_string())) {
        None => (StatusCode::OK, json!({ "found": false }).to_string()).into_response(),
        Some(kv) => {
            const B64: &[u8; 64] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut out = String::new();
            for chunk in kv.bytes.chunks(3) {
                let b = [
                    chunk[0],
                    *chunk.get(1).unwrap_or(&0),
                    *chunk.get(2).unwrap_or(&0),
                ];
                let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
                for shift in [18, 12, 6, 0] {
                    out.push(B64[((n >> shift) & 0x3f) as usize] as char);
                }
            }
            let pad = (3 - kv.bytes.len() % 3) % 3;
            out.truncate(out.len() - pad);
            out.push_str(&"=".repeat(pad));
            (
                StatusCode::OK,
                json!({ "found": true, "value": out, "valueEncoding": "base64" }).to_string(),
            )
                .into_response()
        }
    }
}

async fn kv_put(State(state): State<AppState>, headers: HeaderMap, body: bytes::Bytes) -> Response {
    if let Err(reply) = mutation_gate(&state, &headers, "POST", "/_cello/admin/v1/kv/put").await {
        return reply;
    }
    let body = match read_json(body) {
        Ok(body) => body,
        Err(reply) => return reply,
    };
    record_body(&state, "/_cello/admin/v1/kv/put", &body.to_string());
    let (Some(namespace), Some(key), Some(encoded)) = (
        body.get("namespace").and_then(Value::as_str),
        body.get("key").and_then(Value::as_str),
        body.get("value_base64").and_then(Value::as_str),
    ) else {
        return (
            StatusCode::BAD_REQUEST,
            "\"namespace\", \"key\" and \"value_base64\" are required",
        )
            .into_response();
    };
    // Standard base64, no validation beyond decodability (the cell owns
    // the bounds; the fake only needs the bytes).
    let bytes = match base64::engine::general_purpose::STANDARD.decode(encoded) {
        Ok(bytes) => bytes,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                "\"value_base64\" is not valid base64",
            )
                .into_response();
        }
    };
    state.state.lock().expect("fake state").kv.insert(
        (namespace.to_string(), key.to_string()),
        FakeKv {
            bytes,
            expiration: None,
            metadata: None,
        },
    );
    (StatusCode::OK, json!({ "ok": true }).to_string()).into_response()
}

async fn kv_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: bytes::Bytes,
) -> Response {
    if let Err(reply) = mutation_gate(&state, &headers, "POST", "/_cello/admin/v1/kv/delete").await
    {
        return reply;
    }
    let body = match read_json(body) {
        Ok(body) => body,
        Err(reply) => return reply,
    };
    record_body(&state, "/_cello/admin/v1/kv/delete", &body.to_string());
    let (Some(namespace), Some(keys)) = (
        body.get("namespace").and_then(Value::as_str),
        body.get("keys").and_then(Value::as_array),
    ) else {
        return (
            StatusCode::BAD_REQUEST,
            "\"namespace\" and \"keys\" are required",
        )
            .into_response();
    };
    if keys.is_empty() {
        return (StatusCode::BAD_REQUEST, "\"keys\" must not be empty").into_response();
    }
    let mut inner = state.state.lock().expect("fake state");
    for key in keys.iter().filter_map(Value::as_str) {
        inner.kv.remove(&(namespace.to_string(), key.to_string()));
    }
    (StatusCode::OK, json!({ "ok": true }).to_string()).into_response()
}

async fn kv_list(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: bytes::Bytes,
) -> Response {
    let inner = state.state.lock().expect("fake state");
    if let Err(status) = check_auth(&headers, &inner) {
        return status.into_response();
    }
    drop(inner);
    logged(&state, "POST", "/_cello/admin/v1/kv/list", "");
    let body = match read_json(body) {
        Ok(body) => body,
        Err(reply) => return reply,
    };
    record_body(&state, "/_cello/admin/v1/kv/list", &body.to_string());
    let namespace = body.get("namespace").and_then(Value::as_str).unwrap_or("");
    let prefix = body.get("prefix").and_then(Value::as_str).unwrap_or("");
    let after = body.get("after").and_then(Value::as_str).unwrap_or("");
    let limit = body
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(1000)
        .clamp(1, 1000) as usize;
    let inner = state.state.lock().expect("fake state");
    let mut names: Vec<&String> = inner
        .kv
        .keys()
        .filter(|(ns, _)| ns == namespace)
        .map(|(_, key)| key)
        .filter(|key| key.starts_with(prefix))
        .filter(|key| key.as_str() > after)
        .collect();
    names.sort();
    let keys: Vec<Value> = names
        .into_iter()
        .take(limit)
        .map(|name| kv_entry(name, &inner.kv[&(namespace.to_string(), name.clone())]))
        .collect();
    let complete = keys.len() < limit || keys.is_empty();
    (
        StatusCode::OK,
        json!({ "keys": keys, "complete": complete }).to_string(),
    )
        .into_response()
}

// ---- R2 -----------------------------------------------------------------

async fn r2_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    let inner = state.state.lock().expect("fake state");
    if let Err(status) = check_auth(&headers, &inner) {
        return status.into_response();
    }
    drop(inner);
    let bucket = query.get("bucket").cloned().unwrap_or_default();
    let key = query.get("key").cloned().unwrap_or_default();
    logged(&state, "GET", "/_cello/admin/v1/r2/get", "");
    if bucket.is_empty() || key.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            "\"bucket\" and \"key\" are required",
        )
            .into_response();
    }
    let hang = state.state.lock().expect("fake state").hang_get;
    if hang {
        // A body that never arrives: the status is answered, then silence.
        return Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/octet-stream")
            .body(Body::from_stream(futures::stream::pending::<
                Result<bytes::Bytes, std::io::Error>,
            >()))
            .expect("fake hanging body");
    }
    let inner = state.state.lock().expect("fake state");
    match inner.r2.get(&(bucket.clone(), key.clone())) {
        None => (
            StatusCode::NOT_FOUND,
            json!({ "error": "not_found", "bucket": bucket, "key": key }).to_string(),
        )
            .into_response(),
        Some(obj) => Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/octet-stream")
            .header("content-length", obj.bytes.len().to_string())
            .body(Body::from(obj.bytes.clone()))
            .expect("fake r2 body"),
    }
}

async fn r2_head(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    let inner = state.state.lock().expect("fake state");
    if let Err(status) = check_auth(&headers, &inner) {
        return status.into_response();
    }
    drop(inner);
    let bucket = query.get("bucket").cloned().unwrap_or_default();
    let key = query.get("key").cloned().unwrap_or_default();
    logged(&state, "GET", "/_cello/admin/v1/r2/head", "");
    if bucket.is_empty() || key.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            "\"bucket\" and \"key\" are required",
        )
            .into_response();
    }
    let inner = state.state.lock().expect("fake state");
    match inner.r2.get(&(bucket.clone(), key.clone())) {
        None => (
            StatusCode::NOT_FOUND,
            json!({ "error": "not_found", "bucket": bucket, "key": key }).to_string(),
        )
            .into_response(),
        Some(obj) => {
            let mut head = json!({
                "key": key,
                "size": obj.bytes.len(),
                "etag": "\"fake\"",
                "uploaded": 1_791_234_567_000_i64,
                "httpMetadata": {},
                "customMetadata": {},
            });
            if let Some(content_type) = obj.content_type.clone() {
                head["httpMetadata"] = json!({ "contentType": content_type });
            }
            (StatusCode::OK, head.to_string()).into_response()
        }
    }
}

async fn r2_put(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
    body: bytes::Bytes,
) -> Response {
    if let Err(reply) = mutation_gate(&state, &headers, "PUT", "/_cello/admin/v1/r2/put").await {
        return reply;
    }
    let bucket = query.get("bucket").cloned().unwrap_or_default();
    let key = query.get("key").cloned().unwrap_or_default();
    if bucket.is_empty() || key.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            "\"bucket\" and \"key\" are required",
        )
            .into_response();
    }
    let content_type = headers
        .get("x-cello-r2-http")
        .and_then(|v| v.to_str().ok())
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .and_then(|http| {
            http.get("contentType")
                .and_then(Value::as_str)
                .map(str::to_string)
        });
    let bytes = body;
    record_body(
        &state,
        "/_cello/admin/v1/r2/put",
        &format!("content-type={content_type:?} len={}", bytes.len()),
    );
    state.state.lock().expect("fake state").r2.insert(
        (bucket, key),
        FakeObj {
            bytes: bytes.to_vec(),
            content_type,
        },
    );
    (StatusCode::OK, json!({ "ok": true }).to_string()).into_response()
}

async fn r2_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: bytes::Bytes,
) -> Response {
    if let Err(reply) = mutation_gate(&state, &headers, "POST", "/_cello/admin/v1/r2/delete").await
    {
        return reply;
    }
    let body = match read_json(body) {
        Ok(body) => body,
        Err(reply) => return reply,
    };
    record_body(&state, "/_cello/admin/v1/r2/delete", &body.to_string());
    let (Some(bucket), Some(keys)) = (
        body.get("bucket").and_then(Value::as_str),
        body.get("keys").and_then(Value::as_array),
    ) else {
        return (
            StatusCode::BAD_REQUEST,
            "\"bucket\" and \"keys\" are required",
        )
            .into_response();
    };
    if keys.is_empty() {
        return (StatusCode::BAD_REQUEST, "\"keys\" must not be empty").into_response();
    }
    let mut inner = state.state.lock().expect("fake state");
    let mut deleted = 0;
    for key in keys.iter().filter_map(Value::as_str) {
        inner.r2.remove(&(bucket.to_string(), key.to_string()));
        deleted += 1;
    }
    (
        StatusCode::OK,
        json!({ "ok": true, "deleted": deleted }).to_string(),
    )
        .into_response()
}

async fn r2_list(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: bytes::Bytes,
) -> Response {
    let inner = state.state.lock().expect("fake state");
    if let Err(status) = check_auth(&headers, &inner) {
        return status.into_response();
    }
    drop(inner);
    logged(&state, "POST", "/_cello/admin/v1/r2/list", "");
    let body = match read_json(body) {
        Ok(body) => body,
        Err(reply) => return reply,
    };
    record_body(&state, "/_cello/admin/v1/r2/list", &body.to_string());
    let bucket = body.get("bucket").and_then(Value::as_str).unwrap_or("");
    let prefix = body.get("prefix").and_then(Value::as_str).unwrap_or("");
    let delimiter = body.get("delimiter").and_then(Value::as_str).unwrap_or("");
    let cursor = body.get("cursor").and_then(Value::as_str);
    let limit = body
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(1000)
        .clamp(1, 1000) as usize;
    let inner = state.state.lock().expect("fake state");
    // Resume past the cursor, then walk the bucket's keys in order.
    let mut names: Vec<&String> = inner
        .r2
        .keys()
        .filter(|(b, _)| b == bucket)
        .map(|(_, key)| key)
        .filter(|key| key.starts_with(prefix))
        .collect();
    names.sort();
    if let Some(cursor) = cursor {
        names.retain(|key| key.as_str() > cursor);
    }
    let mut objects = Vec::new();
    let mut prefixes: Vec<String> = Vec::new();
    let mut consumed = 0;
    let mut truncated = false;
    let mut resume = String::new();
    for name in names {
        if consumed >= limit {
            truncated = true;
            break;
        }
        let rest = &name[prefix.len()..];
        let mut rolled_up = false;
        if !delimiter.is_empty() {
            if let Some(pos) = rest.find(delimiter) {
                let rolled = format!("{}{}", prefix, &rest[..=pos]);
                if !prefixes.contains(&rolled) {
                    prefixes.push(rolled);
                }
                resume = name.clone();
                rolled_up = true;
            }
        }
        if rolled_up {
            continue;
        }
        let obj = &inner.r2[&(bucket.to_string(), name.clone())];
        objects.push(json!({
            "key": name,
            "size": obj.bytes.len(),
            "etag": "\"fake\"",
            "uploaded": 1_791_234_567_000_i64,
            "httpMetadata": obj.content_type.clone().map(|c| json!({ "contentType": c })).unwrap_or(json!({})),
            "customMetadata": {},
        }));
        consumed += 1;
        resume = name.clone();
    }
    let cursor_out = truncated.then(|| resume.clone()).filter(|c| !c.is_empty());
    (
        StatusCode::OK,
        json!({
            "objects": objects,
            "delimitedPrefixes": prefixes,
            "truncated": truncated,
            "cursor": cursor_out,
        })
        .to_string(),
    )
        .into_response()
}

// ---- cells --------------------------------------------------------------

async fn cells(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    let inner = state.state.lock().expect("fake state");
    if let Err(status) = check_auth(&headers, &inner) {
        return status.into_response();
    }
    drop(inner);
    logged(&state, "GET", "/_cello/admin/v1/cells", "");
    let limit = query
        .get("limit")
        .and_then(|limit| limit.parse::<usize>().ok())
        .unwrap_or(1000)
        .clamp(1, 1000);
    let inner = state.state.lock().expect("fake state");
    let mut scopes = inner.cells.clone();
    if let Some(after) = query.get("after") {
        scopes.retain(|scope| scope > after);
    }
    if let Some(token) = query.get("page_token") {
        let offset: usize = token.parse().unwrap_or(0);
        scopes = scopes.into_iter().skip(offset).collect();
    }
    let truncated = scopes.len() > limit;
    let page: Vec<String> = scopes.into_iter().take(limit).collect();
    // The opaque token resumes past exactly what this page consumed.
    let start: usize = query
        .get("page_token")
        .and_then(|t| t.parse().ok())
        .unwrap_or(0);
    let mut out = json!({ "scopes": page });
    if truncated {
        out["page_token"] = json!((start + limit).to_string());
    }
    (StatusCode::OK, out.to_string()).into_response()
}

// ---- D1 -----------------------------------------------------------------

fn d1_status(status: u16) -> StatusCode {
    StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
}

async fn d1_execute(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: bytes::Bytes,
) -> Response {
    let inner = state.state.lock().expect("fake state");
    if let Err(status) = check_auth(&headers, &inner) {
        return status.into_response();
    }
    drop(inner);
    logged(&state, "POST", "/_cello/admin/v1/d1/execute", "");
    let body = match read_json(body) {
        Ok(body) => body,
        Err(reply) => return reply,
    };
    record_body(&state, "/_cello/admin/v1/d1/execute", &body.to_string());
    let sql = body.get("sql").and_then(Value::as_str).unwrap_or("");
    let inner = state.state.lock().expect("fake state");
    let scripted = inner
        .d1_exec_rules
        .iter()
        .find(|(contains, _)| sql.contains(contains.as_str()))
        .map(|(_, answer)| answer.clone());
    match scripted {
        Some((status, answer)) => (d1_status(status), answer.to_string()).into_response(),
        None => (
            StatusCode::BAD_REQUEST,
            json!({ "error": "D1_ERROR: no such table: t" }).to_string(),
        )
            .into_response(),
    }
}

async fn d1_batch(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: bytes::Bytes,
) -> Response {
    let inner = state.state.lock().expect("fake state");
    if let Err(status) = check_auth(&headers, &inner) {
        return status.into_response();
    }
    drop(inner);
    logged(&state, "POST", "/_cello/admin/v1/d1/batch", "");
    let body = match read_json(body) {
        Ok(body) => body,
        Err(reply) => return reply,
    };
    record_body(&state, "/_cello/admin/v1/d1/batch", &body.to_string());
    let inner = state.state.lock().expect("fake state");
    match inner.d1_batch.clone() {
        Some((status, answer)) => (d1_status(status), answer.to_string()).into_response(),
        None => (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": "unscripted batch" }).to_string(),
        )
            .into_response(),
    }
}

async fn d1_export(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: bytes::Bytes,
) -> Response {
    let inner = state.state.lock().expect("fake state");
    if let Err(status) = check_auth(&headers, &inner) {
        return status.into_response();
    }
    drop(inner);
    logged(&state, "POST", "/_cello/admin/v1/d1/export", "");
    let body = match read_json(body) {
        Ok(body) => body,
        Err(reply) => return reply,
    };
    record_body(&state, "/_cello/admin/v1/d1/export", &body.to_string());
    let inner = state.state.lock().expect("fake state");
    match inner.d1_export.clone() {
        Some((status, answer)) => {
            let text = answer.to_string();
            Response::builder()
                .status(d1_status(status))
                .header("content-length", text.len().to_string())
                .body(Body::from(text))
                .expect("fake export body")
        }
        None => (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": "unscripted export" }).to_string(),
        )
            .into_response(),
    }
}
