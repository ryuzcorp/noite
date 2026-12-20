//! Runner REST surface: thin handlers grouped by surface; the route table
//! lives in `api::router`, which addresses every handler through the
//! re-exports below.
//!
//! Where handlers live: edge handlers (`edge/edge.rs`: `edge_fallback`,
//! `tls_ask`, `wake`) and git smart-HTTP handlers (`git/git_http.rs`)
//! deliberately live with their domain subsystem. The versioned public
//! surface lives in `api/v1/`, the legacy operator `/v1/*` handlers in
//! `api/operator/`, and the unauthenticated hooks in `api/edge/`;
//! everything else lives in `api/`.
pub mod edge;
pub mod github_webhook;
pub mod operator;
pub mod router;
pub(crate) mod v1;
pub mod void_platform;

#[cfg(test)]
pub(crate) mod tests;

pub(crate) use crate::service::data::scope::auditable_id;

pub use operator::{
    admin::{snapshot, stats},
    apps::{
        app_state_stream, create_app, delete_app, get_app, get_app_by_slug, github_sync_status,
        health, list_apps, patch_app, ready, rename_app, retry_import, sleep_app, sync_from_github,
    },
    deploys::{
        cancel_deploy, deploy_branch, deploy_log, list_deploys, list_deploys_stream, rollback,
    },
    domains::{add_domain, list_domains, remove_domain, verify_domain},
    env::{delete_env, list_env, set_env},
    env_gate::grant_environment,
    environments::{
        create_environment, delete_environment, delete_environment_env, deploy_environment,
        list_environment_env, list_environments, set_environment_env, update_environment,
    },
    errors::{
        get_error, get_ingest_key, ingest_errors, list_errors, list_errors_stream,
        rotate_ingest_key, set_error_status,
    },
    events::{
        get_user_props, identify_user, list_channels, list_events, list_events_stream,
        list_insights, log_event, set_insight,
    },
    git::{
        git_branch_create, git_branch_delete, git_commit, git_compare, git_log, git_refs,
        git_remote,
    },
    limits::{get_limits, set_limits},
    observe::{app_breakdown, app_logs, app_logs_stream, app_metrics, app_metrics_version},
    source::{app_source_commit, source_blob, source_tree},
    storage::{
        app_d1_delete_rows, app_d1_rows, app_d1_schema, app_d1_tables, app_d1_write, app_do,
        app_r2, app_r2_delete, app_r2_delete_many, app_r2_object, app_r2_put, app_r2_raw,
        app_storage,
    },
    telemetry::{get_telemetry, set_telemetry},
    update_check::{get_update_status, set_update_status},
};
