//! Operator transfer routes (stack spec §7).
//!
//! - `POST /api/v1/projects/{id}/transfer/export` is instance-level
//!   (`instance:state`/`instance:admin`) and copies a certified project to an
//!   operator destination.
//! - `POST /api/v1/projects/{id}/transfer/import` is project-level
//!   (`project:deploy`) and installs a verified artifact into a held, empty
//!   destination. The artifact source credentials ride in the request, so the
//!   request body has its own (larger) limit and no credential is ever
//!   derived from this runner's environment.
//! - `GET /api/v1/projects/{id}/transfer/verification` is a read-only
//!   project-level (`project:read`) projection of the durable serving
//!   target, attempt, recorded manifest and domain claims. It never writes,
//!   wakes or calls a store.

use axum::{
    extract::{DefaultBodyLimit, Path, State},
    routing::{get, post},
    Extension, Json, Router,
};

use crate::api_error::ApiError;
use crate::authority::{Access, Scope};
use crate::service::transfer::{
    self, CellView, D1View, DestinationView, ExportBody, ExportDestination, ExportReceipt, GitView,
    SecretsView,
};
use crate::service::transfer_import::{
    self, AbandonBody, AbandonReceipt, ImportBody, ImportReceipt, ImportSource,
};
use crate::service::transfer_verification::{
    self as verification, D1Binding, DurableObjectBinding, KvBinding, QueueBinding, R2Binding,
    TransferBindings, TransferVerification, VerificationAttempt, VerificationDomain,
    VerificationDomainSeal, VerificationIssue, VerificationManifest, VerificationTarget,
    WorkflowBinding,
};
use crate::AppState;

/// Route table for this module (merged by the parent `/api/v1` router).
pub fn router() -> Router<AppState> {
    use super::farol::FarolRouteExt;
    Router::new()
        .farol_route(
            "/projects/{project_id}/transfer/export",
            post(export_handler),
        )
        .farol_route(
            "/projects/{project_id}/transfer/import",
            post(import_handler).layer(DefaultBodyLimit::max(
                transfer_import::MAX_IMPORT_BODY_BYTES,
            )),
        )
        .farol_route(
            "/projects/{project_id}/transfer/import/abandon",
            post(abandon_handler),
        )
        .farol_route(
            "/projects/{project_id}/transfer/verification",
            get(verification_handler),
        )
}

/// OpenAPI surface: both paths plus their request/response schemas. No schema
/// here carries a credential *value*: the export destination keys come from
/// the runner's environment, and the import source fields are request-only
/// and never logged or stored.
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(export_handler, import_handler, abandon_handler, verification_handler),
    components(schemas(
        TransferVerification,
        VerificationIssue,
        VerificationTarget,
        VerificationAttempt,
        VerificationManifest,
        TransferBindings,
        D1Binding,
        KvBinding,
        R2Binding,
        DurableObjectBinding,
        QueueBinding,
        WorkflowBinding,
        VerificationDomain,
        VerificationDomainSeal,
        ExportBody,
        ExportDestination,
        ExportReceipt,
        DestinationView,
        CellView,
        D1View,
        GitView,
        SecretsView,
        ImportBody,
        ImportSource,
        ImportReceipt,
        AbandonBody,
        AbandonReceipt
    ))
)]
pub(super) struct TransferApi;

#[utoipa::path(
    post,
    path = "/api/v1/projects/{project_id}/transfer/export",
    params(("project_id" = String, Path, description = "Project id")),
    request_body = ExportBody,
    responses(
        (status = 200, description = "Export finished under the certified fence (or an idempotent replay returned the stored receipt while that fence is still quiesced)", body = ExportReceipt),
        (status = 400, description = "Malformed destination/operation key, or no transfer destination configured"),
        (status = 401, description = "No valid runner grant"),
        (status = 403, description = "Grant is not instance:state/admin or not scoped to this project"),
        (status = 404, description = "No such project"),
        (status = 409, description = "No certified fence for this exact fenceId, idempotency conflict, destination not empty, export in progress/failed, a final object key over S3's 1024-byte limit, object over 5 GiB, or a copy failed verification (typed codes: transfer_fence_missing, transfer_fence_mismatch, transfer_fence_not_quiesced, transfer_receipt_unbound, idempotency_key_mismatch, transfer_in_progress, transfer_failed, transfer_destination_not_empty, transfer_key_too_long, transfer_object_too_large, transfer_size_mismatch, transfer_hash_mismatch, transfer_metadata_mismatch, transfer_claim_lost)"),
        (status = 500, description = "Object store, git, D1 or local spool failure")
    ),
    security(("grant" = []))
)]
async fn export_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Json(body): Json<ExportBody>,
) -> Result<Json<ExportReceipt>, ApiError> {
    transfer::export(&state, &access, &project_id, body)
        .await
        .map(Json)
}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{project_id}/transfer/import",
    params(("project_id" = String, Path, description = "Destination project id")),
    request_body = ImportBody,
    responses(
        (status = 200, description = "The artifact is installed and the project is still held (or an idempotent replay returned the stored import receipt)", body = ImportReceipt),
        (status = 400, description = "Malformed operation key or artifact source (userinfo, or a host not covered by NOITE_TRANSFER_SOURCE_HOSTS/configured store endpoints)"),
        (status = 401, description = "No valid runner grant"),
        (status = 403, description = "Grant is not project:deploy for this destination"),
        (status = 404, description = "No such destination project"),
        (status = 409, description = "The destination has no matching write embargo or is not held/empty, the receipt or manifest is invalid, an object/key/header/secret/git/D1 mismatch was found, the operation key conflicts, an import is running/failed, or the claim was lost (typed codes: transfer_destination_embargo_missing, transfer_destination_embargoed, transfer_destination_not_held, transfer_destination_not_empty, transfer_destination_fenced, transfer_receipt_invalid, transfer_manifest_invalid, transfer_project_invalid, transfer_owner_record_invalid, transfer_object_mismatch, transfer_wake_not_exported, transfer_artifact_extra_object, transfer_artifact_too_large, transfer_git_mismatch, transfer_git_head_unresolved, transfer_git_install_failed, transfer_d1_cell_missing, transfer_d1_verification_invalid, transfer_d1_missing_owner, transfer_d1_missing_state, transfer_d1_object_mismatch, transfer_d1_verification_failed, transfer_d1_undeclared_cell, transfer_d1_scratch_not_configured, transfer_d1_scratch_unavailable, transfer_d1_cleanup_pending, transfer_d1_cleanup_settled, transfer_resume_unproven, transfer_scratch_versioned, transfer_install_incomplete, transfer_key_too_long, transfer_env_invalid, transfer_secret_invalid, transfer_limits_invalid, transfer_import_spool_full, transfer_import_timeout, idempotency_key_mismatch, transfer_in_progress, transfer_import_failed, transfer_import_same_project, transfer_claim_lost)"),
        (status = 500, description = "Artifact object store, Git WAL, datastore or local spool failure")
    ),
    security(("grant" = []))
)]
async fn import_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Json(body): Json<ImportBody>,
) -> Result<Json<ImportReceipt>, ApiError> {
    transfer_import::import(&state, &access, &project_id, body)
        .await
        .map(Json)
}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{project_id}/transfer/import/abandon",
    params(("project_id" = String, Path, description = "Destination project id")),
    request_body = AbandonBody,
    responses(
        (status = 200, description = "The exact attempt's abort is settled: every fleet/git delete was acknowledged, and the embargo is aborted (or already was, for an idempotent retry); guarded delete is the exit", body = AbandonReceipt),
        (status = 400, description = "Malformed operation key"),
        (status = 401, description = "No valid runner grant"),
        (status = 403, description = "Grant is not project:deploy for this destination"),
        (status = 404, description = "No such destination project"),
        (status = 409, description = "No matching embargo, no attributable claim token, an armed effect without a definitive reply, an owned detached D1 scratch obligation (cleanup claim, exact cleanup lease, or exact scoped credential), a completed staged copy, or a concurrent reclaim (typed codes: transfer_destination_embargo_missing, transfer_destination_embargoed, transfer_claim_missing, transfer_claim_unsettled, transfer_d1_cleanup_pending, transfer_claim_lost). An armed effect or scratch obligation is never re-keyed, revoked or cleared by this route and blocks deletion"),
        (status = 500, description = "A datastore failure while reading/admitting the abort")
    ),
    security(("grant" = []))
)]
async fn abandon_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Json(body): Json<AbandonBody>,
) -> Result<Json<AbandonReceipt>, ApiError> {
    transfer_import::abandon(&state, &access, &project_id, body)
        .await
        .map(Json)
}

/// Read-only projection of the durable transfer state. Authorization is
/// checked before the existence lookup, so a grant that cannot see the
/// project gets 403 whether or not the row exists.
#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/transfer/verification",
    params(("project_id" = String, Path, description = "Project id")),
    responses(
        (status = 200, description = "One read-only snapshot of the production target, serving attempt, recorded structural manifest, domain claims, and project state", body = TransferVerification),
        (status = 401, description = "No valid runner grant"),
        (status = 403, description = "Grant is not project:read for this project"),
        (status = 404, description = "No such project"),
        (status = 500, description = "A datastore read failed")
    ),
    security(("grant" = []))
)]
async fn verification_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
) -> Result<Json<TransferVerification>, ApiError> {
    let app = crate::service::projects::resolve_scoped_project(
        &state.pool,
        &access,
        &project_id,
        require_project_read,
    )
    .await?;
    verification::project_verification(&state.pool, state.config.cf_zone_id.as_deref(), &app.id)
        .await
        .map_err(ApiError::from_anyhow)?
        .map(Json)
        .ok_or_else(|| ApiError::not_found("no such project"))
}

fn require_project_read(access: &Access, project_id: &str) -> Result<(), ApiError> {
    if access.allows(Scope::ProjectRead, Some(project_id), None) {
        Ok(())
    } else {
        Err(ApiError::forbidden("project not visible to this grant"))
    }
}

#[cfg(test)]
mod tests {
    use crate::api::tests::Harness;
    use crate::config::TransferDestination;
    use crate::testutil::{
        s3_object_headers, s3_object_meta, seed_s3_object, seed_s3_object_with_headers,
    };
    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use serde_json::{json, Value};
    use tower::ServiceExt;

    async fn grant(
        h: &Harness,
        scopes: &[&str],
        resource_type: &str,
        project_id: Option<&str>,
    ) -> String {
        let token = crate::authority::mint_bearer();
        let now = crate::models::now_iso();
        let principal = format!("agent-{}", crate::models::new_id());
        sqlx::query("INSERT INTO principal (id, kind, created_at) VALUES (?, 'agent', ?)")
            .bind(&principal)
            .bind(&now)
            .execute(&h.state.pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO grant (id, principal_id, token_digest, scopes, resource_type, project_id, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(format!("grant-{}", crate::models::new_id()))
        .bind(&principal)
        .bind(crate::authority::bearer_digest(&token))
        .bind(serde_json::to_string(scopes).unwrap())
        .bind(resource_type)
        .bind(project_id)
        .bind(now)
        .execute(&h.state.pool)
        .await
        .unwrap();
        token
    }

    async fn verification_call(
        h: &Harness,
        token: Option<&str>,
        project_id: &str,
    ) -> (StatusCode, Value) {
        let mut builder = Request::get(format!(
            "/api/v1/projects/{project_id}/transfer/verification"
        ));
        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let response = h
            .router
            .clone()
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    async fn call(
        h: &Harness,
        token: Option<&str>,
        project_id: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let mut builder = Request::post(format!("/api/v1/projects/{project_id}/transfer/export"))
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let response = h
            .router
            .clone()
            .oneshot(builder.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    fn export_body(destination: &str, key: &str, fence_id: &str) -> Value {
        json!({
            "operationKey": key,
            "fenceId": fence_id,
            "destination": {
                "endpoint": destination,
                "bucket": "destination",
                "prefix": "exports/shop"
            }
        })
    }

    /// A certified (`quiesced`) fence for the app: what quiesce returns only
    /// after a trusted drain. `held` alone is not this.
    async fn certified_fence(h: &Harness, app: &crate::models::App, fence_id: &str) -> String {
        let begun = crate::db::fence::begin(&h.state.pool, &app.id, fence_id, fence_id, "svc")
            .await
            .expect("begin fence");
        let row = match begun {
            crate::db::fence::BeginFence::Started(row)
            | crate::db::fence::BeginFence::Existing(row) => row,
        };
        assert_eq!(row.fence_id, fence_id);
        crate::db::fence::mark_quiesced(&h.state.pool, &app.id, fence_id, "test certified")
            .await
            .unwrap()
            .expect("certified transition");
        fence_id.to_string()
    }

    async fn configured_harness() -> (
        Harness,
        std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, String>>>,
        String,
    ) {
        let (dest, dest_objects) = crate::testutil::spawn_stateful_s3_stub().await;
        let endpoint = dest.clone();
        let h = Harness::with_config(move |cfg| {
            cfg.transfer_destination = Some(TransferDestination {
                endpoint: endpoint.clone(),
                access_key_id: "dest-key".into(),
                secret_access_key: "dest-secret".into(),
                session_token: None,
                region: "us-east-1".into(),
            });
        })
        .await;
        (h, dest_objects, dest)
    }

    async fn seed_verification_target(
        h: &Harness,
        app: &crate::models::App,
        desired_sha: Option<&str>,
        serving_sha: Option<&str>,
        current_generation: i64,
        attempt: Option<(&str, i64, &str, &str)>,
        activated_config_fingerprint: Option<&str>,
    ) -> (String, Option<String>) {
        let target_id = format!("target-{}", crate::models::new_id());
        let now = crate::models::now_iso();
        let serving_deployment_id = attempt.map(|_| format!("attempt-{}", crate::models::new_id()));
        sqlx::query(
            "INSERT INTO deployment_target \
             (id, app_id, kind, source_ref, desired_sha, current_generation, serving_sha, \
              serving_deployment_id, pinned_sha, pinned_reason, created_at, updated_at) \
             VALUES (?, ?, 'production', 'production', ?, ?, ?, ?, NULL, NULL, ?, ?)",
        )
        .bind(&target_id)
        .bind(&app.id)
        .bind(desired_sha)
        .bind(current_generation)
        .bind(serving_sha)
        .bind(serving_deployment_id.as_deref())
        .bind(&now)
        .bind(&now)
        .execute(&h.state.pool)
        .await
        .unwrap();
        if let (Some((sha, generation, status, intent)), Some(deployment_id)) =
            (attempt, serving_deployment_id.as_deref())
        {
            sqlx::query(
                "INSERT INTO target_deployment \
                 (id, target_id, generation, sha, intent, status, error, deploy_id, \
                  activated_config_fingerprint, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, NULL, NULL, ?, ?, ?)",
            )
            .bind(deployment_id)
            .bind(&target_id)
            .bind(generation)
            .bind(sha)
            .bind(intent)
            .bind(status)
            .bind(activated_config_fingerprint)
            .bind(&now)
            .bind(&now)
            .execute(&h.state.pool)
            .await
            .unwrap();
        }
        (target_id, serving_deployment_id)
    }

    async fn set_deployed_config(h: &Harness, app: &crate::models::App, config: Option<&str>) {
        sqlx::query("UPDATE app SET deployed_config = ? WHERE id = ?")
            .bind(config)
            .bind(&app.id)
            .execute(&h.state.pool)
            .await
            .unwrap();
    }

    async fn seed_domain(
        h: &Harness,
        app: &crate::models::App,
        hostname: &str,
        status: &str,
        cf_status: Option<&str>,
    ) {
        let now = crate::models::now_iso();
        sqlx::query(
            "INSERT INTO app_domain (hostname, app_id, status, token, verified_at, created_at) \
             VALUES (?, ?, ?, '', ?, ?)",
        )
        .bind(hostname)
        .bind(&app.id)
        .bind(status)
        .bind((status == "verified").then_some(now.as_str()))
        .bind(&now)
        .execute(&h.state.pool)
        .await
        .unwrap();
        if let Some(cf_status) = cf_status {
            sqlx::query(
                "INSERT INTO domain_cf (hostname, app_id, cf_id, cf_status, updated_at) \
                 VALUES (?, ?, ?, ?, ?)",
            )
            .bind(hostname)
            .bind(&app.id)
            .bind(format!("cf-{hostname}"))
            .bind(cf_status)
            .bind(&now)
            .execute(&h.state.pool)
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn unauthorized_and_wrong_scope_callers_are_refused() {
        let (h, dest_objects, endpoint) = configured_harness().await;
        let app = h.seed_app("shop").await;
        // The configured endpoint is a real stub; this test only proves the
        // 401/403 gates run before any copy.
        let body = export_body(&endpoint, "op-1", "fence-1");

        let (status, _) = call(&h, None, &app.id, body.clone()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let reader = grant(&h, &["project:read"], "project", Some(&app.id)).await;
        let (status, reader_body) = call(&h, Some(&reader), &app.id, body.clone()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{reader_body}");

        // An instance scope on a project grant authorizes nothing.
        let smuggled = grant(&h, &["instance:state"], "project", Some(&app.id)).await;
        let (status, smuggled_body) = call(&h, Some(&smuggled), &app.id, body.clone()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{smuggled_body}");

        // A different instance scope is still refused.
        let wrong_scope = grant(&h, &["instance:projects"], "instance", None).await;
        let (status, _) = call(&h, Some(&wrong_scope), &app.id, body.clone()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Refusals never wrote anything, even though the destination is a
        // live stub.
        assert!(dest_objects.lock().unwrap().is_empty());
        // The same body is accepted once the caller holds instance:state and
        // the project has a certified fence.
        certified_fence(&h, &app, "fence-1").await;
        let instance = grant(&h, &["instance:state"], "instance", None).await;
        let (status, receipt) = call(&h, Some(&instance), &app.id, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{receipt}");
    }

    #[tokio::test]
    async fn export_preserves_metadata_blanks_owner_and_records_hashes() {
        let (h, dest_objects, endpoint) = configured_harness().await;
        let app = h.seed_app("shop").await;
        sqlx::query("UPDATE app SET deployed_config = ? WHERE id = ?")
            .bind(
                json!({"d1_databases": [{"binding": "DB", "database_name": "shop-db"}]})
                    .to_string(),
            )
            .bind(&app.id)
            .execute(&h.state.pool)
            .await
            .unwrap();
        crate::db::set_env(&h.state.pool, &app.id, "PUBLIC_URL", "https://shop.test")
            .await
            .unwrap();
        crate::service::env::set_secret(
            &h.state,
            crate::db::SecretOwner::App,
            &app.id,
            "API_KEY",
            "super-secret",
        )
        .await
        .unwrap();
        crate::db::set_provisioned(
            &h.state.pool,
            &app.id,
            "__VOID_PROXY_TOKEN",
            "provisioned-token-value",
            crate::models::EnvSource::VoidProxyToken,
        )
        .await
        .unwrap();
        // The env/secret/provisioned rows are the certified snapshot the
        // export must carry, so they are written before the fence (the
        // admitted writers refuse under a live hold).
        certified_fence(&h, &app, "fence-meta").await;

        seed_s3_object(
            &h.s3_objects,
            "fleets/shop/cells/do:Room/own.json",
            r#"{"node":"source-node","epoch":7}"#,
            Some("application/json"),
            &[],
        );
        seed_s3_object(
            &h.s3_objects,
            "fleets/shop/cells/do:Room/ltx/e7/00000001-00000001.ltx",
            "ltx-bytes",
            Some("application/octet-stream"),
            &[("x-amz-meta-cello-owner", "source-node")],
        );
        seed_s3_object(
            &h.s3_objects,
            "fleets/shop/cells/d1:abc/own.json",
            r#"{"node":"source-node","epoch":3}"#,
            Some("application/json"),
            &[],
        );
        seed_s3_object(
            &h.s3_objects,
            "fleets/shop/cells/d1:abc/ltx/e3/00000001-00000001.ltx",
            "d1-cell-bytes",
            Some("application/octet-stream"),
            &[("x-amz-meta-cello-kind", "d1")],
        );
        seed_s3_object(
            &h.s3_objects,
            "fleets/shop/r2/photos/cat.png",
            "png-bytes",
            Some("image/png"),
            &[("x-amz-meta-cello-r2", r#"{"contentType":"image/png"}"#)],
        );
        // Wake data must never leave the source.
        seed_s3_object(
            &h.s3_objects,
            "fleets/shop/wake/format.json",
            r#"{"format":2}"#,
            Some("application/json"),
            &[],
        );

        let token = grant(&h, &["instance:state"], "instance", None).await;
        let (status, receipt) = call(
            &h,
            Some(&token),
            &app.id,
            export_body(&endpoint, "op-metadata", "fence-meta"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{receipt}");
        assert_eq!(receipt["projectId"], app.id);
        assert_eq!(receipt["fenceId"], "fence-meta");
        assert_eq!(
            receipt["d1"],
            json!([{
                "binding": "DB",
                "database": "shop-db",
                "identity": "shop-db",
                "cell": "__D1Database:546ab179d0766231cddbdca6df511fc22f607070999fc659b5dec6f228c69fcf",
                "keyPrefix": "exports/shop/fleets/shop/cells/__D1Database:546ab179d0766231cddbdca6df511fc22f607070999fc659b5dec6f228c69fcf",
                "verification": "required_at_import"
            }])
        );
        assert_eq!(receipt["secrets"]["exported"], false);
        assert_eq!(receipt["secrets"]["resetRequired"], true);
        assert_eq!(receipt["secrets"]["names"], json!(["API_KEY"]));

        // Destination keys: cells and R2 under the prefix, no wake data.
        let map = dest_objects.lock().unwrap().clone();
        let keys: Vec<&String> = map.keys().filter(|key| !key.starts_with('\u{0}')).collect();
        assert!(
            keys.contains(
                &&"exports/shop/fleets/shop/cells/do:Room/ltx/e7/00000001-00000001.ltx".to_string()
            ),
            "{keys:?}"
        );
        assert!(
            keys.contains(&&"exports/shop/fleets/shop/r2/photos/cat.png".to_string()),
            "{keys:?}"
        );
        assert!(keys.iter().all(|key| !key.contains("wake")), "{keys:?}");
        assert!(keys.iter().all(|key| !key.contains("nodes/")), "{keys:?}");
        // D1 is exported as portable cell bytes only: no dump is produced
        // from the fenced source.
        assert!(keys.iter().all(|key| !key.ends_with(".sql")), "{keys:?}");

        // Content type and x-amz-meta-* survived the cross-endpoint copy.
        let (content_type, metadata) = s3_object_meta(
            &dest_objects,
            "exports/shop/fleets/shop/cells/do:Room/ltx/e7/00000001-00000001.ltx",
        )
        .unwrap();
        assert_eq!(content_type.as_deref(), Some("application/octet-stream"));
        assert_eq!(
            metadata.get("x-amz-meta-cello-owner").map(String::as_str),
            Some("source-node")
        );
        let (content_type, metadata) =
            s3_object_meta(&dest_objects, "exports/shop/fleets/shop/r2/photos/cat.png").unwrap();
        assert_eq!(content_type.as_deref(), Some("image/png"));
        assert_eq!(
            metadata.get("x-amz-meta-cello-r2").map(String::as_str),
            Some(r#"{"contentType":"image/png"}"#)
        );

        // Owner records are blank and preserve the source epoch; the source
        // node never reaches the destination record.
        let owner: Value = serde_json::from_str(
            map.get("exports/shop/fleets/shop/cells/do:Room/own.json")
                .unwrap(),
        )
        .unwrap();
        assert_eq!(owner, json!({"node": "", "epoch": 7}));
        let owner: Value = serde_json::from_str(
            map.get("exports/shop/fleets/shop/cells/d1:abc/own.json")
                .unwrap(),
        )
        .unwrap();
        assert_eq!(owner, json!({"node": "", "epoch": 3}));
        assert!(!map.iter().any(|(key, body)| {
            !key.starts_with('\u{0}')
                && key != "exports/shop/manifest.json"
                && body.contains("source-node")
        }));

        // project.json carries state, limits, plaintext env and secret names
        // only — never the sealed value.
        let project: Value =
            serde_json::from_str(map.get("exports/shop/project.json").unwrap()).unwrap();
        assert_eq!(project["project"]["state"], "held");
        assert_eq!(project["env"][0]["name"], "PUBLIC_URL");
        assert_eq!(project["env"][0]["value"], "https://shop.test");
        assert_eq!(project["env"][0]["source"], "");
        let provisioned = project["env"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == "__VOID_PROXY_TOKEN")
            .expect("provisioned token row");
        assert_eq!(provisioned["value"], "");
        assert_eq!(provisioned["source"], "void-proxy-token");
        assert_eq!(project["secrets"]["names"], json!(["API_KEY"]));
        assert!(!map.values().any(|body| body.contains("super-secret")));
        assert!(!map
            .values()
            .any(|body| body.contains("provisioned-token-value")));

        // The manifest is last and its size/sha256 entries match the bytes
        // actually stored at the destination.
        let manifest: Value =
            serde_json::from_str(map.get("exports/shop/manifest.json").unwrap()).unwrap();
        assert_eq!(manifest["wake"]["exported"], false);
        assert_eq!(manifest["fenceId"], "fence-meta");
        assert_eq!(
            manifest["d1"],
            json!([{
                "binding": "DB",
                "database": "shop-db",
                "identity": "shop-db",
                "cell": "__D1Database:546ab179d0766231cddbdca6df511fc22f607070999fc659b5dec6f228c69fcf",
                "keyPrefix": "exports/shop/fleets/shop/cells/__D1Database:546ab179d0766231cddbdca6df511fc22f607070999fc659b5dec6f228c69fcf",
                "verification": "required_at_import"
            }])
        );
        assert_eq!(manifest["snapshot"]["atomic"], false);
        assert!(manifest["snapshot"]["detail"]
            .as_str()
            .unwrap()
            .contains("not an atomic snapshot"));
        assert_eq!(manifest["destination"]["prefix"], "exports/shop");
        let cells = manifest["cells"].as_array().unwrap();
        assert_eq!(cells.len(), 2);
        assert!(cells
            .iter()
            .any(|c| c["cell"] == "do:Room" && c["epoch"] == 7));
        for object in manifest["objects"].as_array().unwrap() {
            let key = object["key"].as_str().unwrap();
            let body = map.get(key).unwrap_or_else(|| panic!("missing {key}"));
            assert_eq!(object["size"].as_u64().unwrap(), body.len() as u64, "{key}");
            assert_eq!(
                object["sha256"].as_str().unwrap(),
                crate::host::transfer::sha256_hex(body.as_bytes()),
                "{key}"
            );
            // The manifest binds every header the destination actually
            // holds, not only the content type and user metadata.
            assert_eq!(
                object["headers"],
                serde_json::to_value(s3_object_headers(&dest_objects, key).unwrap_or_default())
                    .unwrap(),
                "{key}"
            );
        }
        assert_eq!(
            manifest["counts"]["objects"].as_u64().unwrap(),
            manifest["objects"].as_array().unwrap().len() as u64
        );
    }

    #[tokio::test]
    async fn export_is_idempotent_by_operation_key() {
        let (h, dest_objects, endpoint) = configured_harness().await;
        let app = h.seed_app("shop").await;
        certified_fence(&h, &app, "fence-repeat").await;
        seed_s3_object(
            &h.s3_objects,
            "fleets/shop/cells/do:Room/own.json",
            r#"{"node":"n","epoch":1}"#,
            Some("application/json"),
            &[],
        );
        seed_s3_object(
            &h.s3_objects,
            "fleets/shop/cells/do:Room/ltx/e1/1.ltx",
            "one",
            Some("application/octet-stream"),
            &[],
        );
        let token = grant(&h, &["instance:state"], "instance", None).await;
        let body = export_body(&endpoint, "op-repeat", "fence-repeat");
        let (first_status, first) = call(&h, Some(&token), &app.id, body.clone()).await;
        assert_eq!(first_status, StatusCode::OK, "{first}");
        let before = dest_objects.lock().unwrap().len();

        let (second_status, second) = call(&h, Some(&token), &app.id, body.clone()).await;
        assert_eq!(second_status, StatusCode::OK, "{second}");
        assert_eq!(first, second);
        assert_eq!(dest_objects.lock().unwrap().len(), before);

        let mut different = body.clone();
        different["destination"]["prefix"] = json!("exports/elsewhere");
        let (mismatch, error) = call(&h, Some(&token), &app.id, different).await;
        assert_eq!(mismatch, StatusCode::CONFLICT);
        assert_eq!(error["code"], "idempotency_key_mismatch");

        // The fence id is part of the body binding: another fence id for the
        // same key is refused before any copy.
        let mut foreign = body.clone();
        foreign["fenceId"] = json!("fence-elsewhere");
        let (wrong_fence, error) = call(&h, Some(&token), &app.id, foreign).await;
        assert_eq!(wrong_fence, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_fence_mismatch");
    }

    #[tokio::test]
    async fn held_without_a_fence_is_refused_without_writes() {
        let (h, dest_objects, endpoint) = configured_harness().await;
        let app = h.seed_app("shop").await;
        // The edge page the old export gate looked at: not a fence.
        crate::db::set_project_state(&h.state.pool, &app.id, "held", "test")
            .await
            .unwrap();
        let token = grant(&h, &["instance:state"], "instance", None).await;
        let (status, error) = call(
            &h,
            Some(&token),
            &app.id,
            export_body(&endpoint, "op-active", "fence-absent"),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_fence_missing");
        assert!(dest_objects.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn destination_equal_to_source_is_refused() {
        let h = Harness::with_config(|cfg| {
            cfg.transfer_destination = Some(TransferDestination {
                endpoint: cfg.s3_endpoint.clone(),
                access_key_id: "dest-key".into(),
                secret_access_key: "dest-secret".into(),
                session_token: None,
                region: "us-east-1".into(),
            });
        })
        .await;
        let app = h.seed_app("shop").await;
        crate::db::set_project_state(&h.state.pool, &app.id, "held", "test")
            .await
            .unwrap();
        let endpoint = h.state.config.s3_endpoint.clone();
        let bucket = h.state.config.s3_bucket.clone();
        let token = grant(&h, &["instance:state"], "instance", None).await;
        let body = json!({
            "operationKey": "op-source",
            "fenceId": "fence-source",
            "destination": {
                "endpoint": endpoint,
                "bucket": bucket,
                "prefix": "source-prefix"
            }
        });
        let (status, error) = call(&h, Some(&token), &app.id, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
    }

    #[tokio::test]
    async fn non_empty_destination_prefix_is_refused() {
        let (h, dest_objects, endpoint) = configured_harness().await;
        let app = h.seed_app("shop").await;
        certified_fence(&h, &app, "fence-nonempty").await;
        seed_s3_object(
            &dest_objects,
            "exports/shop/already-here.txt",
            "old",
            Some("text/plain"),
            &[],
        );
        let token = grant(&h, &["instance:state"], "instance", None).await;
        let (status, error) = call(
            &h,
            Some(&token),
            &app.id,
            export_body(&endpoint, "op-nonempty", "fence-nonempty"),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_destination_not_empty");
        assert!(!dest_objects
            .lock()
            .unwrap()
            .keys()
            .any(|key| key.ends_with("manifest.json")));
    }

    #[tokio::test]
    async fn destination_endpoint_must_be_a_bare_origin_without_writes() {
        let (h, dest_objects, endpoint) = configured_harness().await;
        let app = h.seed_app("shop").await;
        certified_fence(&h, &app, "fence-origin").await;
        seed_s3_object(
            &h.s3_objects,
            "fleets/shop/cells/do:Room/own.json",
            r#"{"node":"n","epoch":1}"#,
            Some("application/json"),
            &[],
        );
        seed_s3_object(
            &h.s3_objects,
            "fleets/shop/cells/do:Room/ltx/e1/1.ltx",
            "one",
            Some("application/octet-stream"),
            &[],
        );
        let token = grant(&h, &["instance:state"], "instance", None).await;
        let authority = endpoint.split_once("://").expect("stub URL").1;
        for bad in [
            format!("{endpoint}/bucket"),
            format!("{endpoint}?query=1"),
            format!("{endpoint}#fragment"),
            format!("http://user:pass@{authority}"),
        ] {
            let (status, body) = call(
                &h,
                Some(&token),
                &app.id,
                export_body(&bad, "op-origin", "fence-origin"),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad:?}: {body}");
            assert!(
                dest_objects.lock().unwrap().is_empty(),
                "{bad:?} wrote to the destination"
            );
        }
    }

    #[tokio::test]
    async fn cosmetic_endpoint_spelling_replays_the_canonical_receipt() {
        let (h, dest_objects, endpoint) = configured_harness().await;
        let app = h.seed_app("shop").await;
        certified_fence(&h, &app, "fence-cosmetic").await;
        seed_s3_object(
            &h.s3_objects,
            "fleets/shop/cells/do:Room/own.json",
            r#"{"node":"n","epoch":1}"#,
            Some("application/json"),
            &[],
        );
        seed_s3_object(
            &h.s3_objects,
            "fleets/shop/cells/do:Room/ltx/e1/1.ltx",
            "one",
            Some("application/octet-stream"),
            &[],
        );
        let token = grant(&h, &["instance:state"], "instance", None).await;
        let cosmetic = format!("{}/", endpoint.replacen("http://", "HTTP://", 1));
        let (status, first) = call(
            &h,
            Some(&token),
            &app.id,
            export_body(&cosmetic, "op-cosmetic", "fence-cosmetic"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{first}");
        assert_eq!(first["destination"]["endpoint"], endpoint);

        let before = dest_objects.lock().unwrap().len();
        let (status, replay) = call(
            &h,
            Some(&token),
            &app.id,
            export_body(&endpoint, "op-cosmetic", "fence-cosmetic"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{replay}");
        assert_eq!(replay, first);
        assert_eq!(dest_objects.lock().unwrap().len(), before);
    }

    #[tokio::test]
    async fn overlong_multibyte_destination_key_is_refused_before_any_put() {
        let (h, dest_objects, endpoint) = configured_harness().await;
        let app = h.seed_app("shop").await;
        certified_fence(&h, &app, "fence-long-key").await;
        // A normal cell proves an accepted request would have written before
        // reaching the late R2 object.
        seed_s3_object(
            &h.s3_objects,
            "fleets/shop/cells/do:Room/own.json",
            r#"{"node":"n","epoch":1}"#,
            Some("application/json"),
            &[],
        );
        seed_s3_object(
            &h.s3_objects,
            "fleets/shop/cells/do:Room/ltx/e1/1.ltx",
            "one",
            Some("application/octet-stream"),
            &[],
        );
        seed_s3_object(
            &h.s3_objects,
            "fleets/shop/r2/aaa-short.txt",
            "short",
            Some("text/plain"),
            &[],
        );
        let long_key = format!("fleets/shop/r2/zzz-{}", "é".repeat(600));
        seed_s3_object(
            &h.s3_objects,
            &long_key,
            "long",
            Some("application/octet-stream"),
            &[],
        );
        let token = grant(&h, &["instance:state"], "instance", None).await;
        let (status, error) = call(
            &h,
            Some(&token),
            &app.id,
            export_body(&endpoint, "op-long-key", "fence-long-key"),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_key_too_long");
        assert!(
            dest_objects.lock().unwrap().is_empty(),
            "nothing may be written before key preflight"
        );
    }

    #[tokio::test]
    async fn potential_bundle_key_is_preflighted_without_a_local_mirror() {
        let (h, dest_objects, endpoint) = configured_harness().await;
        let app = h.seed_app("shop").await;
        certified_fence(&h, &app, "fence-bundle-key").await;
        let token = grant(&h, &["instance:state"], "instance", None).await;
        let mut body = export_body(&endpoint, "op-bundle-key", "fence-bundle-key");
        // The metadata keys fit, but the potential Git bundle key does not.
        body["destination"]["prefix"] = json!("p".repeat(1024 - "/manifest.json".len()));

        let (status, error) = call(&h, Some(&token), &app.id, body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_key_too_long");
        assert!(dest_objects.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn stale_running_claim_is_reclaimed_and_replays() {
        let (h, dest_objects, endpoint) = configured_harness().await;
        let app = h.seed_app("shop").await;
        certified_fence(&h, &app, "fence-stale").await;
        seed_s3_object(
            &h.s3_objects,
            "fleets/shop/cells/do:Room/own.json",
            r#"{"node":"n","epoch":1}"#,
            Some("application/json"),
            &[],
        );
        seed_s3_object(
            &h.s3_objects,
            "fleets/shop/cells/do:Room/ltx/e1/1.ltx",
            "one",
            Some("application/octet-stream"),
            &[],
        );
        let token = grant(&h, &["instance:state"], "instance", None).await;
        let body = export_body(&endpoint, "op-stale", "fence-stale");
        let (status, first) = call(&h, Some(&token), &app.id, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        dest_objects.lock().unwrap().clear();
        sqlx::query(
            "UPDATE transfer_export SET status = 'running', started_at = '2000-01-01T00:00:00.000Z', \
             finished_at = NULL, receipt = NULL WHERE project_id = ? AND operation_key = 'op-stale'",
        )
        .bind(&app.id)
        .execute(&h.state.pool)
        .await
        .unwrap();
        let (status, retried) = call(&h, Some(&token), &app.id, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{retried}");
        assert_ne!(retried["manifestKey"], Value::Null);
        let (status, replayed) = call(&h, Some(&token), &app.id, body).await;
        assert_eq!(status, StatusCode::OK, "{replayed}");
        assert_eq!(replayed, retried);
        let _ = first;
    }

    #[tokio::test]
    async fn quiescing_resumed_foreign_and_refreshed_fences_are_refused() {
        let (h, dest_objects, endpoint) = configured_harness().await;
        let app = h.seed_app("shop").await;
        let token = grant(&h, &["instance:state"], "instance", None).await;

        // A fence that has not certified a stop is not an export authority.
        let begun = crate::db::fence::begin(&h.state.pool, &app.id, "fence-live", "idem", "svc")
            .await
            .unwrap();
        assert!(matches!(begun, crate::db::fence::BeginFence::Started(_)));
        let (status, error) = call(
            &h,
            Some(&token),
            &app.id,
            export_body(&endpoint, "op-live", "fence-live"),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_fence_not_quiesced");
        assert!(dest_objects.lock().unwrap().is_empty());

        // A resumed fence is released, so it authorizes nothing.
        let row = crate::db::fence::get(&h.state.pool, &app.id)
            .await
            .unwrap()
            .unwrap();
        assert!(
            crate::db::fence::begin_resume(&h.state.pool, &app.id, "fence-live")
                .await
                .unwrap()
        );
        assert!(crate::db::fence::finish_resume(
            &h.state.pool,
            &app.id,
            "fence-live",
            &row.prior_state,
            &row.prior_desired,
        )
        .await
        .unwrap());
        let (status, error) = call(
            &h,
            Some(&token),
            &app.id,
            export_body(&endpoint, "op-live", "fence-live"),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_fence_not_quiesced");
        assert!(dest_objects.lock().unwrap().is_empty());

        // Another project's certified fence is not this project's authority.
        let other = h.seed_app("other").await;
        certified_fence(&h, &other, "fence-other").await;
        let (status, error) = call(
            &h,
            Some(&token),
            &app.id,
            export_body(&endpoint, "op-live", "fence-other"),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_fence_mismatch");

        // A refreshed fence replaces the row; the old id is stale.
        certified_fence(&h, &app, "fence-refreshed").await;
        let (status, error) = call(
            &h,
            Some(&token),
            &app.id,
            export_body(&endpoint, "op-live", "fence-live"),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_fence_mismatch");
        assert!(dest_objects.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn replay_after_resume_is_refused_and_writes_nothing() {
        let (h, dest_objects, endpoint) = configured_harness().await;
        let app = h.seed_app("shop").await;
        certified_fence(&h, &app, "fence-replay").await;
        seed_s3_object(
            &h.s3_objects,
            "fleets/shop/cells/do:Room/own.json",
            r#"{"node":"n","epoch":1}"#,
            Some("application/json"),
            &[],
        );
        seed_s3_object(
            &h.s3_objects,
            "fleets/shop/cells/do:Room/ltx/e1/1.ltx",
            "one",
            Some("application/octet-stream"),
            &[],
        );
        let token = grant(&h, &["instance:state"], "instance", None).await;
        let body = export_body(&endpoint, "op-replay", "fence-replay");
        let (status, first) = call(&h, Some(&token), &app.id, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        assert_eq!(first["fenceId"], "fence-replay");

        let row = crate::db::fence::get(&h.state.pool, &app.id)
            .await
            .unwrap()
            .unwrap();
        assert!(
            crate::db::fence::begin_resume(&h.state.pool, &app.id, "fence-replay")
                .await
                .unwrap()
        );
        assert!(crate::db::fence::finish_resume(
            &h.state.pool,
            &app.id,
            "fence-replay",
            &row.prior_state,
            &row.prior_desired,
        )
        .await
        .unwrap());
        let before = dest_objects.lock().unwrap().len();

        // The stored receipt is authority only under its still-quiesced
        // fence; a released fence cannot re-answer 200.
        let (status, error) = call(&h, Some(&token), &app.id, body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_fence_not_quiesced");
        assert_eq!(dest_objects.lock().unwrap().len(), before);
    }

    #[tokio::test]
    async fn competing_resume_waits_for_the_export() {
        let (h, _dest_objects, endpoint) = configured_harness().await;
        let app = h.seed_app("shop").await;
        certified_fence(&h, &app, "fence-race").await;
        seed_s3_object(
            &h.s3_objects,
            "fleets/shop/cells/do:Room/own.json",
            r#"{"node":"n","epoch":1}"#,
            Some("application/json"),
            &[],
        );
        seed_s3_object(
            &h.s3_objects,
            "fleets/shop/cells/do:Room/ltx/e1/1.ltx",
            "one",
            Some("application/octet-stream"),
            &[],
        );
        let token = grant(&h, &["instance:state"], "instance", None).await;
        let gate = crate::service::transfer::test_gate::arm(&app.id).await;

        let router = h.router.clone();
        let app_id = app.id.clone();
        let body = export_body(&endpoint, "op-race", "fence-race").to_string();
        let export_token = token.clone();
        let export = tokio::spawn(async move {
            let request = Request::post(format!("/api/v1/projects/{app_id}/transfer/export"))
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("Bearer {export_token}"))
                .body(Body::from(body))
                .unwrap();
            router.oneshot(request).await.unwrap()
        });
        gate.entered.notified().await;

        let resume_request = Request::post(format!("/api/v1/projects/{}/resume", app.id))
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::from(json!({"fenceId": "fence-race"}).to_string()))
            .unwrap();
        let mut resume = Box::pin(h.router.clone().oneshot(resume_request));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), &mut resume)
                .await
                .is_err(),
            "resume must wait for the export's fence"
        );
        gate.release.notify_one();
        let exported = export.await.unwrap();
        assert_eq!(exported.status(), StatusCode::OK);
        let resumed = resume.await.unwrap();
        assert_eq!(resumed.status(), StatusCode::OK);
        crate::service::transfer::test_gate::clear(&app.id).await;
    }

    #[tokio::test]
    async fn d1_export_maps_binding_display_name_and_identity_to_canonical_cell() {
        let (h, dest_objects, endpoint) = configured_harness().await;
        let app = h.seed_app("shop").await;
        certified_fence(&h, &app, "fence-d1").await;
        // Two declarations: one alias whose identity is its display name,
        // one with a Cloudflare id that the cell must derive from instead.
        sqlx::query("UPDATE app SET deployed_config = ? WHERE id = ?")
            .bind(
                json!({"d1_databases": [
                    {"binding": "ORDERS", "database_name": "orders"},
                    {
                        "binding": "CATALOG",
                        "database_name": "catalog",
                        "database_id": "8f1c2d4a-9b3e-4f5a-9c7d-1e2f3a4b5c6d"
                    }
                ]})
                .to_string(),
            )
            .bind(&app.id)
            .execute(&h.state.pool)
            .await
            .unwrap();
        for (cell, epoch, bytes) in [
            (
                "__D1Database:90ab46bbcb2db415216c967331ab44bcdd0dfe8677acbc3f41578110dce4f484",
                4_u64,
                "orders-cell-bytes",
            ),
            (
                "__D1Database:d3c41d5b5d8aa5115c9fbe0cd8e5e5ef3dde4e925c0bf38587ea68e6523235e5",
                9_u64,
                "catalog-cell-bytes",
            ),
        ] {
            seed_s3_object(
                &h.s3_objects,
                &format!("fleets/shop/cells/{cell}/own.json"),
                &format!(r#"{{"node":"fenced-node","epoch":{epoch}}}"#),
                Some("application/json"),
                &[],
            );
            seed_s3_object(
                &h.s3_objects,
                &format!("fleets/shop/cells/{cell}/ltx/e{epoch}/00000001-00000001.ltx"),
                bytes,
                Some("application/octet-stream"),
                &[("x-amz-meta-cello-owner", "fenced-node")],
            );
        }
        let token = grant(&h, &["instance:state"], "instance", None).await;
        let (status, receipt) = call(
            &h,
            Some(&token),
            &app.id,
            export_body(&endpoint, "op-d1", "fence-d1"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{receipt}");
        let expected = json!([
            {
                "binding": "CATALOG",
                "database": "catalog",
                "identity": "8f1c2d4a-9b3e-4f5a-9c7d-1e2f3a4b5c6d",
                "cell": "__D1Database:d3c41d5b5d8aa5115c9fbe0cd8e5e5ef3dde4e925c0bf38587ea68e6523235e5",
                "keyPrefix": "exports/shop/fleets/shop/cells/__D1Database:d3c41d5b5d8aa5115c9fbe0cd8e5e5ef3dde4e925c0bf38587ea68e6523235e5",
                "verification": "required_at_import"
            },
            {
                "binding": "ORDERS",
                "database": "orders",
                "identity": "orders",
                "cell": "__D1Database:90ab46bbcb2db415216c967331ab44bcdd0dfe8677acbc3f41578110dce4f484",
                "keyPrefix": "exports/shop/fleets/shop/cells/__D1Database:90ab46bbcb2db415216c967331ab44bcdd0dfe8677acbc3f41578110dce4f484",
                "verification": "required_at_import"
            }
        ]);
        assert_eq!(receipt["d1"], expected);

        let map = dest_objects.lock().unwrap().clone();
        let keys: Vec<&String> = map.keys().filter(|key| !key.starts_with('\u{0}')).collect();
        // Each declaration maps to the exact exported object keys; neither
        // the binding nor the display name addresses a different cell.
        for key in [
            "exports/shop/fleets/shop/cells/__D1Database:90ab46bbcb2db415216c967331ab44bcdd0dfe8677acbc3f41578110dce4f484/ltx/e4/00000001-00000001.ltx",
            "exports/shop/fleets/shop/cells/__D1Database:d3c41d5b5d8aa5115c9fbe0cd8e5e5ef3dde4e925c0bf38587ea68e6523235e5/ltx/e9/00000001-00000001.ltx",
        ] {
            assert!(keys.contains(&&key.to_string()), "{keys:?}");
        }
        assert!(keys.iter().all(|key| !key.ends_with(".sql")), "{keys:?}");
        let manifest: Value =
            serde_json::from_str(map.get("exports/shop/manifest.json").unwrap()).unwrap();
        assert_eq!(manifest["d1"], expected);
        assert_eq!(manifest["snapshot"]["atomic"], false);
        let owner: Value = serde_json::from_str(
            map.get("exports/shop/fleets/shop/cells/__D1Database:d3c41d5b5d8aa5115c9fbe0cd8e5e5ef3dde4e925c0bf38587ea68e6523235e5/own.json")
                .unwrap(),
        )
        .unwrap();
        assert_eq!(owner, json!({"node": "", "epoch": 9}));
    }

    #[tokio::test]
    async fn kv_blob_namespaces_export_with_exact_headers() {
        let (h, dest_objects, endpoint) = configured_harness().await;
        let app = h.seed_app("shop").await;
        certified_fence(&h, &app, "fence-kv").await;
        // One representative body in each portable Cello 0.3.9 BlobRef
        // namespace: legacy `kv/blobs/<cell>/<digest>` and epoch-scoped
        // `kv/blobs-v2/<cell>/e<epoch>/<digest>`. The cell is the KV
        // namespace identity plus its shard, which is where `cell_name`
        // puts the slash.
        let legacy_digest = "a".repeat(64);
        let v2_digest = "b".repeat(64);
        let legacy_key = format!("fleets/shop/kv/blobs/ns-a1b2/0/{legacy_digest}");
        let v2_key = format!("fleets/shop/kv/blobs-v2/ns-a1b2/0/e7/{v2_digest}");
        let legacy_headers = [
            ("content-type", "application/octet-stream"),
            ("content-encoding", "gzip"),
            ("cache-control", "public, max-age=60"),
            ("content-language", "en-GB"),
            ("content-disposition", "inline; filename=\"legacy.bin\""),
            ("x-amz-meta-cello-kind", "kv-blob-legacy"),
        ];
        let v2_headers = [
            ("content-type", "application/octet-stream"),
            ("content-encoding", "br"),
            ("cache-control", "private, no-store"),
            ("content-language", "de"),
            ("content-disposition", "attachment; filename=\"v2.bin\""),
            ("x-amz-meta-cello-kind", "kv-blob-v2"),
        ];
        seed_s3_object_with_headers(
            &h.s3_objects,
            &legacy_key,
            "legacy-blob-bytes",
            &legacy_headers,
        );
        seed_s3_object_with_headers(&h.s3_objects, &v2_key, "v2-blob-bytes", &v2_headers);
        // Nothing else under kv/ is portable project state.
        seed_s3_object(
            &h.s3_objects,
            "fleets/shop/kv/notes/readme",
            "not-a-value-body",
            Some("application/json"),
            &[],
        );
        let token = grant(&h, &["instance:state"], "instance", None).await;
        let (status, receipt) = call(
            &h,
            Some(&token),
            &app.id,
            export_body(&endpoint, "op-kv", "fence-kv"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{receipt}");
        let map = dest_objects.lock().unwrap().clone();
        let manifest: Value =
            serde_json::from_str(map.get("exports/shop/manifest.json").unwrap()).unwrap();
        for (source_key, body, headers) in [
            (legacy_key.as_str(), "legacy-blob-bytes", legacy_headers),
            (v2_key.as_str(), "v2-blob-bytes", v2_headers),
        ] {
            let dest_key = format!("exports/shop/{source_key}");
            let expected: std::collections::BTreeMap<String, String> = headers
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect();
            assert_eq!(
                s3_object_headers(&dest_objects, &dest_key),
                Some(expected.clone()),
                "{dest_key}"
            );
            let entry = manifest["objects"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["key"].as_str() == Some(dest_key.as_str()))
                .unwrap_or_else(|| panic!("missing manifest entry for {dest_key}"));
            assert_eq!(entry["headers"], serde_json::to_value(&expected).unwrap());
            assert_eq!(entry["size"].as_u64().unwrap(), body.len() as u64);
            assert_eq!(
                entry["sha256"].as_str().unwrap(),
                crate::host::transfer::sha256_hex(body.as_bytes())
            );
        }
        let kinds: Vec<&str> = manifest["objects"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|entry| entry["kind"].as_str())
            .collect();
        assert!(kinds.contains(&"kv-blob"), "{kinds:?}");
        assert!(kinds.contains(&"kv-blob-v2"), "{kinds:?}");
        assert!(!map.contains_key("exports/shop/fleets/shop/kv/notes/readme"));
        assert!(map.keys().all(|key| !key.contains("kv/notes")));
    }

    #[tokio::test]
    async fn headerless_ltx_object_exports_with_a_default_content_type() {
        let (h, dest_objects, endpoint) = configured_harness().await;
        let app = h.seed_app("shop").await;
        certified_fence(&h, &app, "fence-ltx").await;
        seed_s3_object(
            &h.s3_objects,
            "fleets/shop/cells/do:Room/own.json",
            r#"{"node":"source-node","epoch":7}"#,
            Some("application/json"),
            &[],
        );
        // The real Cello LTX shape: the replica store writes only the
        // Litestream timestamp as object metadata, so the source object has
        // no content-type at all.
        let source_key = "fleets/shop/cells/do:Room/ltx/e7/00000001-00000001.ltx";
        let dest_key = format!("exports/shop/{source_key}");
        seed_s3_object_with_headers(
            &h.s3_objects,
            source_key,
            "ltx-bytes",
            &[("x-amz-meta-litestream-timestamp", "2026-12-10T00:00:00Z")],
        );
        let token = grant(&h, &["instance:state"], "instance", None).await;
        let (status, receipt) = call(
            &h,
            Some(&token),
            &app.id,
            export_body(&endpoint, "op-ltx", "fence-ltx"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{receipt}");

        let expected: std::collections::BTreeMap<String, String> = [
            (
                "content-type".to_string(),
                "application/octet-stream".to_string(),
            ),
            (
                "x-amz-meta-litestream-timestamp".to_string(),
                "2026-12-10T00:00:00Z".to_string(),
            ),
        ]
        .into_iter()
        .collect();
        // The destination holds the default content type next to the source
        // metadata, and the bytes are the source bytes.
        assert_eq!(
            s3_object_headers(&dest_objects, &dest_key),
            Some(expected.clone()),
            "{dest_key}"
        );
        let map = dest_objects.lock().unwrap().clone();
        assert_eq!(map.get(&dest_key).map(String::as_str), Some("ltx-bytes"));

        // The manifest records the same header set the destination holds, so
        // an importer verifies that exact set back.
        let manifest: Value =
            serde_json::from_str(map.get("exports/shop/manifest.json").unwrap()).unwrap();
        let entry = manifest["objects"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["key"].as_str() == Some(dest_key.as_str()))
            .unwrap_or_else(|| panic!("missing manifest entry for {dest_key}"));
        assert_eq!(entry["headers"], serde_json::to_value(&expected).unwrap());
        assert_eq!(entry["size"].as_u64().unwrap(), 9);
        assert_eq!(
            entry["sha256"].as_str().unwrap(),
            crate::host::transfer::sha256_hex(b"ltx-bytes")
        );
    }

    #[tokio::test]
    async fn d1_export_refuses_an_invalid_database_id_without_writing() {
        let (h, dest_objects, endpoint) = configured_harness().await;
        let app = h.seed_app("shop").await;
        certified_fence(&h, &app, "fence-d1-bad").await;
        // Exportable source objects, so a D1 refusal after the first copy
        // would leave a partial prefix instead of writing nothing.
        seed_s3_object(
            &h.s3_objects,
            "fleets/shop/cells/do:Room/own.json",
            r#"{"node":"n","epoch":1}"#,
            Some("application/json"),
            &[],
        );
        seed_s3_object(
            &h.s3_objects,
            "fleets/shop/cells/do:Room/ltx/e1/1.ltx",
            "one",
            Some("application/octet-stream"),
            &[],
        );
        // A present non-string `database_id` is what the released resolver
        // refuses. It must never be treated as absent and mapped to the
        // display name's cell.
        sqlx::query("UPDATE app SET deployed_config = ? WHERE id = ?")
            .bind(
                json!({"d1_databases": [{
                    "binding": "ORDERS",
                    "database_name": "orders",
                    "database_id": 731946
                }]})
                .to_string(),
            )
            .bind(&app.id)
            .execute(&h.state.pool)
            .await
            .unwrap();
        let token = grant(&h, &["instance:state"], "instance", None).await;
        let (status, body) = call(
            &h,
            Some(&token),
            &app.id,
            export_body(&endpoint, "op-d1-bad", "fence-d1-bad"),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert!(!body.to_string().contains("731946"), "{body}");
        assert!(dest_objects.lock().unwrap().is_empty());
        let state: String = sqlx::query_scalar(
            "SELECT status FROM transfer_export WHERE project_id = ? AND operation_key = 'op-d1-bad'",
        )
        .bind(&app.id)
        .fetch_one(&h.state.pool)
        .await
        .unwrap();
        assert_eq!(state, "failed");
    }

    #[tokio::test]
    async fn cancelled_caller_leaves_a_replayable_receipt() {
        let (h, dest_objects, endpoint) = configured_harness().await;
        let app = h.seed_app("shop").await;
        certified_fence(&h, &app, "fence-cancel").await;
        seed_s3_object(
            &h.s3_objects,
            "fleets/shop/cells/do:Room/own.json",
            r#"{"node":"n","epoch":1}"#,
            Some("application/json"),
            &[],
        );
        seed_s3_object(
            &h.s3_objects,
            "fleets/shop/cells/do:Room/ltx/e1/1.ltx",
            "one",
            Some("application/octet-stream"),
            &[],
        );
        let token = grant(&h, &["instance:state"], "instance", None).await;
        let gate = crate::service::transfer::test_gate::arm(&app.id).await;
        let app_id = app.id.clone();
        let body = export_body(&endpoint, "op-cancel", "fence-cancel").to_string();
        let export_token = token.clone();
        let router = h.router.clone();
        let caller = tokio::spawn(async move {
            let request = Request::post(format!("/api/v1/projects/{app_id}/transfer/export"))
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("Bearer {export_token}"))
                .body(Body::from(body))
                .unwrap();
            router.oneshot(request).await
        });
        gate.entered.notified().await;
        // The client goes away after admission. The export task is detached
        // from the request and must still finish with the receipt.
        caller.abort();
        let _ = caller.await;
        gate.release.notify_one();
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            gate.completed.notified(),
        )
        .await
        .expect("the cancelled export must finish");
        let status: String = sqlx::query_scalar(
            "SELECT status FROM transfer_export WHERE project_id = ? AND operation_key = 'op-cancel'",
        )
        .bind(&app.id)
        .fetch_one(&h.state.pool)
        .await
        .unwrap();
        assert_eq!(status, "completed", "the cancelled export must finish");
        crate::service::transfer::test_gate::clear(&app.id).await;

        let (status, receipt) = call(
            &h,
            Some(&token),
            &app.id,
            export_body(&endpoint, "op-cancel", "fence-cancel"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{receipt}");
        assert_eq!(receipt["fenceId"], "fence-cancel");
        assert!(dest_objects
            .lock()
            .unwrap()
            .contains_key("exports/shop/manifest.json"));
    }

    #[tokio::test]
    async fn verification_projects_the_exact_serving_snapshot() {
        let h = Harness::with_config(|cfg| cfg.cf_zone_id = Some("zone-test".into())).await;
        let app = h.seed_app("shop").await;
        let config = json!({
            "name": "shop",
            "vars": {"SECRET": "must-not-leak"},
            "d1_databases": [
                {"binding": "B", "database_name": "b", "database_id": "db-b"},
                {"binding": "A", "database_name": "a"}
            ],
            "r2_buckets": [{"binding": "FILES", "bucket_name": "files"}],
            "triggers": {"crons": ["*/5 * * * *"]},
        })
        .to_string();
        set_deployed_config(&h, &app, Some(&config)).await;
        let fingerprint = crate::config_fingerprint::activated_config_fingerprint(Some(&config));
        let (target_id, attempt_id) = seed_verification_target(
            &h,
            &app,
            Some("sha-serving"),
            Some("sha-serving"),
            7,
            Some(("sha-serving", 7, "serving", "deploy")),
            Some(&fingerprint),
        )
        .await;
        let attempt_id = attempt_id.expect("attempt");
        sqlx::query("UPDATE app SET last_deploy_sha = 'sha-serving' WHERE id = ?")
            .bind(&app.id)
            .execute(&h.state.pool)
            .await
            .unwrap();
        seed_domain(&h, &app, "verified.example", "verified", Some("active")).await;
        seed_domain(&h, &app, "pending.example", "pending", Some("pending")).await;
        sqlx::query(
            "INSERT INTO project_state (app_id, state, updated_at, updated_by) VALUES (?, 'held', ?, 'test')",
        )
        .bind(&app.id)
        .bind(crate::models::now_iso())
        .execute(&h.state.pool)
        .await
        .unwrap();

        let token = grant(&h, &["project:read"], "project", Some(&app.id)).await;
        let (status, body) = verification_call(&h, Some(&token), &app.id).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "ok");
        assert_eq!(body["manifestAssociation"], "verified");
        assert!(!body["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue["code"] == "manifest_association_unproven"));
        assert_eq!(body["target"]["id"], target_id);
        assert_eq!(body["target"]["currentGeneration"], 7);
        assert_eq!(body["target"]["servingDeploymentId"], attempt_id);
        assert_eq!(body["attempt"]["id"], attempt_id);
        assert_eq!(body["attempt"]["generation"], 7);
        assert_eq!(body["attempt"]["status"], "serving");
        assert_eq!(body["manifest"]["source"], "app.deployed_config");
        assert_eq!(body["manifest"]["algorithm"], "sha256");
        assert_eq!(body["manifest"]["sha256"].as_str().unwrap().len(), 64);
        assert_eq!(body["manifest"]["bindings"]["d1"][0]["binding"], "A");
        assert_eq!(body["manifest"]["bindings"]["d1"][1]["binding"], "B");
        assert_eq!(body["manifest"]["bindings"]["r2"][0]["binding"], "FILES");
        assert_eq!(
            body["manifest"]["bindings"]["crons"],
            json!(["*/5 * * * *"])
        );
        assert_eq!(body["projectState"], "held");
        assert_eq!(body["domains"].as_array().unwrap().len(), 2);
        assert_eq!(body["domains"][0]["hostname"], "pending.example");
        assert_eq!(body["domains"][0]["claimStatus"], "pending");
        assert_eq!(body["domains"][0]["observedCfStatus"], "pending");
        assert_eq!(
            body["domainSeal"]["zoneProvenance"],
            "configured-not-recorded"
        );
        assert_eq!(body["domainSeal"]["verifiedDomains"], 1);
        assert_eq!(body["domainSeal"]["zoneDigest"].as_str().unwrap().len(), 64);
        let serialized = body.to_string();
        assert!(!serialized.contains("must-not-leak"));

        // The grant is project-scoped: another project is a 403 even when it
        // exists, and an instance-scoped project:read grant reaches an
        // unknown project's 404.
        let other = h.seed_app("other").await;
        let (forbidden, _) = verification_call(&h, Some(&token), &other.id).await;
        assert_eq!(forbidden, StatusCode::FORBIDDEN);
        let instance = grant(&h, &["project:read"], "instance", None).await;
        let (missing, body) = verification_call(&h, Some(&instance), "no-such-project").await;
        assert_eq!(missing, StatusCode::NOT_FOUND, "{body}");
        let (unauthorized, _) = verification_call(&h, None, &app.id).await;
        assert_eq!(unauthorized, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn verification_accepts_an_explicit_no_config_match() {
        let h = Harness::new().await;
        let app = h.seed_app("static").await;
        let no_config = crate::config_fingerprint::no_config_fingerprint();
        seed_verification_target(
            &h,
            &app,
            Some("sha"),
            Some("sha"),
            1,
            Some(("sha", 1, "serving", "deploy")),
            Some(&no_config),
        )
        .await;
        sqlx::query("UPDATE app SET last_deploy_sha = 'sha' WHERE id = ?")
            .bind(&app.id)
            .execute(&h.state.pool)
            .await
            .unwrap();

        let token = grant(&h, &["project:read"], "project", Some(&app.id)).await;
        let (status, body) = verification_call(&h, Some(&token), &app.id).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "ok");
        assert_eq!(body["manifestAssociation"], "verified_no_config");
        assert!(body["manifest"].is_null());
        assert!(!body["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue["code"] == "missing_deployed_manifest"));
    }

    #[tokio::test]
    async fn verification_reports_missing_and_mismatched_associations() {
        let h = Harness::new().await;
        let app = h.seed_app("shop").await;
        let (target_id, attempt_id) = seed_verification_target(
            &h,
            &app,
            Some("sha-desired"),
            Some("sha-serving"),
            5,
            Some(("sha-other", 4, "superseded", "deploy")),
            None,
        )
        .await;
        let attempt_id = attempt_id.expect("attempt");
        // An attempt row that claims another real target is drift, not a
        // second source of truth.
        let other_app = h.seed_app("other").await;
        let (other_target, _) =
            seed_verification_target(&h, &other_app, None, None, 0, None, None).await;
        sqlx::query("UPDATE target_deployment SET target_id = ? WHERE id = ?")
            .bind(&other_target)
            .bind(&attempt_id)
            .execute(&h.state.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE app SET last_deploy_sha = 'sha-legacy' WHERE id = ?")
            .bind(&app.id)
            .execute(&h.state.pool)
            .await
            .unwrap();
        set_deployed_config(&h, &app, Some(r#"{"d1_databases":[{"binding":"DB"}]}"#)).await;
        seed_domain(&h, &app, "pending.example", "pending", Some("active")).await;

        let token = grant(&h, &["project:read"], "project", Some(&app.id)).await;
        let (status, body) = verification_call(&h, Some(&token), &app.id).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "drift");
        assert_eq!(body["target"]["id"], target_id);
        assert!(body["manifest"].is_null());
        let codes: Vec<&str> = body["issues"]
            .as_array()
            .unwrap()
            .iter()
            .map(|issue| issue["code"].as_str().unwrap())
            .collect();
        for code in [
            "serving_attempt_target_mismatch",
            "serving_attempt_sha_mismatch",
            "serving_attempt_not_serving",
            "generation_drift",
            "desired_sha_ahead",
            "legacy_serving_mismatch",
            "unidentified_binding_declaration",
        ] {
            assert!(codes.contains(&code), "{codes:?}");
        }
        // A pending claim is never promoted by an observed active CF object;
        // there is no verified domain, so no seal.
        assert_eq!(body["domains"][0]["claimStatus"], "pending");
        assert_eq!(body["domains"][0]["observedCfStatus"], "active");
        assert!(body["domainSeal"].is_null());
    }

    #[tokio::test]
    async fn verification_does_not_treat_a_same_sha_as_manifest_proof() {
        let h = Harness::new().await;
        let app = h.seed_app("shop").await;
        let observed_config = r#"{"triggers":{"crons":["0 0 * * *"]}}"#;
        let activated_config = r#"{"triggers":{"crons":["30 1 * * *"]}}"#;
        set_deployed_config(&h, &app, Some(observed_config)).await;
        let activated_fingerprint =
            crate::config_fingerprint::activated_config_fingerprint(Some(activated_config));
        let (target_id, attempt_id) = seed_verification_target(
            &h,
            &app,
            Some("same-sha"),
            Some("same-sha"),
            2,
            Some(("same-sha", 2, "serving", "deploy")),
            Some(&activated_fingerprint),
        )
        .await;
        let now = crate::models::now_iso();
        // The previous generation deployed the same SHA with different
        // settings; the durable rows cannot say which config the serving
        // attempt activated.
        sqlx::query(
            "INSERT INTO target_deployment \
             (id, target_id, generation, sha, intent, status, error, deploy_id, created_at, updated_at) \
             VALUES ('attempt-old', ?, 1, 'same-sha', 'deploy', 'superseded', NULL, NULL, ?, ?)",
        )
        .bind(&target_id)
        .bind(&now)
        .bind(&now)
        .execute(&h.state.pool)
        .await
        .unwrap();
        sqlx::query("UPDATE app SET last_deploy_sha = 'same-sha' WHERE id = ?")
            .bind(&app.id)
            .execute(&h.state.pool)
            .await
            .unwrap();

        let token = grant(&h, &["project:read"], "project", Some(&app.id)).await;
        let (status, body) = verification_call(&h, Some(&token), &app.id).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["attempt"]["id"], attempt_id.expect("attempt"));
        assert_eq!(body["manifestAssociation"], "mismatch");
        assert_eq!(body["status"], "drift");
        assert_eq!(body["manifest"]["bindings"]["crons"], json!(["0 0 * * *"]));
        assert!(body["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue["code"] == "manifest_association_mismatch"));
    }

    #[tokio::test]
    async fn verification_marks_legacy_activation_as_unproven() {
        let h = Harness::new().await;
        let app = h.seed_app("legacy").await;
        set_deployed_config(
            &h,
            &app,
            Some(r#"{"r2_buckets":[{"binding":"FILES","bucket_name":"files"}]}"#),
        )
        .await;
        // A serving row that predates the fingerprint column has no proof;
        // the observed config must not be promoted to a match.
        seed_verification_target(
            &h,
            &app,
            Some("sha"),
            Some("sha"),
            1,
            Some(("sha", 1, "serving", "deploy")),
            None,
        )
        .await;
        sqlx::query("UPDATE app SET last_deploy_sha = 'sha' WHERE id = ?")
            .bind(&app.id)
            .execute(&h.state.pool)
            .await
            .unwrap();

        let token = grant(&h, &["project:read"], "project", Some(&app.id)).await;
        let (status, body) = verification_call(&h, Some(&token), &app.id).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["manifestAssociation"], "unproven");
        assert_eq!(body["status"], "drift");
        assert!(body["manifest"].is_object());
        assert!(body["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue["code"] == "manifest_association_unproven"));
    }

    #[tokio::test]
    async fn verification_reports_no_target_and_no_serving_deployment() {
        let h = Harness::new().await;
        let app = h.seed_app("shop").await;
        let token = grant(&h, &["project:read"], "project", Some(&app.id)).await;

        let (status, body) = verification_call(&h, Some(&token), &app.id).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "no_target");
        assert_eq!(body["manifestAssociation"], "no_serving_attempt");
        assert_eq!(body["projectState"], "active");
        assert!(body["target"].is_null());
        assert!(body["attempt"].is_null());
        assert!(body["manifest"].is_null());
        assert!(body["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue["code"] == "no_production_target"));

        seed_verification_target(&h, &app, None, None, 0, None, None).await;
        let (status, body) = verification_call(&h, Some(&token), &app.id).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "no_serving_deployment");
        assert!(body["attempt"].is_null());
        assert!(body["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue["code"] == "no_serving_deployment"));
    }

    #[tokio::test]
    async fn verification_is_read_only_and_does_not_touch_the_store() {
        let h = Harness::new().await;
        let app = h.seed_app("shop").await;
        set_deployed_config(
            &h,
            &app,
            Some(r#"{"r2_buckets":[{"binding":"FILES","bucket_name":"files"}]}"#),
        )
        .await;
        seed_verification_target(
            &h,
            &app,
            Some("sha"),
            Some("sha"),
            1,
            Some(("sha", 1, "serving", "deploy")),
            None,
        )
        .await;
        seed_domain(&h, &app, "example.com", "verified", Some("active")).await;

        let count = |table: &'static str| {
            let pool = h.state.pool.clone();
            async move {
                let sql = format!("SELECT COUNT(*) FROM {table}");
                sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql))
                    .fetch_one(&pool)
                    .await
                    .unwrap()
            }
        };
        let before_targets = count("deployment_target").await;
        let before_attempts = count("target_deployment").await;
        let before_domains = count("app_domain").await;
        let before_cf = count("domain_cf").await;
        let before_states = count("project_state").await;
        let before_audit = count("audit_log").await;
        let before_events = count("app_event").await;

        let token = grant(&h, &["project:read"], "project", Some(&app.id)).await;
        let (status, body) = verification_call(&h, Some(&token), &app.id).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // The inner projection takes an existing transaction and never
        // begins its own: a write transaction can read the same snapshot.
        let mut tx = h.state.pool.begin().await.unwrap();
        sqlx::query("UPDATE app SET name = name WHERE id = ?")
            .bind(&app.id)
            .execute(&mut *tx)
            .await
            .unwrap();
        let inline =
            crate::service::transfer_verification::project_verification_in(&mut tx, None, &app.id)
                .await
                .unwrap()
                .expect("project");
        tx.rollback().await.unwrap();
        assert_eq!(inline.manifest_association, "unproven");

        assert_eq!(count("deployment_target").await, before_targets);
        assert_eq!(count("target_deployment").await, before_attempts);
        assert_eq!(count("app_domain").await, before_domains);
        assert_eq!(count("domain_cf").await, before_cf);
        assert_eq!(count("project_state").await, before_states);
        assert_eq!(count("audit_log").await, before_audit);
        assert_eq!(count("app_event").await, before_events);
        assert!(h.s3_objects.lock().unwrap().is_empty());
    }
}
