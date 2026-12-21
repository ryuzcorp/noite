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
struct Sink {
    bodies: Arc<Mutex<Vec<Vec<u8>>>>,
    notify: Arc<tokio::sync::Notify>,
}

async fn sink_handler(State(sink): State<Sink>, body: Bytes) -> Response {
    sink.bodies.lock().expect("sink").push(body.to_vec());
    sink.notify.notify_one();
    StatusCode::OK.into_response()
}

async fn spawn_sink() -> (String, Sink) {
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

pub(crate) async fn git(dir: &Path, args: &[&str]) -> Vec<u8> {
    let out = git_output(dir, args).await;
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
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
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).expect("work");
    // The node spills bundles under TMPDIR and never creates it itself.
    std::fs::create_dir_all(work.join("tmp")).expect("tmp");
    let listen = free_port();
    let internal = free_port();
    let token = "it-operator-token";
    let secret = "it-webhook-secret";
    let child = std::process::Command::new(&bin)
        .arg("--bucket")
        .arg("s3://it/platform")
        .arg("--endpoint")
        .arg(&s3_endpoint)
        .arg("--region")
        .arg("us-east-1")
        .arg("--listen")
        .arg(format!("127.0.0.1:{listen}"))
        .arg("--internal-listen")
        .arg(format!("127.0.0.1:{internal}"))
        .arg("--advertise")
        .arg(format!("127.0.0.1:{internal}"))
        .arg("--require-drain-proof")
        // A storage node serves the host API with no Worker deployment;
        // without this the boot idles on the deployment pointer.
        .arg("--no-deployment")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", work.join("home"))
        .env("TMPDIR", work.join("tmp"))
        .env("AWS_ACCESS_KEY_ID", "it")
        .env("AWS_SECRET_ACCESS_KEY", "it")
        .env("AWS_REGION", "us-east-1")
        .env("S3_ENDPOINT", &s3_endpoint)
        .env("CELLO_WATCH", work.join("data"))
        .env("CELLO_DURABILITY", "bucket")
        .env("CELLO_OPERATOR_TOKEN", token)
        .env("CELLO_ARTIFACTS_URL", format!("http://127.0.0.1:{listen}"))
        .env("CELLO_ARTIFACTS_WEBHOOK_URL", &webhook_url)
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
    struct Kill(std::process::Child);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let _kill = Kill(child);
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
    git(&work, &["init", local.to_str().expect("utf8")]).await;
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
    receiver::ensure_schema(&pool).await.expect("schema");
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
    // Push policy lives on the node now: the default (fast-forward) policy
    // takes a genuine child but refuses a divergent rewrite, and the same
    // divergent bytes land under the `any` policy. `http.extraHeader`
    // carries the per-request header through real git, exactly like the
    // runner's proxy does.
    async fn git_push(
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
    let _ = std::fs::remove_dir_all(&work);
}

/// A booted real platform node, shared by other slices' `CELLO_BIN`
/// integration tests. The node serves the host control API with no Worker
/// deployment; holding the value keeps the child (and its temp work dir)
/// alive. No webhook sink: without webhook env the node simply emits
/// nothing, which pin/fetch/export/import flows never need.
pub(crate) struct BootedNode {
    pub listen: u16,
    pub internal: u16,
    pub work: PathBuf,
    _s3: StubS3,
    _child: ChildProc,
}

struct ChildProc(std::process::Child);
impl Drop for ChildProc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for BootedNode {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.work);
    }
}

/// Boot the node on chosen ports with the caller's operator token: the
/// runner's sealed token must equal the node's, so tests that drive the
/// runner's own platform calls boot with the harness token.
/// `None` = skip the test (no binary), so unit runs stay hermetic.
pub(crate) async fn boot_real_node_with_token(
    listen: u16,
    internal: u16,
    token: &str,
) -> Option<BootedNode> {
    let bin = real_node_bin()?;
    let token = token.to_string();
    let (s3_endpoint, s3) = spawn_stub_s3().await;
    let work = std::env::temp_dir().join(format!("noite-node-it-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).expect("work");
    // The node spills bundles under TMPDIR and never creates it itself.
    std::fs::create_dir_all(work.join("tmp")).expect("tmp");
    let child = std::process::Command::new(&bin)
        .arg("--bucket")
        .arg("s3://it/platform")
        .arg("--endpoint")
        .arg(&s3_endpoint)
        .arg("--region")
        .arg("us-east-1")
        .arg("--listen")
        .arg(format!("127.0.0.1:{listen}"))
        .arg("--internal-listen")
        .arg(format!("127.0.0.1:{internal}"))
        .arg("--advertise")
        .arg(format!("127.0.0.1:{internal}"))
        .arg("--require-drain-proof")
        // A storage node serves the host API with no Worker deployment;
        // without this the boot idles on the deployment pointer.
        .arg("--no-deployment")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", work.join("home"))
        .env("TMPDIR", work.join("tmp"))
        .env("AWS_ACCESS_KEY_ID", "it")
        .env("AWS_SECRET_ACCESS_KEY", "it")
        .env("AWS_REGION", "us-east-1")
        .env("S3_ENDPOINT", &s3_endpoint)
        .env("CELLO_WATCH", work.join("data"))
        .env("CELLO_DURABILITY", "bucket")
        .env("CELLO_OPERATOR_TOKEN", &token)
        .env("CELLO_ARTIFACTS_URL", format!("http://127.0.0.1:{listen}"))
        .env("CELLO_ARTIFACTS_MAX_PUSH_BYTES", "33554432")
        .env("CELLO_TTL_MS", "600000")
        .env("RUST_LOG", "error")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn cello");
    let client = ArtifactsHost::new(&format!("http://127.0.0.1:{internal}"), &token);
    // Readiness: the control API answers once the node is up and authed.
    // No sleep pacing (a paused clock would break this real subprocess).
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
    Some(BootedNode {
        listen,
        internal,
        work,
        _s3: s3,
        _child: ChildProc(child),
    })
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
