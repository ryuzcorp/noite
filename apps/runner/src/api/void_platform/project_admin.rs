//! Feature flags on the Void surface.
//!
//! `void flags set <key> <value> [--replace-definition]` calls
//! `PUT /projects/:id/flags/:key` with `{ value, replaceDefinition }` and
//! expects `{ ok: true, key, value }` (`packages/void/src/cli/client.ts:2208-2227`,
//! `cli/flags.ts:28-45`). Noite/Cello has no Flagship binding or flag store,
//! and the deploy manifest refuses `bindings.flagship`; discovery and
//! `/capabilities` keep `flagship: false` so `void deploy` with flags is
//! refused client-side with the upgrade sentence. The route itself still
//! answers the CLI's structured 501 capability refusal instead of a raw
//! axum 404 (which surfaces as an unparsed CLI error).
//!
//! The project is resolved through the shared `app_scoped` resolver first,
//! so a foreign/missing project gets the same 403 (scope before existence)
//! and a read-only grant cannot even probe the refusal.

use axum::{
    extract::{Extension, Path, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};

use crate::{
    authority::{Access, Scope},
    AppState,
};

use super::projects::app_scoped;

const FLAG_REFUSAL: &str =
    "This Void platform does not support feature flags; no Flagship binding is available.";

/// `PUT /projects/:id/flags/:key`: a loud, structured capability refusal.
/// The request body is intentionally not extracted and no value is stored:
/// the CLI only treats an `{ok:true,key,value}` answer as success.
pub async fn set_flag_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((id, _key)): Path<(String, String)>,
) -> impl IntoResponse {
    if let Err(res) = app_scoped(&state.pool, &access, Scope::ProjectDeploy, &id).await {
        return res;
    }
    (
        StatusCode::NOT_IMPLEMENTED,
        Json(serde_json::json!({
            "error": "platform capability unavailable",
            "capability": "flagship",
            "message": FLAG_REFUSAL,
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::super::{public_router, router as void_router};
    use super::*;
    use crate::authority::{NewGrant, Resource};
    use axum::body::Body;
    use axum::http::Request;
    use serde_json::json;
    use tower::ServiceExt;

    fn now_iso() -> String {
        chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    async fn test_state() -> (AppState, crate::transfer::fakenode::FakeNode) {
        // Project create/delete publish through the platform node, so the
        // harness carries the hermetic fake (ports pointed at it).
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
        super::super::schema::apply_schema(&pool)
            .await
            .expect("void schema");
        let node = crate::transfer::fakenode::FakeNode::spawn().await;
        let mut cfg = crate::config::config_for_tests();
        cfg.source_listen_port = node.port();
        cfg.source_internal_port = node.port();
        cfg.work_dir = std::env::temp_dir()
            .join(format!("void-admin-test-{}", crate::models::new_id()))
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
        insert_app(&state, "app_1", "void-test").await;
        insert_app(&state, "app_2", "void-other").await;
        (state, node)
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

    async fn mark_void(state: &AppState, id: &str) {
        sqlx::query("INSERT INTO void_project (app_id, created_at) VALUES (?, ?)")
            .bind(id)
            .bind(now_iso())
            .execute(&state.pool)
            .await
            .expect("void marker");
    }

    async fn mint(
        state: &AppState,
        principal: &str,
        scopes: Vec<Scope>,
        resource: Resource,
    ) -> String {
        sqlx::query("INSERT OR IGNORE INTO principal (id, created_at) VALUES (?, ?)")
            .bind(principal)
            .bind(now_iso())
            .execute(&state.pool)
            .await
            .expect("principal");
        let (_, bearer) = crate::authority::create_grant(
            &state.pool,
            &NewGrant {
                principal_id: principal.to_string(),
                label: "test".to_string(),
                scopes,
                resource,
                expires_at: None,
            },
        )
        .await
        .expect("mint grant");
        bearer
    }

    fn router_app(state: &AppState) -> axum::Router {
        public_router()
            .merge(void_router(state))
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

    fn request(
        method: &str,
        uri: &str,
        token: &str,
        body: Option<serde_json::Value>,
    ) -> Request<Body> {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {token}"));
        match body {
            Some(body) => {
                builder = builder.header("content-type", "application/json");
                builder.body(Body::from(body.to_string())).expect("request")
            }
            None => builder.body(Body::empty()).expect("request"),
        }
    }

    #[tokio::test]
    async fn flag_set_refusal_and_scopes() {
        let (state, _node) = test_state().await;
        let deployer = mint(
            &state,
            "deployer",
            vec![Scope::ProjectRead, Scope::ProjectDeploy],
            Resource::Project {
                project_id: "app_1".to_string(),
            },
        )
        .await;
        let reader = mint(
            &state,
            "reader",
            vec![Scope::ProjectRead],
            Resource::Project {
                project_id: "app_1".to_string(),
            },
        )
        .await;

        // Foreign and missing projects refuse identically with 403.
        for id in ["app_2", "missing"] {
            let (status, body) = roundtrip(
                router_app(&state),
                request(
                    "PUT",
                    &format!("/projects/{id}/flags/checkout"),
                    &deployer,
                    Some(json!({ "value": true })),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "project {id}");
            assert_eq!(body["error"], json!("forbidden"));
        }
        // Read-only grants cannot reach the mutating refusal.
        let (status, _) = roundtrip(
            router_app(&state),
            request(
                "PUT",
                "/projects/app_1/flags/checkout",
                &reader,
                Some(json!({ "value": true })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Deploy-scoped grant gets the structured 501 capability refusal.
        let (status, body) = roundtrip(
            router_app(&state),
            request(
                "PUT",
                "/projects/app_1/flags/checkout",
                &deployer,
                Some(json!({ "value": true, "replaceDefinition": false })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
        assert_eq!(body["error"], json!("platform capability unavailable"));
        assert_eq!(body["capability"], json!("flagship"));
        assert!(
            body["message"]
                .as_str()
                .is_some_and(|message| !message.is_empty()),
            "{body}"
        );
        // The refusal matches the shared stub capability envelope.
        let (stub_status, stub_body) = roundtrip(
            router_app(&state),
            Request::builder()
                .method("GET")
                .uri("/projects/app_1/email/usage")
                .header("authorization", format!("Bearer {deployer}"))
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(stub_status, StatusCode::NOT_IMPLEMENTED);
        assert_eq!(body["error"], stub_body["error"]);
    }

    #[tokio::test]
    async fn project_delete_requires_instance_projects_grant_and_void_marker() {
        let (state, _node) = test_state().await;
        let project_deployer = mint(
            &state,
            "proj",
            vec![Scope::ProjectRead, Scope::ProjectDeploy],
            Resource::Project {
                project_id: "app_1".to_string(),
            },
        )
        .await;
        let reader = mint(
            &state,
            "reader",
            vec![Scope::ProjectRead],
            Resource::Instance,
        )
        .await;
        let deploy_only = mint(
            &state,
            "deploy-only",
            vec![Scope::ProjectRead, Scope::ProjectDeploy],
            Resource::Instance,
        )
        .await;
        let human = mint(
            &state,
            "human",
            vec![
                Scope::ProjectRead,
                Scope::ProjectDeploy,
                Scope::ProjectPreview,
                Scope::ProjectReplay,
                Scope::ProjectDataRead,
                Scope::ProjectDataWrite,
                Scope::InstanceProjects,
                Scope::InstanceDomains,
            ],
            Resource::Instance,
        )
        .await;

        // Project-scoped CI tokens and read-only instance grants cannot
        // delete projects, even their own.
        for (token, label) in [(&project_deployer, "project token"), (&reader, "reader")] {
            let (status, body) = roundtrip(
                router_app(&state),
                request("DELETE", "/projects/app_1", token, None),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{label}");
            assert_eq!(body["error"], json!("forbidden"));
        }

        // The human login grant still cannot delete a git-sourced app that
        // the Void contract never created.
        let (status, body) = roundtrip(
            router_app(&state),
            request("DELETE", "/projects/app_1", &human, None),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(crate::db::get_app(&state.pool, "app_1")
            .await
            .expect("read")
            .is_some());

        // Once created through the Void contract, an instance grant without
        // `instance:projects` is still refused (runner API parity), and the human
        // login grant deletes it.
        mark_void(&state, "app_1").await;
        let (status, body) = roundtrip(
            router_app(&state),
            request("DELETE", "/projects/app_1", &deploy_only, None),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(crate::db::get_app(&state.pool, "app_1")
            .await
            .expect("read")
            .is_some());
        let (status, deleted) = roundtrip(
            router_app(&state),
            request("DELETE", "/projects/app_1", &human, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{deleted}");
        assert_eq!(deleted["ok"], json!(true));
        assert_eq!(deleted["id"], json!("app_1"));
        assert_eq!(deleted["slug"], json!("void-test"));
        assert!(crate::db::get_app(&state.pool, "app_1")
            .await
            .expect("read")
            .is_none());
        let audit: Option<(String, String)> = sqlx::query_as(
            "SELECT action, outcome FROM audit_log WHERE action = 'void.project.delete' ORDER BY rowid DESC LIMIT 1",
        )
        .fetch_optional(&state.pool)
        .await
        .expect("audit read");
        assert_eq!(
            audit,
            Some(("void.project.delete".to_string(), "ok".to_string()))
        );

        // A project-scoped grant is still refused a foreign or missing id
        // before existence is disclosed.
        let (status, _) = roundtrip(
            router_app(&state),
            request("DELETE", "/projects/app_2", &project_deployer, None),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
}
