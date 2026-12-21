//! Real-node integration: the platform Cello binary behind the source plane.
//!
//! Gated on `CELLO_BIN` (a real 0.8 `feat/artifacts-host` build) plus a git
//! CLI. Without either the tests report a skip instead of failing, so unit
//! runs stay hermetic: unit tests must never need a real node.
//!
//! The flow proves the whole slice end to end: create project repo (host
//! control API) → `git push` through the proxy transport (role mapped to the
//! `X-Artifacts-Push-Policy` header) → node webhook (real signature, real
//! `dedupKey`) → receiver → `TipNotify` → mirror `fetch` has the sha. The
//! force-push pin proves the node refuses non-fast-forward under the
//! `fast-forward` policy and allows it under `any`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{
    body::Bytes,
    extract::{Path as AxumPath, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Router,
};

use super::client::ArtifactsHost;
use super::identity::NAMESPACE;
use super::{identity, mirror, receiver};

/// `Some(path)` when a real node can boot: `CELLO_BIN` names an executable
/// cello binary and `git` answers `--version`. `None` = skip the test.
pub(crate) fn real_node_bin() -> Option<PathBuf> {
    let raw = std::env::var("CELLO_BIN").ok()?;
    if raw.trim().is_empty() {
        return None;
    }
    let path = PathBuf::from(&raw);
    if !path.is_file() {
        return None;
    }
    let git = std::process::Command::new("git")
        .arg("--version")
        .output()
        .ok()?;
    if !git.status.success() {
        return None;
    }
    Some(path)
}

pub(crate) fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("loopback bind")
        .local_addr()
        .expect("local addr")
        .port()
}

/// Minimal S3 the real node can CAS against: ETags (quoted md5), `HEAD`,
/// conditional PUTs (`If-None-Match: *` creates, `If-Match` CAS-updates),
/// `GET` (+ `Range`), `DELETE`, ListObjectsV2 (`prefix`, `delimiter=/`),
/// and batch `?delete`. Auth is ignored (loopback test double).
#[derive(Clone, Default)]
pub(crate) struct StubS3 {
    objects: Arc<Mutex<HashMap<String, Vec<u8>>>>,
}

fn md5_etag(body: &[u8]) -> String {
    format!("{:x}", md5::compute(body))
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

async fn s3_handler(
    State(stub): State<StubS3>,
    method: axum::http::Method,
    AxumPath(key): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if query.contains_key("delete") {
        let text = String::from_utf8_lossy(&body).into_owned();
        let mut deleted = String::new();
        let mut rest = text.as_str();
        while let Some(start) = rest.find("<Key>") {
            let after = &rest[start + 5..];
            let Some(end) = after.find("</Key>") else {
                break;
            };
            let key = &after[..end];
            stub.objects.lock().expect("stub").remove(key);
            deleted.push_str(&format!(
                "<Deleted><Key>{}</Key></Deleted>",
                xml_escape(key)
            ));
            rest = &after[end + 6..];
        }
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/xml")],
            format!(
                "<?xml version=\"1.0\"?><DeleteResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">{deleted}</DeleteResult>"
            ),
        )
            .into_response();
    }
    let is_list = query.contains_key("list-type") || headers.contains_key("x-stub-list");
    if method == axum::http::Method::GET
        && (is_list || query.contains_key("prefix") || query.is_empty() && key.is_empty())
    {
        let prefix = query.get("prefix").cloned().unwrap_or_default();
        let delimiter = query.get("delimiter").cloned().unwrap_or_default();
        let store = stub.objects.lock().expect("stub");
        let mut contents = String::new();
        let mut prefixes: std::collections::BTreeSet<String> = Default::default();
        for name in store.keys().filter(|k| k.starts_with(&prefix)) {
            let rest = &name[prefix.len()..];
            if delimiter == "/" {
                if let Some(pos) = rest.find('/') {
                    prefixes.insert(format!("{}{}/", prefix, &rest[..pos]));
                    continue;
                }
            }
            contents.push_str(&format!(
                "<Contents><Key>{}</Key><Size>{}</Size></Contents>",
                xml_escape(name),
                store[name].len()
            ));
        }
        let mut common = String::new();
        for p in prefixes {
            common.push_str(&format!(
                "<CommonPrefixes><Prefix>{}</Prefix></CommonPrefixes>",
                xml_escape(&p)
            ));
        }
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/xml")],
            format!(
                "<?xml version=\"1.0\"?><ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Name>t</Name><Prefix>{}</Prefix>{contents}{common}</ListBucketResult>",
                xml_escape(&prefix)
            ),
        )
            .into_response();
    }
    match method {
        axum::http::Method::PUT => {
            let mut store = stub.objects.lock().expect("stub");
            let current = store.get(&key).map(|b| md5_etag(b));
            if let Some(none) = headers
                .get(header::IF_NONE_MATCH)
                .and_then(|v| v.to_str().ok())
            {
                if none.trim() == "*" && current.is_some() {
                    return (StatusCode::PRECONDITION_FAILED, "exists").into_response();
                }
            }
            if let Some(m) = headers.get(header::IF_MATCH).and_then(|v| v.to_str().ok()) {
                let want = m.trim().trim_matches('"');
                if current.as_deref() != Some(want) {
                    return (StatusCode::PRECONDITION_FAILED, "etag mismatch").into_response();
                }
            }
            let etag = md5_etag(&body);
            store.insert(key, body.to_vec());
            (StatusCode::OK, [(header::ETAG, format!("\"{etag}\""))], "").into_response()
        }
        axum::http::Method::GET => {
            let store = stub.objects.lock().expect("stub");
            let Some(value) = store.get(&key) else {
                return (StatusCode::NOT_FOUND, "NoSuchKey").into_response();
            };
            let etag = md5_etag(value);
            if let Some(none) = headers
                .get(header::IF_NONE_MATCH)
                .and_then(|v| v.to_str().ok())
            {
                if none.trim().trim_matches('"') == etag {
                    return StatusCode::NOT_MODIFIED.into_response();
                }
            }
            if let Some(range) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
                if let Some(spec) = range.strip_prefix("bytes=") {
                    let mut parts = spec.split('-');
                    let start: usize = parts.next().unwrap_or("").parse().unwrap_or(0);
                    let end: usize = parts
                        .next()
                        .and_then(|e| e.parse::<usize>().ok())
                        .unwrap_or_else(|| value.len().saturating_sub(1));
                    let end = end.min(value.len().saturating_sub(1));
                    if start <= end && end < value.len() {
                        let slice = value[start..=end].to_vec();
                        return (
                            StatusCode::PARTIAL_CONTENT,
                            [
                                (header::ETAG, format!("\"{etag}\"")),
                                (
                                    header::CONTENT_RANGE,
                                    format!("bytes {start}-{end}/{}", value.len()),
                                ),
                            ],
                            slice,
                        )
                            .into_response();
                    }
                }
            }
            (
                StatusCode::OK,
                [(header::ETAG, format!("\"{etag}\""))],
                value.clone(),
            )
                .into_response()
        }
        axum::http::Method::HEAD => {
            let store = stub.objects.lock().expect("stub");
            match store.get(&key) {
                Some(value) => {
                    let etag = md5_etag(value);
                    (StatusCode::OK, [(header::ETAG, format!("\"{etag}\""))], "").into_response()
                }
                None => StatusCode::NOT_FOUND.into_response(),
            }
        }
        axum::http::Method::DELETE => {
            stub.objects.lock().expect("stub").remove(&key);
            StatusCode::NO_CONTENT.into_response()
        }
        _ => (StatusCode::BAD_REQUEST, "stub: bad method").into_response(),
    }
}

pub(crate) async fn spawn_stub_s3() -> (String, StubS3) {
    let stub = StubS3::default();
    let app = Router::new()
        .route(
            "/{*key}",
            get(s3_handler)
                .put(s3_handler)
                .head(s3_handler)
                .delete(s3_handler)
                .post(s3_handler),
        )
        .with_state(stub.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stub");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve stub");
    });
    (format!("http://{addr}"), stub)
}

/// Test webhook sink: records raw batches the node POSTs, so the test can
/// feed the exact bytes into the real receiver. `notify` fires per delivery
/// so the test awaits a real signal instead of polling.
#[derive(Clone, Default)]
pub(crate) struct Sink {
    bodies: Arc<Mutex<Vec<Vec<u8>>>>,
    notify: Arc<tokio::sync::Notify>,
}

async fn sink_handler(State(sink): State<Sink>, body: Bytes) -> Response {
    sink.bodies.lock().expect("sink").push(body.to_vec());
    sink.notify.notify_one();
    StatusCode::OK.into_response()
}

pub(crate) async fn spawn_sink() -> (String, Sink) {
    let sink = Sink::default();
    let app = Router::new()
        .route("/hook", post(sink_handler))
        .with_state(sink.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind sink");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve sink");
    });
    (format!("http://{addr}/hook"), sink)
}

/// Blocking git subprocesses must never run on a runtime worker: the stub
/// S3 and webhook sink servers live on this test's runtime, and a blocked
/// worker stalls the node's bucket reads mid-push (rewrite lookup times
/// out, the push 401s). Every subprocess goes through the blocking pool.
pub(crate) async fn git_output(dir: &Path, args: &[&str]) -> std::process::Output {
    let dir = dir.to_path_buf();
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    tokio::task::spawn_blocking(move || {
        std::process::Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(&args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .unwrap_or_else(|e| panic!("git {args:?}: {e}"))
    })
    .await
    .expect("git task")
}

// Push policy lives on the node now: the default (fast-forward) policy
// takes a genuine child but refuses a divergent rewrite, and the same
// divergent bytes land under the `any` policy. `http.extraHeader`
// carries the per-request header through real git, exactly like the
// runner's proxy does.
pub(crate) async fn git_push(
    local: &Path,
    url: &str,
    bearer: &str,
    policy: Option<&str>,
    branch: &str,
) -> std::process::Output {
    let local = local.to_path_buf();
    let url = url.to_string();
    let bearer = bearer.to_string();
    let policy = policy.map(str::to_string);
    let branch = branch.to_string();
    tokio::task::spawn_blocking(move || {
        let mut cmd = std::process::Command::new("git");
        cmd.arg("-C").arg(&local);
        cmd.arg("-c").arg(format!("http.extraHeader={bearer}"));
        if let Some(header) = &policy {
            cmd.arg("-c").arg(format!("http.extraHeader={header}"));
        }
        cmd.arg("push")
            .arg(&url)
            .arg(&branch)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .expect("push")
    })
    .await
    .expect("push task")
}

pub(crate) async fn git(dir: &Path, args: &[&str]) -> Vec<u8> {
    let out = git_output(dir, args).await;
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

/// A booted platform node for the real-node tests: loopback listeners, the
/// operator token and webhook secret it was spawned with, and the host
/// client to drive it. Killed on drop.
pub(crate) struct LiveNode {
    _kill: Kill,
    pub client: ArtifactsHost,
    pub listen: u16,
    pub internal: u16,
    token: String,
    secret: String,
    work: PathBuf,
}

struct Kill(std::process::Child);
impl Drop for Kill {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Options for [`boot_node`]: the single helper every real-node test uses
/// to spawn a platform node. Ports are claimed inside unless the caller
/// passes them (a harness whose config must name the ports before the boot
/// claims them up front with [`free_port`]); `work` is a per-test scratch
/// dir (never shared, never wiped — parallel tests must not clobber each
/// other).
pub(crate) struct NodeOpts<'a> {
    pub s3_endpoint: &'a str,
    pub webhook_url: &'a str,
    pub work: &'a Path,
    pub token: &'a str,
    pub secret: &'a str,
    pub ports: Option<(u16, u16)>,
}

pub(crate) async fn boot_node(bin: &Path, opts: NodeOpts<'_>) -> LiveNode {
    boot_node_inner(bin, opts, true).await
}

/// Boot a platform node that loads a Worker deployment from its bucket
/// prefix (no `--no-deployment`): the serving boot installs Artifacts too,
/// so one node answers the host API and the deployed Worker. The
/// deployment pointer must already exist (deploy first); the boot waits
/// for it like production.
pub(crate) async fn boot_node_serving(bin: &Path, opts: NodeOpts<'_>) -> LiveNode {
    boot_node_inner(bin, opts, false).await
}

async fn boot_node_inner(bin: &Path, opts: NodeOpts<'_>, no_deployment: bool) -> LiveNode {
    let NodeOpts {
        s3_endpoint,
        webhook_url,
        work,
        token,
        secret,
        ports,
    } = opts;
    std::fs::create_dir_all(work).expect("work");
    let (listen, internal) = ports.unwrap_or_else(|| (free_port(), free_port()));
    // The node spills bundles under TMPDIR and never creates it itself.
    std::fs::create_dir_all(work.join("tmp")).expect("tmp");
    let mut cmd = std::process::Command::new(bin);
    cmd.arg("--bucket")
        .arg("s3://it/platform")
        .arg("--endpoint")
        .arg(s3_endpoint)
        .arg("--region")
        .arg("us-east-1")
        .arg("--listen")
        .arg(format!("127.0.0.1:{listen}"))
        .arg("--internal-listen")
        .arg(format!("127.0.0.1:{internal}"))
        .arg("--advertise")
        .arg(format!("127.0.0.1:{internal}"))
        .arg("--require-drain-proof");
    if no_deployment {
        // A storage node serves the host API with no Worker deployment;
        // without this the boot idles on the deployment pointer.
        cmd.arg("--no-deployment");
    }
    let child = cmd
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", work.join("home"))
        .env("TMPDIR", work.join("tmp"))
        .env("AWS_ACCESS_KEY_ID", "it")
        .env("AWS_SECRET_ACCESS_KEY", "it")
        .env("AWS_REGION", "us-east-1")
        .env("S3_ENDPOINT", s3_endpoint)
        .env("CELLO_WATCH", work.join("data"))
        .env("CELLO_DURABILITY", "bucket")
        .env("CELLO_OPERATOR_TOKEN", token)
        .env("CELLO_ARTIFACTS_URL", format!("http://127.0.0.1:{listen}"))
        .env("CELLO_ARTIFACTS_WEBHOOK_URL", webhook_url)
        .env("CELLO_ARTIFACTS_WEBHOOK_SECRET", secret)
        .env("CELLO_ARTIFACTS_MAX_PUSH_BYTES", "33554432")
        // Generous lease TTL: a single test node never contends, and this
        // keeps the watchdog from racing the push while serve-mode renew
        // scheduling is under investigation upstream.
        .env("CELLO_TTL_MS", "600000")
        .env("RUST_LOG", "error")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn cello");
    let client = ArtifactsHost::new(&format!("http://127.0.0.1:{internal}"), token);
    // Readiness: the control API answers once the node is up and authed.
    // No sleep pacing (a paused clock would break this real subprocess):
    // the loop yields between refused connections and the timeout bounds
    // a node that never comes up.
    let ready = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            if client.list_repos(NAMESPACE, 1, None).await.is_ok() {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(ready.is_ok(), "platform node never became ready");
    LiveNode {
        _kill: Kill(child),
        client,
        listen,
        internal,
        token: token.to_string(),
        secret: secret.to_string(),
        work: work.to_path_buf(),
    }
}

// Batches a header-recording sink saw, each with the node's own signature.
type WebhookDeliveries = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

/// The platform node's push deliveries carry a signature the receiver
/// accepts: boots a real node, pushes, and checks the node's own
/// `X-Artifacts-Signature` header against [`receiver::verify_signature`]
/// (a self-signed oracle would pass even if Cello changed its scheme).
/// Uses a mint-shaped secret so the production secret shape is covered.
#[tokio::test]
async fn platform_webhook_arrives_with_a_receivable_signature() {
    let Some(bin) = real_node_bin() else {
        eprintln!(
            "SKIP platform_webhook signature: set CELLO_BIN to a 0.8 artifacts-host cello binary"
        );
        return;
    };
    let (s3_endpoint, _s3) = spawn_stub_s3().await;
    let received: WebhookDeliveries = Arc::new(Mutex::new(Vec::new()));
    let recv2 = received.clone();
    let notify = Arc::new(tokio::sync::Notify::new());
    let notify2 = notify.clone();
    let app = Router::new().route(
        "/hook",
        post(move |headers: axum::http::HeaderMap, body: Bytes| {
            let recv2 = recv2.clone();
            let notify2 = notify2.clone();
            async move {
                let sig = headers
                    .get("x-artifacts-signature")
                    .map(|v| v.to_str().unwrap_or("?").to_string())
                    .unwrap_or("<missing>".to_string());
                eprintln!("node signature header: {sig}");
                eprintln!(
                    "node delivery header names: {:?}",
                    headers.keys().map(|k| k.to_string()).collect::<Vec<_>>()
                );
                recv2.lock().expect("sink").push((sig, body.to_vec()));
                notify2.notify_one();
                StatusCode::OK.into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind sink");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve sink");
    });
    let webhook_url = format!("http://{addr}/hook");
    let work = std::env::temp_dir().join(format!("noite-source-websig-{}", std::process::id()));
    // A mint-shaped secret (43-char unpadded base64url, like
    // `credentials::mint_operator_token` seals): the test must cover the
    // production secret shape, not just a short ASCII word.
    let probe_secret = "sZqxwv7fbg7boglspuO9tgS4zDOUvImEdOsFNrpgbRQ";
    let node = boot_node(
        &bin,
        NodeOpts {
            s3_endpoint: &s3_endpoint,
            webhook_url: &webhook_url,
            work: &work,
            token: "it-operator-token",
            secret: probe_secret,
            ports: None,
        },
    )
    .await;
    let app_id = "11111111-2222-3333-4444-555555555555";
    let name = identity::repo_name(app_id);
    node.client
        .create_repo(NAMESPACE, &name, "main")
        .await
        .expect("create repo");
    let local = work.join("local");
    std::fs::create_dir_all(&local).expect("local");
    git(&work, &["init", local.to_str().expect("utf8")]).await;
    std::fs::write(local.join("f.txt"), "v1\n").expect("write");
    git(&local, &["add", "."]).await;
    git(&local, &["commit", "-m", "one", "--quiet"]).await;
    git(&local, &["branch", "-M", "main"]).await;
    let remote = format!(
        "http://127.0.0.1:{}/git/{NAMESPACE}/{name}.git",
        node.listen
    );
    git(&local, &["remote", "add", "origin", &remote]).await;
    let bearer = format!("Authorization: Bearer {}", node.token.as_str());
    let push = git_push(&local, &remote, &bearer, None, "main").await;
    assert!(push.status.success());
    tokio::time::timeout(Duration::from_secs(30), notify.notified())
        .await
        .expect("webhook delivery");
    let (sig, batch) = received.lock().expect("sink").pop().expect("batch");
    let expected = receiver::sign_body(probe_secret.as_bytes(), &batch);
    eprintln!("node signature:   {sig}");
    eprintln!("receiver expects: {expected}");
    eprintln!("delivery body: {}", String::from_utf8_lossy(&batch));
    assert_eq!(
        sig, expected,
        "node signature must verify under the receiver scheme"
    );
}

#[tokio::test]
async fn platform_round_trip_push_webhook_fetch() {
    let Some(bin) = real_node_bin() else {
        eprintln!("SKIP platform_round_trip: set CELLO_BIN to a 0.8 artifacts-host cello binary");
        return;
    };
    let (s3_endpoint, _s3) = spawn_stub_s3().await;
    let (webhook_url, sink) = spawn_sink().await;
    let work = std::env::temp_dir().join(format!("noite-source-it-{}", std::process::id()));
    let node = boot_node(
        &bin,
        NodeOpts {
            s3_endpoint: &s3_endpoint,
            webhook_url: &webhook_url,
            work: &work,
            token: "it-operator-token",
            secret: "it-webhook-secret",
            ports: None,
        },
    )
    .await;
    let client = &node.client;
    let token = node.token.as_str();
    let secret = node.secret.as_str();
    let listen = node.listen;
    let work = &node.work;
    // Create the project repo (host control API).
    let app_id = "11111111-2222-3333-4444-555555555555";
    let name = identity::repo_name(app_id);
    let created = client
        .create_repo(NAMESPACE, &name, "main")
        .await
        .expect("create repo");
    assert_eq!(created.name, name);
    // Push through the real smart-HTTP surface with the operator token.
    let local = work.join("local");
    std::fs::create_dir_all(&local).expect("local");
    git(work, &["init", local.to_str().expect("utf8")]).await;
    std::fs::write(local.join("f.txt"), "v1\n").expect("write");
    git(&local, &["add", "."]).await;
    git(&local, &["commit", "-m", "one", "--quiet"]).await;
    git(&local, &["branch", "-M", "main"]).await;
    let remote = format!("http://127.0.0.1:{listen}/git/{NAMESPACE}/{name}.git");
    git(&local, &["remote", "add", "origin", &remote]).await;
    // Bearer auth, the same spelling the runner's proxy and mirror sync
    // use (never a password in a URL, which would land in logs).
    let authed = remote.clone();
    let bearer = format!("Authorization: Bearer {token}");
    let push = git_push(&local, &authed, &bearer, None, "main").await;
    assert!(
        push.status.success(),
        "push failed: {}",
        String::from_utf8_lossy(&push.stderr)
    );
    let sha = String::from_utf8(git(&local, &["rev-parse", "HEAD"]).await)
        .expect("utf8")
        .trim()
        .to_string();
    // The platform webhook fires with the real signature; the receiver turns
    // the batch into the deploy notification. The repo create already emits
    // a lifecycle event that never tips, and its delivery parks a stale
    // notify permit — so the test waits for a batch that actually tips a
    // deploy instead of trusting the first delivery.
    let pool = sqlx::SqlitePool::connect("sqlite::memory:")
        .await
        .expect("pool");
    crate::db::ensure_boot_schema(&pool)
        .await
        .expect("boot schema");
    let tips = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            sink.notify.notified().await;
            let batch: Vec<u8> = sink
                .bodies
                .lock()
                .expect("sink")
                .last()
                .cloned()
                .expect("webhook batch");
            let sig = receiver::sign_body(secret.as_bytes(), &batch);
            assert!(receiver::verify_signature(
                secret.as_bytes(),
                &batch,
                Some(&sig)
            ));
            let receiver::Accept::Accepted { tips, .. } =
                receiver::accept(&pool, secret.as_bytes(), Some(&sig), &batch).await
            else {
                panic!("receiver must accept the node's batch");
            };
            if !tips.is_empty() {
                break tips;
            }
        }
    })
    .await
    .expect("tipping webhook batch");
    assert_eq!(tips.len(), 1, "one ref event tips one deploy");
    assert_eq!(tips[0].app_id, app_id);
    assert_eq!(tips[0].git_ref, "refs/heads/main");
    assert_eq!(tips[0].tip.sha, sha);
    // The mirror sync fetches the pushed sha from the platform node.
    let mirror_dir = work.join("mirror.git");
    std::fs::create_dir_all(&mirror_dir).expect("mirror");
    git(&mirror_dir, &["init", "--bare", "--quiet", "."]).await;
    let mut cfg = crate::config::config_for_tests();
    cfg.source_listen_port = listen;
    mirror::sync_mirror(&cfg, token, app_id, &mirror_dir)
        .await
        .expect("sync mirror");
    let has = git_output(&mirror_dir, &["cat-file", "-e", &sha]).await;
    assert!(has.status.success(), "mirror fetch must hold {sha}");
    std::fs::write(local.join("f.txt"), "v2-child\n").expect("write");
    git(&local, &["commit", "-am", "two", "--quiet"]).await;
    let child = String::from_utf8(git(&local, &["rev-parse", "HEAD"]).await)
        .expect("utf8")
        .trim()
        .to_string();
    // Sanity: a force-push needs an actual divergence, not a child.
    let ff = git_push(&local, &authed, &bearer, None, "main").await;
    assert!(
        ff.status.success(),
        "child push failed: {}",
        String::from_utf8_lossy(&ff.stderr)
    );
    // Back to the old tip, then a divergent commit on top of it.
    git(&local, &["reset", "--hard", "--quiet", &sha]).await;
    std::fs::write(local.join("f.txt"), "v2-diverged\n").expect("write");
    git(&local, &["commit", "-am", "diverged", "--quiet"]).await;
    let diverged = String::from_utf8(git(&local, &["rev-parse", "HEAD"]).await)
        .expect("utf8")
        .trim()
        .to_string();
    assert_ne!(diverged, child);
    // Forced refspecs: the git client never refuses a non-fast-forward
    // itself, so each verdict below is the node's.
    let refused = git_push(&local, &authed, &bearer, None, "+main").await;
    assert!(
        !refused.status.success(),
        "a divergent push must not land under fast-forward"
    );
    let stderr = String::from_utf8_lossy(&refused.stderr).into_owned();
    assert!(
        stderr.contains("[remote rejected]"),
        "the node, not the client, refuses the ref: {stderr}"
    );
    let admin = git_push(
        &local,
        &authed,
        &bearer,
        Some("X-Artifacts-Push-Policy: any"),
        "+main",
    )
    .await;
    assert!(
        admin.status.success(),
        "admin policy push failed: {}",
        String::from_utf8_lossy(&admin.stderr)
    );
    let ls_remote_header = format!("http.extraHeader={bearer}");
    let tip = String::from_utf8(
        git(
            &local,
            &[
                "-c",
                &ls_remote_header,
                "ls-remote",
                &authed,
                "refs/heads/main",
            ],
        )
        .await,
    )
    .expect("utf8");
    assert!(
        tip.starts_with(&diverged),
        "admin push moved main to {diverged}: {tip}"
    );
    let _ = std::fs::remove_dir_all(work);
}

/// The platform node boots as a serving node: the same boot that loads the
/// cohosted void-proxy Worker from the platform prefix still serves
/// Artifacts (create repo + push through smart-HTTP), the proxy answers
/// `/ai/*` with its own capability shape when the operator configured no
/// AI backend, and a redeploy + `/reload` adopts the new render live.
#[tokio::test]
async fn platform_node_serves_proxy_deployment_and_artifacts() {
    use crate::void::void_proxy::{render_platform_proxy, PlatformProxyRenderCtx};

    let Some(bin) = real_node_bin() else {
        eprintln!("SKIP serving platform node: set CELLO_BIN to a 0.8 artifacts-host cello binary");
        return;
    };
    let (s3_endpoint, _s3) = spawn_stub_s3().await;
    let (webhook_url, _sink) = spawn_sink().await;
    let work = std::env::temp_dir().join(format!("noite-source-serving-{}", std::process::id()));
    // Like the node itself, `cello deploy` spills under TMPDIR without
    // creating it.
    std::fs::create_dir_all(work.join("tmp")).expect("tmp");
    std::fs::create_dir_all(work.join("home")).expect("home");

    // Deploy the platform proxy into the platform prefix first: the
    // serving boot below waits for this pointer.
    async fn deploy_proxy(
        bin: &std::path::Path,
        s3_endpoint: &str,
        work: &std::path::Path,
        ai_base_url: &str,
    ) {
        let operator = crate::config::VoidProxyConfig {
            ai_base_url: ai_base_url.to_string(),
            ..crate::config::VoidProxyConfig::default()
        };
        let render = render_platform_proxy(&PlatformProxyRenderCtx {
            proxy_token: "it-proxy-token",
            api_origin: "http://127.0.0.1:9/",
            operator: &operator,
        });
        let dir = work.join("proxy-dist");
        let _ = std::fs::remove_dir_all(&dir);
        render.write_project(&dir).expect("write proxy project");
        let mut deploy = tokio::process::Command::new(bin);
        deploy
            .arg("deploy")
            .arg(&dir)
            .arg("--bucket")
            .arg("s3://it/platform")
            .arg("--endpoint")
            .arg(s3_endpoint)
            .arg("--region")
            .arg("us-east-1");
        deploy
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", work.join("home"))
            .env("TMPDIR", work.join("tmp"))
            .env("AWS_ACCESS_KEY_ID", "it")
            .env("AWS_SECRET_ACCESS_KEY", "it")
            .env("AWS_REGION", "us-east-1")
            .env("S3_ENDPOINT", s3_endpoint);
        // A wrapper-script esbuild (mise/npm shims) cannot run under the
        // deploy's Landlock confinement; point CELLO_ESBUILD at the
        // self-contained release binary in such environments.
        if let Some(esbuild) = std::env::var("CELLO_ESBUILD")
            .ok()
            .filter(|v| !v.is_empty())
        {
            deploy.env("CELLO_ESBUILD", esbuild);
        }
        let status = deploy
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn cello deploy")
            .wait_with_output()
            .await
            .expect("cello deploy");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            status.status.success(),
            "proxy deploy failed: {}",
            String::from_utf8_lossy(&status.stderr)
        );
    }

    deploy_proxy(&bin, &s3_endpoint, &work, "").await;
    let node = boot_node_serving(
        &bin,
        NodeOpts {
            s3_endpoint: &s3_endpoint,
            webhook_url: &webhook_url,
            work: &work,
            token: "it-operator-token",
            secret: "it-webhook-secret",
            ports: None,
        },
    )
    .await;
    let http = reqwest::Client::new();

    // Artifacts still serves on the serving boot: create + push.
    let app_id = "33333333-4444-4444-4444-444444444444";
    let name = identity::repo_name(app_id);
    node.client
        .create_repo(NAMESPACE, &name, "main")
        .await
        .expect("create repo on serving node");
    let local = work.join("local");
    std::fs::create_dir_all(&local).expect("local");
    git(&work, &["init", local.to_str().expect("utf8")]).await;
    std::fs::write(local.join("f.txt"), "v1\n").expect("write");
    git(&local, &["add", "."]).await;
    git(&local, &["commit", "-m", "one", "--quiet"]).await;
    git(&local, &["branch", "-M", "main"]).await;
    let remote = format!(
        "http://127.0.0.1:{}/git/{NAMESPACE}/{name}.git",
        node.listen
    );
    git(&local, &["remote", "add", "origin", &remote]).await;
    let push = git_push(
        &local,
        &remote,
        "Authorization: Bearer it-operator-token",
        None,
        "main",
    )
    .await;
    assert!(
        push.status.success(),
        "push to serving node failed: {}",
        String::from_utf8_lossy(&push.stderr)
    );

    // The proxy answers `/ai/*` in platform mode (any project with the
    // platform token). No AI backend is configured, so the proxy's own
    // capability refusal proves the request reached the Worker — no
    // upstream network involved.
    let ai = http
        .post(format!("http://127.0.0.1:{}/ai/run", node.listen))
        .header("content-type", "application/json")
        .json(&serde_json::json!({
            "projectId": "any-project",
            "aiToken": "it-proxy-token",
            "model": "@cf/meta/llama",
            "inputs": {},
        }))
        .send()
        .await
        .expect("ai request to serving node");
    assert_eq!(ai.status(), reqwest::StatusCode::NOT_IMPLEMENTED);
    assert_eq!(
        ai.json::<serde_json::Value>().await.expect("ai body"),
        serde_json::json!({
            "error": "platform capability unavailable",
            "capability": "ai",
            "message": "This Void platform does not enable Workers AI.",
        })
    );

    // A runner upgrade redeploys the bundle and reloads the live node
    // (`POST /reload`, forced): the new render (AI backend configured)
    // takes effect without a restart.
    deploy_proxy(&bin, &s3_endpoint, &work, "https://ai.example.test/v1").await;
    let reloaded: serde_json::Value = http
        .post(format!("http://127.0.0.1:{}/reload", node.internal))
        .header("authorization", "Bearer it-operator-token")
        .send()
        .await
        .expect("reload request")
        .json()
        .await
        .expect("reload body");
    assert_eq!(reloaded["ok"], true, "{reloaded}");
    assert!(
        reloaded["outcome"] == "adopted" || reloaded["outcome"] == "unchanged",
        "unexpected reload outcome: {reloaded}"
    );
    let health: serde_json::Value = http
        .get(format!("http://127.0.0.1:{}/health", node.listen))
        .send()
        .await
        .expect("health request")
        .json()
        .await
        .expect("health body");
    assert_eq!(health["ok"], true);
    assert_eq!(health["bindings"]["ai"], true, "{health}");

    let _ = std::fs::remove_dir_all(work);
}

/// A browser web commit lands on the node through the server-side write
/// path (build locally, CAS, push with the operator token) and fires the
/// webhook path: the node's batch carries the new tip, and the receiver
/// turns it into the deploy notification. A second commit proves the
/// append CAS against the live tip.
#[tokio::test]
async fn web_commit_lands_on_node_and_fires_the_webhook() {
    let Some(bin) = real_node_bin() else {
        eprintln!("SKIP web_commit_node: set CELLO_BIN to a 0.8 artifacts-host cello binary");
        return;
    };
    let (s3_endpoint, _s3) = spawn_stub_s3().await;
    let (webhook_url, sink) = spawn_sink().await;
    let work = std::env::temp_dir().join(format!("noite-source-webcommit-{}", std::process::id()));
    // Minimal runner state: the write path needs the pool (app row, fence,
    // sealed operator token), the config (work root, node ports) and the
    // per-slug guard — the same pieces production wires.
    let dir = work.join("runner");
    std::fs::create_dir_all(&dir).expect("runner dir");
    let mut cfg = crate::config::config_for_tests();
    cfg.database_url = format!("sqlite:{}?mode=rwc", dir.join("noite.sqlite").display());
    cfg.work_dir = dir.join("work").to_string_lossy().into_owned();
    // The node boots on the runner's own sealed operator token — the same
    // token the write path authenticates with. Ports land on the config
    // once the node claims them.
    let pool = crate::db::connect(&cfg.database_url)
        .await
        .expect("connect db");
    let operator_token = crate::source::platform::platform_operator_token(&pool, &cfg)
        .await
        .expect("sealed operator token");
    let node = boot_node(
        &bin,
        NodeOpts {
            s3_endpoint: &s3_endpoint,
            webhook_url: &webhook_url,
            work: &work,
            token: &operator_token,
            secret: "it-webhook-secret",
            ports: None,
        },
    )
    .await;
    cfg.source_listen_port = node.listen;
    cfg.source_internal_port = node.internal;
    let config = std::sync::Arc::new(cfg);
    let secret = node.secret.as_str();
    let (tip_tx, _tip_rx) = crate::git::tips::channel();
    let (log_notify, _log_rx) = tokio::sync::watch::channel(0u64);
    let state = crate::AppState {
        pool: pool.clone(),
        config: config.clone(),
        procs: crate::fleet::supervisor::new_procs(),
        logs: crate::telemetry::logs::new_state(),
        deploying: crate::deploy::new_deploying(),
        log_notify,
        wal: crate::git::git_store::build_wal(&config),
        tip_tx,
        ready: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        isolation: std::sync::Arc::new(tokio::sync::RwLock::new(
            crate::host::isolation::IsolationStatus::default(),
        )),
        state_sync: crate::host::state::StateSync::new(),
        dns: std::sync::Arc::new(crate::dns::FakeResolver::default()),
        bucket_ok: std::sync::Arc::new(tokio::sync::RwLock::new((
            true,
            String::new(),
            std::time::Instant::now(),
        ))),
        started_at: chrono::Utc::now(),
        source_maps: Default::default(),
    };
    let app = crate::db::create_app(
        &pool,
        &config,
        crate::db::NewApp {
            name: "webcommit",
            slug: "webcommit",
            user_id: "user_owner",
            subdomain: "webcommit.localhost",
            listen: 0,
            internal: 0,
        },
    )
    .await
    .expect("app row");
    crate::source::platform::ensure_repo(&pool, &config, &app.id)
        .await
        .expect("node repo");
    crate::db::ensure_boot_schema(&pool)
        .await
        .expect("boot schema");
    let actor = crate::git::git_identity::noreply(&config, "user_1", "Ada");
    let file = |path: &str, content: &str| crate::deploy::web_commit::WebFile {
        path: path.to_string(),
        content: crate::deploy::web_commit::WebContent::Text(content.to_string()),
    };
    // Root commit on a fresh repo: no `main` on the node yet, so the create
    // CAS (expected tip `None`) must hold and the push creates the branch.
    let files = vec![file("README.md", "# hello\n")];
    let first = crate::deploy::web_commit::web_commit(
        &state,
        &app,
        &actor,
        "hello from the browser",
        crate::deploy::web_commit::WebChanges {
            files: &files,
            moves: &[],
            edits: &[],
            line_edits: &[],
            inserts: &[],
            patch: None,
            deletes: &[],
        },
        Some("main"),
        None,
        None,
    )
    .await
    .expect("root web commit");
    // The node serves the new tip on `main` (ls-remote, the same read the
    // CAS below builds on), and the control-API `log` answers the pushed
    // history newest-first.
    let tip = mirror::node_tip(&config, &node.token, &app.id, "refs/heads/main")
        .await
        .expect("node tip")
        .expect("main on the node");
    assert_eq!(tip, first, "node serves the web commit");
    let name = super::identity::repo_name(&app.id);
    let log = node
        .client
        .log(super::identity::NAMESPACE, &name, "refs/heads/main", 10)
        .await
        .expect("control log decodes the node's bare commit array");
    assert_eq!(log.len(), 1, "log holds the root commit");
    assert_eq!(log[0].hash, first);
    assert!(
        log[0]
            .message
            .as_deref()
            .unwrap_or_default()
            .contains("hello from the browser"),
        "node metadata carries the message: {:?}",
        log[0].message
    );
    // The node's webhook batch carries the same tip, and the receiver turns
    // it into the deploy notification (at-least-once: retries dedupe on the
    // delivery key, so the batch that tips is the one the test reads).
    let tips = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            sink.notify.notified().await;
            let batch: Vec<u8> = sink
                .bodies
                .lock()
                .expect("sink")
                .last()
                .cloned()
                .expect("webhook batch");
            let sig = receiver::sign_body(secret.as_bytes(), &batch);
            assert!(receiver::verify_signature(
                secret.as_bytes(),
                &batch,
                Some(&sig)
            ));
            let receiver::Accept::Accepted { tips, .. } =
                receiver::accept(&pool, secret.as_bytes(), Some(&sig), &batch).await
            else {
                panic!("receiver must accept the node's batch");
            };
            if !tips.is_empty() {
                break tips;
            }
        }
    })
    .await
    .expect("tipping webhook batch");
    assert_eq!(tips.len(), 1, "one ref event tips one deploy");
    assert_eq!(tips[0].app_id, app.id);
    assert_eq!(tips[0].git_ref, "refs/heads/main");
    assert_eq!(tips[0].tip.sha, first);
    // The forge mirror fetches the commit from the node (no WAL reads).
    let bare = crate::git::forge::read_mirror_for_app(&state, &app)
        .await
        .expect("forge mirror");
    let resolved = crate::git::forge::resolve_user_ref(&bare, "main")
        .await
        .expect("resolve main");
    assert_eq!(resolved, first);
    // Append on the live tip: the caller's compare-and-set names the tip it
    // read, and the push fast-forwards `main` on the node.
    let files = vec![file("second.txt", "two\n")];
    let second = crate::deploy::web_commit::web_commit(
        &state,
        &app,
        &actor,
        "second from the browser",
        crate::deploy::web_commit::WebChanges {
            files: &files,
            moves: &[],
            edits: &[],
            line_edits: &[],
            inserts: &[],
            patch: None,
            deletes: &[],
        },
        Some("main"),
        None,
        Some(&first),
    )
    .await
    .expect("append web commit");
    assert_ne!(second, first);
    let tip = mirror::node_tip(&config, &node.token, &app.id, "refs/heads/main")
        .await
        .expect("node tip")
        .expect("main on the node");
    assert_eq!(tip, second, "append moved main on the node");
    let log = node
        .client
        .log(super::identity::NAMESPACE, &name, "refs/heads/main", 10)
        .await
        .expect("control log after append");
    assert_eq!(
        log.iter().map(|e| e.hash.as_str()).collect::<Vec<_>>(),
        vec![second.as_str(), first.as_str()],
        "log is newest-first"
    );
    let _ = std::fs::remove_dir_all(&work);
}

/// Seed one legacy WAL repo in the stub bucket: two branches plus an
/// annotated tag, one tip bundle per ref, and the `MANIFEST.json` the boot
/// sweep reads. Returns the ref→sha map the test verifies against.
async fn seed_legacy_repo(
    objects: &std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, String>>>,
    slug: &str,
    work: &Path,
) -> Vec<(String, String)> {
    let seed = work.join(format!("seed-{slug}"));
    let _ = std::fs::remove_dir_all(&seed);
    git(work, &["init", seed.to_str().expect("utf8")]).await;
    std::fs::write(seed.join("f.txt"), "v1\n").expect("write");
    git(&seed, &["add", "."]).await;
    git(&seed, &["commit", "-m", "one", "--quiet"]).await;
    git(&seed, &["branch", "-M", "main"]).await;
    git(&seed, &["checkout", "-qb", "feat"]).await;
    std::fs::write(seed.join("f.txt"), "v2\n").expect("write");
    git(&seed, &["commit", "-am", "two", "--quiet"]).await;
    git(&seed, &["tag", "-a", "v1", "-m", "one"]).await;
    git(&seed, &["checkout", "-q", "main"]).await;
    let mut refs = Vec::new();
    for git_ref in ["refs/heads/main", "refs/heads/feat", "refs/tags/v1"] {
        let sha = String::from_utf8(git(&seed, &["rev-parse", git_ref]).await)
            .expect("utf8")
            .trim()
            .to_string();
        let bundle = work.join(format!("tip-{}-{}.bundle", slug, refs.len()));
        git(
            &seed,
            &["bundle", "create", bundle.to_str().expect("utf8"), git_ref],
        )
        .await;
        let bytes = tokio::fs::read(&bundle).await.expect("tip bundle");
        let key = format!("git/{slug}/{git_ref}/{sha}.bundle");
        crate::testutil::seed_s3_object_bytes_with_headers(objects, &key, &bytes, &[]);
        refs.push((git_ref.to_string(), sha));
    }
    let manifest = serde_json::json!({
        "version": 2,
        "seq": 1,
        "refs": refs.iter().map(|(git_ref, sha)| {
            (git_ref.clone(), serde_json::json!({
                "sha": sha,
                "bundle": format!("git/{slug}/{git_ref}/{sha}.bundle"),
            }))
        }).collect::<serde_json::Map<String, serde_json::Value>>(),
    });
    crate::testutil::seed_s3_object(
        objects,
        &format!("git/{slug}/MANIFEST.json"),
        &serde_json::to_string(&manifest).expect("manifest"),
        None,
        &[],
    );
    refs
}

#[tokio::test]
async fn legacy_import_verifies_refs_then_purges() {
    let Some(bin) = real_node_bin() else {
        eprintln!("SKIP legacy_import: set CELLO_BIN to a 0.8 artifacts-host cello binary");
        return;
    };
    let (node_s3, node_objects) = spawn_stub_s3().await;
    let work = std::env::temp_dir().join(format!("noite-source-import-it-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).expect("work");
    // The runner's legacy S3: the stateful stub, keyed by bare object key.
    let (legacy_s3, legacy_objects) = crate::testutil::spawn_stateful_s3_stub().await;
    let dir = work.join("runner");
    std::fs::create_dir_all(&dir).expect("dir");
    let mut cfg = crate::config::config_for_tests();
    cfg.database_url = format!("sqlite:{}?mode=rwc", dir.join("noite.sqlite").display());
    cfg.s3_endpoint = legacy_s3.clone();
    cfg.s3_public_endpoint = legacy_s3;
    cfg.s3_bucket = "noite".to_string();
    cfg.work_dir = dir.join("work").to_string_lossy().into_owned();
    cfg.master_key = Some(crate::credentials::master_key::test_key());
    let pool = crate::db::connect(&cfg.database_url)
        .await
        .expect("connect db");
    // The node trusts the runner's sealed platform token, like a real boot
    // (the sweep and the purge both authenticate through it).
    let token = super::platform::platform_operator_token(&pool, &cfg)
        .await
        .expect("sealed token");
    // The import path never delivers webhooks, so the node points at a sink
    // that answers 2xx and is otherwise ignored.
    let (webhook_url, _sink) = spawn_sink().await;
    let node = boot_node(
        &bin,
        NodeOpts {
            s3_endpoint: &node_s3,
            webhook_url: &webhook_url,
            work: &work,
            token: &token,
            secret: "it-secret",
            ports: None,
        },
    )
    .await;
    cfg.source_listen_port = node.listen;
    cfg.source_internal_port = node.internal;
    let operator = ArtifactsHost::new(&format!("http://127.0.0.1:{}", node.internal), &token);
    let _node = node;
    let wal = crate::git::git_store::build_wal(&cfg);
    let app = crate::db::create_app(
        &pool,
        &cfg,
        crate::db::NewApp {
            name: "demo",
            slug: "demo",
            user_id: "local",
            subdomain: "demo.localhost",
            listen: 30000,
            internal: 30001,
        },
    )
    .await
    .expect("seed app");
    let legacy = seed_legacy_repo(&legacy_objects, "demo", &work).await;
    // A Void drive-upload artifact next to the legacy repo, plus a
    // build-check input bundle: the purge must keep the former and take
    // the latter.
    crate::testutil::seed_s3_object_bytes_with_headers(
        &legacy_objects,
        &format!("git/demo/noite-uploads/{}/u.bundle", app.id),
        b"upload-bytes",
        &[],
    );
    crate::testutil::seed_s3_object_bytes_with_headers(
        &legacy_objects,
        "build-checks/demo/b1.bundle",
        b"check-bytes",
        &[],
    );
    crate::db::ensure_boot_schema(&pool)
        .await
        .expect("boot schema");
    // Purge refuses while any row is unverified — here a planted pending row.
    sqlx::query(
        "INSERT INTO source_import (app_id, slug, state, detail, updated_at) VALUES ('ghost', 'stuck', 'pending', '', 't')",
    )
    .execute(&pool)
    .await
    .expect("seed ghost row");
    let refused = super::import::purge_legacy(&pool, &cfg)
        .await
        .expect_err("purge refuses before verify");
    assert!(
        format!("{refused:#}").contains("not verified") && format!("{refused:#}").contains("stuck"),
        "refusal names the stuck project: {refused:#}"
    );
    sqlx::query("DELETE FROM source_import WHERE app_id = 'ghost'")
        .execute(&pool)
        .await
        .expect("drop ghost row");
    // First boot: the empty node repo fills from the tip bundles, every
    // legacy ref verifies, and the gate passes.
    let report = super::import::sweep(&pool, &cfg, &wal)
        .await
        .expect("sweep");
    assert_eq!(
        report,
        super::import::SweepReport {
            attempted: 1,
            migrated: 1,
            skipped: 0,
            failed: 0,
        }
    );
    let name = super::identity::repo_name(&app.id);
    let node_refs = operator
        .list_refs(NAMESPACE, &name, None)
        .await
        .expect("node refs");
    assert_eq!(node_refs.refs.len(), legacy.len());
    for (git_ref, sha) in &legacy {
        let found = node_refs.refs.iter().find(|r| &r.name == git_ref);
        assert_eq!(found.map(|r| &r.hash), Some(sha), "ref {git_ref}");
    }
    super::import::require_imported(&pool, &app.id)
        .await
        .expect("gate passes after verify");
    // Second boot is a no-op: the row is verified, the node keeps its
    // incarnation, and no bundle is posted (the node's bucket is untouched).
    let node_keys_before = node_objects.objects.lock().expect("node stub").len();
    let again = super::import::sweep(&pool, &cfg, &wal)
        .await
        .expect("re-sweep");
    assert_eq!(again.migrated, 0);
    assert_eq!(again.skipped, 1);
    assert_eq!(again.failed, 0);
    assert_eq!(
        node_objects.objects.lock().expect("node stub").len(),
        node_keys_before,
        "second boot posts nothing"
    );
    // A failed row refuses the git routes with a 409 (a verified row is
    // terminal, so this plants the row directly instead of transitioning).
    sqlx::query(
        "INSERT INTO source_import (app_id, slug, state, detail, updated_at) VALUES ('fail1', 'old', 'failed', 'boom', 't')",
    )
    .execute(&pool)
    .await
    .expect("seed failed row");
    let (status, _) = super::import::require_imported(&pool, "fail1")
        .await
        .expect_err("failed row refuses");
    assert_eq!(status, axum::http::StatusCode::CONFLICT);
    sqlx::query("DELETE FROM source_import WHERE app_id = 'fail1'")
        .execute(&pool)
        .await
        .expect("drop failed row");
    // Purge after verify: both projects' legacy prefixes disappear, and a
    // second purge is a no-op success.
    crate::db::create_app(
        &pool,
        &cfg,
        crate::db::NewApp {
            name: "other",
            slug: "other",
            user_id: "local",
            subdomain: "other.localhost",
            listen: 30002,
            internal: 30003,
        },
    )
    .await
    .expect("seed app2");
    let _ = seed_legacy_repo(&legacy_objects, "other", &work).await;
    let second = super::import::sweep(&pool, &cfg, &wal)
        .await
        .expect("sweep app2");
    assert_eq!(second.migrated, 1, "app2 migrates: {second:?}");
    let purged = super::import::purge_legacy(&pool, &cfg)
        .await
        .expect("purge");
    assert_eq!(purged.len(), 2);
    {
        let map = legacy_objects.lock().expect("legacy stub");
        assert!(
            !map.keys()
                .any(|k| k.starts_with("git/") && !k.contains("noite-uploads/")),
            "legacy WAL objects are gone"
        );
        assert!(
            map.keys()
                .any(|k| k == &format!("git/demo/noite-uploads/{}/u.bundle", app.id)),
            "drive uploads survive the purge"
        );
        assert!(
            !map.keys().any(|k| k.starts_with("build-checks/")),
            "build-check bundles are gone"
        );
    }
    let repurge = super::import::purge_legacy(&pool, &cfg)
        .await
        .expect("re-purge");
    assert_eq!(repurge.len(), 2, "purge is idempotent");
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn push_policy_maps_roles_to_the_node_header() {
    // The node is the single enforcer: the runner only maps the authorized
    // role onto the per-request policy header — `push` stays fast-forward,
    // instance admin may force-push and delete.
    assert_eq!(
        super::proxy::policy_for_role(false),
        super::proxy::PushPolicy::FastForward
    );
    assert_eq!(
        super::proxy::policy_for_role(true),
        super::proxy::PushPolicy::Any
    );
    assert_eq!(
        super::proxy::policy_for_role(false).header_value(),
        "fast-forward"
    );
    assert_eq!(super::proxy::policy_for_role(true).header_value(), "any");
}
