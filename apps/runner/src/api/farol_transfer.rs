//! `POST /v2/projects/{id}/transfer/export` (stack spec §7): the operator
//! move's data export. Instance-level (`instance:state`/`instance:admin`)
//! and project-confined; the service owns validation, idempotency, audit and
//! every byte-level verification. Destination credentials are read from the
//! runner environment (`NOITE_TRANSFER_DEST_*`) and never appear in this
//! module's schema.

use axum::{
    extract::{Path, State},
    routing::post,
    Extension, Json, Router,
};

use crate::api_error::ApiError;
use crate::authority::Access;
use crate::service::transfer::{
    self, CellView, D1View, DestinationView, ExportBody, ExportDestination, ExportReceipt, GitView,
    SecretsView,
};
use crate::AppState;

/// v2 route table for this module (merged by the parent `/v2` router).
pub fn router() -> Router<AppState> {
    Router::new().route(
        "/v2/projects/{project_id}/transfer/export",
        post(export_handler),
    )
}

/// OpenAPI surface: one path plus the request/response schemas. No schema
/// here carries a credential: the destination endpoint/bucket/prefix are
/// operator input, and the destination keys ride only in the runner's env.
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(export_handler),
    components(schemas(
        ExportBody,
        ExportDestination,
        ExportReceipt,
        DestinationView,
        CellView,
        D1View,
        GitView,
        SecretsView
    ))
)]
pub(super) struct TransferApi;

#[utoipa::path(
    post,
    path = "/v2/projects/{project_id}/transfer/export",
    params(("project_id" = String, Path, description = "Project id")),
    request_body = ExportBody,
    responses(
        (status = 200, description = "Export finished (or an idempotent replay returned the stored receipt)", body = ExportReceipt),
        (status = 400, description = "Malformed destination/operation key, or no transfer destination configured"),
        (status = 401, description = "No valid runner grant"),
        (status = 403, description = "Grant is not instance:state/admin or not scoped to this project"),
        (status = 404, description = "No such project"),
        (status = 409, description = "Idempotency conflict, source not held, destination not empty, export in progress/failed, object over 5 GiB, or a copy failed verification (typed codes: idempotency_key_mismatch, transfer_in_progress, transfer_failed, transfer_source_not_held, transfer_destination_not_empty, transfer_object_too_large, transfer_size_mismatch, transfer_hash_mismatch, transfer_metadata_mismatch, transfer_integrity_failed, transfer_claim_lost)"),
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

#[cfg(test)]
mod tests {
    use crate::api::tests::Harness;
    use crate::config::TransferDestination;
    use crate::testutil::{s3_object_meta, seed_s3_object};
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

    async fn call(
        h: &Harness,
        token: Option<&str>,
        project_id: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let mut builder = Request::post(format!("/v2/projects/{project_id}/transfer/export"))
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

    fn export_body(destination: &str, key: &str) -> Value {
        json!({
            "operationKey": key,
            "destination": {
                "endpoint": destination,
                "bucket": "destination",
                "prefix": "exports/shop"
            }
        })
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

    #[tokio::test]
    async fn unauthorized_and_wrong_scope_callers_are_refused() {
        let (h, dest_objects, endpoint) = configured_harness().await;
        let app = h.seed_app("shop").await;
        // The configured endpoint is a real stub; this test only proves the
        // 401/403 gates run before any copy.
        let body = export_body(&endpoint, "op-1");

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
        // the source is held.
        crate::db::set_project_state(&h.state.pool, &app.id, "held", "test")
            .await
            .unwrap();
        let instance = grant(&h, &["instance:state"], "instance", None).await;
        let (status, receipt) = call(&h, Some(&instance), &app.id, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{receipt}");
    }

    #[tokio::test]
    async fn export_preserves_metadata_blanks_owner_and_records_hashes() {
        let (h, dest_objects, endpoint) = configured_harness().await;
        let app = h.seed_app("shop").await;
        crate::db::set_project_state(&h.state.pool, &app.id, "held", "test")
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
            export_body(&endpoint, "op-metadata"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{receipt}");
        assert_eq!(receipt["projectId"], app.id);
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
        crate::db::set_project_state(&h.state.pool, &app.id, "held", "test")
            .await
            .unwrap();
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
        let body = export_body(&endpoint, "op-repeat");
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
    }

    #[tokio::test]
    async fn active_source_is_refused_without_writes() {
        let (h, dest_objects, endpoint) = configured_harness().await;
        let app = h.seed_app("shop").await;
        let token = grant(&h, &["instance:state"], "instance", None).await;
        let (status, error) = call(
            &h,
            Some(&token),
            &app.id,
            export_body(&endpoint, "op-active"),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_source_not_held");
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
        crate::db::set_project_state(&h.state.pool, &app.id, "held", "test")
            .await
            .unwrap();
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
            export_body(&endpoint, "op-nonempty"),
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
    async fn stale_running_claim_is_reclaimed_and_replays() {
        let (h, dest_objects, endpoint) = configured_harness().await;
        let app = h.seed_app("shop").await;
        crate::db::set_project_state(&h.state.pool, &app.id, "held", "test")
            .await
            .unwrap();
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
        let body = export_body(&endpoint, "op-stale");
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
}
