//! Runner REST surface: thin handlers grouped by domain; the route table
//! lives in `api::router`, which addresses every handler through the
//! re-exports below.
//!
//! Where handlers live: edge handlers (`host/edge.rs`: `edge_fallback`,
//! `tls_ask`, `wake`) and git smart-HTTP handlers (`host/git_http.rs`)
//! deliberately live with their host subsystem; everything else lives in
//! `api/`.
pub mod admin;
pub mod apps;
pub mod deploys;
pub mod domains;
pub mod edge_beacon;
pub mod env;
pub mod env_gate;
pub mod environments;
pub mod errors;
pub mod events;
pub(crate) mod farol;
pub(crate) mod farol_alerts;
pub(crate) mod farol_audit;
pub(crate) mod farol_auth;
pub(crate) mod farol_builds;
pub(crate) mod farol_commits;
pub(crate) mod farol_console;
mod farol_data;
pub(crate) mod farol_fence;
pub(crate) use farol_data::auditable_id;
pub(crate) mod farol_grants;
pub(crate) mod farol_hosted;
pub(crate) mod farol_ingest;
mod farol_kv;
mod farol_mcp;
pub(crate) mod farol_oauth;
mod farol_observe;
mod farol_ops;
mod farol_pairing;
mod farol_previews;
pub(crate) mod farol_projects;
mod farol_replay;
mod farol_sandbox;
mod farol_snapshots;
mod farol_streams;
mod farol_transfer;
mod farol_usage;
mod farol_workflows;
pub mod git;
pub mod github_webhook;
pub mod limits;
pub mod observe;
pub mod router;
pub mod source;
pub mod sse;
pub mod storage;
pub mod telemetry;
pub mod update_check;
pub mod void_access;
pub mod void_platform;

#[cfg(test)]
mod cancel_tests;

#[cfg(test)]
mod edge_beacon_tests;
#[cfg(test)]
mod env_gate_tests;

#[cfg(test)]
mod void_access_tests;

#[cfg(test)]
pub(crate) mod tests;

pub use admin::{snapshot, stats};
pub use apps::{
    app_state_stream, create_app, delete_app, get_app, get_app_by_slug, github_sync_status, health,
    list_apps, patch_app, ready, rename_app, retry_import, sleep_app, sync_from_github,
};
pub use deploys::{
    cancel_deploy, deploy_branch, deploy_log, list_deploys, list_deploys_stream, rollback,
};
pub use domains::{add_domain, list_domains, remove_domain, verify_domain};
pub use env::{delete_env, list_env, set_env};
pub use env_gate::grant_environment;
pub use environments::{
    create_environment, delete_environment, delete_environment_env, deploy_environment,
    list_environment_env, list_environments, set_environment_env, update_environment,
};
pub use errors::{
    get_error, get_ingest_key, ingest_errors, list_errors, list_errors_stream, rotate_ingest_key,
    set_error_status,
};
pub use events::{
    get_user_props, identify_user, list_channels, list_events, list_events_stream, list_insights,
    log_event, set_insight,
};
pub use git::{
    git_branch_create, git_branch_delete, git_commit, git_compare, git_log, git_refs, git_remote,
};
pub use limits::{get_limits, set_limits};
pub use observe::{app_breakdown, app_logs, app_logs_stream, app_metrics, app_metrics_version};
pub use source::{app_source_commit, source_blob, source_tree};
pub use storage::{
    app_d1_delete_rows, app_d1_rows, app_d1_schema, app_d1_tables, app_d1_write, app_do, app_r2,
    app_r2_delete, app_r2_delete_many, app_r2_object, app_r2_put, app_r2_raw, app_storage,
};
pub use telemetry::{get_telemetry, set_telemetry};
pub use update_check::{get_update_status, set_update_status};
