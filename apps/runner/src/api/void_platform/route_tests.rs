//! Router-level tests for the granted Void surface (`/migrations`,
//! `/migrations/apply`, `/migrations/rename`, `/d1/query`, `/requests`,
//! `logs?deploymentId`, the module-wide foreign-vs-missing scope matrix,
//! the stub 501s, and the shared [`app_scoped`] helper). Every test
//! below drives `public_router()` + `router()` with `grant_middleware`, the
//! way the stock CLI does — handler-level tests skip the middleware and
//! prove nothing about the real auth shape.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::IntoResponse;
use tower::ServiceExt;

use crate::authority::{Access, Resource, Scope};
use crate::AppState;

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

async fn caddy_admin_stub() -> String {
    let app = axum::Router::new()
        .route(
            "/edge/routes",
            axum::routing::get(|| async { axum::Json(serde_json::json!({ "generation": 1 })) })
                .post(|| async { axum::Json(serde_json::json!({ "accepted": true })) }),
        )
        .route(
            "/edge/isr/purge",
            axum::routing::post(|| async { axum::Json(serde_json::json!({ "purged": 0 })) }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind admin stub");
    let addr = listener.local_addr().expect("admin addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

async fn void_test_state() -> AppState {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("memory pool");
    sqlx::raw_sql(include_str!("../../../schema.sql"))
        .execute(&pool)
        .await
        .expect("base schema");
    crate::deployment_target::store::apply_schema(&pool)
        .await
        .expect("targets schema");
    super::schema::apply_schema(&pool)
        .await
        .expect("void schema");
    let mut cfg = crate::config::config_for_tests();
    cfg.work_dir = std::env::temp_dir()
        .join(format!("void-routes-test-{}", crate::models::new_id()))
        .to_string_lossy()
        .into_owned();
    cfg.caddy_admin_url = caddy_admin_stub().await;
    cfg.routes_path = format!("{}/routes.json", cfg.work_dir);
    let (tip_tx, _tip_rx) = crate::git::tips::channel();
    let (log_notify, _log_rx) = tokio::sync::watch::channel(0u64);
    AppState {
        pool,
        config: std::sync::Arc::new(cfg),
        procs: crate::fleet::supervisor::new_procs(),
        logs: crate::telemetry::logs::new_state(),
        deploying: crate::deploy::new_deploying(),
        log_notify,
        wal: crate::git::git_store::build_wal(&crate::config::config_for_tests()),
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
    }
}

async fn insert_app(state: &AppState, id: &str, slug: &str) {
    sqlx::query(
        "INSERT INTO app (id, slug, name, subdomain, git_prefix, fleet_bucket, created_at, updated_at) \
         VALUES (?, ?, ?, ?, 'g', 'b', ?, ?)",
    )
    .bind(id)
    .bind(slug)
    .bind(slug)
    .bind(format!("{slug}.localhost"))
    .bind(now_iso())
    .bind(now_iso())
    .execute(&state.pool)
    .await
    .expect("app row");
}
async fn mint(
    state: &AppState,
    principal: &str,
    scopes: Vec<Scope>,
    resource: Resource,
) -> (Access, String) {
    sqlx::query("INSERT OR IGNORE INTO principal (id, created_at) VALUES (?, ?)")
        .bind(principal)
        .bind(now_iso())
        .execute(&state.pool)
        .await
        .expect("principal");
    let (meta, bearer) = crate::authority::create_grant(
        &state.pool,
        &crate::authority::NewGrant {
            principal_id: principal.to_string(),
            label: "test".to_string(),
            scopes: scopes.clone(),
            resource: resource.clone(),
            expires_at: None,
        },
    )
    .await
    .expect("mint grant");
    (
        Access {
            grant_id: meta.id,
            principal_id: principal.to_string(),
            scopes,
            resource,
            expires_at: None,
        },
        bearer,
    )
}

fn router_app(state: &AppState) -> axum::Router {
    super::public_router()
        .merge(super::router(state))
        .with_state(state.clone())
}

async fn roundtrip(app: axum::Router, req: Request<Body>) -> (StatusCode, serde_json::Value) {
    let res = app.oneshot(req).await.expect("oneshot");
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 8 * 1024 * 1024)
        .await
        .expect("body");
    let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, json)
}

fn get(uri: String, token: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder().method("GET").uri(uri);
    if let Some(t) = token {
        builder = builder.header("authorization", format!("Bearer {t}"));
    }
    builder.body(Body::empty()).expect("request")
}

fn post(uri: String, token: Option<&str>, body: serde_json::Value) -> Request<Body> {
    let mut builder = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json");
    if let Some(t) = token {
        builder = builder.header("authorization", format!("Bearer {t}"));
    }
    builder.body(Body::from(body.to_string())).expect("request")
}

fn all_scopes() -> Vec<Scope> {
    vec![
        Scope::ProjectRead,
        Scope::ProjectDeploy,
        Scope::ProjectDataWrite,
    ]
}

async fn two_apps() -> (AppState, String, String) {
    let state = void_test_state().await;
    insert_app(&state, "app_1", "void-test").await;
    insert_app(&state, "app_2", "void-other").await;
    (state, "app_1".to_string(), "app_2".to_string())
}

/// Every granted route refuses without a bearer, and an unknown bearer
/// reads as expired (so the CLI starts a fresh login instead of aborting).
#[tokio::test]
async fn missing_and_unknown_bearers_are_401_everywhere() {
    let (state, _, _) = two_apps().await;
    let routes = vec![
        get("/projects/app_1/migrations".to_string(), None),
        post(
            "/projects/app_1/migrations/apply".to_string(),
            None,
            serde_json::json!({}),
        ),
        post(
            "/projects/app_1/migrations/rename".to_string(),
            None,
            serde_json::json!({}),
        ),
        post("/d1/query".to_string(), None, serde_json::json!({})),
        get("/projects/app_1/requests".to_string(), None),
        get("/projects/app_1/logs".to_string(), None),
    ];
    for req in routes {
        let (status, _) = roundtrip(router_app(&state), req).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    // An unknown bearer is a 401 too (never a 403 or 500).
    let (status, _) = roundtrip(
        router_app(&state),
        get(
            "/projects/app_1/migrations".to_string(),
            Some("nt_deadbeef"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

/// A grant that cannot touch the project learns nothing about which rows
/// exist: an existing foreign project and a missing one both read 403.
#[tokio::test]
async fn grant_scope_checked_before_existence() {
    let (state, _, _) = two_apps().await;
    let (_, bearer) = mint(
        &state,
        "p2",
        all_scopes(),
        Resource::Project {
            project_id: "app_2".to_string(),
        },
    )
    .await;
    for id in ["app_1", "no-such-app"] {
        let (status, _) = roundtrip(
            router_app(&state),
            get(format!("/projects/{id}/migrations"), Some(&bearer)),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "project {id}");
    }
    // The grant's own project works, by slug as well as by id.
    for id in ["app_2", "void-other"] {
        let (status, body) = roundtrip(
            router_app(&state),
            get(format!("/projects/{id}/migrations"), Some(&bearer)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "project {id}");
        assert_eq!(body["applied"], serde_json::json!([]));
    }
}

fn req(method: &str, uri: String, token: Option<&str>, json: bool) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(t) = token {
        builder = builder.header("authorization", format!("Bearer {t}"));
    }
    if json {
        builder
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .expect("request")
    } else {
        builder.body(Body::empty()).expect("request")
    }
}

/// Scope before existence, module-wide: every project-scoped route answers
/// a foreign project and a missing id with the same 403, and the grant's
/// own project never 403s. POST/PUT/PATCH carry `{}` so the JSON extractor
/// passes and the handler's scope check is what answers. Driven through
/// the real router + middleware, like the stock CLI.
#[tokio::test]
async fn project_scope_before_existence_everywhere() {
    let (state, _, _) = two_apps().await;
    let (_, bearer) = mint(
        &state,
        "p2",
        all_scopes(),
        Resource::Project {
            project_id: "app_2".to_string(),
        },
    )
    .await;
    // (method, path template, JSON body?) — every granted project route.
    let routes: &[(&str, &str, bool)] = &[
        ("GET", "/projects/{id}", false),
        ("GET", "/projects/{id}/deployments", false),
        ("GET", "/projects/{id}/deployments/dep-1/events", false),
        ("POST", "/projects/{id}/deployments/dep-1/cancel", true),
        ("POST", "/projects/{id}/deploy/preflight", true),
        ("POST", "/projects/{id}/deploy/upload-urls", true),
        ("POST", "/projects/{id}/deploy/worker-upload-urls", true),
        ("POST", "/projects/{id}/deploy", true),
        ("POST", "/projects/{id}/rollback", true),
        ("POST", "/projects/{id}/revalidate", true),
        ("GET", "/projects/{id}/logs", false),
        ("GET", "/projects/{id}/migrations", false),
        ("POST", "/projects/{id}/migrations/apply", true),
        ("POST", "/projects/{id}/migrations/rename", true),
        ("GET", "/projects/{id}/requests", false),
        ("GET", "/projects/{id}/secrets", false),
        ("PUT", "/projects/{id}/secrets/x", true),
        ("DELETE", "/projects/{id}/secrets/x", false),
        ("GET", "/projects/{id}/resources", false),
        ("POST", "/projects/{id}/prerender-token", false),
        ("POST", "/projects/{id}/database", true),
        ("GET", "/projects/{id}/domains", false),
        ("GET", "/projects/{id}/domains/d-1", false),
        ("PUT", "/projects/{id}/flags/k", true),
        ("GET", "/projects/{id}/email/usage", false),
        ("GET", "/projects/{id}/email/logs", false),
        (
            "GET",
            "/projects/{id}/email/operations/{operation_id}",
            false,
        ),
        ("GET", "/projects/{id}/email/destinations", false),
        ("POST", "/projects/{id}/email/destinations", true),
        (
            "DELETE",
            "/projects/{id}/email/destinations/{destination_id}",
            false,
        ),
        ("GET", "/projects/{id}/email/settings", false),
        ("PUT", "/projects/{id}/email/alias", true),
        ("GET", "/projects/{id}/email/domains", false),
        ("POST", "/projects/{id}/email/domains", true),
        ("GET", "/projects/{id}/email/domains/example.com", false),
        ("DELETE", "/projects/{id}/email/domains/example.com", false),
        (
            "POST",
            "/projects/{id}/email/domains/example.com/rotate-secret",
            true,
        ),
        (
            "POST",
            "/projects/{id}/email/domains/example.com/sync",
            false,
        ),
        ("GET", "/projects/{id}/github", false),
        ("POST", "/projects/{id}/github", false),
        ("PATCH", "/projects/{id}/github", false),
        ("GET", "/projects/{id}/members", false),
        ("PATCH", "/projects/{id}/members/m-1", false),
        ("DELETE", "/projects/{id}/members/m-1", false),
        ("GET", "/projects/{id}/invitations", false),
        ("POST", "/projects/{id}/invitations", false),
        ("DELETE", "/projects/{id}/invitations/i-1", false),
        ("POST", "/projects/{id}/leave", false),
        ("GET", "/projects/{id}/zero-trust", false),
        ("PUT", "/projects/{id}/zero-trust", true),
        ("POST", "/projects/{id}/zero-trust/reconcile", false),
        (
            "POST",
            "/projects/{id}/zero-trust/public-request/bypass",
            true,
        ),
        ("GET", "/projects/{id}/database-url", false),
        ("PUT", "/projects/{id}/database-url", false),
    ];
    for (method, template, json) in routes {
        for id in ["app_1", "no-such-app"] {
            let (status, body) = roundtrip(
                router_app(&state),
                req(method, template.replace("{id}", id), Some(&bearer), *json),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {template} {id}");
            assert_eq!(
                body["error"],
                serde_json::json!("forbidden"),
                "{method} {template} {id}"
            );
        }
        let (status, _) = roundtrip(
            router_app(&state),
            req(
                method,
                template.replace("{id}", "app_2"),
                Some(&bearer),
                *json,
            ),
        )
        .await;
        assert_ne!(status, StatusCode::FORBIDDEN, "{method} {template} own");
    }
    // Instance-gated routes 403 a project grant on every id alike — own,
    // foreign, and missing are indistinguishable.
    for (method, template, json) in [
        ("DELETE", "/projects/{id}", false),
        ("POST", "/projects/{id}/domains", true),
        ("DELETE", "/projects/{id}/domains/d-1", false),
        ("GET", "/projects/{id}/tokens", false),
        ("POST", "/projects/{id}/tokens", true),
        ("DELETE", "/projects/{id}/tokens/c-1", false),
        ("POST", "/projects/{id}/tokens/c-1/renew", true),
    ] {
        for id in ["app_2", "app_1", "no-such-app"] {
            let (status, _) = roundtrip(
                router_app(&state),
                req(method, template.replace("{id}", id), Some(&bearer), json),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {template} {id}");
        }
    }
    // The body-scoped proxy route: foreign and missing projectIds 403, the
    // grant's own project reaches the binding lookup (404, no D1 config).
    for project_id in ["app_1", "no-such-app"] {
        let (status, _) = roundtrip(
            router_app(&state),
            post(
                "/d1/query".to_string(),
                Some(&bearer),
                serde_json::json!({"projectId": project_id, "binding": "nope", "sql": "select 1", "params": []}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "d1/query {project_id}");
    }
    let (status, _) = roundtrip(
        router_app(&state),
        post(
            "/d1/query".to_string(),
            Some(&bearer),
            serde_json::json!({"projectId": "app_2", "binding": "nope", "sql": "select 1", "params": []}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// A project-scoped read grant reaches its own project's refusal stubs:
/// the standard capability sentence where upstream names one, the plain
/// sentence otherwise — never a 403 on its own project.
#[tokio::test]
async fn read_grant_on_own_stubs_reads_501() {
    let (state, _, _) = two_apps().await;
    let (_, bearer) = mint(
        &state,
        "reader",
        vec![Scope::ProjectRead],
        Resource::Project {
            project_id: "app_2".to_string(),
        },
    )
    .await;
    // (method, path, expected capability or None for the plain sentence)
    for (method, path, capability) in [
        ("GET", "/projects/app_2/email/usage", Some("email")),
        ("GET", "/projects/app_2/email/logs", Some("email")),
        (
            "GET",
            "/projects/app_2/email/operations/op-1",
            Some("email"),
        ),
        ("GET", "/projects/app_2/email/destinations", Some("email")),
        ("GET", "/projects/app_2/email/settings", Some("email")),
        ("GET", "/projects/app_2/email/domains", Some("email")),
        (
            "GET",
            "/projects/app_2/email/domains/example.com",
            Some("email"),
        ),
        ("GET", "/projects/app_2/github", Some("githubActions")),
        ("GET", "/projects/app_2/members", None),
        ("GET", "/projects/app_2/invitations", None),
        ("GET", "/projects/app_2/database-url", None),
    ] {
        let (status, body) = roundtrip(
            router_app(&state),
            req(method, path.to_string(), Some(&bearer), false),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{method} {path}");
        match capability {
            Some(capability) => assert_eq!(
                body["capability"],
                serde_json::json!(capability),
                "{method} {path}"
            ),
            None => assert!(
                body.get("capability").is_none(),
                "{method} {path} carries no fabricated capability: {body}"
            ),
        }
        assert!(
            body.get("message")
                .and_then(|m| m.as_str())
                .is_some_and(|m| !m.is_empty()),
            "{method} {path} carries the sentence: {body}"
        );
    }
    // A deploy-scoped grant reaches the mutating stubs the same way.
    let (_, deployer) = mint(
        &state,
        "deployer",
        vec![Scope::ProjectDeploy],
        Resource::Project {
            project_id: "app_2".to_string(),
        },
    )
    .await;
    for (method, path, capability) in [
        ("POST", "/projects/app_2/email/destinations", Some("email")),
        (
            "DELETE",
            "/projects/app_2/email/destinations/d-1",
            Some("email"),
        ),
        ("PUT", "/projects/app_2/email/alias", Some("email")),
        ("POST", "/projects/app_2/email/domains", Some("email")),
        (
            "DELETE",
            "/projects/app_2/email/domains/example.com",
            Some("email"),
        ),
        (
            "POST",
            "/projects/app_2/email/domains/example.com/rotate-secret",
            Some("email"),
        ),
        (
            "POST",
            "/projects/app_2/email/domains/example.com/sync",
            Some("email"),
        ),
        ("PUT", "/projects/app_2/flags/FEATURE", Some("flagship")),
        ("POST", "/projects/app_2/invitations", None),
        ("POST", "/projects/app_2/leave", None),
        ("PUT", "/projects/app_2/database-url", None),
    ] {
        let expects_json = path.contains("/email/") && (method == "POST" || method == "PUT");
        let (status, body) = roundtrip(
            router_app(&state),
            req(method, path.to_string(), Some(&deployer), expects_json),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{method} {path}");
        match capability {
            Some(capability) => assert_eq!(
                body["capability"],
                serde_json::json!(capability),
                "{method} {path}"
            ),
            None => assert!(
                body.get("capability").is_none(),
                "{method} {path} carries no fabricated capability: {body}"
            ),
        }
    }
    // Zero Trust project routes are backed by the per-project protection
    // row: readers see the status, deployers flip it, reconcile returns it,
    // and the scan-gated bypass honestly reports there is no public request.
    let (_, reader) = mint(
        &state,
        "zt-reader",
        vec![Scope::ProjectRead],
        Resource::Project {
            project_id: "app_2".to_string(),
        },
    )
    .await;
    let (status, body) = roundtrip(
        router_app(&state),
        get("/projects/app_2/zero-trust".to_string(), Some(&reader)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["project"]["effective_protected"], false);
    assert_eq!(body["project"]["state"], "public");
    let (status, body) = roundtrip(
        router_app(&state),
        Request::builder()
            .method("PUT")
            .uri("/projects/app_2/zero-trust")
            .header("authorization", format!("Bearer {deployer}"))
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({"protected": true}).to_string(),
            ))
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["project"]["effective_protected"], true);
    assert_eq!(body["project"]["state"], "protected");
    assert_eq!(body["project"]["audience"], "app_2");
    let (status, body) = roundtrip(
        router_app(&state),
        post(
            "/projects/app_2/zero-trust/reconcile".to_string(),
            Some(&deployer),
            serde_json::json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["project"]["effective_protected"], true);
    let (status, body) = roundtrip(
        router_app(&state),
        post(
            "/projects/app_2/zero-trust/public-request/bypass".to_string(),
            Some(&deployer),
            serde_json::json!({"reason": "test"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "no public request");
}

#[tokio::test]
async fn zero_trust_non_accepted_route_push_is_an_error() {
    let (mut state, _, _) = two_apps().await;
    let mut cfg = (*state.config).clone();
    cfg.caddy_admin_url = "http://127.0.0.1:1".into();
    cfg.routes_path = format!("{}/routes-fail.json", cfg.work_dir);
    state.config = std::sync::Arc::new(cfg);
    let (_, deployer) = mint(
        &state,
        "p-zt-fail",
        vec![Scope::ProjectRead, Scope::ProjectDeploy],
        Resource::Project {
            project_id: "app_2".to_string(),
        },
    )
    .await;

    // The setting is stored, but the handler refuses success until the edge
    // accepts the updated table.
    let (status, body) = roundtrip(
        router_app(&state),
        Request::builder()
            .method("PUT")
            .uri("/projects/app_2/zero-trust")
            .header("authorization", format!("Bearer {deployer}"))
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({"protected": true}).to_string(),
            ))
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["error"], "internal_error");
    assert_eq!(body["message"], "edge route update failed");
    // Fail closed: the failed edge purge/push rolls the DB change back so
    // the row and the edge never disagree.
    assert!(
        !crate::void::protection::get(&state.pool, "app_2")
            .await
            .unwrap()
            .protected
    );
    let outcome: String = sqlx::query_scalar(
        "SELECT outcome FROM audit_log WHERE action = 'project.zero_trust' \
         ORDER BY rowid DESC LIMIT 1",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert_eq!(outcome, "edge_push_failed");

    let (status, body) = roundtrip(
        router_app(&state),
        post(
            "/projects/app_2/zero-trust/reconcile".to_string(),
            Some(&deployer),
            serde_json::json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["error"], "internal_error");
    assert_eq!(body["message"], "edge route update failed");
    let outcome: String = sqlx::query_scalar(
        "SELECT outcome FROM audit_log WHERE action = 'project.zero_trust.reconcile' \
         ORDER BY rowid DESC LIMIT 1",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert_eq!(outcome, "edge_push_failed");
}

#[tokio::test]
async fn zero_trust_change_purges_edge_and_rolls_back_on_purge_failure() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    let purge_calls = Arc::new(AtomicUsize::new(0));
    let routes_calls = Arc::new(AtomicUsize::new(0));
    let fail_purge = Arc::new(AtomicBool::new(false));
    let app = axum::Router::new()
        .route(
            "/edge/isr/purge",
            axum::routing::post({
                let purge_calls = Arc::clone(&purge_calls);
                let fail_purge = Arc::clone(&fail_purge);
                move || {
                    let purge_calls = Arc::clone(&purge_calls);
                    let fail_purge = Arc::clone(&fail_purge);
                    async move {
                        purge_calls.fetch_add(1, Ordering::SeqCst);
                        if fail_purge.load(Ordering::SeqCst) {
                            axum::response::IntoResponse::into_response((
                                StatusCode::BAD_GATEWAY,
                                "purge failed",
                            ))
                        } else {
                            axum::response::IntoResponse::into_response(axum::Json(
                                serde_json::json!({ "purged": 1 }),
                            ))
                        }
                    }
                }
            }),
        )
        .route(
            "/edge/routes",
            axum::routing::post({
                let routes_calls = Arc::clone(&routes_calls);
                move || {
                    let routes_calls = Arc::clone(&routes_calls);
                    async move {
                        routes_calls.fetch_add(1, Ordering::SeqCst);
                        axum::Json(serde_json::json!({ "accepted": true }))
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind admin stub");
    let addr = listener.local_addr().expect("admin addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let (mut state, _, _) = two_apps().await;
    let mut cfg = (*state.config).clone();
    cfg.caddy_admin_url = format!("http://{addr}");
    cfg.routes_path = format!("{}/routes-zt-purge.json", cfg.work_dir);
    state.config = std::sync::Arc::new(cfg);
    let (_, deployer) = mint(
        &state,
        "p-zt-purge",
        vec![Scope::ProjectRead, Scope::ProjectDeploy],
        Resource::Project {
            project_id: "app_2".to_string(),
        },
    )
    .await;
    let put = |protected: bool| {
        Request::builder()
            .method("PUT")
            .uri("/projects/app_2/zero-trust")
            .header("authorization", format!("Bearer {deployer}"))
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({"protected": protected}).to_string(),
            ))
            .expect("request")
    };
    let (status, body) = roundtrip(router_app(&state), put(true)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        crate::void::protection::get(&state.pool, "app_2")
            .await
            .unwrap()
            .protected
    );
    assert_eq!(purge_calls.load(Ordering::SeqCst), 1);
    assert_eq!(routes_calls.load(Ordering::SeqCst), 1);

    fail_purge.store(true, Ordering::SeqCst);
    let (status, body) = roundtrip(router_app(&state), put(false)).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["message"], "edge route update failed");
    assert!(
        crate::void::protection::get(&state.pool, "app_2")
            .await
            .unwrap()
            .protected,
        "failed purge must roll the DB change back"
    );
    assert_eq!(purge_calls.load(Ordering::SeqCst), 2);
    assert_eq!(routes_calls.load(Ordering::SeqCst), 1);
}

/// A target-scoped grant cannot use the project-level data plane, even on
/// its own project.
#[tokio::test]
async fn target_scoped_grant_refused_on_project_routes() {
    let (state, _, _) = two_apps().await;
    let (_, bearer) = mint(
        &state,
        "p1",
        all_scopes(),
        Resource::Target {
            project_id: "app_1".to_string(),
            target_id: "tgt_1".to_string(),
        },
    )
    .await;
    let (status, _) = roundtrip(
        router_app(&state),
        get("/projects/app_1/migrations".to_string(), Some(&bearer)),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = roundtrip(
        router_app(&state),
        get("/projects/app_1/logs".to_string(), Some(&bearer)),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

/// Migration status validation happens before any D1 call.
#[tokio::test]
async fn migration_status_validation_needs_no_d1() {
    let (state, _, _) = two_apps().await;
    let (_, bearer) = mint(
        &state,
        "p1",
        all_scopes(),
        Resource::Project {
            project_id: "app_1".to_string(),
        },
    )
    .await;
    let (status, _) = roundtrip(
        router_app(&state),
        get(
            "/projects/app_1/migrations?dialect=postgresql".to_string(),
            Some(&bearer),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = roundtrip(
        router_app(&state),
        get(
            "/projects/app_1/migrations?dialect=plan9".to_string(),
            Some(&bearer),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, body) = roundtrip(
        router_app(&state),
        get(
            "/projects/app_1/migrations?dialect=sqlite".to_string(),
            Some(&bearer),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["applied"], serde_json::json!([]));
}

/// Apply validation 400s before any snapshot or D1 call; a valid batch on
/// a D1-less project refuses loudly.
#[tokio::test]
async fn apply_validation_needs_no_d1() {
    let (state, _, _) = two_apps().await;
    let (_, bearer) = mint(
        &state,
        "p1",
        all_scopes(),
        Resource::Project {
            project_id: "app_1".to_string(),
        },
    )
    .await;
    let (status, _) = roundtrip(
        router_app(&state),
        post(
            "/projects/app_1/migrations/apply".to_string(),
            Some(&bearer),
            serde_json::json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = roundtrip(
        router_app(&state),
        post(
            "/projects/app_1/migrations/apply".to_string(),
            Some(&bearer),
            serde_json::json!({"migrations": [
                {"name": "a.sql", "sql": "SELECT 1"},
                {"name": "a.sql", "sql": "SELECT 2"},
            ]}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, body) = roundtrip(
        router_app(&state),
        post(
            "/projects/app_1/migrations/apply".to_string(),
            Some(&bearer),
            serde_json::json!({"migrations": [
                {"name": "0001.sql", "sql": "CREATE TABLE t (id INTEGER);"},
            ]}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"].as_str().unwrap().contains("no D1 database"));
}

/// Rename validation 400s before any D1 call; a valid batch on a D1-less
/// project refuses loudly.
#[tokio::test]
async fn rename_validation_needs_no_d1() {
    let (state, _, _) = two_apps().await;
    let (_, bearer) = mint(
        &state,
        "p1",
        all_scopes(),
        Resource::Project {
            project_id: "app_1".to_string(),
        },
    )
    .await;
    let (status, _) = roundtrip(
        router_app(&state),
        post(
            "/projects/app_1/migrations/rename".to_string(),
            Some(&bearer),
            serde_json::json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, body) = roundtrip(
        router_app(&state),
        post(
            "/projects/app_1/migrations/rename".to_string(),
            Some(&bearer),
            serde_json::json!({"renames": [
                {"from": "a.sql", "to": "b.sql"},
                {"from": "b.sql", "to": "c.sql"},
            ]}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"].as_str().unwrap().contains("chains"));
    let (status, body) = roundtrip(
        router_app(&state),
        post(
            "/projects/app_1/migrations/rename".to_string(),
            Some(&bearer),
            serde_json::json!({"renames": [{"from": "a.sql", "to": "b.sql"}]}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"].as_str().unwrap().contains("no D1 database"));
}

/// `/d1/query` validates the body before resolving anything, and an
/// unknown binding 404s without touching Cello.
#[tokio::test]
async fn d1_query_validation_needs_no_cello() {
    let (state, _, _) = two_apps().await;
    let (_, bearer) = mint(
        &state,
        "p1",
        all_scopes(),
        Resource::Project {
            project_id: "app_1".to_string(),
        },
    )
    .await;
    let query = |body: serde_json::Value| post("/d1/query".to_string(), Some(&bearer), body);
    let (status, _) = roundtrip(router_app(&state), query(serde_json::json!({}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = roundtrip(
        router_app(&state),
        query(serde_json::json!({
            "projectId": "app_1", "binding": "DB", "sql": "SELECT 1", "method": "bogus",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = roundtrip(
        router_app(&state),
        query(serde_json::json!({
            "projectId": "app_1", "binding": "DB", "sql": "SELECT 1", "params": ["x"],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = roundtrip(
        router_app(&state),
        query(serde_json::json!({
            "projectId": "   ", "binding": "DB", "sql": "SELECT 1",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // A grant for another project is 403 even though the binding is unknown.
    let (_, other) = mint(
        &state,
        "p2",
        all_scopes(),
        Resource::Project {
            project_id: "app_2".to_string(),
        },
    )
    .await;
    let (status, _) = roundtrip(
        router_app(&state),
        post(
            "/d1/query".to_string(),
            Some(&other),
            serde_json::json!({"projectId": "app_1", "binding": "DB", "sql": "SELECT 1"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // The own project's unknown binding 404s without touching Cello.
    let (status, _) = roundtrip(
        router_app(&state),
        query(serde_json::json!({"projectId": "app_1", "binding": "DB", "sql": "SELECT 1"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// The migration envelopes match the platform exactly: GET returns
/// `{applied: [{name, applied_at}]}` (the CLI maps `.name` and compares
/// full filenames), and every 400 refusal is a bare `{error}` — the CLI
/// throws on the status before reading `ok`, and the platform never sends
/// `ok` on refusals.
#[tokio::test]
async fn migration_envelopes_match_the_platform() {
    let (state, _, _) = two_apps().await;
    let (_, bearer) = mint(
        &state,
        "p1",
        all_scopes(),
        Resource::Project {
            project_id: "app_1".to_string(),
        },
    )
    .await;
    let (status, body) = roundtrip(
        router_app(&state),
        get("/projects/app_1/migrations".to_string(), Some(&bearer)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let applied = body["applied"].as_array().expect("applied is an array");
    assert!(applied.is_empty(), "D1-less app reads empty");
    // A bad dialect refuses with a bare `{error}` (never `ok`).
    let (status, body) = roundtrip(
        router_app(&state),
        get(
            "/projects/app_1/migrations?dialect=plan9".to_string(),
            Some(&bearer),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"].is_string());
    assert!(body.get("ok").is_none(), "refusals carry no ok: {body}");
    // A valid apply on a D1-less project refuses loudly with the same bare
    // shape.
    let (status, body) = roundtrip(
        router_app(&state),
        post(
            "/projects/app_1/migrations/apply".to_string(),
            Some(&bearer),
            serde_json::json!({"migrations": [
                {"name": "0001.sql", "sql": "CREATE TABLE t (id INTEGER);"},
            ]}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"].as_str().unwrap().contains("no D1 database"));
    assert!(body.get("ok").is_none(), "refusals carry no ok: {body}");
    // Rename refusals are bare `{error}` too.
    let (status, body) = roundtrip(
        router_app(&state),
        post(
            "/projects/app_1/migrations/rename".to_string(),
            Some(&bearer),
            serde_json::json!({"renames": [{"from": "a.sql", "to": "a.sql"}]}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"].is_string());
    assert!(body.get("ok").is_none(), "refusals carry no ok: {body}");
}

/// Requests and logs validate their query params; empty backends read as
/// empty, and a malformed deployment id fails closed.
#[tokio::test]
async fn requests_and_logs_validation() {
    let (state, _, _) = two_apps().await;
    let (_, bearer) = mint(
        &state,
        "p1",
        all_scopes(),
        Resource::Project {
            project_id: "app_1".to_string(),
        },
    )
    .await;
    let (status, _) = roundtrip(
        router_app(&state),
        get(
            "/projects/app_1/requests?since=zzz".to_string(),
            Some(&bearer),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = roundtrip(
        router_app(&state),
        get(
            "/projects/app_1/requests?status=bogus".to_string(),
            Some(&bearer),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, body) = roundtrip(
        router_app(&state),
        get("/projects/app_1/requests".to_string(), Some(&bearer)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"], serde_json::json!([]));
    let (status, _) = roundtrip(
        router_app(&state),
        get(
            "/projects/app_1/logs?level=bogus".to_string(),
            Some(&bearer),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = roundtrip(
        router_app(&state),
        get(
            "/projects/app_1/logs?deploymentId=not-a-uuid".to_string(),
            Some(&bearer),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // An unknown-but-wellformed id reads as empty, never as an error.
    let (status, body) = roundtrip(
        router_app(&state),
        get(
            "/projects/app_1/logs?deploymentId=00000000-0000-0000-0000-000000000000".to_string(),
            Some(&bearer),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"], serde_json::json!([]));
}

/// The requests feed attributes a flat preview host to the environment whose
/// canonical hostname it is, and only to that app: an unknown hash or a
/// sibling project's flat host never appears in this project's records.
#[tokio::test]
async fn requests_feed_attributes_own_flat_preview_host() {
    let (mut state, _, _) = two_apps().await;
    let bases = state.config.tenant_bases();
    let base = bases.first().cloned().expect("tenant base");
    seed_env(&state, "env-own", "feat", "refs/heads/feat").await;
    sqlx::query(
        "INSERT INTO environment \
         (id, app_id, label, kind, git_ref, fleet_bucket, created_at, updated_at) \
         VALUES ('env-sibling', 'app_2', 'feat', 'branch', 'refs/heads/feat', 'b', ?, ?)",
    )
    .bind(now_iso())
    .bind(now_iso())
    .execute(&state.pool)
    .await
    .expect("sibling env row");
    let own = crate::edge::preview_auth::flat_preview_hostname(
        "void-test",
        "app_1",
        "refs/heads/feat",
        &base,
    );
    let sibling = crate::edge::preview_auth::flat_preview_hostname(
        "void-other",
        "app_2",
        "refs/heads/feat",
        &base,
    );
    let unknown = crate::edge::preview_auth::flat_preview_hostname(
        "void-test",
        "app_1",
        "refs/heads/nope",
        &base,
    );
    let log = std::env::temp_dir().join(format!(
        "void-requests-flat-{}.log",
        crate::models::new_id()
    ));
    let now = chrono::Utc::now().timestamp() as f64;
    let line = |host: &str| {
        serde_json::json!({
            "ts": now,
            "status": 200,
            "duration": 0.012,
            "size": 512,
            "request": {"host": host, "method": "GET", "uri": "/x"},
        })
        .to_string()
            + "\n"
    };
    std::fs::write(&log, [line(&own), line(&sibling), line(&unknown)].concat())
        .expect("access log");
    let mut cfg = (*state.config).clone();
    cfg.caddy_access_log = log.display().to_string();
    state.config = std::sync::Arc::new(cfg);

    let (_, bearer) = mint(
        &state,
        "p1",
        all_scopes(),
        Resource::Project {
            project_id: "app_1".to_string(),
        },
    )
    .await;
    let (status, body) = roundtrip(
        router_app(&state),
        get("/projects/app_1/requests".to_string(), Some(&bearer)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let data = body["data"].as_array().expect("data array");
    assert_eq!(data.len(), 1, "only this project's own flat host: {body}");
    assert_eq!(data[0]["status"], "200");

    // The sibling project's feed sees its own flat host, never ours.
    let (_, other_bearer) = mint(
        &state,
        "p2",
        all_scopes(),
        Resource::Project {
            project_id: "app_2".to_string(),
        },
    )
    .await;
    let (status, body) = roundtrip(
        router_app(&state),
        get("/projects/app_2/requests".to_string(), Some(&other_bearer)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let data = body["data"].as_array().expect("data array");
    assert_eq!(data.len(), 1, "the sibling's own host: {body}");
    let _ = std::fs::remove_file(&log);
}

/// Two environment rows of one project for the same ref (a teardown
/// duplicate; the edge routes the name to one winner) render one flat
/// hostname, so no feed may select those log lines. A sibling project's feed
/// never sees them, and each project still sees its own unambiguous host
/// (including a port in the logged host). Ownership is decided over the whole
/// routed inventory, parked rows included.
#[tokio::test]
async fn requests_feed_drops_a_flat_host_two_environment_rows_render() {
    let (mut state, _, _) = two_apps().await;
    insert_app(&state, "app_dup", "dup-a").await;
    insert_app(&state, "app_sibling", "dup-b").await;
    for (id, app, label, git_ref) in [
        ("env-dup-live", "app_dup", "feat-1", "refs/heads/feat"),
        ("env-dup-parked", "app_dup", "feat-2", "refs/heads/feat"),
        ("env-dup-solo", "app_dup", "solo", "refs/heads/solo"),
        ("env-sibling", "app_sibling", "feat", "refs/heads/feat"),
    ] {
        sqlx::query(
            "INSERT INTO environment \
             (id, app_id, label, kind, git_ref, fleet_bucket, created_at, updated_at) \
             VALUES (?, ?, ?, 'branch', ?, 'b', ?, ?)",
        )
        .bind(id)
        .bind(app)
        .bind(label)
        .bind(git_ref)
        .bind(now_iso())
        .bind(now_iso())
        .execute(&state.pool)
        .await
        .expect("env row");
    }
    let base = state
        .config
        .tenant_bases()
        .first()
        .cloned()
        .expect("tenant base");
    let ambiguous = crate::edge::preview_auth::flat_preview_hostname(
        "dup-a",
        "app_dup",
        "refs/heads/feat",
        &base,
    );
    let solo = crate::edge::preview_auth::flat_preview_hostname(
        "dup-a",
        "app_dup",
        "refs/heads/solo",
        &base,
    );
    let sibling = crate::edge::preview_auth::flat_preview_hostname(
        "dup-b",
        "app_sibling",
        "refs/heads/feat",
        &base,
    );
    assert_ne!(solo, ambiguous);
    assert_ne!(sibling, ambiguous);
    let log = std::env::temp_dir().join(format!(
        "void-requests-duplicate-flat-{}.log",
        crate::models::new_id()
    ));
    let now = chrono::Utc::now().timestamp() as f64;
    let line = |host: &str| {
        serde_json::json!({
            "ts": now,
            "status": 200,
            "duration": 0.012,
            "size": 512,
            "request": {"host": host, "method": "GET", "uri": "/x"},
        })
        .to_string()
            + "\n"
    };
    std::fs::write(
        &log,
        [
            line(&format!("{ambiguous}:9443")),
            line(&format!("{solo}:9443")),
            line(&format!("{sibling}:9443")),
        ]
        .concat(),
    )
    .expect("access log");
    let mut cfg = (*state.config).clone();
    cfg.caddy_access_log = log.display().to_string();
    state.config = std::sync::Arc::new(cfg);

    let (_, dup) = mint(
        &state,
        "p-dup",
        all_scopes(),
        Resource::Project {
            project_id: "app_dup".to_string(),
        },
    )
    .await;
    let (status, body) = roundtrip(
        router_app(&state),
        get("/projects/app_dup/requests".to_string(), Some(&dup)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let data = body["data"].as_array().expect("data array");
    assert_eq!(
        data.len(),
        1,
        "the duplicated host is ambiguous; only the solo host counts: {body}"
    );
    let (_, sibling_bearer) = mint(
        &state,
        "p-sibling",
        all_scopes(),
        Resource::Project {
            project_id: "app_sibling".to_string(),
        },
    )
    .await;
    let (status, body) = roundtrip(
        router_app(&state),
        get(
            "/projects/app_sibling/requests".to_string(),
            Some(&sibling_bearer),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["data"].as_array().map(Vec::len),
        Some(1),
        "the sibling sees its own host only, never the duplicated one: {body}"
    );
    let _ = std::fs::remove_file(&log);
}

/// A tenant slug that spells a preview's flat label owns the host on the
/// edge, so the preview's feed must not claim the requests; the tenant's own
/// feed does.
#[tokio::test]
async fn requests_feed_excludes_a_flat_host_a_tenant_owns() {
    let (mut state, _, _) = two_apps().await;
    let base = state
        .config
        .tenant_bases()
        .first()
        .cloned()
        .expect("tenant base");
    seed_env(&state, "env-own", "feat", "refs/heads/feat").await;
    let flat = crate::edge::preview_auth::flat_preview_hostname(
        "void-test",
        "app_1",
        "refs/heads/feat",
        &base,
    );
    let label = flat
        .strip_suffix(&format!(".{base}"))
        .expect("flat host under the base")
        .to_string();
    // A second tenant whose slug is the flat label: the edge serves it there.
    insert_app(&state, "app_hijack", &label).await;
    let log = std::env::temp_dir().join(format!(
        "void-requests-shadowed-{}.log",
        crate::models::new_id()
    ));
    let line = serde_json::json!({
        "ts": chrono::Utc::now().timestamp() as f64,
        "status": 200,
        "duration": 0.012,
        "size": 512,
        "request": {"host": flat, "method": "GET", "uri": "/x"},
    })
    .to_string()
        + "\n";
    std::fs::write(&log, line).expect("access log");
    let mut cfg = (*state.config).clone();
    cfg.caddy_access_log = log.display().to_string();
    state.config = std::sync::Arc::new(cfg);

    let (_, bearer) = mint(
        &state,
        "p1",
        all_scopes(),
        Resource::Project {
            project_id: "app_1".to_string(),
        },
    )
    .await;
    let (status, body) = roundtrip(
        router_app(&state),
        get("/projects/app_1/requests".to_string(), Some(&bearer)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["data"],
        serde_json::json!([]),
        "the preview never claims a tenant-owned host: {body}"
    );
    let _ = std::fs::remove_file(&log);
}

async fn seed_target(
    state: &AppState,
    target_id: &str,
    kind: &str,
    source_ref: &str,
    serving_deployment_id: Option<&str>,
) {
    sqlx::query(
        "INSERT INTO deployment_target \
         (id, app_id, kind, source_ref, current_generation, serving_deployment_id, created_at, updated_at) \
         VALUES (?, 'app_1', ?, ?, 1, ?, ?, ?)",
    )
    .bind(target_id)
    .bind(kind)
    .bind(source_ref)
    .bind(serving_deployment_id)
    .bind(now_iso())
    .bind(now_iso())
    .execute(&state.pool)
    .await
    .expect("target row");
}

async fn seed_deployment(state: &AppState, deployment_id: &str, target_id: &str) {
    sqlx::query(
        "INSERT INTO target_deployment \
         (id, target_id, generation, sha, intent, status, created_at, updated_at) \
         VALUES (?, ?, 1, 'abc123', 'deploy', 'serving', ?, ?)",
    )
    .bind(deployment_id)
    .bind(target_id)
    .bind(now_iso())
    .bind(now_iso())
    .execute(&state.pool)
    .await
    .expect("deployment row");
}

async fn seed_env(state: &AppState, env_id: &str, label: &str, git_ref: &str) {
    sqlx::query(
        "INSERT INTO environment \
         (id, app_id, label, kind, git_ref, fleet_bucket, created_at, updated_at) \
         VALUES (?, 'app_1', ?, 'branch', ?, 'b', ?, ?)",
    )
    .bind(env_id)
    .bind(label)
    .bind(git_ref)
    .bind(now_iso())
    .bind(now_iso())
    .execute(&state.pool)
    .await
    .expect("env row");
}

/// A production `deploymentId` resolves with a production marker and keeps
/// reading production telemetry.
#[tokio::test]
async fn logs_production_deployment_has_production_marker() {
    let (state, _, _) = two_apps().await;
    let dep = "11111111-1111-1111-1111-111111111111";
    seed_target(&state, "tgt-prod", "production", "production", Some(dep)).await;
    seed_deployment(&state, dep, "tgt-prod").await;
    let (_, bearer) = mint(
        &state,
        "p1",
        all_scopes(),
        Resource::Project {
            project_id: "app_1".to_string(),
        },
    )
    .await;
    let (status, body) = roundtrip(
        router_app(&state),
        get(
            format!("/projects/app_1/logs?deploymentId={dep}"),
            Some(&bearer),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"], serde_json::json!([]));
    assert_eq!(body["deployment"]["id"], serde_json::json!(dep));
    assert_eq!(
        body["deployment"]["target"],
        serde_json::json!("production")
    );
}

/// A preview `deploymentId` resolves with a preview marker and reads the
/// preview's telemetry — never production's.
#[tokio::test]
async fn logs_preview_deployment_has_preview_marker() {
    let (state, _, _) = two_apps().await;
    let dep = "22222222-2222-2222-2222-222222222222";
    seed_env(&state, "env-feat", "feat", "refs/heads/feat").await;
    seed_target(&state, "tgt-prev", "preview", "refs/heads/feat", Some(dep)).await;
    seed_deployment(&state, dep, "tgt-prev").await;
    let (_, bearer) = mint(
        &state,
        "p1",
        all_scopes(),
        Resource::Project {
            project_id: "app_1".to_string(),
        },
    )
    .await;
    let (status, body) = roundtrip(
        router_app(&state),
        get(
            format!("/projects/app_1/logs?deploymentId={dep}"),
            Some(&bearer),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"], serde_json::json!([]));
    assert_eq!(body["deployment"]["id"], serde_json::json!(dep));
    assert_eq!(body["deployment"]["target"], serde_json::json!("preview"));
}

/// A preview `deploymentId` whose storage is already gone reads as empty
/// with its preview marker — never production logs.
#[tokio::test]
async fn logs_preview_deployment_without_storage_is_empty_with_marker() {
    let (state, _, _) = two_apps().await;
    let dep = "33333333-3333-3333-3333-333333333333";
    seed_target(&state, "tgt-gone", "preview", "refs/heads/gone", Some(dep)).await;
    seed_deployment(&state, dep, "tgt-gone").await;
    let (_, bearer) = mint(
        &state,
        "p1",
        all_scopes(),
        Resource::Project {
            project_id: "app_1".to_string(),
        },
    )
    .await;
    let (status, body) = roundtrip(
        router_app(&state),
        get(
            format!("/projects/app_1/logs?deploymentId={dep}"),
            Some(&bearer),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"], serde_json::json!([]));
    assert_eq!(body["deployment"]["target"], serde_json::json!("preview"));
}

/// A deployment id from another project reads as empty, never as that
/// project's logs.
#[tokio::test]
async fn logs_deployment_from_another_project_is_empty() {
    let (state, _, _) = two_apps().await;
    let dep = "44444444-4444-4444-4444-444444444444";
    sqlx::query(
        "INSERT INTO deployment_target \
         (id, app_id, kind, source_ref, current_generation, serving_deployment_id, created_at, updated_at) \
         VALUES ('tgt-other', 'app_2', 'production', 'production', 1, ?, ?, ?)",
    )
    .bind(dep)
    .bind(now_iso())
    .bind(now_iso())
    .execute(&state.pool)
    .await
    .expect("target row");
    seed_deployment(&state, dep, "tgt-other").await;
    let (_, bearer) = mint(
        &state,
        "p1",
        all_scopes(),
        Resource::Project {
            project_id: "app_1".to_string(),
        },
    )
    .await;
    let (status, body) = roundtrip(
        router_app(&state),
        get(
            format!("/projects/app_1/logs?deploymentId={dep}"),
            Some(&bearer),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"], serde_json::json!([]));
    assert_eq!(body.get("deployment"), None);
}

/// Stand-in for the platform node's cohosted proxy: checks the runner's
/// platform token, then answers `/ai/run` with the canned status, headers
/// and body (other actions get a trivial 200). Internal-only headers stay
/// behind; the payload headers the runner forwards are pinned per test.
async fn fake_platform_node(
    status: StatusCode,
    headers: Vec<(&'static str, &'static str)>,
    body: bytes::Bytes,
) -> (u16, tokio::task::JoinHandle<()>) {
    let app = axum::Router::new().route(
        "/ai/{action}",
        axum::routing::post(
            move |axum::extract::Path(action): axum::extract::Path<String>,
                  body_in: axum::body::Bytes| async move {
                let received: serde_json::Value =
                    serde_json::from_slice(&body_in).unwrap_or(serde_json::Value::Null);
                let good = received.get("aiToken").and_then(serde_json::Value::as_str)
                    == Some("test-platform-token")
                    && received
                        .get("projectId")
                        .and_then(serde_json::Value::as_str)
                        == Some("app_1");
                if !good {
                    return (
                        StatusCode::FORBIDDEN,
                        axum::Json(serde_json::json!({ "error": "invalid project token" })),
                    )
                        .into_response();
                }
                if action != "run" {
                    return (
                        StatusCode::OK,
                        axum::Json(serde_json::json!({ "action": action })),
                    )
                        .into_response();
                }
                let mut builder = axum::response::Response::builder().status(status);
                for (name, value) in &headers {
                    builder = builder.header(*name, *value);
                }
                builder
                    .body(axum::body::Body::from(body.clone()))
                    .expect("fake body")
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fake platform");
    let port = listener.local_addr().expect("fake platform addr").port();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (port, server)
}

async fn ai_reader(state: &AppState) -> String {
    let (_, bearer) = mint(
        state,
        "reader",
        vec![Scope::ProjectRead],
        Resource::Project {
            project_id: "app_1".to_string(),
        },
    )
    .await;
    bearer
}

/// Point the runner at the fake platform node: the loopback public base
/// plus the AI operator section (the capability gate) and the sealed
/// platform token row the forward authenticates with.
fn ai_platform_config(state: &mut AppState, port: u16) {
    crate::credentials::cache_operator_token_for_test("platform-proxy", "test-platform-token");
    let config = std::sync::Arc::get_mut(&mut state.config).expect("unique test config");
    config.source_listen_port = port;
    config.void_proxy.ai_base_url = "https://ai.example.com/v1".to_string();
}

#[tokio::test]
async fn ai_http_path_forwards_project_attribution_with_platform_token() {
    let mut state = void_test_state().await;
    insert_app(&state, "app_1", "void-test").await;
    let (port, server) = fake_platform_node(
        StatusCode::OK,
        vec![
            ("content-type", "application/json"),
            ("x-proxy-internal", "dropped"),
        ],
        bytes::Bytes::from_static(b"{\"ok\":true}"),
    )
    .await;
    ai_platform_config(&mut state, port);
    let reader = ai_reader(&state).await;

    let payload = serde_json::json!({
        "inputs": { "prompt": "hi" },
        "model": "@cf/meta/llama-3.3-70b-instruct-fp8-fast",
        "projectId": "app_1",
    });
    let (status, body) = roundtrip(
        router_app(&state),
        post("/ai/run".to_string(), Some(&reader), payload),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, serde_json::json!({ "ok": true }));

    for path in ["/ai/models", "/ai/toMarkdown", "/ai/provider"] {
        // oxlint-disable-next-line no-await-in-loop -- sequential route checks
        let (status, body) = roundtrip(
            router_app(&state),
            post(
                path.to_string(),
                Some(&reader),
                serde_json::json!({ "inputs": {}, "projectId": "app_1" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
    }

    let (status, _) = roundtrip(
        router_app(&state),
        post(
            "/ai/run".to_string(),
            None,
            serde_json::json!({ "inputs": {}, "projectId": "app_1" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    server.abort();
}

#[tokio::test]
async fn ai_http_path_streams_sse_frames_untouched() {
    let mut state = void_test_state().await;
    insert_app(&state, "app_1", "void-test").await;
    let frames = "data: {\"response\": \"he\"}\n\ndata: {\"response\": \"llo\"}\n\n";
    let (port, server) = fake_platform_node(
        StatusCode::OK,
        vec![("content-type", "text/event-stream")],
        bytes::Bytes::from_static(frames.as_bytes()),
    )
    .await;
    ai_platform_config(&mut state, port);
    let reader = ai_reader(&state).await;

    let req = post(
        "/ai/run".to_string(),
        Some(&reader),
        serde_json::json!({
            "inputs": { "prompt": "hi", "stream": true },
            "model": "@cf/meta/llama",
            "projectId": "app_1",
        }),
    );
    let res = router_app(&state).oneshot(req).await.expect("oneshot");
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers().get("content-type").expect("sse type"),
        "text/event-stream"
    );
    let collected = axum::body::to_bytes(res.into_body(), 1024 * 1024)
        .await
        .expect("sse body");
    assert_eq!(collected, bytes::Bytes::from_static(frames.as_bytes()));
    server.abort();
}

#[tokio::test]
async fn ai_http_path_maps_proxy_refusals_verbatim() {
    let mut state = void_test_state().await;
    insert_app(&state, "app_1", "void-test").await;
    let (port, server) = fake_platform_node(
        StatusCode::TOO_MANY_REQUESTS,
        vec![("content-type", "application/json"), ("retry-after", "7")],
        bytes::Bytes::from_static(b"{\"error\":{\"code\":\"usage_limit\",\"resource\":\"ai\"}}"),
    )
    .await;
    ai_platform_config(&mut state, port);
    let reader = ai_reader(&state).await;

    let req = post(
        "/ai/run".to_string(),
        Some(&reader),
        serde_json::json!({ "inputs": {}, "projectId": "app_1" }),
    );
    let res = router_app(&state).oneshot(req).await.expect("oneshot");
    assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(res.headers().get("retry-after").expect("retry"), "7");
    let collected = axum::body::to_bytes(res.into_body(), 1024 * 1024)
        .await
        .expect("refusal body");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&collected).expect("refusal json"),
        serde_json::json!({ "error": { "code": "usage_limit", "resource": "ai" } }),
    );
    server.abort();
}

#[tokio::test]
async fn ai_http_path_rejects_bad_bodies_before_dialing() {
    let mut state = void_test_state().await;
    insert_app(&state, "app_1", "void-test").await;
    // No fake node: validation fires before any proxy request.
    std::sync::Arc::get_mut(&mut state.config)
        .expect("unique test config")
        .void_proxy
        .ai_base_url = "https://ai.example.com/v1".to_string();
    let reader = ai_reader(&state).await;

    let (status, _) = roundtrip(
        router_app(&state),
        post(
            "/ai/run".to_string(),
            Some(&reader),
            serde_json::json!({ "inputs": {} }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn ai_http_path_reports_disabled_capability() {
    let state = void_test_state().await;
    insert_app(&state, "app_1", "void-test").await;
    let (_, reader) = mint(
        &state,
        "reader",
        vec![Scope::ProjectRead],
        Resource::Project {
            project_id: "app_1".to_string(),
        },
    )
    .await;
    let (status, body) = roundtrip(
        router_app(&state),
        post(
            "/ai/run".to_string(),
            Some(&reader),
            serde_json::json!({ "inputs": {}, "projectId": "app_1" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(body["error"], "platform capability unavailable");
    assert_eq!(body["capability"], "ai");
}
