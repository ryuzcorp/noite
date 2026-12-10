//! `/v2/projects/{id}/quiesce` and `/resume` (stack spec §7): the narrow
//! service-plane surface a mover uses to fence a project's source, and to
//! restore it on rollback.
//!
//! Both routes live under the parent `/v2` router's scoped-grant middleware
//! (`Access` is in `Extension` before these run). The service enforces
//! `instance:state` on an instance-scoped grant; a project grant carrying the
//! scope authorizes nothing.

use axum::{
    extract::{Path, State},
    response::{IntoResponse, Response},
    routing::post,
    Extension, Json, Router,
};
use serde::Deserialize;

use crate::authority::Access;
use crate::service::fence::{self, FenceReceipt, QuiesceOutcome, ResumeReceipt};
use crate::AppState;

/// `POST …/quiesce` body. The key is the mover's stable operation identity:
/// retries with the same key reconcile one fence.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct QuiesceBody {
    /// Stable idempotency key (1..=200 chars). A different key while a fence
    /// is active is a 409.
    pub idempotency_key: String,
}

/// `POST …/resume` body. Only the exact active fence id releases the hold.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ResumeBody {
    /// The `fenceId` the quiesce returned.
    pub fence_id: String,
}

/// v2 route table for this module (merged by the parent `/v2` router).
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v2/projects/{project_id}/quiesce", post(quiesce_handler))
        .route("/v2/projects/{project_id}/resume", post(resume_handler))
}

/// OpenAPI surface of this module.
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(quiesce_handler, resume_handler),
    components(schemas(QuiesceBody, ResumeBody, FenceReceipt, ResumeReceipt))
)]
pub(super) struct FenceApi;

fn quiesce_response(outcome: QuiesceOutcome) -> Response {
    match outcome {
        QuiesceOutcome::Quiesced(receipt) => {
            (axum::http::StatusCode::OK, Json(receipt)).into_response()
        }
        QuiesceOutcome::Incomplete(receipt) => {
            (axum::http::StatusCode::CONFLICT, Json(receipt)).into_response()
        }
        QuiesceOutcome::Pending(receipt) => {
            (axum::http::StatusCode::ACCEPTED, Json(receipt)).into_response()
        }
    }
}

#[utoipa::path(
    post,
    path = "/v2/projects/{project_id}/quiesce",
    params(("project_id" = String, Path, description = "Project id")),
    request_body = QuiesceBody,
    responses(
        (status = 200, description = "Source fenced and the stop certified", body = FenceReceipt),
        (status = 202, description = "Fence applied; a deploy or process is still converging", body = FenceReceipt),
        (status = 409, description = "Fence applied but not certifiable, or a conflicting fence is active", body = FenceReceipt)
    ),
    security(("grant" = []))
)]
async fn quiesce_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Json(body): Json<QuiesceBody>,
) -> Response {
    match fence::quiesce(&state, &access, &project_id, &body.idempotency_key).await {
        Ok(outcome) => quiesce_response(outcome),
        Err(error) => error.into_response(),
    }
}

#[utoipa::path(
    post,
    path = "/v2/projects/{project_id}/resume",
    params(("project_id" = String, Path, description = "Project id")),
    request_body = ResumeBody,
    responses(
        (status = 200, description = "Fence released; the prior edge state and desired intent restored", body = ResumeReceipt),
        (status = 409, description = "No active fence, or the fence id does not match")
    ),
    security(("grant" = []))
)]
async fn resume_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Json(body): Json<ResumeBody>,
) -> Response {
    match fence::resume(&state, &access, &project_id, &body.fence_id).await {
        Ok(receipt) => (axum::http::StatusCode::OK, Json(receipt)).into_response(),
        Err(error) => error.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use crate::api::tests::Harness;
    use crate::authority::grants::{create_grant, NewGrant};
    use crate::authority::Resource;
    use crate::models::{new_id, DesiredState};
    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use serde_json::{json, Value};
    use tower::ServiceExt;

    async fn instance_grant(pool: &sqlx::SqlitePool, scopes: &[crate::authority::Scope]) -> String {
        let principal = new_id();
        crate::authority::create_principal(pool, &principal, "operator", "test")
            .await
            .expect("principal");
        let (_, bearer) = create_grant(
            pool,
            &NewGrant {
                principal_id: principal,
                label: "test".into(),
                scopes: scopes.to_vec(),
                resource: Resource::Instance,
                expires_at: None,
            },
        )
        .await
        .expect("mint grant");
        bearer
    }

    async fn rogue_project_grant(
        pool: &sqlx::SqlitePool,
        project: &str,
        scope: crate::authority::Scope,
    ) -> String {
        let token = crate::authority::mint_bearer();
        let now = crate::models::now_iso();
        sqlx::query(
            "INSERT OR IGNORE INTO principal (id, kind, created_at) VALUES ('rogue', 'agent', ?)",
        )
        .bind(&now)
        .execute(pool)
        .await
        .expect("principal");
        sqlx::query(
            "INSERT INTO grant (id, principal_id, label, token_digest, scopes, resource_type, \
             project_id, created_at) VALUES (?, 'rogue', 'rogue', ?, ?, 'project', ?, ?)",
        )
        .bind(new_id())
        .bind(crate::authority::bearer_digest(&token))
        .bind(format!("[\"{}\"]", scope.as_str()))
        .bind(project)
        .bind(now)
        .execute(pool)
        .await
        .expect("rogue grant");
        token
    }

    async fn http(
        h: &Harness,
        method: &str,
        path: &str,
        bearer: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        http_router(h.router.clone(), method, path, bearer, body).await
    }

    async fn http_router(
        router: axum::Router,
        method: &str,
        path: &str,
        bearer: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(path);
        if let Some(token) = bearer {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let body = match body {
            Some(value) => {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
                Body::from(value.to_string())
            }
            None => Body::empty(),
        };
        let res = router
            .oneshot(builder.body(body).expect("request"))
            .await
            .expect("router call");
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .expect("body");
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    fn quiesce_path(id: &str) -> String {
        format!("/v2/projects/{id}/quiesce")
    }
    fn resume_path(id: &str) -> String {
        format!("/v2/projects/{id}/resume")
    }

    #[tokio::test]
    async fn quiesce_grant_is_instance_state_only() {
        let h = Harness::new().await;
        let a = h.seed_app("fence-grant-a").await;

        let (status, _) = http(
            &h,
            "POST",
            &quiesce_path(&a.id),
            None,
            Some(json!({"idempotencyKey":"k"})),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // A project-scoped grant smuggling the instance scope authorizes
        // nothing.
        let rogue =
            rogue_project_grant(&h.state.pool, &a.id, crate::authority::Scope::InstanceState).await;
        let (status, _) = http(
            &h,
            "POST",
            &quiesce_path(&a.id),
            Some(&rogue),
            Some(json!({"idempotencyKey":"k"})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // An instance grant without the scope is refused too.
        let reader = instance_grant(&h.state.pool, &[crate::authority::Scope::ProjectRead]).await;
        let (status, _) = http(
            &h,
            "POST",
            &quiesce_path(&a.id),
            Some(&reader),
            Some(json!({"idempotencyKey":"k"})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // `instance:state` on an instance grant starts the fence. No fleet is
        // running in the harness, so the honest answer is the fail-closed 409
        // (process absence is not a certificate), never a 200.
        let state = instance_grant(&h.state.pool, &[crate::authority::Scope::InstanceState]).await;
        let (status, body) = http(
            &h,
            "POST",
            &quiesce_path(&a.id),
            Some(&state),
            Some(json!({"idempotencyKey":"k"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["state"], "quiescing");
        assert_eq!(body["code"], "fence_incomplete");
        assert_eq!(body["process"], "absent");
        assert_eq!(body["durability"], "unverified");
        h.finish().await;
    }

    #[tokio::test]
    async fn cross_project_fence_ids_never_cross() {
        let h = Harness::new().await;
        let a = h.seed_app("fence-cross-a").await;
        let b = h.seed_app("fence-cross-b").await;
        let admin = instance_grant(&h.state.pool, &[crate::authority::Scope::InstanceAdmin]).await;

        let (status, body) = http(
            &h,
            "POST",
            &quiesce_path(&a.id),
            Some(&admin),
            Some(json!({"idempotencyKey":"a-1"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let a_fence = body["fenceId"].as_str().expect("fence id").to_string();

        // A project-scoped grant on B cannot even reach B's resume.
        let b_project =
            rogue_project_grant(&h.state.pool, &b.id, crate::authority::Scope::InstanceState).await;
        let (status, _) = http(
            &h,
            "POST",
            &resume_path(&b.id),
            Some(&b_project),
            Some(json!({"fenceId": a_fence})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // An instance grant can resume B, but A's fence id does not match.
        let (status, body) = http(
            &h,
            "POST",
            &resume_path(&b.id),
            Some(&admin),
            Some(json!({"fenceId": a_fence})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "no_fence");

        // B has its own fence; A still does. Resuming A with B's id fails.
        let (status, body) = http(
            &h,
            "POST",
            &quiesce_path(&b.id),
            Some(&admin),
            Some(json!({"idempotencyKey":"b-1"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let b_fence = body["fenceId"].as_str().expect("fence id").to_string();
        assert_ne!(a_fence, b_fence);
        let (status, body) = http(
            &h,
            "POST",
            &resume_path(&a.id),
            Some(&admin),
            Some(json!({"fenceId": b_fence})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "fence_mismatch");

        // The exact fence releases A.
        let (status, body) = http(
            &h,
            "POST",
            &resume_path(&a.id),
            Some(&admin),
            Some(json!({"fenceId": a_fence})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["replay"], false);
    }

    #[tokio::test]
    async fn quiesce_retries_by_key_and_conflicts_on_another() {
        let h = Harness::new().await;
        let a = h.seed_app("fence-key-a").await;
        let b = h.seed_app("fence-key-b").await;
        let admin = instance_grant(&h.state.pool, &[crate::authority::Scope::InstanceAdmin]).await;

        let (s1, b1) = http(
            &h,
            "POST",
            &quiesce_path(&a.id),
            Some(&admin),
            Some(json!({"idempotencyKey":"run-1"})),
        )
        .await;
        let (s2, b2) = http(
            &h,
            "POST",
            &quiesce_path(&a.id),
            Some(&admin),
            Some(json!({"idempotencyKey":"run-1"})),
        )
        .await;
        assert_eq!(s1, StatusCode::CONFLICT);
        assert_eq!(s2, StatusCode::CONFLICT);
        assert_eq!(b1["fenceId"], b2["fenceId"]);

        let (status, body) = http(
            &h,
            "POST",
            &quiesce_path(&a.id),
            Some(&admin),
            Some(json!({"idempotencyKey":"run-2"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "fence_conflict");

        // The same key is scoped to its project: B creates its own fence.
        let (status, body) = http(
            &h,
            "POST",
            &quiesce_path(&b.id),
            Some(&admin),
            Some(json!({"idempotencyKey":"run-1"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_ne!(body["fenceId"], b1["fenceId"]);

        let (status, _) = http(
            &h,
            "POST",
            &quiesce_path(&a.id),
            Some(&admin),
            Some(json!({"idempotencyKey":""})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn fence_holds_every_writer_and_resume_restores_the_snapshot() {
        let h = Harness::new().await;
        let app = h.seed_app("fence-writers").await;
        crate::db::set_project_state(&h.state.pool, &app.id, "sleeping", "test")
            .await
            .expect("prior state");
        let admin = instance_grant(&h.state.pool, &[crate::authority::Scope::InstanceAdmin]).await;

        let (status, body) = http(
            &h,
            "POST",
            &quiesce_path(&app.id),
            Some(&admin),
            Some(json!({"idempotencyKey":"w-1"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let fence_id = body["fenceId"].as_str().expect("fence").to_string();
        assert_eq!(body["priorState"], "sleeping");
        assert_eq!(body["priorDesired"], "running");

        // The durable consequences.
        assert_eq!(
            crate::db::get_project_state(&h.state.pool, &app.id)
                .await
                .unwrap(),
            "held"
        );
        assert_eq!(
            crate::db::get_app(&h.state.pool, &app.id)
                .await
                .unwrap()
                .unwrap()
                .desired(),
            DesiredState::Stopped
        );

        // State, desired intent, deploy, commit, look token, D1 write, R2 put.
        let (status, body) = http(
            &h,
            "PUT",
            &format!("/v2/projects/{}/state", app.id),
            Some(&admin),
            Some(json!({"state":"active"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "project_quiesced");

        let (status, body) = http(
            &h,
            "PATCH",
            &format!("/v2/projects/{}/settings", app.id),
            Some(&admin),
            Some(json!({"desiredState":"running"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "project_quiesced");

        let (status, body) = http(
            &h,
            "POST",
            &format!("/v2/projects/{}/deployments", app.id),
            Some(&admin),
            Some(json!({"sha":"0123456789abcdef0123456789abcdef01234567"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "project_quiesced");

        let (status, body) = http(
            &h,
            "POST",
            &format!("/v2/projects/{}/commits", app.id),
            Some(&admin),
            Some(json!({"message":"x","author":{"name":"T","email":"t@example.com"},"puts":[{"path":"a.txt","text":"x"}]})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "project_quiesced");

        let (status, body) = http(
            &h,
            "POST",
            &format!("/v2/projects/{}/look-tokens", app.id),
            Some(&admin),
            Some(json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "project_quiesced");

        let (status, body) = http(
            &h,
            "POST",
            &format!("/v2/projects/{}/data/d1/db/write", app.id),
            Some(&admin),
            Some(json!({"table":"t","op":"insert","values":{}})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "project_quiesced");

        let (status, _) = http(
            &h,
            "PUT",
            &format!("/v2/projects/{}/data/r2/b/object?key=k", app.id),
            Some(&admin),
            Some(json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);

        // Rename moves the source prefixes and delete purges them: both are
        // source writers and are refused.
        let (status, _) = h
            .rest(
                "POST",
                &format!("/v1/apps/{}/rename", app.id),
                Some(json!({"name":"Moved"})),
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (status, _) = h
            .rest("DELETE", &format!("/v1/apps/{}", app.id), None)
            .await;
        assert_eq!(status, StatusCode::CONFLICT);

        // The edge wake refuses rather than spawning behind the fence.
        let res = h
            .router
            .clone()
            .oneshot(
                Request::get("/v1/edge/wake")
                    .header("host", format!("{}.localhost", app.slug))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("wake");
        assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);

        // Exact-fence resume restores both captured values; a replay is safe.
        let (status, body) = http(
            &h,
            "POST",
            &resume_path(&app.id),
            Some(&admin),
            Some(json!({"fenceId": fence_id})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["restoredState"], "sleeping");
        assert_eq!(body["restoredDesired"], "running");
        assert_eq!(body["replay"], false);
        assert_eq!(
            crate::db::get_project_state(&h.state.pool, &app.id)
                .await
                .unwrap(),
            "sleeping"
        );
        assert_eq!(
            crate::db::get_app(&h.state.pool, &app.id)
                .await
                .unwrap()
                .unwrap()
                .desired(),
            DesiredState::Running
        );
        let (status, body) = http(
            &h,
            "POST",
            &resume_path(&app.id),
            Some(&admin),
            Some(json!({"fenceId": fence_id})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["replay"], true);

        // Admission is open again.
        let (status, _) = http(
            &h,
            "PUT",
            &format!("/v2/projects/{}/state", app.id),
            Some(&admin),
            Some(json!({"state":"active"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        h.finish().await;
    }

    #[tokio::test]
    async fn a_new_key_after_resume_starts_a_fresh_fence_over_http() {
        let h = Harness::new().await;
        let app = h.seed_app("fence-refence").await;
        let admin = instance_grant(&h.state.pool, &[crate::authority::Scope::InstanceAdmin]).await;
        let (status, body) = http(
            &h,
            "POST",
            &quiesce_path(&app.id),
            Some(&admin),
            Some(json!({"idempotencyKey":"old-key"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let old = body["fenceId"].as_str().unwrap().to_string();
        let (status, _) = http(
            &h,
            "POST",
            &resume_path(&app.id),
            Some(&admin),
            Some(json!({"fenceId": old})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // The released run's key does not silently start another fence.
        let (status, body) = http(
            &h,
            "POST",
            &quiesce_path(&app.id),
            Some(&admin),
            Some(json!({"idempotencyKey":"old-key"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "fence_conflict");

        // A new operation gets a new fence and the restored lifecycle as its
        // prior snapshot.
        let (status, body) = http(
            &h,
            "POST",
            &quiesce_path(&app.id),
            Some(&admin),
            Some(json!({"idempotencyKey":"new-key"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_ne!(body["fenceId"], old);
        assert_eq!(body["priorState"], "active");
        assert_eq!(body["priorDesired"], "running");
        h.finish().await;
    }

    #[tokio::test]
    async fn restart_loses_only_the_memory_mark_never_the_fence() {
        let h = Harness::new().await;
        let app = h.seed_app("fence-restart").await;
        let admin = instance_grant(&h.state.pool, &[crate::authority::Scope::InstanceAdmin]).await;
        let (status, body) = http(
            &h,
            "POST",
            &quiesce_path(&app.id),
            Some(&admin),
            Some(json!({"idempotencyKey":"r-1"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let fence_id = body["fenceId"].as_str().expect("fence").to_string();

        // A fresh process has no in-memory mark; the durable row is the gate.
        crate::host::supervisor::clear_app_fenced(&h.state.procs, &app.id).await;
        assert!(
            crate::service::fence::require_writable(&h.state.pool, &app.id)
                .await
                .is_err()
        );
        let err = crate::host::supervisor::ensure_fleet(
            &h.state.pool,
            &h.state.config,
            &h.state.procs,
            &h.state.logs,
            &app,
        )
        .await
        .expect_err("fenced fleet must not start");
        assert!(format!("{err:#}").contains("quiescing"));
        let err = crate::host::sleep::wake_app(
            &h.state.pool,
            &h.state.config,
            &h.state.procs,
            &h.state.logs,
            &app.id,
        )
        .await
        .expect_err("fenced wake must refuse");
        assert!(format!("{err:#}").contains("quiescing"));

        // Only the exact fence unlocks, even after the mark is gone.
        let (status, body) = http(
            &h,
            "POST",
            &resume_path(&app.id),
            Some(&admin),
            Some(json!({"fenceId":"wrong"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "fence_mismatch");
        let (status, _) = http(
            &h,
            "POST",
            &resume_path(&app.id),
            Some(&admin),
            Some(json!({"fenceId": fence_id})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        h.finish().await;
    }

    #[tokio::test]
    async fn stale_queued_deploy_is_refused_at_admission() {
        let h = Harness::new().await;
        let app = h.seed_app("fence-queue").await;
        let admin = instance_grant(&h.state.pool, &[crate::authority::Scope::InstanceAdmin]).await;
        let deploy_id = crate::db::queue_deploy(
            &h.state.pool,
            &app.id,
            None,
            crate::models::DeployIntent::Deploy,
            "0123456789abcdef0123456789abcdef01234567",
            None,
        )
        .await
        .expect("queued row");
        // Queue the item, then fence the project: the queue entry is stale.
        let (status, _) = http(
            &h,
            "POST",
            &quiesce_path(&app.id),
            Some(&admin),
            Some(json!({"idempotencyKey":"q-1"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        crate::host::deploy::deploy_app(
            &h.state.pool,
            &h.state.config,
            &h.state.procs,
            &h.state.logs,
            &h.state.deploying,
            app.clone(),
            crate::host::deploy::DeployTarget::Production,
            "git/fence-queue/main/0123456789abcdef0123456789abcdef01234567.bundle",
            Some("0123456789abcdef0123456789abcdef01234567"),
            crate::host::deploy::DeployTrigger::Tip,
            Some(&deploy_id),
        )
        .await;
        let (status, log): (String, Option<String>) =
            sqlx::query_as("SELECT status, log FROM deploy WHERE id = ?")
                .bind(&deploy_id)
                .fetch_one(&h.state.pool)
                .await
                .expect("deploy row");
        assert_eq!(status, "failed");
        assert!(log.unwrap_or_default().contains("quiesced"));
        assert!(crate::host::deploy::snapshot_claimed(&h.state.deploying)
            .await
            .is_empty());
        h.finish().await;
    }

    #[tokio::test]
    async fn deploy_in_flight_is_pending_then_reconciles() {
        let h = Harness::new().await;
        let app = h.seed_app("fence-pending").await;
        let admin = instance_grant(&h.state.pool, &[crate::authority::Scope::InstanceAdmin]).await;
        // A deploy holds the app claim: the fence applies, the stop waits,
        // and the answer is a retryable 202 (never a certified 200).
        let claim = crate::host::deploy::claim_owned(&h.state.deploying, &app.id)
            .await
            .expect("claim");
        let (status, body) = http(
            &h,
            "POST",
            &quiesce_path(&app.id),
            Some(&admin),
            Some(json!({"idempotencyKey":"p-1"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(body["code"], "fence_pending");
        assert_eq!(body["process"], "blocked");
        assert_eq!(
            crate::db::get_app(&h.state.pool, &app.id)
                .await
                .unwrap()
                .unwrap()
                .desired(),
            DesiredState::Stopped
        );
        // The deploy ends (or is cancelled): a retry with the same key
        // reconciles the stop and reports the fail-closed reason.
        drop(claim);
        let (status, body) = http(
            &h,
            "POST",
            &quiesce_path(&app.id),
            Some(&admin),
            Some(json!({"idempotencyKey":"p-1"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "fence_incomplete");
        assert_eq!(body["process"], "absent");
        assert!(crate::host::deploy::snapshot_claimed(&h.state.deploying)
            .await
            .is_empty());
        h.finish().await;
    }

    async fn drain_child(code: i32) -> tokio::process::Child {
        use tokio::io::AsyncBufReadExt;
        let mut child = tokio::process::Command::new("sh")
            .args([
                "-c",
                &format!("trap 'exit {code}' TERM; echo ready; while :; do sleep 0.1; done"),
            ])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("drain child");
        let stdout = child.stdout.take().expect("piped stdout");
        let mut lines = tokio::io::BufReader::new(stdout).lines();
        let line = lines
            .next_line()
            .await
            .expect("ready read")
            .expect("ready line");
        assert_eq!(line, "ready");
        child
    }

    #[tokio::test]
    async fn resume_between_drain_and_certification_conflicts() {
        let h = Harness::with_config(|cfg| cfg.fleet_drain_proof = true).await;
        let app = h.seed_app("fence-interleave").await;
        let admin = instance_grant(&h.state.pool, &[crate::authority::Scope::InstanceAdmin]).await;
        crate::host::supervisor::test_insert_child(
            &h.state.procs,
            &app.slug,
            drain_child(0).await,
            true,
        )
        .await;
        let gate = crate::service::fence::test_gate::arm(&app.id).await;
        let router = h.router.clone();
        let path = quiesce_path(&app.id);
        let task = tokio::spawn(async move {
            http_router(
                router,
                "POST",
                &path,
                Some(&admin),
                Some(json!({"idempotencyKey":"interleave"})),
            )
            .await
        });
        gate.entered.notified().await;
        let row = crate::db::fence::get(&h.state.pool, &app.id)
            .await
            .expect("fence read")
            .expect("fence row");
        assert_eq!(row.state, "quiescing");
        // The exact race: only `begin_resume` runs, so the row is `resuming`
        // at the certification attempt. The parent code certified this state
        // (200, durability certified); the guarded transition must refuse it.
        assert!(
            crate::db::fence::begin_resume(&h.state.pool, &app.id, &row.fence_id)
                .await
                .expect("begin resume")
        );
        gate.release.notify_one();
        let (status, body) = task.await.expect("quiesce task");
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "fence_conflict");
        let after = crate::db::fence::get(&h.state.pool, &app.id)
            .await
            .expect("fence read")
            .expect("fence row");
        assert_eq!(
            after.state, "resuming",
            "never quiesced under an interleaved resume"
        );
        // Cleanup so the harness ends in a released state.
        assert!(crate::db::fence::finish_resume(
            &h.state.pool,
            &app.id,
            &row.fence_id,
            &after.prior_state,
            &after.prior_desired,
        )
        .await
        .expect("finish resume"));
        crate::service::fence::test_gate::clear(&app.id).await;
    }

    #[tokio::test]
    async fn queued_delete_refuses_certification() {
        let h = Harness::with_config(|cfg| cfg.fleet_drain_proof = true).await;
        let app = h.seed_app("fence-queued-delete").await;
        let admin = instance_grant(&h.state.pool, &[crate::authority::Scope::InstanceAdmin]).await;
        crate::host::supervisor::test_insert_child(
            &h.state.procs,
            &app.slug,
            drain_child(0).await,
            true,
        )
        .await;
        let gate = crate::service::fence::test_gate::arm(&app.id).await;
        let router = h.router.clone();
        let path = quiesce_path(&app.id);
        let task = tokio::spawn(async move {
            http_router(
                router,
                "POST",
                &path,
                Some(&admin),
                Some(json!({"idempotencyKey":"queued-delete"})),
            )
            .await
        });
        gate.entered.notified().await;
        // A delete claimed the app before the fence took the deploy claim and
        // is waiting behind it.
        assert!(crate::service::apps::deleting_claim_for_test(&app.id));
        gate.release.notify_one();
        let (status, body) = task.await.expect("quiesce task");
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(body["code"], "fence_pending");
        let after = crate::db::fence::get(&h.state.pool, &app.id)
            .await
            .expect("fence read")
            .expect("fence row");
        assert_eq!(
            after.state, "quiescing",
            "a queued delete must block certification"
        );
        crate::service::apps::deleting_release_for_test(&app.id);
        crate::service::fence::test_gate::clear(&app.id).await;
    }

    #[tokio::test]
    async fn trusted_drain_zero_certifies_and_exit_four_fails_closed() {
        let h = Harness::with_config(|cfg| cfg.fleet_drain_proof = true).await;
        let app = h.seed_app("fence-drain-ok").await;
        let bad = h.seed_app("fence-drain-cut").await;
        let admin = instance_grant(&h.state.pool, &[crate::authority::Scope::InstanceAdmin]).await;

        crate::host::supervisor::test_insert_child(
            &h.state.procs,
            &app.slug,
            drain_child(0).await,
            true,
        )
        .await;
        let (status, body) = http(
            &h,
            "POST",
            &quiesce_path(&app.id),
            Some(&admin),
            Some(json!({"idempotencyKey":"d-ok"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["state"], "quiesced");
        assert_eq!(body["durability"], "certified");
        assert_eq!(body["code"], Value::Null);

        crate::host::supervisor::test_insert_child(
            &h.state.procs,
            &bad.slug,
            drain_child(4).await,
            true,
        )
        .await;
        let (status, body) = http(
            &h,
            "POST",
            &quiesce_path(&bad.id),
            Some(&admin),
            Some(json!({"idempotencyKey":"d-cut"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "fence_incomplete");
        assert_eq!(body["process"], "exited");
        assert!(body["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("exit 4"));
        h.finish().await;
    }

    #[tokio::test]
    async fn certified_row_replays_as_200_and_resumes() {
        let h = Harness::new().await;
        let app = h.seed_app("fence-cert").await;
        let admin = instance_grant(&h.state.pool, &[crate::authority::Scope::InstanceAdmin]).await;
        // Simulate the future supported-receipt path: a durable quiesced row.
        crate::db::fence::begin(&h.state.pool, &app.id, "cert-fence", "cert-key", "svc")
            .await
            .expect("begin");
        assert!(
            crate::db::fence::mark_quiesced(&h.state.pool, &app.id, "cert-fence", "sealed")
                .await
                .expect("mark")
                .is_some()
        );
        let (status, body) = http(
            &h,
            "POST",
            &quiesce_path(&app.id),
            Some(&admin),
            Some(json!({"idempotencyKey":"cert-key"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["state"], "quiesced");
        assert!(body["code"].is_null());
        let (status, body) = http(
            &h,
            "POST",
            &resume_path(&app.id),
            Some(&admin),
            Some(json!({"fenceId":"cert-fence"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["state"], "resumed");
        h.finish().await;
    }
}
