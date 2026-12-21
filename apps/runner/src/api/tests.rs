//! Handler-level REST tests: drive the real `api::router::router` over a
//! temporary SQLite state and assert the `/v1/...` handlers answer with the
//! documented status and shape, including the not-found / conflict /
//! validation statuses.
//!
//! S3 is stubbed with an in-process LIST-only server: purge, rename and
//! source-rev resolution answer "nothing there" instead of dialing RustFS.
//! Paths that shell out to Cello (storage inventory/D1/R2) or Caddy
//! (`sleep`) are deliberately not exercised here.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::models::new_id;
use crate::AppState;

pub(crate) const TOKEN: &str = "test-token";

/// Shared by every `crate::api` test module (this one and
/// `super::env_gate_tests`): the same router, state, temp dir, and fake
/// platform node (every project create/delete publishes through it, so the
/// harness carries one the way production carries the supervised node).
pub(crate) struct Harness {
    pub(crate) router: axum::Router,
    pub(crate) state: AppState,
    pub(crate) node: crate::transfer::fakenode::FakeNode,
    pub(crate) dir: std::path::PathBuf,
    pub(crate) s3_objects:
        std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, String>>>,
}

impl Harness {
    pub(crate) async fn new() -> Self {
        Self::with_config(|_| {}).await
    }

    /// A harness whose config the test tweaks before it is shared. Config is
    /// frozen in an `Arc` for the router's lifetime, so overrides happen here.
    pub(crate) async fn with_config(tweak: impl FnOnce(&mut crate::config::Config)) -> Self {
        let dir = std::env::temp_dir().join(format!("noite-api-tests-{}", new_id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        // Stateful: PUT/HEAD round-trip (the WAL manifest publish needs a
        // HEAD-readable object after PUT), while an empty store answers
        // exactly like the old LIST-only stub (empty listing, 404 objects).
        let (s3, s3_objects) = crate::testutil::spawn_stateful_s3_stub().await;
        let node = crate::transfer::fakenode::FakeNode::spawn().await;
        let mut cfg = crate::config::config_for_tests();
        cfg.source_listen_port = node.port();
        cfg.source_internal_port = node.port();
        cfg.database_url = format!("sqlite:{}?mode=rwc", dir.join("noite.sqlite").display());
        cfg.s3_endpoint = s3.clone();
        cfg.s3_public_endpoint = s3;
        cfg.work_dir = dir.join("work").to_string_lossy().into_owned();
        cfg.caddyfile_path = dir.join("Caddyfile").to_string_lossy().into_owned();
        cfg.caddy_access_log = dir.join("access.log").to_string_lossy().into_owned();
        tweak(&mut cfg);
        let config = Arc::new(cfg);
        let pool = crate::db::connect(&config.database_url)
            .await
            .expect("connect db");
        // Boot parity: the same schema set `main.rs` applies after
        // `db::connect` (`db::ensure_boot_schema`), so a route that passes
        // here passes in prod.
        crate::db::ensure_boot_schema(&pool)
            .await
            .expect("boot schema");
        let (tip_tx, _tip_rx) = crate::git::tips::channel();
        let (log_notify, _log_rx) = tokio::sync::watch::channel(0u64);
        let state = AppState {
            pool,
            config: config.clone(),
            procs: crate::fleet::supervisor::new_procs(),
            logs: crate::telemetry::logs::new_state(),
            deploying: crate::deploy::new_deploying(),
            log_notify,
            wal: crate::git::git_store::build_wal(&config),
            tip_tx,
            ready: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            isolation: Arc::new(tokio::sync::RwLock::new(
                crate::host::isolation::IsolationStatus::default(),
            )),
            state_sync: crate::host::state::StateSync::new(),
            dns: std::sync::Arc::new(crate::dns::FakeResolver::default()),
            bucket_ok: Arc::new(tokio::sync::RwLock::new((
                true,
                String::new(),
                std::time::Instant::now(),
            ))),
            started_at: chrono::Utc::now(),
            source_maps: Default::default(),
        };
        let router = crate::api::router::router_for_tests(state.clone());
        Self {
            router,
            state,
            node,
            dir,
            s3_objects,
        }
    }

    pub(crate) async fn seed_app(&self, slug: &str) -> crate::models::App {
        self.seed_app_named(slug, slug).await
    }

    pub(crate) async fn seed_app_named(&self, slug: &str, name: &str) -> crate::models::App {
        crate::db::create_app(
            &self.state.pool,
            &self.state.config,
            crate::db::NewApp {
                name,
                slug,
                user_id: "local",
                subdomain: &format!("{slug}.localhost"),
                listen: 30000,
                internal: 30001,
            },
        )
        .await
        .expect("seed app")
    }

    pub(crate) async fn rest(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {TOKEN}"));
        let body = match body {
            Some(value) => {
                builder = builder.header("content-type", "application/json");
                Body::from(value.to_string())
            }
            None => Body::empty(),
        };
        let request = builder.body(body).expect("build request");
        let response = self
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("router call");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        (status, parse_body(&bytes))
    }

    pub(crate) async fn finish(&self) {
        self.state.pool.clone().close().await;
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        // `finish` is the tidy path (it closes the pool first); this is the
        // panic path, so a failing assert never leaves the dir behind.
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn parse_body(bytes: &[u8]) -> Value {
    if bytes.is_empty() {
        return Value::Null;
    }
    serde_json::from_slice(bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(bytes).into_owned()))
}

#[tokio::test]
async fn apps_create() {
    let h = Harness::new().await;
    let (status, rest_app) = h
        .rest(
            "POST",
            "/v1/apps",
            Some(json!({ "name": "App", "slug": "rest-app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(rest_app["slug"], "rest-app");
    h.finish().await;
}

#[tokio::test]
async fn apps_get() {
    let h = Harness::new().await;
    let app = h.seed_app("read-app").await;
    let (status, rest_app) = h.rest("GET", &format!("/v1/apps/{}", app.id), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rest_app["id"], json!(app.id));
    h.finish().await;
}

/// The route table's static segments must win over the `{id}` and
/// `{fingerprint}` parameters: a slug lookup is not an app id, the ingest-key
/// reads are not error fingerprints, and the errors stream is not one either.
/// A precedence regression (matchit treats a static sibling over a parameter)
/// would turn each of these into a 404 of the wrong handler without touching
/// any handler's code, so each is pinned here.
#[tokio::test]
async fn static_segments_win_over_the_parameter_routes() {
    let h = Harness::new().await;
    let app = h.seed_app("routed-app").await;

    // `by-slug` is not an app id: the id route would answer 404 (and this
    // test's own 404 check below would pass for the wrong reason).
    let (status, by_slug) = h.rest("GET", "/v1/apps/by-slug/routed-app", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(by_slug["id"], json!(app.id));
    assert_eq!(by_slug["slug"], "routed-app");

    // `ingest-key` is not a fingerprint: the read route answers the app's
    // ingest identity instead of "no such issue".
    let (status, key) = h
        .rest(
            "GET",
            &format!("/v1/apps/{}/errors/ingest-key?role=view", app.id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(key["key"].is_string(), "{key}");

    // `ingest-key/rotate` is two static segments, not `{fingerprint}/…`.
    let (status, rotated) = h
        .rest(
            "POST",
            &format!("/v1/apps/{}/errors/ingest-key/rotate?role=admin", app.id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_ne!(rotated["key"], key["key"], "rotate mints a new key");

    // `stream` is not a fingerprint: it answers an SSE stream, so only the
    // head is read (the body never completes).
    let request = Request::builder()
        .method("GET")
        .uri(format!("/v1/apps/{}/errors/stream?status=open", app.id))
        .header("authorization", format!("Bearer {TOKEN}"))
        .body(Body::empty())
        .expect("build request");
    let response = h
        .router
        .clone()
        .oneshot(request)
        .await
        .expect("router call");
    assert_eq!(response.status(), StatusCode::OK);
    let content_type = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    assert!(
        content_type.starts_with("text/event-stream"),
        "{content_type}"
    );

    // The batch delete is a POST on its own segment: an empty selection is
    // refused by that handler's service call, never routed to the
    // single-object `DELETE …/object?key=` above it.
    let (status, body) = h
        .rest(
            "POST",
            &format!("/v1/apps/{}/storage/r2/assets/delete", app.id),
            Some(json!({ "keys": [] })),
        )
        .await;
    assert_ne!(status, StatusCode::NOT_FOUND, "{body}");
    assert_ne!(status, StatusCode::METHOD_NOT_ALLOWED, "{body}");
    assert!(
        body.as_str()
            .is_some_and(|text| text.contains("select 1 to 100 objects")),
        "{body}"
    );

    h.finish().await;
}

/// Rotating the ingest key is admin-only, and the refusal is the runner's
/// (the role is resolved by the control UI, re-checked here). The view role
/// may read the key but never rotate it.
#[tokio::test]
async fn rotating_the_ingest_key_needs_admin() {
    let h = Harness::new().await;
    let app = h.seed_app("key-app").await;

    for role in ["view", "push"] {
        let (status, body) = h
            .rest(
                "POST",
                &format!("/v1/apps/{}/errors/ingest-key/rotate?role={role}", app.id),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{role}: {body}");
    }

    let (status, body) = h
        .rest(
            "POST",
            &format!("/v1/apps/{}/errors/ingest-key/rotate", app.id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "no role: {body}");

    h.finish().await;
}

/// The app API carries the supervisor's crash/OOM hold, on the read and in
/// the list: a crash-looping fleet answered `running` with nothing to
/// say why, which is what the "crashed, retrying" badge reads. A fleet that is
/// not held omits the field entirely (the row never carries it).
#[tokio::test]
async fn apps_report_a_held_fleet() {
    let h = Harness::new().await;
    let held = h.seed_app("held-app").await;
    let fine = h.seed_app("fine-app").await;
    // A fleet that exited on its own, through the supervisor's own exit path,
    // plus one that never ran.
    {
        let child = tokio::process::Command::new("true")
            .kill_on_drop(true)
            .spawn()
            .expect("a child that exits at once");
        let mut map = h.state.procs.lock().await;
        map.insert(
            held.slug.clone(),
            crate::fleet::supervisor::FleetEntry::test_entry(child),
        );
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if crate::fleet::supervisor::note_exit(&h.state.procs, &held.slug, 256)
            .await
            .is_some()
        {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(
        crate::fleet::supervisor::hold_until(&h.state.procs, &held.slug)
            .await
            .is_some(),
        "the fleet took its crash hold"
    );

    let (status, rest_app) = h.rest("GET", &format!("/v1/apps/{}", held.id), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rest_app["fleetHold"]["hold"], "crash");
    assert!(
        chrono::DateTime::parse_from_rfc3339(
            rest_app["fleetHold"]["retryAt"]
                .as_str()
                .expect("retryAt is a string")
        )
        .is_ok(),
        "retryAt is RFC 3339: {}",
        rest_app["fleetHold"]["retryAt"]
    );

    let (status, list) = h.rest("GET", "/v1/apps", None).await;
    assert_eq!(status, StatusCode::OK);
    let listed = list
        .as_array()
        .expect("a list of apps")
        .iter()
        .find(|app| app["id"] == json!(held.id))
        .expect("the held app is listed");
    assert_eq!(listed["fleetHold"]["hold"], "crash");
    let other = list
        .as_array()
        .expect("a list of apps")
        .iter()
        .find(|app| app["id"] == json!(fine.id))
        .expect("the running app is listed");
    assert!(
        other.get("fleetHold").is_none(),
        "a fleet that is not held sends no hold: {other}"
    );
    h.finish().await;
}

#[tokio::test]
async fn apps_patch() {
    let h = Harness::new().await;
    let a = h.seed_app_named("patch-a", "Patch App").await;

    let (status, rest_app) = h
        .rest(
            "PATCH",
            &format!("/v1/apps/{}", a.id),
            Some(json!({ "desiredState": "stopped" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rest_app["desiredState"], "stopped");
    h.finish().await;
}

#[tokio::test]
async fn apps_rename() {
    let h = Harness::new().await;
    let a = h.seed_app("rename-a").await;

    let (status, rest_app) = h
        .rest(
            "POST",
            &format!("/v1/apps/{}/rename", a.id),
            Some(json!({ "name": "Renamed", "slug": "rest-renamed" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rest_app["slug"], "rest-renamed");
    h.finish().await;
}

#[tokio::test]
async fn apps_delete() {
    let h = Harness::new().await;
    let a = h.seed_app("delete-a").await;

    let (status, body) = h.rest("DELETE", &format!("/v1/apps/{}", a.id), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(body, Value::Null);

    assert!(crate::db::get_app(&h.state.pool, &a.id)
        .await
        .expect("lookup a")
        .is_none());
    h.finish().await;
}

#[tokio::test]
async fn domains() {
    let h = Harness::new().await;
    let app = h.seed_app("dom-app").await;

    let (status, listed) = h
        .rest(
            "POST",
            &format!("/v1/apps/{}/domains?role=admin", app.id),
            Some(json!({ "hostname": "one.example.com" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed.as_array().map(Vec::len), Some(1));

    let (status, added) = h
        .rest(
            "POST",
            &format!("/v1/apps/{}/domains?role=admin", app.id),
            Some(json!({ "hostname": "two.example.com" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(added.as_array().map(Vec::len), Some(2));
    // `domains.verify` is a round-trip on an already-verified claim here
    // (single tenancy verifies on add): it answers the list.
    let (status, rest_verified) = h
        .rest(
            "POST",
            &format!("/v1/apps/{}/domains/verify?role=admin", app.id),
            Some(json!({ "hostname": "one.example.com" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rest_verified, added);
    let (status, rest_list) = h
        .rest(
            "GET",
            &format!("/v1/apps/{}/domains?role=view", app.id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rest_list, added);

    let (status, after_remove) = h
        .rest(
            "DELETE",
            &format!("/v1/apps/{}/domains/one.example.com?role=admin", app.id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(after_remove.as_array().map(Vec::len), Some(1));

    let (status, empty) = h
        .rest(
            "DELETE",
            &format!("/v1/apps/{}/domains/two.example.com?role=admin", app.id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(empty.as_array().map(Vec::len), Some(0));
    let (status, rest_list) = h
        .rest(
            "GET",
            &format!("/v1/apps/{}/domains?role=admin", app.id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rest_list, empty);
    // Verifying a detached hostname 404s.
    let (status, _) = h
        .rest(
            "POST",
            &format!("/v1/apps/{}/domains/verify?role=admin", app.id),
            Some(json!({ "hostname": "gone.example.com" })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    h.finish().await;
}

#[tokio::test]
async fn domains_roles_hold() {
    let h = Harness::new().await;
    let app = h.seed_app("role-app").await;
    // No role is a refusal, never a default.
    let (status, _) = h
        .rest(
            "POST",
            &format!("/v1/apps/{}/domains", app.id),
            Some(json!({ "hostname": "gated.example.com" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = h
        .rest("GET", &format!("/v1/apps/{}/domains", app.id), None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // A viewer reads but mutates nothing.
    let (status, _) = h
        .rest(
            "GET",
            &format!("/v1/apps/{}/domains?role=view", app.id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = h
        .rest(
            "POST",
            &format!("/v1/apps/{}/domains?role=view", app.id),
            Some(json!({ "hostname": "gated.example.com" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // An admin passes everywhere: this claim also proves the 200 path still
    // works with a role attached.
    let (status, listed) = h
        .rest(
            "POST",
            &format!("/v1/apps/{}/domains?role=admin", app.id),
            Some(json!({ "hostname": "gated.example.com" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed.as_array().map(Vec::len), Some(1));
    h.finish().await;
}

#[tokio::test]
async fn pending_domains_mint_no_certificates() {
    let h = Harness::new().await;
    let app = h.seed_app("tls-app").await;
    crate::db::write_app_status(
        &h.state.pool,
        &app.id,
        crate::models::AppStatus::Running,
        None,
        Some("abc"),
        crate::models::WriteGuard::Table,
    )
    .await
    .expect("deployed");
    // A pending claim (what `domains.add` writes in `multi` tenancy) mints
    // no certificate, even on a deployed and running app.
    crate::db::add_domain(
        &h.state.pool,
        &app.id,
        "shop.example.com",
        crate::models::DomainStatus::Pending,
        "tok",
        None,
    )
    .await
    .expect("pending claim");
    let (status, _) = h
        .rest("GET", "/v1/edge/tls-ask?domain=shop.example.com", None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "pending mints nothing");
    // Once verified, the same hostname mints.
    assert_eq!(
        crate::db::verify_domain(&h.state.pool, &app.id, "shop.example.com")
            .await
            .expect("flip"),
        crate::db::VerifyOutcome::Verified
    );
    let (status, _) = h
        .rest("GET", "/v1/edge/tls-ask?domain=shop.example.com", None)
        .await;
    assert_eq!(status, StatusCode::OK, "verified mints");
    h.finish().await;
}

#[tokio::test]
async fn env() {
    let h = Harness::new().await;
    let app = h.seed_app("env-app").await;

    let (status, set) = h
        .rest(
            "POST",
            &format!("/v1/apps/{}/env", app.id),
            Some(json!({ "name": "API_KEY", "value": "1" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(set, json!({ "ok": true, "name": "API_KEY" }));

    let (status, rest_list) = h
        .rest("GET", &format!("/v1/apps/{}/env", app.id), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rest_list[0]["name"], "API_KEY");
    assert_eq!(rest_list[0]["value"], "1");

    let (status, _) = h
        .rest(
            "POST",
            &format!("/v1/apps/{}/env", app.id),
            Some(json!({ "name": "TOKEN", "value": "2" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, rest_list) = h
        .rest("GET", &format!("/v1/apps/{}/env", app.id), None)
        .await;
    assert_eq!(rest_list.as_array().map(Vec::len), Some(2));

    let (status, _) = h
        .rest("DELETE", &format!("/v1/apps/{}/env/TOKEN", app.id), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, rest_list) = h
        .rest("GET", &format!("/v1/apps/{}/env", app.id), None)
        .await;
    assert_eq!(rest_list.as_array().map(Vec::len), Some(1));
    assert_eq!(rest_list[0]["name"], "API_KEY");

    let (status, _) = h
        .rest("DELETE", &format!("/v1/apps/{}/env/API_KEY", app.id), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, rest_list) = h
        .rest("GET", &format!("/v1/apps/{}/env", app.id), None)
        .await;
    assert_eq!(rest_list, json!([]));
    h.finish().await;
}

#[tokio::test]
async fn git_remote_drops_the_duplicate_field() {
    let h = Harness::new().await;
    let app = h.seed_app("git-app").await;

    let (status, rest_info) = h
        .rest("POST", &format!("/v1/apps/{}/git-remote", app.id), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rest_info["url"], "https://git.localhost/git-app");
    assert!(
        rest_info.get("remote").is_none(),
        "`remote` duplicates `url` and must be gone: {rest_info}"
    );
    h.finish().await;
}

#[tokio::test]
async fn not_found_statuses() {
    let h = Harness::new().await;

    let (status, _) = h.rest("GET", "/v1/apps/missing", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = h
        .rest(
            "POST",
            "/v1/apps/missing/env",
            Some(json!({ "name": "A", "value": "1" })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = h.rest("DELETE", "/v1/apps/missing", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    h.finish().await;
}

#[tokio::test]
async fn conflict_statuses() {
    let h = Harness::new().await;
    let _taken = h.seed_app("taken-slug").await;

    let (status, _) = h
        .rest(
            "POST",
            "/v1/apps",
            Some(json!({ "name": "Other", "slug": "taken-slug" })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);

    let a = h.seed_app("conflict-a").await;
    let b = h.seed_app("conflict-b").await;
    let (status, _) = h
        .rest(
            "POST",
            &format!("/v1/apps/{}/rename", a.id),
            Some(json!({ "slug": "conflict-b" })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // A verified hostname belongs to exactly one app (single tenancy verifies
    // on claim, so the second claim conflicts).
    let _ = h
        .rest(
            "POST",
            &format!("/v1/apps/{}/domains?role=admin", a.id),
            Some(json!({ "hostname": "shared.example.com" })),
        )
        .await;
    let (status, _) = h
        .rest(
            "POST",
            &format!("/v1/apps/{}/domains?role=admin", b.id),
            Some(json!({ "hostname": "shared.example.com" })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    h.finish().await;
}

#[tokio::test]
async fn validation_statuses() {
    let h = Harness::new().await;
    let app = h.seed_app("valid-app").await;

    // Invalid create slug.
    let (status, _) = h
        .rest(
            "POST",
            "/v1/apps",
            Some(json!({ "name": "x", "slug": "Bad Slug" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Invalid desired state.
    let (status, _) = h
        .rest(
            "PATCH",
            &format!("/v1/apps/{}", app.id),
            Some(json!({ "desiredState": "bogus" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Rename needs at least one field.
    let (status, _) = h
        .rest(
            "POST",
            &format!("/v1/apps/{}/rename", app.id),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Env name grammar.
    let (status, _) = h
        .rest(
            "POST",
            &format!("/v1/apps/{}/env", app.id),
            Some(json!({ "name": "1bad", "value": "x" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Hostname grammar, then a platform hostname (validated after the role
    // gate, so these carry an admin role to reach the shape checks).
    for hostname in ["bad host", "app.localhost"] {
        let (status, _) = h
            .rest(
                "POST",
                &format!("/v1/apps/{}/domains?role=admin", app.id),
                Some(json!({ "hostname": hostname })),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{hostname}");
    }
    h.finish().await;
}

/// No control host is served in Farol, so a tenant may take any retired
/// control label as a slug (create or rename). In-base custom claims stay
/// refused (tenant sites serve there); API/Git slugs stay reserved.
#[tokio::test]
async fn retired_control_label_is_a_free_tenant_slug() {
    let h = Harness::new().await;

    let (status, created) = h
        .rest(
            "POST",
            "/v1/apps",
            Some(json!({ "name": "Console", "slug": "console" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(created["slug"], "console");

    let app = h.seed_app("keep").await;
    let (status, _) = h
        .rest(
            "POST",
            &format!("/v1/apps/{}/rename", app.id),
            Some(json!({ "slug": "console2" })),
        )
        .await;
    assert!(status.is_success(), "rename to a free label: {status}");

    // Claims under the base domain stay platform-reserved: tenant sites
    // serve there, so any in-base claim would collide — independent of
    // the retired control hostname.
    let (status, _) = h
        .rest(
            "POST",
            &format!("/v1/apps/{}/domains?role=admin", app.id),
            Some(json!({ "hostname": "console.localhost" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // API/Git hosts stay platform-reserved.
    let (status, _) = h
        .rest(
            "POST",
            "/v1/apps",
            Some(json!({ "name": "Api", "slug": "api" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    h.finish().await;
}

#[tokio::test]
async fn patch_rejects_unknown_keys() {
    let h = Harness::new().await;
    let app = h.seed_app("strict-patch").await;

    // A misspelled key must never silently no-op (it did on REST before).
    let (rest_status, _) = h
        .rest(
            "PATCH",
            &format!("/v1/apps/{}", app.id),
            Some(json!({ "desiredState": "stopped", "desired_state": "stopped" })),
        )
        .await;
    assert!(
        rest_status.is_client_error(),
        "REST must reject unknown patch keys, got {rest_status}"
    );

    // The stored state is untouched by the rejected request.
    let stored = crate::db::get_app(&h.state.pool, &app.id)
        .await
        .expect("lookup")
        .expect("app");
    assert_eq!(stored.desired_state, crate::models::DesiredState::Running);
    h.finish().await;
}

#[tokio::test]
async fn deploys_list() {
    let h = Harness::new().await;
    let app = h.seed_app("deploys-app").await;
    let (status, rest_list) = h
        .rest("GET", &format!("/v1/apps/{}/deploys", app.id), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rest_list, json!([]));
    h.finish().await;
}

#[tokio::test]
async fn source_without_a_mirror_is_not_found() {
    let h = Harness::new().await;
    let app = h.seed_app("source-app").await;

    let (status, _) = h
        .rest("GET", &format!("/v1/apps/{}/tree", app.id), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = h.rest("GET", "/v1/apps/missing/tree", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    h.finish().await;
}

/// Instance telemetry: the kill switch locks the effective state while the
/// stored preference still moves (the test harness runs on `localhost`, a
/// local domain), and the preview is the contract payload.
#[tokio::test]
async fn telemetry_status() {
    let h = Harness::new().await;

    let (status, rest) = h.rest("GET", "/v1/admin/telemetry", None).await;
    assert_eq!(status, StatusCode::OK);

    // localhost is a local domain: locked off, preference still on.
    assert_eq!(rest["enabled"], json!(false));
    assert_eq!(rest["setting"], json!(true));
    assert_eq!(rest["locked"], json!(true));
    assert_eq!(rest["lockReason"], json!("local domain"));
    assert!(rest["lastSentAt"].is_null());

    let install_id = rest["installId"].as_str().unwrap_or_default();
    assert!(!install_id.is_empty(), "install id is bootstrapped");
    assert_eq!(rest["preview"]["event"], json!("instance_heartbeat"));
    assert_eq!(rest["preview"]["distinct_id"], json!(install_id));
    assert_eq!(rest["preview"]["properties"]["$geoip_disable"], json!(true));
    assert_eq!(
        rest["preview"]["properties"]["$process_person_profile"],
        json!(false)
    );
    assert!(!rest["preview"]["api_key"]
        .as_str()
        .unwrap_or_default()
        .is_empty());
    let users = rest["preview"]["properties"]["users"]
        .as_str()
        .unwrap_or_default();
    assert!(
        matches!(users, "1" | "2-5" | "6-20" | "21+" | "unknown"),
        "{users}"
    );

    // The preference moves through the API while the lock holds.
    let (status, put) = h
        .rest(
            "PUT",
            "/v1/admin/telemetry",
            Some(json!({ "enabled": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(put["setting"], json!(true));
    assert_eq!(put["enabled"], json!(false), "still locked");

    let (status, put) = h
        .rest(
            "PUT",
            "/v1/admin/telemetry",
            Some(json!({ "enabled": false })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(put["setting"], json!(false));
    let (status, rest) = h.rest("GET", "/v1/admin/telemetry", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rest["setting"], json!(false));
    assert_eq!(
        crate::db::get_setting(&h.state.pool, crate::db::TELEMETRY_ENABLED)
            .await
            .expect("read setting"),
        Some("0".to_string())
    );
    h.finish().await;
}

/// Update check: off by default, and the stored preference moves through the
/// API. Only the disabled direction is exercised here — enabling runs a live
/// fetch against the release list (covered with a stub feed in
/// `crate::telemetry::update_check` tests).
#[tokio::test]
async fn update_status() {
    let h = Harness::new().await;

    let (status, rest) = h.rest("GET", "/v1/admin/update", None).await;
    assert_eq!(status, StatusCode::OK);

    // On by default; the test harness is not locked (only
    // `NOITE_UPDATE_CHECK=off` locks the check).
    assert_eq!(rest["enabled"], json!(true));
    assert_eq!(rest["setting"], json!(true));
    assert_eq!(rest["locked"], json!(false));
    assert_eq!(rest["checking"], json!(false), "reads never report a check");
    assert_eq!(rest["current"], json!("dev"));
    assert!(rest["latest"].is_null());
    assert!(rest["checkedAt"].is_null());
    assert!(rest["notesUrl"].is_null());

    // The preference moves through the API while staying off.
    let (status, put) = h
        .rest("PUT", "/v1/admin/update", Some(json!({ "enabled": false })))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(put["setting"], json!(false));

    let (status, rest) = h.rest("GET", "/v1/admin/update", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rest["setting"], json!(false));
    assert_eq!(
        crate::db::get_setting(&h.state.pool, crate::db::UPDATE_CHECK_ENABLED)
            .await
            .expect("read setting"),
        Some("0".to_string())
    );
    h.finish().await;
}

/// Every surface that accepts a caller-supplied ref refuses the runner's
/// hidden namespace (`refs/previews/…`, another user's workspace snapshot)
/// with a 4xx instead of resolving it, while branches and shas keep working.
#[tokio::test]
async fn caller_refs_refuse_hidden_preview_refs() {
    let h = Harness::new().await;
    let app = h.seed_app("ref-guard").await;

    // A push mirror with one commit on `main`, plus a hidden preview ref on
    // the same commit (what another user's workspace preview writes).
    let bare = crate::git::git_http::http_bare(&h.state.config, &app.slug);
    let work = h.dir.join("ref-guard-work");
    std::fs::create_dir_all(work.join("src")).expect("worktree");
    std::fs::write(work.join("src/index.ts"), "export const a = 1;\n").expect("source");
    git(&work, &["init", "-q", "--initial-branch=main", "."]).await;
    git(&work, &["add", "-A"]).await;
    git(&work, &["commit", "-qm", "init"]).await;
    let sha = git(&work, &["rev-parse", "HEAD"]).await.trim().to_string();
    std::fs::create_dir_all(bare.parent().expect("mirror parent")).expect("mirror parent");
    git(
        &h.dir,
        &[
            "init",
            "-q",
            "--bare",
            "--initial-branch=main",
            bare.to_str().expect("mirror path"),
        ],
    )
    .await;
    git(
        &bare,
        &[
            "fetch",
            "-q",
            work.to_str().expect("work path"),
            "HEAD:refs/heads/main",
            "HEAD:refs/heads/feature",
        ],
    )
    .await;
    // The mirror syncs from the node, so seed through it: the CAS path for
    // the visible branches…
    crate::git::forge::publish_refname(&h.state, &app, "refs/heads/main", None, Some(&sha))
        .await
        .expect("publish main");
    crate::git::forge::publish_refname(&h.state, &app, "refs/heads/feature", None, Some(&sha))
        .await
        .expect("publish feature");
    // A commit only the hidden workspace-preview ref carries: the sha a
    // deploy or environment row would disclose to a view-only caller.
    git(&work, &["commit", "-q", "--allow-empty", "-m", "wip"]).await;
    let preview_only = git(&work, &["rev-parse", "HEAD"]).await.trim().to_string();
    // …and a direct push for the retired preview namespace, which no serving
    // path publishes anymore (what an old runner left behind).
    let repo = crate::source::identity::repo_name(&app.id);
    git(
        &work,
        &[
            "push",
            "-q",
            h.node
                .repo_dir("noite", &repo)
                .to_str()
                .expect("node repo path"),
            "HEAD:refs/previews/user_1/feature",
        ],
    )
    .await;
    // No FETCH_HEAD planting: the mirror syncs from the node on every read,
    // so a sync rewrites FETCH_HEAD — the hidden-ref guard below is purely
    // ref-name based, and these reads prove it.

    let preview = "refs/previews/user_1/feature";
    // git's DWIM expands the bare spelling to the same hidden ref.
    let bare_preview = "previews/user_1/feature";
    let short = &sha[..7];

    // Reads: repo_tree / repo_blob / git_log / git_commit / git_compare.
    for (name, path, fragment) in [
        (
            "tree",
            format!("/v1/apps/{}/tree?ref={preview}", app.id),
            "invalid ref",
        ),
        (
            "blob",
            format!("/v1/apps/{}/blob/src/index.ts?ref={preview}", app.id),
            "invalid ref",
        ),
        (
            "log",
            format!("/v1/apps/{}/git/log?ref={preview}", app.id),
            "invalid ref",
        ),
        (
            "tree-bare",
            format!("/v1/apps/{}/tree?ref={bare_preview}", app.id),
            "invalid ref",
        ),
        (
            "tree-sha",
            format!("/v1/apps/{}/tree?ref={preview_only}", app.id),
            "not found",
        ),
        (
            "fetch-head",
            format!("/v1/apps/{}/tree?ref=FETCH_HEAD", app.id),
            "not found",
        ),
        (
            "compare",
            format!("/v1/apps/{}/git/compare?base=main&head={preview}", app.id),
            "invalid ref",
        ),
    ] {
        let (status, body) = h.rest("GET", &path, None).await;
        assert!(
            status.is_client_error(),
            "{name} resolved a hidden ref: {status} {body}"
        );
        assert!(body.to_string().contains(fragment), "{name} -> {body}");
    }
    let (status, body) = h
        .rest(
            "GET",
            &format!("/v1/apps/{}/git/commits/{preview}", app.id),
            None,
        )
        .await;
    assert!(status.is_client_error(), "git_commit: {status} {body}");
    // The same reads still resolve a branch and a sha.
    for query in ["?ref=main", &format!("?ref={short}")] {
        let (status, _) = h
            .rest("GET", &format!("/v1/apps/{}/tree{query}", app.id), None)
            .await;
        assert_eq!(status, StatusCode::OK, "tree{query}");
        let (status, _) = h
            .rest(
                "GET",
                &format!("/v1/apps/{}/blob/src/index.ts{query}", app.id),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "blob{query}");
        let (status, _) = h
            .rest("GET", &format!("/v1/apps/{}/git/log{query}", app.id), None)
            .await;
        assert_eq!(status, StatusCode::OK, "log{query}");
    }

    // Environment create: a `refs/…` name is refused as a branch name before
    // the existence check runs (which must not leak a preview ref).
    let (status, body) = h
        .rest(
            "POST",
            &format!("/v1/apps/{}/environments", app.id),
            Some(json!({ "branch": preview, "role": "push" })),
        )
        .await;
    assert!(
        status.is_client_error(),
        "environment create: {status} {body}"
    );
    assert!(body.to_string().contains("invalid branch name"), "{body}");
    let (status, body) = h
        .rest(
            "POST",
            &format!("/v1/apps/{}/environments", app.id),
            Some(json!({ "branch": "feature", "role": "push" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "a real branch: {body}");

    // Branch create: `from` may be a branch or sha, never the hidden ref.
    let (status, body) = h
        .rest(
            "POST",
            &format!("/v1/apps/{}/git/branches", app.id),
            Some(json!({ "name": "leak", "from": preview })),
        )
        .await;
    assert!(status.is_client_error(), "branch create: {status} {body}");
    assert!(body.to_string().contains("invalid ref"), "{body}");
    let refs = crate::git::git_http::list_refs(&bare).await.expect("refs");
    assert!(!refs.contains_key("refs/heads/leak"), "nothing published");
    // A branch and a sha still start a branch (no publish happens on refusal;
    // the accepted forms are covered by the forge tests, whose S3 stub can
    // store the manifest the publish writes).

    let actor = json!({ "userId": "user_1", "name": "Ada" });

    // Web commit: `fromSha` and `expectedTip` are caller refs too.
    let files = json!([{ "path": "src/new.ts", "content": "export {};\n" }]);
    let (status, body) = h
        .rest(
            "POST",
            &format!("/v1/apps/{}/source/commit", app.id),
            Some(json!({
                "actor": actor,
                "branch": "leak-commit",
                "files": files,
                "fromSha": preview,
                "message": "leak",
            })),
        )
        .await;
    assert!(status.is_client_error(), "web commit: {status} {body}");
    assert!(body.to_string().contains("invalid ref"), "{body}");
    let (status, body) = h
        .rest(
            "POST",
            &format!("/v1/apps/{}/source/commit", app.id),
            Some(json!({
                "actor": actor,
                "branch": "tip-commit",
                "files": files,
                "expectedTip": preview,
                "message": "leak",
            })),
        )
        .await;
    assert!(status.is_client_error(), "web commit tip: {status} {body}");
    assert!(body.to_string().contains("invalid ref"), "{body}");
    let refs = crate::git::git_http::list_refs(&bare).await.expect("refs");
    assert!(!refs.contains_key("refs/heads/leak-commit"));
    assert!(!refs.contains_key("refs/heads/tip-commit"));
    // The accepted branch/sha forms are covered by the forge web-commit test,
    // whose S3 stub can store the manifest a publish writes.

    h.finish().await;
}

/// A git command in `dir`, panicking with git's output on failure.
async fn git(dir: &std::path::Path, args: &[&str]) -> String {
    crate::host::exec::run_cmd(
        "git",
        args,
        Some(dir),
        &[
            ("GIT_AUTHOR_NAME", "Test"),
            ("GIT_AUTHOR_EMAIL", "test@example.com"),
            ("GIT_COMMITTER_NAME", "Test"),
            ("GIT_COMMITTER_EMAIL", "test@example.com"),
        ],
        std::time::Duration::from_secs(30),
    )
    .await
    .unwrap_or_else(|e| panic!("git {args:?}: {e:#}"))
}

/// Deploying another branch to production resolves *that* branch's tip and
/// fetches its own sha: never the production branch's sha. The
/// row records the operator's choice (`branch` intent plus the branch ref in
/// `actor`), which is what the history paints.
#[tokio::test]
async fn branch_deploy_resolves_that_branchs_tip() {
    let h = Harness::new().await;
    let app = h.seed_app("branch-deploy").await;

    let bare = crate::git::git_http::http_bare(&h.state.config, &app.slug);
    let work = h.dir.join("branch-deploy-work");
    std::fs::create_dir_all(&work).expect("worktree");
    std::fs::write(work.join("index.ts"), "export const a = 1;\n").expect("source");
    git(&work, &["init", "-q", "--initial-branch=main", "."]).await;
    git(&work, &["add", "-A"]).await;
    git(&work, &["commit", "-qm", "main"]).await;
    let main_sha = git(&work, &["rev-parse", "HEAD"]).await.trim().to_string();
    git(&work, &["checkout", "-qb", "feature"]).await;
    git(&work, &["commit", "-qm", "feature", "--allow-empty"]).await;
    let feature_sha = git(&work, &["rev-parse", "HEAD"]).await.trim().to_string();
    std::fs::create_dir_all(bare.parent().expect("mirror parent")).expect("mirror parent");
    git(
        &h.dir,
        &[
            "init",
            "-q",
            "--bare",
            "--initial-branch=main",
            bare.to_str().expect("mirror path"),
        ],
    )
    .await;
    git(
        &bare,
        &[
            "fetch",
            "-q",
            work.to_str().expect("work path"),
            "main:refs/heads/main",
            "feature:refs/heads/feature",
        ],
    )
    .await;
    assert_ne!(main_sha, feature_sha);
    // Through the node (the mirror syncs from it, so a direct mirror write
    // would not survive the read): the CAS path server-side writes use.
    crate::git::forge::publish_refname(&h.state, &app, "refs/heads/main", None, Some(&main_sha))
        .await
        .expect("publish main");
    crate::git::forge::publish_refname(
        &h.state,
        &app,
        "refs/heads/feature",
        None,
        Some(&feature_sha),
    )
    .await
    .expect("publish feature");

    let prepared =
        crate::service::deploys::prepare_branch_deploy(&h.state, &app.id, "feature", Some("admin"))
            .await
            .expect("prepare branch deploy");
    assert_eq!(prepared.sha, feature_sha, "the branch tip, not main's");
    assert_eq!(
        prepared.key, feature_sha,
        "a branch deploy fetches its own tip sha, not main's bundle"
    );

    let row = crate::db::get_deploy(&h.state.pool, &app.id, &prepared.deploy_id)
        .await
        .expect("read row")
        .expect("queued row");
    assert_eq!(row.intent, crate::models::DeployIntent::Branch);
    assert_eq!(row.actor.as_deref(), Some("refs/heads/feature"));
    assert_eq!(row.sha.as_deref(), Some(feature_sha.as_str()));

    // A name that looks like a sha is still a branch name.
    git(
        &bare,
        &[
            "fetch",
            "-q",
            work.to_str().expect("work path"),
            "HEAD:refs/heads/20240101",
        ],
    )
    .await;
    crate::git::forge::publish_refname(
        &h.state,
        &app,
        "refs/heads/20240101",
        None,
        Some(&feature_sha),
    )
    .await
    .expect("publish dated branch");
    let dated = crate::service::deploys::prepare_branch_deploy(
        &h.state,
        &app.id,
        "20240101",
        Some("admin"),
    )
    .await
    .expect("a hex-looking branch name deploys");
    assert_eq!(dated.sha, feature_sha);

    // The branch deploy lands: a rollback to its sha must fetch the branch's
    // own sha (no ref history lookup).
    crate::db::upsert_deploy(
        &h.state.pool,
        Some(&prepared.deploy_id),
        &app.id,
        None,
        crate::models::DeployStatus::Building,
        Some(&feature_sha),
        "",
    )
    .await
    .expect("building");
    crate::db::upsert_deploy(
        &h.state.pool,
        Some(&prepared.deploy_id),
        &app.id,
        None,
        crate::models::DeployStatus::Success,
        Some(&feature_sha),
        "",
    )
    .await
    .expect("success");
    let rollback = crate::service::deploys::prepare_rollback(&h.state, &app.id, &feature_sha, None)
        .await
        .expect("rollback to a branch deploy");
    assert_eq!(
        rollback.key, feature_sha,
        "a rollback of a branch deploy fetches the branch sha, not main's"
    );

    // The rollback lands: the newest success at the sha is now a `rollback`
    // row, and the next rollback must still read the branch bundle.
    crate::db::upsert_deploy(
        &h.state.pool,
        Some(&rollback.deploy_id),
        &app.id,
        None,
        crate::models::DeployStatus::Building,
        Some(&feature_sha),
        "",
    )
    .await
    .expect("rollback building");
    crate::db::upsert_deploy(
        &h.state.pool,
        Some(&rollback.deploy_id),
        &app.id,
        None,
        crate::models::DeployStatus::Success,
        Some(&feature_sha),
        "",
    )
    .await
    .expect("rollback success");
    let again = crate::service::deploys::prepare_rollback(&h.state, &app.id, &feature_sha, None)
        .await
        .expect("rollback of a rollback");
    assert_eq!(
        again.key, feature_sha,
        "a later rollback still fetches the same sha"
    );

    // A ref the caller cannot see is refused before anything is queued.
    let hidden = crate::service::deploys::prepare_branch_deploy(
        &h.state,
        &app.id,
        "refs/previews/user/wip",
        Some("push"),
    )
    .await;
    assert!(hidden.is_err(), "a reserved ref must not deploy");

    // A read-only collaborator cannot deploy a branch (same gate as Redeploy).
    let forbidden =
        crate::service::deploys::prepare_branch_deploy(&h.state, &app.id, "feature", Some("view"))
            .await;
    assert!(forbidden.is_err(), "deploying a branch needs push");

    // Native branch rules are deleted: a push member cannot deploy a branch
    // around GitHub review (default-deny); an admin keeps the override.
    let protected =
        crate::service::deploys::prepare_branch_deploy(&h.state, &app.id, "feature", Some("push"))
            .await;
    assert!(
        protected.is_err(),
        "a push member must open a pull request instead of deploying a branch"
    );
    let admin =
        crate::service::deploys::prepare_branch_deploy(&h.state, &app.id, "feature", Some("admin"))
            .await;
    assert!(admin.is_ok(), "an admin may deploy a branch");

    h.finish().await;
}

/// Seed one branch environment of `app` directly (no mirror needed).
async fn seed_env(
    h: &Harness,
    app: &crate::models::App,
    label: &str,
    git_ref: &str,
) -> crate::models::Environment {
    crate::db::create_environment(
        &h.state.pool,
        &h.state.config,
        crate::db::NewEnvironment {
            app_id: &app.id,
            slug: &app.slug,
            label,
            kind: crate::models::EnvironmentKind::Branch,
            git_ref,
            created_by: "user_1",
            listen: 31000,
            internal: 31001,
        },
    )
    .await
    .expect("seed environment")
}

/// An environment deploy someone is watching (its "queued" row already
/// exists) waits out the app's in-flight production deploy instead of failing
/// as skipped: creating an environment while production builds used to leave
/// it `failed` with nothing deployed.
#[tokio::test]
async fn a_watched_environment_deploy_waits_for_the_apps_other_deploy() {
    let h = Harness::new().await;
    let app = h.seed_app("env-wait").await;
    let env = seed_env(&h, &app, "feature", "refs/heads/feature").await;
    let deploy_id = crate::db::upsert_deploy(
        &h.state.pool,
        None,
        &app.id,
        Some(&env.id),
        crate::models::DeployStatus::Building,
        Some("0123456789abcdef0123456789abcdef01234567"),
        "▸ queued\n",
    )
    .await
    .expect("queued row")
    .id;
    // Production holds the app's lock.
    let prod_lock = crate::deploy::claim_owned(&h.state.deploying, &app.id)
        .await
        .expect("production takes the claim");
    let state = h.state.clone();
    let (task_app, task_id) = (app.clone(), deploy_id.clone());
    let mut task = tokio::spawn(async move {
        crate::deploy::deploy_app(
            &state.pool,
            &state.config,
            &state.procs,
            &state.logs,
            &state.deploying,
            task_app,
            crate::deploy::DeployTarget::Environment(Box::new(env)),
            "git/env-wait/refs/heads/feature/missing.bundle",
            Some("0123456789abcdef0123456789abcdef01234567"),
            crate::deploy::DeployTrigger::Explicit,
            Some(&task_id),
        )
        .await;
    });
    // The environment deploy must still be waiting on the app's lock: a
    // timeout race proves it stayed pending (a deploy that skips instead of
    // waiting, or one that ignores the lock, finishes early and fails here).
    // The final assertions below catch the skip itself deterministically.
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(600), &mut task)
            .await
            .is_err(),
        "the deploy waits for the lock"
    );
    let waiting = crate::db::get_deploy_log(&h.state.pool, &app.id, &deploy_id)
        .await
        .expect("log")
        .expect("row");
    assert!(!waiting.contains("skipped"), "{waiting}");
    // Production ends: the environment's deploy runs (and fails at fetch —
    // there is no bundle here — which is a real attempt, not a skip).
    drop(prod_lock);
    tokio::time::timeout(std::time::Duration::from_secs(30), task)
        .await
        .expect("deploy ran after the lock freed")
        .expect("task");
    let log = crate::db::get_deploy_log(&h.state.pool, &app.id, &deploy_id)
        .await
        .expect("log")
        .expect("row");
    assert!(!log.contains("skipped"), "{log}");
}

/// A rollback issued while the app's previous deploy is still finishing
/// queues behind it instead of vanishing: the lane's rollback spec watched
/// `ok: true` turn into no row at all and waited 8 minutes for a deploy
/// that never started (the previous deploy's tail still held the lock).
#[tokio::test]
async fn rollback_queues_behind_the_apps_in_flight_deploy() {
    let h = Harness::new().await;
    let app = h.seed_app("rollback-wait").await;
    let sha = "0123456789abcdef0123456789abcdef01234567";
    // Rollback needs a successful deploy at this sha.
    crate::db::upsert_deploy(
        &h.state.pool,
        None,
        &app.id,
        None,
        crate::models::DeployStatus::Success,
        Some(sha),
        "deploy complete\n",
    )
    .await
    .expect("seed success row");
    // The previous deploy still holds the app's lock: its success row is
    // written, but the tail (health gate, prune) still owns the claim.
    let previous = crate::deploy::claim_owned(&h.state.deploying, &app.id)
        .await
        .expect("previous deploy takes the claim");
    let prepared = crate::service::deploys::prepare_rollback(&h.state, &app.id, sha, None)
        .await
        .expect("rollback queues");
    assert_eq!(prepared.sha, sha);
    let deploy_id = prepared.deploy_id.clone();
    assert!(!deploy_id.is_empty(), "rollback hands back its row");
    // The row exists before the run is even spawned: without the pre-created
    // row this lookup fails and the caller waits on a deploy that never
    // started.
    let queued = crate::db::get_deploy_log(&h.state.pool, &app.id, &deploy_id)
        .await
        .expect("log")
        .expect("row");
    assert!(queued.contains("queued"), "{queued}");
    // The run cannot proceed while the previous deploy holds the lock (the
    // queued wait touches no row), so spawning it changes nothing yet.
    let task = tokio::spawn(async move { prepared.run().await });
    let waiting = crate::db::get_deploy_log(&h.state.pool, &app.id, &deploy_id)
        .await
        .expect("log")
        .expect("row");
    assert!(waiting.contains("queued"), "{waiting}");
    // The previous deploy ends: the rollback runs to a real attempt — fetch
    // fails here (no bundle in the stubbed S3) — never a skip.
    drop(previous);
    tokio::time::timeout(std::time::Duration::from_secs(30), task)
        .await
        .expect("rollback ran after the lock freed")
        .expect("task");
    let log = crate::db::get_deploy_log(&h.state.pool, &app.id, &deploy_id)
        .await
        .expect("log")
        .expect("row");
    assert_ne!(log, waiting, "the run wrote its row: {log}");
    assert!(!log.contains("skipped"), "{log}");

    h.finish().await;
}

/// The environment role gates are real: a read needs `view`, toggling public
/// and deleting need `admin`.
#[tokio::test]
async fn environments_gate_on_role() {
    let h = Harness::new().await;
    let app = h.seed_app("env-api").await;
    let branch = seed_env(&h, &app, "feature", "refs/heads/feature").await;

    let (status, rest) = h
        .rest(
            "GET",
            &format!("/v1/apps/{}/environments?role=view", app.id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rest[0]["label"], json!("feature"));
    assert_eq!(rest[0]["kind"], json!("branch"));
    assert_eq!(rest[0]["public"], json!(false));
    assert_eq!(
        rest[0]["fleetBucket"],
        json!(format!(
            "s3://{}/envs/env-api/feature",
            h.state.config.s3_bucket
        ))
    );
    assert_eq!(rest[0]["appSlug"], json!("env-api"));

    // A read without a role is refused (never defaulted to view).
    let (status, _) = h
        .rest("GET", &format!("/v1/apps/{}/environments", app.id), None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Public toggle: admin only.
    let (status, _) = h
        .rest(
            "PATCH",
            &format!("/v1/apps/{}/environments/{}", app.id, branch.id),
            Some(json!({ "public": true })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, updated) = h
        .rest(
            "PATCH",
            &format!("/v1/apps/{}/environments/{}", app.id, branch.id),
            Some(json!({ "public": true, "role": "admin" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["public"], json!(true));

    // Overrides: push may write them, view may read them.
    let (status, _) = h
        .rest(
            "POST",
            &format!("/v1/apps/{}/environments/{}/env", app.id, branch.id),
            Some(json!({ "name": "SHARED", "value": "env", "role": "view" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = h
        .rest(
            "POST",
            &format!("/v1/apps/{}/environments/{}/env", app.id, branch.id),
            Some(json!({ "name": "SHARED", "value": "env", "role": "push" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, vars) = h
        .rest(
            "GET",
            &format!(
                "/v1/apps/{}/environments/{}/env?role=view",
                app.id, branch.id
            ),
            None,
        )
        .await;
    assert_eq!(vars[0]["name"], json!("SHARED"));
    assert_eq!(vars[0]["value"], json!("env"));

    // Delete: admin only, and it takes the row with it.
    let (status, _) = h
        .rest(
            "DELETE",
            &format!("/v1/apps/{}/environments/{}?role=push", app.id, branch.id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = h
        .rest(
            "DELETE",
            &format!("/v1/apps/{}/environments/{}?role=admin", app.id, branch.id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(crate::db::list_environments(&h.state.pool, &app.id)
        .await
        .expect("list")
        .is_empty());
    h.finish().await;
}

/// An environment's deploy history is its own: the app's list stays
/// production-only, and the filter returns the environment's rows.
#[tokio::test]
async fn deploys_filter_by_environment() {
    let h = Harness::new().await;
    let app = h.seed_app("env-deploys").await;
    let env = seed_env(&h, &app, "staging", "refs/heads/staging").await;
    let pool = &h.state.pool;
    crate::db::upsert_deploy(
        pool,
        None,
        &app.id,
        None,
        crate::models::DeployStatus::Success,
        Some("aaa1111"),
        "",
    )
    .await
    .expect("production deploy");
    crate::db::upsert_deploy(
        pool,
        None,
        &app.id,
        Some(&env.id),
        crate::models::DeployStatus::Success,
        Some("bbb2222"),
        "",
    )
    .await
    .expect("environment deploy");

    let (_, rest) = h
        .rest("GET", &format!("/v1/apps/{}/deploys", app.id), None)
        .await;
    assert_eq!(rest.as_array().expect("array").len(), 1);
    assert_eq!(rest[0]["sha"], json!("aaa1111"));
    assert_eq!(rest[0]["environmentId"], Value::Null);

    let (_, rest) = h
        .rest(
            "GET",
            &format!("/v1/apps/{}/deploys?environmentId={}", app.id, env.id),
            None,
        )
        .await;
    assert_eq!(rest[0]["sha"], json!("bbb2222"));
    assert_eq!(rest[0]["environmentId"], json!(env.id));

    // The environment deploy never wrote the app's own pointer: it still
    // carries the production sha, not the preview's.
    let fresh = crate::db::get_app(pool, &app.id)
        .await
        .expect("app")
        .expect("row");
    assert_eq!(fresh.last_deploy_sha.as_deref(), Some("aaa1111"));
    // And the app's production list is empty of environment rows.
    assert!(crate::db::list_deploys(pool, &app.id, None)
        .await
        .expect("list")
        .iter()
        .all(|d| d.environment_id.is_none()));

    // A snapshot of an environment JSON row carries the fields the UI needs.
    let (_, one) = h
        .rest(
            "GET",
            &format!("/v1/apps/{}/environments?role=view", app.id),
            None,
        )
        .await;
    assert_eq!(one[0]["desiredState"], json!("running"));
    // The environment's own deploy marked it live at its own sha.
    assert_eq!(one[0]["status"], json!("running"));
    assert_eq!(one[0]["lastDeploySha"], json!("bbb2222"));
    assert_eq!(one[0]["listenPort"], json!(31000));
    h.finish().await;
}

/// Per-app and instance caps are enforced before a row lands, and a workspace
/// preview's label carries its owner.
#[tokio::test]
async fn environment_caps_and_labels() {
    use crate::edge::env_label;
    let h = Harness::new().await;
    let app = h.seed_app("env-caps").await;
    assert_eq!(h.state.config.max_environments_per_app, 5);
    for i in 0..5 {
        let label = env_label::unique_label(
            &env_label::sanitize_label(&format!("feature/{i}")),
            &crate::db::list_environments(&h.state.pool, &app.id)
                .await
                .expect("list")
                .iter()
                .map(|e| e.label.clone())
                .collect::<Vec<_>>(),
        );
        seed_env(&h, &app, &label, &format!("refs/heads/feature/{i}")).await;
    }
    // The cap is what `environments.create` checks; at the limit it refuses
    // with a conflict before any git work.
    let (status, body) = h
        .rest(
            "POST",
            &format!("/v1/apps/{}/environments", app.id),
            Some(json!({ "branch": "feature/9", "role": "push" })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    h.finish().await;
}

/// A retired `kind='workspace'` row is invisible to model reads, but its
/// `(app_id, label)` still occupies the unique index until the boot teardown
/// removes it: a branch environment that sanitizes to the same label must
/// take a suffix, not fail the insert.
#[tokio::test]
async fn environment_create_suffixes_a_label_a_retired_row_holds() {
    let h = Harness::new().await;
    let app = h.seed_app("env-legacy-label").await;
    // A mirror carrying `feature`, the ref the create checks.
    let bare = crate::git::git_http::http_bare(&h.state.config, &app.slug);
    let work = h.dir.join("env-legacy-label-work");
    std::fs::create_dir_all(&work).expect("worktree");
    std::fs::write(work.join("index.ts"), "export const a = 1;\n").expect("source");
    git(&work, &["init", "-q", "--initial-branch=main", "."]).await;
    git(&work, &["add", "-A"]).await;
    git(&work, &["commit", "-qm", "init"]).await;
    let sha = git(&work, &["rev-parse", "HEAD"]).await.trim().to_string();
    std::fs::create_dir_all(bare.parent().expect("mirror parent")).expect("mirror parent");
    git(
        &h.dir,
        &[
            "init",
            "-q",
            "--bare",
            "--initial-branch=main",
            bare.to_str().expect("mirror path"),
        ],
    )
    .await;
    git(
        &bare,
        &[
            "fetch",
            "-q",
            work.to_str().expect("work path"),
            "HEAD:refs/heads/main",
            "HEAD:refs/heads/feature",
        ],
    )
    .await;
    // The mirror syncs from the node, so the refs the create checks must
    // live there (a direct mirror write would not survive the read).
    crate::git::forge::publish_refname(&h.state, &app, "refs/heads/main", None, Some(&sha))
        .await
        .expect("publish main");
    crate::git::forge::publish_refname(&h.state, &app, "refs/heads/feature", None, Some(&sha))
        .await
        .expect("publish feature");
    // The row a failed upgrade teardown left for the next boot.
    sqlx::query(
        "INSERT INTO environment (id, app_id, label, kind, git_ref, created_by, \
         fleet_bucket, listen_port, internal_port, desired_state, created_at, updated_at) \
         VALUES ('legacy-label', ?, 'feature', 'workspace', 'refs/previews/user/wip', '', \
         ?, 32000, 32001, 'running', '2020-01-01T00:00:00.000Z', '2020-01-01T00:00:00.000Z')",
    )
    .bind(&app.id)
    .bind(h.state.config.envs_uri(&app.slug, "feature"))
    .execute(&h.state.pool)
    .await
    .expect("legacy workspace row");

    let (status, body) = h
        .rest(
            "POST",
            &format!("/v1/apps/{}/environments", app.id),
            Some(json!({ "branch": "feature", "role": "push" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["label"], json!("feature-2"), "{body}");
    assert_eq!(body["kind"], json!("branch"), "{body}");
    h.finish().await;
}

/// Live logs follow the deploy target: the app's own ring by default, one
/// environment's ring when asked (and never production's lines), and an
/// environment of another app is a 404 rather than that app's slug key.
#[tokio::test]
async fn logs_scope_to_environment() {
    let h = Harness::new().await;
    let app = h.seed_app("env-logs").await;
    let env = seed_env(&h, &app, "staging", "refs/heads/staging").await;
    // A sibling app with its own environment: its ring key must not cross.
    let other = h.seed_app("other-logs").await;
    let other_env = seed_env(&h, &other, "staging", "refs/heads/staging").await;

    crate::telemetry::logs::append(&h.state.logs, &app.slug, "prod line".into()).await;
    crate::telemetry::logs::append(
        &h.state.logs,
        &crate::fleet::supervisor::env_fleet_key(&app.slug, &env.label),
        "env line".into(),
    )
    .await;

    let (status, rest) = h
        .rest("GET", &format!("/v1/apps/{}/logs", app.id), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rest, json!(["prod line"]));

    let (status, rest) = h
        .rest(
            "GET",
            &format!("/v1/apps/{}/logs?environmentId={}", app.id, env.id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rest, json!(["env line"]));

    // Another app's environment is a 404, never its own (or production's) key.
    let (status, _) = h
        .rest(
            "GET",
            &format!("/v1/apps/{}/logs?environmentId={}", app.id, other_env.id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // An unknown environment is a 404 too.
    let (status, _) = h
        .rest(
            "GET",
            &format!("/v1/apps/{}/logs?environmentId=nope", app.id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    h.finish().await;
}

/// An SSE response body read frame by frame (keep-alive comments skipped).
struct SseReader {
    body: axum::body::BodyDataStream,
    buf: String,
}

impl SseReader {
    /// The next `data:` frame as JSON, within 10 s.
    async fn next_json(&mut self) -> Value {
        use futures::StreamExt;
        loop {
            while let Some(end) = self.buf.find("\n\n") {
                let event: String = self.buf.drain(..end + 2).collect();
                let data: Vec<&str> = event
                    .lines()
                    .filter_map(|line| line.strip_prefix("data:"))
                    .map(str::trim_start)
                    .collect();
                if !data.is_empty() {
                    return serde_json::from_str(&data.join("\n")).expect("json frame");
                }
            }
            let chunk = tokio::time::timeout(std::time::Duration::from_secs(10), self.body.next())
                .await
                .expect("a frame within 10 s")
                .expect("stream still open")
                .expect("body chunk");
            self.buf
                .push_str(std::str::from_utf8(&chunk).expect("utf-8 frame"));
        }
    }
}

/// The state stream every status badge follows: the first frame carries the
/// app and its environments, a status change on either sends a fresh frame,
/// and an unknown app is a 404.
#[tokio::test]
async fn the_state_stream_resends_the_app_and_its_environments_on_change() {
    let h = Harness::new().await;
    let app = h.seed_app("state").await;
    let env = seed_env(&h, &app, "feature", "refs/heads/feature").await;
    let request = Request::builder()
        .uri(format!("/v1/apps/{}/state/stream", app.id))
        .header("authorization", format!("Bearer {TOKEN}"))
        .body(Body::empty())
        .expect("build request");
    let response = h
        .router
        .clone()
        .oneshot(request)
        .await
        .expect("router call");
    assert_eq!(response.status(), StatusCode::OK);
    let mut frames = SseReader {
        body: response.into_body().into_data_stream(),
        buf: String::new(),
    };

    let first = frames.next_json().await;
    assert_eq!(first["app"]["id"], json!(app.id));
    assert_eq!(first["app"]["status"], json!(app.status));
    assert_eq!(first["environments"][0]["id"], json!(env.id));

    crate::db::write_app_status(
        &h.state.pool,
        &app.id,
        crate::models::AppStatus::Running,
        None,
        Some("abc123"),
        crate::models::WriteGuard::Table,
    )
    .await
    .expect("app status");
    let deployed = frames.next_json().await;
    assert_eq!(deployed["app"]["status"], json!("running"));
    assert_eq!(deployed["app"]["lastDeploySha"], json!("abc123"));

    crate::db::write_environment_status(
        &h.state.pool,
        &env.id,
        crate::models::AppStatus::Failed,
        Some("boom"),
        crate::models::WriteGuard::Table,
    )
    .await
    .expect("environment status");
    let failed = frames.next_json().await;
    assert_eq!(failed["environments"][0]["status"], json!("failed"));

    let (status, _) = h.rest("GET", "/v1/apps/nope/state/stream", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    h.finish().await;
}

/// `limits.set` gates on the caller's role, like the domains mutations: a
/// missing role, `view` or `push` is a 403 (the role is deserialized and
/// forwarded, not dropped), `admin` passes, and `limits.get` stays role-free.
#[tokio::test]
async fn limits_set_role_gate_holds() {
    let h = Harness::new().await;
    let app = h.seed_app("limits-gate").await;
    for body in [
        json!({ "clientRpm": 30 }),
        json!({ "clientRpm": 30, "role": "view" }),
        json!({ "clientRpm": 30, "role": "push" }),
    ] {
        let (status, _) = h
            .rest(
                "PUT",
                &format!("/v1/apps/{}/limits", app.id),
                Some(body.clone()),
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }
    let (status, set) = h
        .rest(
            "PUT",
            &format!("/v1/apps/{}/limits", app.id),
            Some(json!({ "clientRpm": 30, "role": "admin" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(set["clientRpm"], json!(30));
    let (status, got) = h
        .rest("GET", &format!("/v1/apps/{}/limits", app.id), None)
        .await;
    assert_eq!(status, StatusCode::OK, "limits.get needs no role");
    assert_eq!(got["clientRpm"], json!(30));
    h.finish().await;
}

/// Retrying an import on an app that already deployed used to flip its badge
/// to `importing` while its fleet kept serving. The retry gate is the status
/// write itself now, and a deployed app answers 409 instead.
#[tokio::test]
async fn retry_import_refuses_an_app_that_is_already_deployed() {
    let h = Harness::new().await;
    let app = h.seed_app("retry-deployed").await;
    let source = crate::models::AppSource::Git(crate::models::GitSource {
        url: "https://github.com/example/repo".to_string(),
        reference: None,
        squash: true,
        path: None,
        actor: crate::git::git_identity::Actor {
            user_id: "user_1".to_string(),
            name: "User One".to_string(),
        },
    });
    let stored = serde_json::to_string(&source).expect("source json");
    crate::db::set_app_import_source(&h.state.pool, &app.id, Some(&stored))
        .await
        .expect("store source");
    crate::db::write_app_status(
        &h.state.pool,
        &app.id,
        crate::models::AppStatus::Running,
        None,
        Some("abc1234"),
        crate::models::WriteGuard::Table,
    )
    .await
    .expect("app deployed");

    let (status, body) = h
        .rest("POST", &format!("/v1/apps/{}/retry-import", app.id), None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body:?}");
    let row = crate::db::get_app(&h.state.pool, &app.id)
        .await
        .expect("lookup")
        .expect("app");
    assert_eq!(
        row.status,
        crate::models::AppStatus::Running,
        "the deployed app keeps its status"
    );

    // A failed import is exactly what Retry is for.
    crate::db::write_app_status(
        &h.state.pool,
        &app.id,
        crate::models::AppStatus::Failed,
        Some("import failed"),
        None,
        crate::models::WriteGuard::Table,
    )
    .await
    .expect("failed");
    let (retried, body) = h
        .rest("POST", &format!("/v1/apps/{}/retry-import", app.id), None)
        .await;
    assert_eq!(retried, StatusCode::OK, "{body:?}");
    assert_eq!(body["status"], json!("importing"));
    h.finish().await;
}
