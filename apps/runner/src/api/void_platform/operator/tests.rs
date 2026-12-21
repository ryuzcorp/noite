//! Router-level tests for the operator API core: session elevation and
//! refusals, mutation preview/apply protocol, every core family's shape and
//! validation, authorization refusals, audit events, and the extras-router
//! extension point.

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::routing::{get, post};
use axum::{Extension, Router};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::api::void_platform::auth::LOGIN_GRANT_LABEL;
use crate::authority::{self, NewEntitlement, NewGrant, Resource, Scope};
use crate::models;
use crate::AppState;

use super::{ok_json, OperatorAuth, OperatorBody};

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

async fn operator_test_state() -> (AppState, crate::transfer::fakenode::FakeNode) {
    // Project create/delete publish through the platform node, so the
    // harness carries the hermetic fake (ports pointed at it).
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("memory pool");
    sqlx::raw_sql(include_str!("../../../../schema.sql"))
        .execute(&pool)
        .await
        .expect("base schema");
    crate::deployment_target::store::apply_schema(&pool)
        .await
        .expect("targets schema");
    super::super::schema::apply_schema(&pool)
        .await
        .expect("void schema");
    sqlx::raw_sql("ATTACH DATABASE ':memory:' AS metrics")
        .execute(&pool)
        .await
        .expect("metrics attach");
    sqlx::raw_sql(include_str!("../../../../schema.metrics.sql"))
        .execute(&pool)
        .await
        .expect("metrics schema");
    let node = crate::transfer::fakenode::FakeNode::spawn().await;
    let mut cfg = crate::config::config_for_tests();
    cfg.source_listen_port = node.port();
    cfg.source_internal_port = node.port();
    cfg.work_dir = std::env::temp_dir()
        .join(format!("void-operator-test-{}", models::new_id()))
        .to_string_lossy()
        .into_owned();
    let (tip_tx, _tip_rx) = crate::git::tips::channel();
    let (log_notify, _log_rx) = tokio::sync::watch::channel(0u64);
    let state = AppState {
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
    };
    (state, node)
}

fn app(state: &AppState) -> Router {
    super::router_with_extras(state, Router::new()).with_state(state.clone())
}

fn full_app(state: &AppState) -> Router {
    super::super::router(state).with_state(state.clone())
}

async fn call(app: Router, req: Request<Body>) -> (StatusCode, Value, HeaderMap) {
    let res = app.oneshot(req).await.expect("oneshot");
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = axum::body::to_bytes(res.into_body(), 8 * 1024 * 1024)
        .await
        .expect("body");
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json, headers)
}

fn get_req(uri: &str, token: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder().method("GET").uri(uri);
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    builder.body(Body::empty()).expect("request")
}

fn post_req(uri: &str, token: Option<&str>, body: Value) -> Request<Body> {
    let mut builder = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json");
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    builder.body(Body::from(body.to_string())).expect("request")
}

async fn seed_principal(state: &AppState, id: &str, kind: &str, display: &str) {
    authority::create_principal(&state.pool, id, kind, display)
        .await
        .expect("principal");
}

async fn seed_entitlement(state: &AppState, principal_id: &str, scopes: Vec<Scope>) {
    authority::create_entitlement(
        &state.pool,
        &NewEntitlement {
            principal_id: principal_id.to_string(),
            label: "test".to_string(),
            scopes,
            resource: Resource::Instance,
        },
    )
    .await
    .expect("entitlement");
}

async fn mint_labelled_grant(
    state: &AppState,
    principal_id: &str,
    scopes: Vec<Scope>,
    resource: Resource,
    label: &str,
) -> String {
    let (_, bearer) = authority::create_grant(
        &state.pool,
        &NewGrant {
            principal_id: principal_id.to_string(),
            label: label.to_string(),
            scopes,
            resource,
            expires_at: None,
        },
    )
    .await
    .expect("grant");
    bearer
}

/// The ordinary test API session: a login-labelled Void CLI grant.
async fn mint_grant(
    state: &AppState,
    principal_id: &str,
    scopes: Vec<Scope>,
    resource: Resource,
) -> String {
    mint_labelled_grant(state, principal_id, scopes, resource, LOGIN_GRANT_LABEL).await
}

async fn insert_app(state: &AppState, id: &str, slug: &str, user_id: &str) {
    let now = now_iso();
    sqlx::query(
        "INSERT INTO app (id, slug, name, user_id, subdomain, git_prefix, fleet_bucket, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, 'g', 'b', ?, ?)",
    )
    .bind(id)
    .bind(slug)
    .bind(slug)
    .bind(user_id)
    .bind(format!("{slug}.localhost"))
    .bind(&now)
    .bind(&now)
    .execute(&state.pool)
    .await
    .expect("app row");
}

#[allow(clippy::too_many_arguments)]
async fn seed_deployment(
    state: &AppState,
    app_id: &str,
    dep_id: &str,
    status: &str,
    intent: &str,
    created_at: &str,
    updated_at: &str,
    serving: Option<&str>,
) {
    let target_id = format!("tgt_{app_id}");
    sqlx::query(
        "INSERT OR IGNORE INTO deployment_target \
         (id, app_id, kind, source_ref, current_generation, created_at, updated_at) \
         VALUES (?, ?, 'production', 'production', 0, ?, ?)",
    )
    .bind(&target_id)
    .bind(app_id)
    .bind(created_at)
    .bind(updated_at)
    .execute(&state.pool)
    .await
    .expect("target");
    let generation: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(generation), 0) + 1 FROM target_deployment WHERE target_id = ?",
    )
    .bind(&target_id)
    .fetch_one(&state.pool)
    .await
    .expect("generation");
    sqlx::query(
        "INSERT INTO target_deployment \
         (id, target_id, generation, sha, intent, status, error, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, NULL, ?, ?)",
    )
    .bind(dep_id)
    .bind(&target_id)
    .bind(generation)
    .bind(format!("sha_{dep_id}"))
    .bind(intent)
    .bind(status)
    .bind(created_at)
    .bind(updated_at)
    .execute(&state.pool)
    .await
    .expect("deployment");
    sqlx::query("UPDATE deployment_target SET current_generation = ? WHERE id = ?")
        .bind(generation)
        .bind(&target_id)
        .execute(&state.pool)
        .await
        .expect("target generation");
    if let Some(serving) = serving {
        sqlx::query(
            "UPDATE deployment_target SET serving_deployment_id = ?, serving_sha = ? WHERE id = ?",
        )
        .bind(serving)
        .bind(format!("sha_{serving}"))
        .bind(&target_id)
        .execute(&state.pool)
        .await
        .expect("serving");
    }
}

/// Seed an admin operator principal with instance-admin standing plus an
/// ordinary instance-scoped API session grant, then exchange it for an
/// operator token.
async fn admin_session(state: &AppState) -> String {
    seed_principal(state, "admin", "operator", "root").await;
    seed_entitlement(state, "admin", vec![Scope::InstanceAdmin]).await;
    let api_token = mint_grant(
        state,
        "admin",
        vec![Scope::ProjectRead, Scope::ProjectDeploy],
        Resource::Instance,
    )
    .await;
    let (status, body, _) = call(
        app(state),
        post_req("/operator/v1/session", Some(&api_token), json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["token"].as_str().expect("operator token").to_string()
}

#[tokio::test]
async fn session_elevation_status_refusals_and_logout() {
    let (state, _node) = operator_test_state().await;
    seed_principal(&state, "admin", "operator", "root").await;
    seed_entitlement(&state, "admin", vec![Scope::InstanceAdmin]).await;
    let api_token = mint_grant(
        &state,
        "admin",
        vec![Scope::ProjectRead, Scope::ProjectDeploy],
        Resource::Instance,
    )
    .await;
    let (status, body, headers) = call(
        app(&state),
        post_req("/operator/v1/session", Some(&api_token), json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(headers.get("cache-control").unwrap(), "no-store");
    assert_eq!(headers.get("x-void-operator-api-version").unwrap(), "1");
    assert_eq!(body["apiVersion"], 1);
    assert_eq!(
        body["user"],
        json!({"id": "admin", "login": "root", "role": "admin"})
    );
    let token = body["token"].as_str().expect("token").to_string();
    assert!(token.starts_with("nt_"));
    let expires = body["expiresAt"].as_str().expect("expiresAt");
    assert!(chrono::DateTime::parse_from_rfc3339(expires).is_ok());
    // The route mounted inside the full void_platform router works without
    // passing through the grant middleware.
    let (status, body, _) = call(
        full_app(&state),
        post_req("/operator/v1/session", Some(&api_token), json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let second = body["token"].as_str().unwrap().to_string();
    let (status, body, _) = call(
        full_app(&state),
        get_req("/operator/v1/users", Some(&second)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body, _) = call(app(&state), get_req("/operator/v1/session", Some(&token))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["apiVersion"], 1);
    assert_eq!(body["user"]["login"], "root");
    assert_eq!(body["capabilities"]["images"], false);
    assert_eq!(body["hostedWorkerOperations"], false);

    // Existing operator tokens cannot bootstrap a new elevation.
    let (status, body, _) = call(
        app(&state),
        post_req("/operator/v1/session", Some(&token), json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["error"], "unauthorized");

    // A narrow instance bearer of an admin principal (e.g. an OAuth/MCP
    // token) is not a login session and cannot elevate.
    let narrow_token = mint_labelled_grant(
        &state,
        "admin",
        vec![Scope::ProjectRead],
        Resource::Instance,
        "oauth mcp test",
    )
    .await;
    let (status, body, _) = call(
        app(&state),
        post_req("/operator/v1/session", Some(&narrow_token), json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["error"], "unauthorized");

    // The passkey session path still elevates an admin.
    authority::operator::link_test_identity(&state.pool, "admin").await;
    let (_sid, passkey_token) =
        authority::create_session(&state.pool, "admin", chrono::Utc::now().timestamp_millis())
            .await
            .expect("passkey session");
    let (status, body, _) = call(
        app(&state),
        post_req("/operator/v1/session", Some(&passkey_token), json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["apiVersion"], 1);

    // A non-admin principal gets the CLI's forbidden refusal.
    seed_principal(&state, "plain", "operator", "plain").await;
    let plain_token = mint_grant(
        &state,
        "plain",
        vec![Scope::ProjectRead],
        Resource::Instance,
    )
    .await;
    let (status, body, _) = call(
        app(&state),
        post_req("/operator/v1/session", Some(&plain_token), json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "forbidden");
    assert_eq!(
        body["message"],
        "An active administrator account is required."
    );

    // Refused elevations are audited (operator-token reuse, non-login grant,
    // non-admin principal).
    let refused: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_log \
         WHERE action = 'operator.session.create' AND outcome = 'refused'",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert_eq!(refused, 3);

    // Missing/invalid bearers are 401.
    let (status, _, _) = call(
        app(&state),
        post_req("/operator/v1/session", None, json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body, _) = call(app(&state), get_req("/operator/v1/session", None)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"], "unauthorized");

    let (status, body, _) = call(
        app(&state),
        post_req("/operator/v1/session/logout", Some(&token), json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"ok": true}));
    let (status, _, _) = call(app(&state), get_req("/operator/v1/session", Some(&token))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn bootstrap_grant_with_instance_admin_can_exchange() {
    let (state, _node) = operator_test_state().await;
    seed_principal(&state, "boot", "operator", "boot").await;
    let bootstrap = mint_labelled_grant(
        &state,
        "boot",
        vec![Scope::InstanceAdmin],
        Resource::Instance,
        "bootstrap",
    )
    .await;
    let (status, body, _) = call(
        app(&state),
        post_req("/operator/v1/session", Some(&bootstrap), json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["user"]["id"], "boot");
    assert_eq!(body["user"]["role"], "admin");
}

#[tokio::test]
async fn operator_standing_is_rechecked_per_request_and_exchange() {
    let (state, _node) = operator_test_state().await;
    let token = admin_session(&state).await;
    // Admin-socket `grant revoke` on the entitlement revokes only that row;
    // the elevated operator grant and its session row stay live until expiry.
    let entitlement_id: String = sqlx::query_scalar(
        "SELECT id FROM entitlement WHERE principal_id = 'admin' AND revoked_at IS NULL LIMIT 1",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap();
    let mut conn = state.pool.acquire().await.unwrap();
    authority::revoke_grant_match(&mut conn, &entitlement_id)
        .await
        .expect("admin revoke");
    drop(conn);

    let (status, body, _) = call(app(&state), get_req("/operator/v1/users", Some(&token))).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "forbidden");
    assert_eq!(
        body["message"],
        "An active administrator account is required."
    );

    let login = mint_grant(
        &state,
        "admin",
        vec![Scope::ProjectRead],
        Resource::Instance,
    )
    .await;
    let (status, body, _) = call(
        app(&state),
        post_req("/operator/v1/session", Some(&login), json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "forbidden");
    let refused: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_log \
         WHERE action = 'operator.session.create' AND outcome = 'refused'",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert_eq!(refused, 1);
}

#[tokio::test]
async fn body_validation_pagination_and_unknown_endpoint() {
    let (state, _node) = operator_test_state().await;
    let token = admin_session(&state).await;
    seed_principal(&state, "alice", "operator", "alice@example.com").await;

    let request = Request::builder()
        .method("POST")
        .uri("/operator/v1/session")
        .header("content-type", "text/plain")
        .body(Body::from("{}"))
        .unwrap();
    let (status, body, _) = call(app(&state), request).await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{body}");
    assert_eq!(body["error"], "invalid_content_type");

    let request = Request::builder()
        .method("POST")
        .uri("/operator/v1/users/alice/restore")
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Body::from("{bad"))
        .unwrap();
    let (status, body, _) = call(app(&state), request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_json");

    let request = Request::builder()
        .method("POST")
        .uri("/operator/v1/users/alice/restore")
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Body::from("[]"))
        .unwrap();
    let (status, body, _) = call(app(&state), request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["message"], "The request body must be a JSON object.");

    let (status, body, _) = call(
        app(&state),
        post_req(
            "/operator/v1/users/alice/restore",
            Some(&token),
            json!({"dryRun": "true"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_argument");
    assert_eq!(body["message"], "dryRun must be a boolean.");

    let oversized = "a".repeat(40_000);
    let request = Request::builder()
        .method("POST")
        .uri("/operator/v1/users/alice/restore")
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Body::from(format!("{{\"data\":\"{oversized}\"}}")))
        .unwrap();
    let (status, body, _) = call(app(&state), request).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(body["error"], "body_too_large");

    for query in [
        "page=0",
        "limit=101",
        "page=1x",
        "limit=-1",
        "page=9007199254740992",
    ] {
        let (status, body, _) = call(
            app(&state),
            get_req(&format!("/operator/v1/users?{query}"), Some(&token)),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
        assert_eq!(body["error"], "invalid_argument", "{query}");
    }

    // Unknown endpoints keep the JSON error shape (and need auth).
    let (status, body, _) = call(
        app(&state),
        get_req("/operator/v1/no-such-family", Some(&token)),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"], "not_found");
    assert_eq!(body["message"], "Unknown operator API endpoint.");
    let (status, _, _) = call(app(&state), get_req("/operator/v1/no-such-family", None)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // A preview produces no audit event.
    let (status, _, _) = call(
        app(&state),
        post_req(
            "/operator/v1/users/alice/restore",
            Some(&token),
            json!({"dryRun": true}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body, _) = call(
        app(&state),
        get_req("/operator/v1/system/events", Some(&token)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 0);
}

#[tokio::test]
async fn users_list_show_role_plan_and_last_admin() {
    let (state, _node) = operator_test_state().await;
    let token = admin_session(&state).await;
    seed_principal(&state, "alice", "operator", "alice@example.com").await;
    seed_principal(&state, "svc", "service", "svc").await;

    let (status, body, _) = call(
        app(&state),
        get_req("/operator/v1/users?limit=2", Some(&token)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 3);
    assert_eq!(body["page"], 1);
    assert_eq!(body["limit"], 2);
    assert_eq!(body["totalPages"], 2);
    assert_eq!(body["users"].as_array().unwrap().len(), 2);
    let (status, body, _) = call(
        app(&state),
        get_req("/operator/v1/users?search=alice", Some(&token)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 1);
    assert_eq!(body["users"][0]["id"], "alice");
    assert_eq!(body["users"][0]["login"], "alice@example.com");
    assert_eq!(body["users"][0]["email"], "alice@example.com");
    assert_eq!(body["users"][0]["role"], "user");

    let (status, body, _) = call(
        app(&state),
        get_req("/operator/v1/users/alice", Some(&token)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["user"]["id"], "alice");
    assert_eq!(body["projects"], json!([]));
    assert_eq!(body["deploysToday"], 0);
    assert_eq!(body["usage"]["totalRequests"], 0);
    assert_eq!(body["usage"]["totalBandwidth"], 0);
    let (status, _, _) = call(
        app(&state),
        get_req("/operator/v1/users/missing", Some(&token)),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Promotion: preview first, then apply.
    let (status, body, _) = call(
        app(&state),
        post_req(
            "/operator/v1/users/alice/role",
            Some(&token),
            json!({"role": "admin", "dryRun": true}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["dryRun"], true);
    assert_eq!(body["action"], "user.role");
    assert_eq!(
        body["target"],
        json!({"id": "alice", "login": "alice@example.com"})
    );
    assert_eq!(body["previousRole"], "user");
    assert_eq!(body["role"], "admin");
    assert_eq!(body["changed"], true);
    let (_, body, _) = call(
        app(&state),
        get_req("/operator/v1/users/alice", Some(&token)),
    )
    .await;
    assert_eq!(body["user"]["role"], "user");
    let (status, body, _) = call(
        app(&state),
        post_req(
            "/operator/v1/users/alice/role",
            Some(&token),
            json!({"role": "admin"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["action"], "user.role");
    assert_eq!(body["changed"], true);
    let (_, body, _) = call(
        app(&state),
        get_req("/operator/v1/users/alice", Some(&token)),
    )
    .await;
    assert_eq!(body["user"]["role"], "admin");

    // Demote alice again (admin remains), then the last admin cannot demote.
    let (status, _, _) = call(
        app(&state),
        post_req(
            "/operator/v1/users/alice/role",
            Some(&token),
            json!({"role": "user"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    for dry in [true, false] {
        let (status, body, _) = call(
            app(&state),
            post_req(
                "/operator/v1/users/admin/role",
                Some(&token),
                json!({"role": "user", "dryRun": dry}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "last_admin");
    }
    // Non-operator principals cannot hold instance:admin.
    let (status, body, _) = call(
        app(&state),
        post_req(
            "/operator/v1/users/svc/role",
            Some(&token),
            json!({"role": "admin", "dryRun": true}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body["message"],
        "instance:admin requires an operator principal"
    );
    let (status, body, _) = call(
        app(&state),
        post_req(
            "/operator/v1/users/alice/role",
            Some(&token),
            json!({"role": "owner"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["message"], "Platform role must be user or admin.");

    // Plan: the built-in plan is an idempotent no-op; anything else refuses.
    let (status, body, _) = call(
        app(&state),
        post_req(
            "/operator/v1/users/alice/plan",
            Some(&token),
            json!({"plan": "noite", "dryRun": true}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["action"], "user.plan");
    assert_eq!(body["plan"], "noite");
    let (status, body, _) = call(
        app(&state),
        post_req(
            "/operator/v1/users/alice/plan",
            Some(&token),
            json!({"plan": "noite"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["cleanupComplete"], true);
    let (status, body, _) = call(
        app(&state),
        post_req(
            "/operator/v1/users/alice/plan",
            Some(&token),
            json!({"plan": "pro", "dryRun": true}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(body["error"], "capability_unavailable");

    // Applied mutations wrote operator events and authority audit rows.
    let (status, body, _) = call(
        app(&state),
        get_req("/operator/v1/system/events?limit=10", Some(&token)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["total"].as_u64().unwrap() >= 3);
    let audit_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE action LIKE 'operator.user.%'")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert!(audit_count >= 3);
}

#[tokio::test]
async fn users_suspend_restore_and_delete() {
    let (state, _node) = operator_test_state().await;
    let token = admin_session(&state).await;
    seed_principal(&state, "bob", "operator", "bob").await;
    let bob_grant = mint_grant(&state, "bob", vec![Scope::ProjectRead], Resource::Instance).await;
    insert_app(&state, "app_bob", "bob-app", "bob").await;

    let (status, body, _) = call(
        app(&state),
        post_req(
            "/operator/v1/users/bob/suspend",
            Some(&token),
            json!({"reason": "operator_review", "dryRun": true}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["dryRun"], true);
    assert_eq!(body["action"], "user.suspend");
    assert_eq!(body["reason"], "operator_review");
    assert!(body["effect"]
        .as_str()
        .unwrap()
        .contains("Restore does not bring them back."));
    assert_eq!(
        body["projects"],
        json!([{"id": "app_bob", "slug": "bob-app"}])
    );
    assert!(authority::authenticate(&state.pool, &bob_grant)
        .await
        .unwrap()
        .is_some());

    let (status, body, _) = call(
        app(&state),
        post_req(
            "/operator/v1/users/bob/suspend",
            Some(&token),
            json!({"reason": "operator_review"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["action"], "user.suspend");
    assert!(authority::authenticate(&state.pool, &bob_grant)
        .await
        .unwrap()
        .is_none());
    let (status, body, _) =
        call(app(&state), get_req("/operator/v1/users/bob", Some(&token))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["user"]["suspended_reason"], "operator_review");

    let (status, body, _) = call(
        app(&state),
        post_req(
            "/operator/v1/users/bob/restore",
            Some(&token),
            json!({"dryRun": true}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["action"], "user.restore");
    assert_eq!(body["previousReason"], "operator_review");
    let (status, body, _) = call(
        app(&state),
        post_req("/operator/v1/users/bob/restore", Some(&token), json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["cleanupComplete"], true);
    let (_, body, _) = call(app(&state), get_req("/operator/v1/users/bob", Some(&token))).await;
    assert_eq!(body["user"]["suspended_reason"], Value::Null);

    // Reserved usage reasons are refused before any change.
    let (status, body, _) = call(
        app(&state),
        post_req(
            "/operator/v1/users/bob/suspend",
            Some(&token),
            json!({"reason": "requests_exceeded", "dryRun": true}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["message"]
        .as_str()
        .unwrap()
        .contains("Reserved reason"));

    // Last active admin cannot be suspended, previewed or applied.
    for dry in [true, false] {
        let (status, body, _) = call(
            app(&state),
            post_req(
                "/operator/v1/users/admin/suspend",
                Some(&token),
                json!({"dryRun": dry}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "last_admin");
    }

    // Deletion previews the owned projects and applies teardown + principal
    // removal.
    let (status, body, _) = call(
        app(&state),
        post_req(
            "/operator/v1/users/bob/delete",
            Some(&token),
            json!({"dryRun": true}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["action"], "user.delete");
    assert_eq!(body["target"], json!({"id": "bob", "login": "bob"}));
    assert_eq!(body["deletesAllProjectResources"], true);
    let (status, body, _) = call(
        app(&state),
        post_req("/operator/v1/users/bob/delete", Some(&token), json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["deleted"], true);
    assert_eq!(body["deletedProjects"], json!(["app_bob"]));
    let (status, _, _) = call(app(&state), get_req("/operator/v1/users/bob", Some(&token))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn user_delete_disables_audits_partial_and_rescans() {
    let (state, _node) = operator_test_state().await;
    let token = admin_session(&state).await;
    seed_principal(&state, "bob", "operator", "bob").await;
    let bob_grant = mint_grant(&state, "bob", vec![Scope::ProjectRead], Resource::Instance).await;
    for i in 0..9 {
        insert_app(
            &state,
            &format!("app_bob_{i}"),
            &format!("bob-app-{i}"),
            "bob",
        )
        .await;
    }

    let (status, body, _) = call(
        app(&state),
        post_req("/operator/v1/users/bob/delete", Some(&token), json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "partial_failure");
    assert_eq!(
        body["details"]["deletedProjects"].as_array().unwrap().len(),
        8
    );
    assert_eq!(body["details"]["remainingProjects"], 1);

    // The principal is disabled immediately and its credentials are dead, so
    // no login can create projects behind the teardown.
    let disabled: Option<String> =
        sqlx::query_scalar("SELECT disabled_at FROM principal WHERE id = 'bob'")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert!(disabled.is_some());
    assert!(authority::authenticate(&state.pool, &bob_grant)
        .await
        .unwrap()
        .is_none());
    let apps_left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app WHERE user_id = 'bob'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(apps_left, 1);

    // The revocation transaction wrote its audit row; the partial answer adds
    // a partial-outcome row.
    let ok_rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_log \
         WHERE action = 'operator.user.delete' AND outcome = 'ok'",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert!(ok_rows >= 1);
    let partial_rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_log \
         WHERE action = 'operator.user.delete' AND outcome = 'partial'",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert!(partial_rows >= 1);

    // Re-running completes the remaining project and removes the principal
    // even though it is already disabled.
    let (status, body, _) = call(
        app(&state),
        post_req("/operator/v1/users/bob/delete", Some(&token), json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["deleted"], true);
    assert_eq!(body["deletedProjects"].as_array().unwrap().len(), 1);
    let user_exists: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM principal WHERE id = 'bob'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(user_exists, 0);
    let apps_left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app WHERE user_id = 'bob'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(apps_left, 0);
}

#[tokio::test]
async fn projects_list_show_owner_and_delete_preview() {
    let (state, _node) = operator_test_state().await;
    let token = admin_session(&state).await;
    seed_principal(&state, "alice", "operator", "alice").await;
    insert_app(&state, "app1", "alpha", "admin").await;
    insert_app(&state, "app2", "beta", "alice").await;
    let now = now_iso();
    seed_deployment(
        &state,
        "app1",
        "dep1",
        "serving",
        "upload",
        &now,
        &now,
        Some("dep1"),
    )
    .await;
    sqlx::query(
        "INSERT INTO void_deployment_meta \
         (deployment_id, client_sha, synthetic_sha, manifest_json, artifact_digest, asset_manifest_json, created_at) \
         VALUES ('dep1', 'abc123', 'sha_dep1', ?, 'd', '{}', ?)",
    )
    .bind(json!({"bindings": {"d1": ["DB"], "kv": ["KV"]}}).to_string())
    .bind(&now)
    .execute(&state.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO app_domain (hostname, app_id, status, token, created_at) \
         VALUES ('alpha.example.com', 'app1', 'pending', 't', ?)",
    )
    .bind(&now)
    .execute(&state.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO project_build \
         (id, project_id, source_ref, sha, input_key, status, log, log_truncated, created_at, updated_at) \
         VALUES ('bld1', 'app1', 'refs/heads/main', 'sha1', 'k', 'success', 'ok\\n', 0, ?, ?)",
    )
    .bind(&now)
    .bind(&now)
    .execute(&state.pool)
    .await
    .unwrap();

    let (status, body, _) = call(
        app(&state),
        get_req("/operator/v1/projects?user=admin", Some(&token)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 1);
    let project = &body["projects"][0];
    assert_eq!(project["id"], "app1");
    assert_eq!(project["slug"], "alpha");
    assert_eq!(project["owner_login"], "root");
    assert_eq!(project["active_deployment_id"], "dep1");
    assert_eq!(project["last_deploy_id"], "dep1");
    assert_eq!(project["last_deploy_status"], "live");
    let (status, body, _) = call(
        app(&state),
        get_req("/operator/v1/projects?search=beta", Some(&token)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 1);
    assert_eq!(body["projects"][0]["id"], "app2");

    let (status, body, _) = call(
        app(&state),
        get_req("/operator/v1/projects/app1", Some(&token)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["project"]["id"], "app1");
    assert_eq!(body["deployments"].as_array().unwrap().len(), 1);
    assert_eq!(body["deployments"][0]["id"], "dep1");
    assert_eq!(body["resources"][0]["binding_name"], "DB");
    assert_eq!(body["resources"][1]["type"], "kv");
    assert_eq!(body["domains"][0]["hostname"], "alpha.example.com");
    assert_eq!(body["domains"][0]["status"], "pending");
    assert_eq!(body["builds"][0]["id"], "bld1");
    assert_eq!(body["builds"][0]["status"], "complete");
    assert_eq!(body["owner"]["id"], "admin");
    assert_eq!(body["aiLogging"]["mode"], "off");
    assert_eq!(body["browserRate"]["effective"], 0);
    let (status, _, _) = call(
        app(&state),
        get_req("/operator/v1/projects/missing", Some(&token)),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Ownership transfer: preview, blocker refusal, then apply.
    let (status, body, _) = call(
        app(&state),
        post_req(
            "/operator/v1/projects/app1/owner",
            Some(&token),
            json!({"userId": "alice", "dryRun": true}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["dryRun"], true);
    assert_eq!(body["action"], "project.owner");
    assert_eq!(
        body["target"],
        json!({"id": "app1", "slug": "alpha", "userId": "alice"})
    );
    assert_eq!(body["changed"], true);
    assert_eq!(body["newOwner"]["id"], "alice");
    assert_eq!(body["blockers"], json!([]));
    let (status, body, _) = call(
        app(&state),
        post_req(
            "/operator/v1/projects/app1/owner",
            Some(&token),
            json!({"userId": "missing", "dryRun": true}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body, _) = call(
        app(&state),
        post_req(
            "/operator/v1/projects/app1/owner",
            Some(&token),
            json!({"userId": "missing"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["message"], "User not found");

    let in_flight = now_iso();
    seed_deployment(
        &state,
        "app1",
        "dep_inflight",
        "staging",
        "upload",
        &in_flight,
        &in_flight,
        Some("dep1"),
    )
    .await;
    // The batch project projection picks only the latest deployment per app
    // (window query), not the full deployment history.
    let (status, body, _) = call(
        app(&state),
        get_req("/operator/v1/projects?user=admin", Some(&token)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["projects"][0]["last_deploy_id"], "dep_inflight");
    assert_eq!(body["projects"][0]["last_deploy_status"], "uploading");
    let (status, body, _) = call(
        app(&state),
        post_req(
            "/operator/v1/projects/app1/owner",
            Some(&token),
            json!({"userId": "alice", "dryRun": true}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["blockers"][0]["id"], "dep_inflight");
    assert_eq!(body["blockers"][0]["status"], "uploading");
    let (status, body, _) = call(
        app(&state),
        post_req(
            "/operator/v1/projects/app1/owner",
            Some(&token),
            json!({"userId": "alice"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "ownership_transfer_blocked");
    sqlx::query("UPDATE target_deployment SET status = 'failed' WHERE id = 'dep_inflight'")
        .execute(&state.pool)
        .await
        .unwrap();
    let (status, body, _) = call(
        app(&state),
        post_req(
            "/operator/v1/projects/app1/owner",
            Some(&token),
            json!({"userId": "alice"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["changed"], true);
    assert_eq!(body["convergence"]["routingComplete"], true);
    let owner: String = sqlx::query_scalar("SELECT user_id FROM app WHERE id = 'app1'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(owner, "alice");

    // Delete preview reports the resources/domains and changes nothing.
    let (status, body, _) = call(
        app(&state),
        post_req(
            "/operator/v1/projects/app2/delete",
            Some(&token),
            json!({"dryRun": true}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["dryRun"], true);
    assert_eq!(body["action"], "project.delete");
    assert_eq!(
        body["target"],
        json!({"id": "app2", "slug": "beta", "userId": "alice"})
    );
    assert!(body["resources"].is_array());
    assert!(body["domains"].is_array());
    let exists: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app WHERE id = 'app2'")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(exists, 1);
    let (status, body, _) = call(
        app(&state),
        post_req("/operator/v1/projects/app2/delete", Some(&token), json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["deleted"], true);
}

#[tokio::test]
async fn deployments_list_show_cancel_migrate_and_logs() {
    let (state, _node) = operator_test_state().await;
    let token = admin_session(&state).await;
    insert_app(&state, "app1", "alpha", "admin").await;
    let now_ms = chrono::Utc::now().timestamp_millis();
    let created = chrono::DateTime::from_timestamp_millis(now_ms - 300_000)
        .unwrap()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let updated = now_iso();
    seed_deployment(
        &state,
        "app1",
        "dep_live",
        "serving",
        "upload",
        &created,
        &updated,
        Some("dep_live"),
    )
    .await;
    seed_deployment(
        &state,
        "app1",
        "dep_queued",
        "queued",
        "upload",
        &updated,
        &updated,
        Some("dep_live"),
    )
    .await;
    sqlx::query(
        "INSERT INTO void_deployment_meta \
         (deployment_id, client_sha, synthetic_sha, manifest_json, artifact_digest, asset_manifest_json, created_at) \
         VALUES ('dep_live', 'abc123', 'sha_dep_live', '{\"type\":\"void\"}', 'd', '{}', ?)",
    )
    .bind(&created)
    .execute(&state.pool)
    .await
    .unwrap();

    let (status, body, _) = call(
        app(&state),
        get_req(
            "/operator/v1/deployments?project=alpha&status=live",
            Some(&token),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 1);
    let deployment = &body["deployments"][0];
    assert_eq!(deployment["id"], "dep_live");
    assert_eq!(deployment["status"], "live");
    assert_eq!(deployment["project_id"], "app1");
    assert_eq!(deployment["project_slug"], "alpha");
    assert_eq!(deployment["commit"], "abc123");
    assert_eq!(deployment["active_deployment_id"], "dep_live");
    let (status, body, _) = call(
        app(&state),
        get_req("/operator/v1/deployments?status=unknown", Some(&token)),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["message"], "Unknown deployment status.");

    let (status, body, _) = call(
        app(&state),
        get_req("/operator/v1/deployments/dep_live", Some(&token)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["deployment"]["id"], "dep_live");
    assert_eq!(body["project"]["id"], "app1");
    let (status, _, _) = call(
        app(&state),
        get_req("/operator/v1/deployments/missing", Some(&token)),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, body, _) = call(
        app(&state),
        post_req(
            "/operator/v1/deployments/dep_queued/cancel",
            Some(&token),
            json!({"dryRun": true}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["dryRun"], true);
    assert_eq!(body["action"], "deployment.cancel");
    assert_eq!(body["target"], "dep_queued");
    assert_eq!(body["deployment"]["status"], "pending");
    let (status, body, _) = call(
        app(&state),
        post_req(
            "/operator/v1/deployments/dep_queued/cancel",
            Some(&token),
            json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["deployment"]["status"], "canceled");
    let (status, body, _) = call(
        app(&state),
        post_req(
            "/operator/v1/deployments/dep_live/cancel",
            Some(&token),
            json!({"dryRun": true}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body["message"].as_str().unwrap().contains("while live"));

    let (status, body, _) = call(
        app(&state),
        post_req(
            "/operator/v1/deployments/dep_live/migrate-assets",
            Some(&token),
            json!({"dryRun": true}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{body}");
    assert_eq!(body["error"], "capability_unavailable");

    // Seed two runtime log rows within the attempt window.
    for (offset_s, line) in [(-120_i64, "first line"), (-60_i64, "second line")] {
        let ts_ms = now_ms + offset_s * 1000;
        sqlx::query(
            "INSERT INTO metrics.app_log (app_id, environment_id, ts_us, body) \
             VALUES ('app1', '', ?, ?)",
        )
        .bind(ts_ms * 1000)
        .bind(line)
        .execute(&state.pool)
        .await
        .unwrap();
    }
    let (status, body, _) = call(
        app(&state),
        get_req(
            "/operator/v1/deployments/dep_live/logs?limit=1",
            Some(&token),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let data = body["data"].as_array().unwrap();
    assert_eq!(data.len(), 1, "{body}");
    assert_eq!(data[0]["logs"][0]["message"], "first line");
    assert!(data[0]["ingestedAt"].is_i64());
    assert!(body["nextCursor"].is_string());
    assert!(body["watermark"].is_string());
    let cursor = body["nextCursor"]
        .as_str()
        .unwrap()
        .replace('+', "%2B")
        .replace('/', "%2F")
        .replace('=', "%3D");
    let (status, body, _) = call(
        app(&state),
        get_req(
            &format!("/operator/v1/deployments/dep_live/logs?limit=1&cursor={cursor}"),
            Some(&token),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"].as_array().unwrap().len(), 1);
    assert_eq!(body["data"][0]["logs"][0]["message"], "second line");
    assert_eq!(body["nextCursor"], Value::Null);

    for (query, message) in [
        ("cursor=garbage", "Invalid deployment log cursor."),
        ("limit=-1", "limit must be between 1 and 500."),
        ("after=garbage", "Invalid deployment log follow cursor."),
    ] {
        let (status, body, _) = call(
            app(&state),
            get_req(
                &format!("/operator/v1/deployments/dep_live/logs?{query}"),
                Some(&token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
        assert_eq!(body["message"], message, "{query}");
    }
    let (status, _, _) = call(
        app(&state),
        get_req("/operator/v1/deployments/missing/logs", Some(&token)),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn builds_show_and_logs() {
    let (state, _node) = operator_test_state().await;
    let token = admin_session(&state).await;
    insert_app(&state, "app1", "alpha", "admin").await;
    let now = now_iso();
    sqlx::query(
        "INSERT INTO project_build \
         (id, project_id, source_ref, sha, input_key, status, log, log_truncated, created_at, updated_at, started_at, finished_at) \
         VALUES ('bld1', 'app1', 'refs/heads/main', 'sha1', 'k', 'success', ?, 0, ?, ?, ?, ?)",
    )
    .bind("line1\nline2\nline3\n")
    .bind(&now)
    .bind(&now)
    .bind(&now)
    .bind(&now)
    .execute(&state.pool)
    .await
    .unwrap();

    let (status, body, _) = call(
        app(&state),
        get_req("/operator/v1/builds/bld1", Some(&token)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["build"]["id"], "bld1");
    assert_eq!(body["build"]["project_id"], "app1");
    assert_eq!(body["build"]["status"], "complete");
    assert_eq!(body["build"]["branch"], "main");
    assert_eq!(body["terminal"], true);

    let (status, body, _) = call(
        app(&state),
        get_req(
            "/operator/v1/builds/bld1/logs?since=1&limit=1",
            Some(&token),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["lines"].as_array().unwrap().len(), 1);
    assert_eq!(body["lines"][0]["seq"], 2);
    assert_eq!(body["lines"][0]["line"], "line2");
    assert_eq!(body["lines"][0]["stream"], "stdout");
    assert_eq!(body["lastSeq"], 2);
    assert_eq!(body["hasMore"], true);
    assert_eq!(body["status"], "complete");
    assert_eq!(body["terminal"], true);
    assert_eq!(body["logsComplete"], true);
    assert_eq!(body["external"], Value::Null);

    let (status, body, _) = call(
        app(&state),
        get_req(
            "/operator/v1/builds/bld1/logs?since=2&limit=1",
            Some(&token),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["lines"][0]["seq"], 3);
    assert_eq!(body["lastSeq"], 3);
    assert_eq!(body["hasMore"], false);
    let (status, body, _) = call(
        app(&state),
        get_req("/operator/v1/builds/bld1/logs?since=9", Some(&token)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["lines"], json!([]));
    assert_eq!(body["lastSeq"], 9);

    for (query, message) in [
        ("since=-1", "since must be a nonnegative integer cursor."),
        ("limit=501", "limit must be between 1 and 500."),
    ] {
        let (status, body, _) = call(
            app(&state),
            get_req(
                &format!("/operator/v1/builds/bld1/logs?{query}"),
                Some(&token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
        assert_eq!(body["message"], message);
    }
    let (status, _, _) = call(
        app(&state),
        get_req("/operator/v1/builds/missing", Some(&token)),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn system_overview_health_and_audit_events() {
    let (state, _node) = operator_test_state().await;
    let token = admin_session(&state).await;
    seed_principal(&state, "alice", "operator", "alice").await;
    insert_app(&state, "app1", "alpha", "admin").await;
    let now = now_iso();
    seed_deployment(
        &state,
        "app1",
        "dep1",
        "serving",
        "upload",
        &now,
        &now,
        Some("dep1"),
    )
    .await;

    let (status, body, _) = call(
        app(&state),
        get_req("/operator/v1/system/overview", Some(&token)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["stats"],
        json!({"users": 2, "projects": 1, "deployments": 1})
    );
    assert_eq!(body["projects"].as_array().unwrap().len(), 1);
    assert_eq!(body["deployments"].as_array().unwrap().len(), 1);
    assert_eq!(body["installationId"], Value::Null);
    assert_eq!(body["topProjects"], json!([]));
    assert_eq!(body["capabilities"]["images"], false);
    assert!(body["version"].is_string());
    assert!(body["siteDomain"].is_string());

    let (status, body, _) = call(
        app(&state),
        get_req("/operator/v1/system/health", Some(&token)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let checks = body["checks"].as_array().unwrap();
    assert!(checks
        .iter()
        .any(|check| check["name"] == "api" && check["ok"] == true));
    assert!(checks
        .iter()
        .any(|check| check["name"] == "db" && check["ok"] == true));
    assert!(body["allOk"].is_boolean());

    // Successful mutation records an event with an allowlisted JSON target.
    let (status, _, _) = call(
        app(&state),
        post_req(
            "/operator/v1/users/alice/plan",
            Some(&token),
            json!({"plan": "noite"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // Failed validation is recorded as a failed mutation attempt.
    let (status, _, _) = call(
        app(&state),
        post_req(
            "/operator/v1/users/alice/role",
            Some(&token),
            json!({"role": "nope"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, body, _) = call(
        app(&state),
        get_req("/operator/v1/system/events?limit=10", Some(&token)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 2);
    assert_eq!(body["limit"], 10);
    let events = body["events"].as_array().unwrap();
    assert_eq!(events[0]["action"], "users/alice/role");
    assert_eq!(events[0]["status"], "failed");
    assert_eq!(events[0]["http_status"], 400);
    assert_eq!(events[1]["login"], "root");
    assert_eq!(events[1]["action"], "users/alice/plan");
    assert_eq!(events[1]["status"], "success");
    assert_eq!(events[1]["http_status"], 200);
    let target: Value = serde_json::from_str(events[1]["target"].as_str().unwrap()).unwrap();
    assert_eq!(target, json!({"userId": "alice", "plan": "noite"}));
    let (status, body, _) = call(
        app(&state),
        get_req("/operator/v1/system/events?limit=101", Some(&token)),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_argument");
}

#[tokio::test]
async fn every_route_requires_an_operator_token_and_extras_mount_in_chain() {
    let (state, _node) = operator_test_state().await;
    seed_principal(&state, "admin", "operator", "root").await;
    seed_entitlement(&state, "admin", vec![Scope::InstanceAdmin]).await;
    let api_token = mint_grant(
        &state,
        "admin",
        vec![Scope::ProjectRead],
        Resource::Instance,
    )
    .await;
    // An API bearer (even of an admin) is not an operator session token.
    let routes = [
        ("GET", "/operator/v1/session"),
        ("GET", "/operator/v1/users"),
        ("GET", "/operator/v1/users/admin"),
        ("GET", "/operator/v1/projects"),
        ("GET", "/operator/v1/deployments"),
        ("GET", "/operator/v1/builds/b1"),
        ("GET", "/operator/v1/system/overview"),
        ("GET", "/operator/v1/system/health"),
        ("GET", "/operator/v1/system/events"),
    ];
    for (method, path) in routes {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty())
            .unwrap();
        let (status, body, headers) = call(app(&state), request).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
        assert_eq!(body["error"], "unauthorized", "{method} {path}");
        assert_eq!(headers.get("cache-control").unwrap(), "no-store");
        let (status, _, _) = call(app(&state), get_req(path, Some(&api_token))).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "api bearer {method} {path}"
        );
    }
    for (path, body) in [
        ("/operator/v1/session/logout", json!({})),
        ("/operator/v1/users/admin/role", json!({"role": "admin"})),
        ("/operator/v1/users/admin/suspend", json!({})),
        ("/operator/v1/users/admin/delete", json!({})),
        ("/operator/v1/projects/app1/delete", json!({})),
        ("/operator/v1/projects/app1/owner", json!({"userId": "x"})),
        ("/operator/v1/deployments/d1/cancel", json!({})),
        ("/operator/v1/deployments/d1/migrate-assets", json!({})),
    ] {
        let (status, body, _) = call(app(&state), post_req(path, None, body.clone())).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
        assert_eq!(body["error"], "unauthorized", "{path}");
    }

    // Extension point: an extras router mounts inside the exact same auth /
    // body / audit chain, including POST body delivery.
    async fn extra_handler(Extension(auth): Extension<OperatorAuth>) -> axum::response::Response {
        ok_json(json!({"ok": true, "login": auth.login}))
    }
    async fn extra_post_handler(
        Extension(auth): Extension<OperatorAuth>,
        Extension(body): Extension<OperatorBody>,
    ) -> axum::response::Response {
        ok_json(json!({
            "ok": true,
            "login": auth.login,
            "value": body.0.get("value").cloned().unwrap_or(Value::Null),
        }))
    }
    let extras = Router::new()
        .route("/operator/v1/test-extra", get(extra_handler))
        .route("/operator/v1/test-extra-post", post(extra_post_handler));
    let custom = super::router_with_extras(&state, extras).with_state(state.clone());
    let (status, _, _) = call(custom.clone(), get_req("/operator/v1/test-extra", None)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body, _) = call(
        custom.clone(),
        post_req(
            "/operator/v1/test-extra-post",
            None,
            json!({"value": "unauthenticated"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["error"], "unauthorized");
    let (status, body, _) = call(
        app(&state),
        post_req("/operator/v1/session", Some(&api_token), json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let token = body["token"].as_str().unwrap().to_string();
    let (status, body, _) = call(
        custom.clone(),
        get_req("/operator/v1/test-extra", Some(&token)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["login"], "root");
    let (status, body, _) = call(
        custom,
        post_req(
            "/operator/v1/test-extra-post",
            Some(&token),
            json!({"value": "delivered"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["login"], "root");
    assert_eq!(body["value"], "delivered");
}
