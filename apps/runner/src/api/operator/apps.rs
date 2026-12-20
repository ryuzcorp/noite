//! App CRUD + health/readiness (thin adapters over `service::projects`).
use std::time::Duration;

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;

use crate::api::operator::sse::poll_stream;
use crate::models::{CreateApp, PatchApp, RenameApp};
use crate::service;
use crate::AppState;

pub async fn health(State(state): State<AppState>) -> impl IntoResponse {
    Json(crate::service::instance::health(&state).await)
}

/// Readiness for the edge: 200 only when every probe holds (see
/// `service::instance::readiness`); the body names the failing ones.
pub async fn ready(State(state): State<AppState>) -> impl IntoResponse {
    let (ok, body) = crate::service::instance::readiness(&state).await;
    if ok {
        Json(body).into_response()
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, Json(body)).into_response()
    }
}

pub async fn list_apps(State(state): State<AppState>) -> impl IntoResponse {
    service::projects::list(&state).await.map(Json)
}

pub async fn create_app(
    State(state): State<AppState>,
    Json(body): Json<CreateApp>,
) -> impl IntoResponse {
    service::projects::create(
        &state,
        &body.name,
        &body.slug,
        body.user_id.as_deref(),
        body.source.as_ref(),
    )
    .await
    .map(|app| (StatusCode::CREATED, Json(app)))
}

/// Retry a failed import (A2) with the source the app was created from.
pub async fn retry_import(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    service::projects::retry_import(&state, &id).await.map(Json)
}
/// The Sync from GitHub status: the stored origin, the last synced sha, the
/// current tip and how many Noite commits a sync would overwrite.
pub async fn github_sync_status(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    service::github_sync::status(&state, &id).await.map(Json)
}

/// Force sync the production branch with the GitHub origin (one new commit
/// with the origin's tree, then the normal deploy path). A sync that would
/// overwrite Noite commits needs `confirm`; a stale `expectedTip` is a 409.
pub async fn sync_from_github(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<service::github_sync::GithubSyncBody>,
) -> impl IntoResponse {
    service::github_sync::sync(&state, &id, &body)
        .await
        .map(Json)
}

pub async fn get_app(State(state): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    service::projects::get(&state, &id).await.map(Json)
}

/// Look an app up by slug (API clients and the git-auth hook have a slug,
/// not an id).
pub async fn get_app_by_slug(
    State(state): State<AppState>,
    Path(slug): Path<String>,
) -> impl IntoResponse {
    service::projects::get_by_slug(&state, &slug)
        .await
        .map(Json)
}

pub async fn patch_app(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<PatchApp>,
) -> impl IntoResponse {
    service::projects::patch(&state, &id, body.desired_state.as_deref())
        .await
        .map(Json)
}

pub async fn rename_app(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<RenameApp>,
) -> impl IntoResponse {
    service::projects::rename(&state, &id, body.name.as_deref(), body.slug.as_deref())
        .await
        .map(Json)
}

pub async fn delete_app(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    // 204 once the purge finished; 202 while it still runs in the
    // background (the app is already gone from every listing).
    service::projects::delete(&state, &id)
        .await
        .map(|deletion| match deletion {
            service::projects::Deletion::Done => StatusCode::NO_CONTENT.into_response(),
            service::projects::Deletion::InProgress => {
                (StatusCode::ACCEPTED, Json(json!({ "deleting": true }))).into_response()
            }
        })
}

/// Park an app now (SPEC, Scale to zero), skipping the idle check — the
/// operator's lever, and how tests exercise wake-on-request without waiting
/// out the idle threshold. 409 when the app cannot sleep (stopped,
/// undeployed, already asleep, or not running yet).
pub async fn sleep_app(State(state): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    match service::projects::sleep(&state, &id).await {
        Ok(true) => (StatusCode::OK, Json(json!({ "ok": true, "asleep": true }))).into_response(),
        Ok(false) => crate::api_error::ApiError::conflict(
            "app cannot sleep (stopped, undeployed, already asleep or not running)",
        )
        .into_response(),
        Err(e) => e.into_response(),
    }
}

/// The app's row and its environments as server-sent events, one
/// `AppStateFrame` per message, sent only when either changed (plus
/// keep-alive comments). Consumers follow it, so a deploy, a stop or a
/// sleep shows everywhere at once.
pub async fn app_state_stream(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let app = match service::projects::app_or_404(&state, &id).await {
        Ok(app) => app,
        Err(e) => return e.into_response(),
    };
    let app_id = app.id;
    let frame_state = state.clone();
    poll_stream("state", Duration::from_secs(2), move || {
        let frame_state = frame_state.clone();
        let app_id = app_id.clone();
        async move { crate::service::projects::project_state_frame(&frame_state, &app_id).await }
    })
}

#[cfg(test)]
mod tests {
    use crate::config::Tenancy;

    #[tokio::test]
    async fn ready_reports_cloud_tenancy_without_hosted_block() {
        use tower::ServiceExt as _;
        let h = crate::api::tests::Harness::with_config(|cfg| {
            cfg.tenancy = Tenancy::Cloud;
            cfg.app_uid_base = Some(crate::config::APP_UID_BASE);
        })
        .await;
        let res = h
            .router
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/ready")
                    .body(axum::body::Body::empty())
                    .expect("request"),
            )
            .await
            .expect("ready response");
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .expect("body");
        let body: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(body["tenancy"], "cloud");
        assert!(body.get("hosted").is_none(), "{body}");
        assert!(body["cookie_isolation"].is_object(), "{body}");
        assert!(body.get("edge_ingress").is_some(), "{body}");
        h.finish().await;
    }

    /// The state stream feeds every live badge and the Deployments pause line:
    /// a frame built without the automatic-deploy annotation reported
    /// `eligible` while the deploy history said the sha was paused.
    #[tokio::test]
    async fn a_state_frame_carries_the_auto_deploy_pause() {
        let h = crate::api::tests::Harness::new().await;
        let app = h.seed_app("paused-frame").await;
        for _ in 0..2 {
            crate::db::upsert_deploy(
                &h.state.pool,
                None,
                &app.id,
                None,
                crate::models::DeployStatus::Failed,
                Some("sha1"),
                "boom",
            )
            .await
            .expect("failed deploy");
        }

        let json = crate::service::projects::project_state_frame(&h.state, &app.id)
            .await
            .expect("frame");
        let frame: serde_json::Value = serde_json::from_str(&json).expect("frame json");
        assert_eq!(
            frame["app"]["autoDeploy"],
            serde_json::json!({ "state": "exhausted", "sha": "sha1", "failures": 2 })
        );
        h.finish().await;
    }

    #[test]
    fn edge_ingress_reports_the_trusted_uid_list_with_the_first_as_primary() {
        let multi =
            crate::service::instance::edge_ingress_value(&[1001, 999], "127.0.0.1:8091", true);
        assert_eq!(multi["trusted_uids"], serde_json::json!([1001, 999]));
        assert_eq!(multi["trusted_uid"], serde_json::json!(1001));
        assert_eq!(multi["policy"], serde_json::json!("owner-match"));
        assert_eq!(multi["mode"], serde_json::json!("external"));
        assert_eq!(multi["bind"], serde_json::json!("127.0.0.1:8091"));
        assert!(multi["netns"].is_string());

        // The pre-list shape: one uid reads exactly as before.
        let single = crate::service::instance::edge_ingress_value(&[1001], "127.0.0.1:8091", true);
        assert_eq!(single["trusted_uids"], serde_json::json!([1001]));
        assert_eq!(single["trusted_uid"], serde_json::json!(1001));

        let unset = crate::service::instance::edge_ingress_value(&[], "127.0.0.1:8091", false);
        assert_eq!(unset["trusted_uids"], serde_json::json!([]));
        assert!(unset["trusted_uid"].is_null());
        assert_eq!(unset["policy"], serde_json::json!("invalid"));
    }

    #[test]
    fn tripped_containment_blocks_multi_but_warns_single() {
        // A fleet limit refused after boot trips install-wide containment.
        crate::fleet::cgroups::note_limit_failed("fleet-a", "memory.max refused".into());
        let (active, detail) = crate::fleet::cgroups::status();
        assert!(!active, "tripped status is not active");
        assert!(
            crate::service::instance::cgroup_readiness(&Tenancy::Multi, active, &detail).is_some(),
            "multi refuses on a live trip"
        );
        assert!(
            crate::service::instance::cgroup_readiness(&Tenancy::Single, active, &detail).is_none(),
            "single keeps warning on a live trip"
        );
        assert!(
            crate::service::instance::cgroup_readiness(
                &Tenancy::Multi,
                true,
                "per-fleet cgroups under /x"
            )
            .is_none(),
            "multi stays ok while containment holds"
        );
    }

    #[test]
    fn readiness_surfaces_the_install_fleet_caps() {
        let mut cfg = crate::config::config_for_tests();
        cfg.fleet_memory_mb = 512;
        cfg.fleet_cpu_max = "50000 100000".into();
        let status = crate::service::instance::fleet_limits_status(&cfg);
        assert_eq!(status["memory_mb"], 512);
        assert_eq!(status["cpu_max"], "50000 100000");
        assert_eq!(status["cpu_max_percent"], 50);
        assert_eq!(status["cpu_max_percent_max"], 50);
        assert_eq!(status["pids_max"], crate::fleet::cgroups::FLEET_PIDS_MAX);
        // An uncapped install reports no default but the absolute ceiling.
        cfg.fleet_cpu_max = "max 100000".into();
        let status = crate::service::instance::fleet_limits_status(&cfg);
        assert!(status["cpu_max_percent"].is_null());
        assert_eq!(
            status["cpu_max_percent_max"],
            crate::service::limits::MAX_FLEET_CPU_PERCENT
        );
    }

    #[test]
    fn readiness_keeps_the_failing_order_and_degrades_on_one_probe() {
        assert_eq!(
            crate::Readiness::resolve(true, Vec::new()).failing(),
            Vec::<String>::new()
        );
        assert!(crate::Readiness::resolve(true, Vec::new()).ok());
        // A boot still names the first reconcile pass.
        let starting = crate::Readiness::resolve(false, Vec::new());
        assert_eq!(starting.failing(), vec!["reconcile".to_string()]);
        // Probe failures keep the pre-machine order: reconcile, bucket,
        // isolation, then the rest.
        let readiness = crate::Readiness::resolve(
            false,
            vec![
                crate::ReadyFailure::Bucket("head-bucket b unreachable".into()),
                crate::ReadyFailure::Isolation("cgroups unavailable".into()),
                crate::ReadyFailure::Ingress("edge allowlist missing".into()),
                crate::ReadyFailure::Caddy("load refused".into()),
            ],
        );
        assert!(!readiness.ok());
        assert_eq!(
            readiness.failing(),
            vec![
                "reconcile".to_string(),
                "bucket: head-bucket b unreachable".to_string(),
                "isolation: cgroups unavailable".to_string(),
                "ingress: edge allowlist missing".to_string(),
                "caddy: load refused".to_string(),
            ]
        );
        assert!(matches!(readiness, crate::Readiness::Blocked { .. }));
        assert!(matches!(
            crate::Readiness::resolve(true, vec![crate::ReadyFailure::Reconcile]),
            crate::Readiness::Degraded { .. }
        ));
        // An unproven drain contract degrades readiness with the reason.
        let unproven = crate::Readiness::resolve(
            true,
            vec![crate::ReadyFailure::DrainProof(
                "cello --help does not list --require-drain-proof".into(),
            )],
        );
        assert!(!unproven.ok());
        assert_eq!(
            unproven.failing(),
            vec!["cello drain proof: cello --help does not list --require-drain-proof".to_string()]
        );
    }
}
