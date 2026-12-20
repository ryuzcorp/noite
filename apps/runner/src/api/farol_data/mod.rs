//! Typed project-data routes (Farol stack spec §§4.2–4.3, §10).
//!
//! The dashboard parity list needs D1 browsing/editing, read-only Durable
//! Object inspection, and R2 browsing/upload/delete directly against the
//! runner: `GET/POST /api/v1/projects/{project_id}/data/...`, plus the MCP tool
//! `d1_query`. The REST handlers below are thin adapters over the shared
//! callbacks, so HTTP and MCP cannot disagree.
//!
//! Authorization (stack spec §4.2):
//!
//! - Reads need `project:data:read`; every mutation — curated D1 writes,
//!   every raw `d1/query` statement (Cello has no per-statement engine
//!   time limit, so there is no read-only raw path), R2 put/delete — needs
//!   the corresponding `project:data:write` scope.
//! - Scope is verified before any existence lookup: a grant that cannot
//!   touch the address gets 403 whether or not the rows exist, so denials
//!   are never a project oracle. A missing row (or a row owned by another
//!   project) reads as 404.
//! - Every route takes an optional `?target=` naming a `deployment_target`
//!   row of the project (absent = the production default). Each target
//!   addresses its own isolated storage (stack spec §4.2): production serves
//!   the production fleet's bucket, a preview row serves its environment's
//!   own `envs/<slug>/<label>` bucket. A target-scoped grant may address
//!   only its own target; a project- or instance-scoped data grant may
//!   address any target of the project.
//!   Cross-project rows read as 404, never as data from another project.
//! - The backing store is the addressed target's deployed storage (the same
//!   services the `/v1` storage routes use — never `/v1` itself).
//!
//! Caps: row pages clamp to `1..=100`, raw `SELECT`/`VALUES` run wrapped so
//! the engine stops after the page plus one (anything else runs as-is),
//! raw queries add a 100-row plus 256 KiB byte budget (`truncated` set when
//! any cap cuts the tail), R2 listings to `1..=100`, DO probes to 200
//! instances with bounded concurrency, R2 uploads stream to a spool file
//! under the configurable `RUNNER_FAROL_R2_UPLOAD_CAP` (100 MiB default)
//! and are refused with 413 past it, downloads stream the bytes (never
//! buffered whole) up to the larger of the 64 MiB default and the upload
//! cap. Address segments with surrounding whitespace are rejected, never
//! trimmed. Backend failures are scrubbed to `data store unavailable` at
//! this module's edge.
//!
//! Concurrency lanes: at most 8 concurrent R2 transfers (uploads plus
//! streaming downloads) and 16 concurrent data mutations, each with a
//! per-owner share (2 transfers, 4 mutations, keyed on the app's `user_id`)
//! so one account cannot fill the global lane however many projects it
//! spreads the load over; past either the route sheds with 503
//! `transfer_busy` / `mutation_busy` plus `Retry-After: 5`. Uploads take
//! only the transfer lane. Two independent deadlines bound a download: a
//! stalled backend errors the body stream after 60 s without a chunk
//! (killing the child and freeing the slot), and a watchdog frees the slot
//! and kills the backend child a grace plus the size at 256 KiB/s after the
//! response starts even if the client never reads again. A stalled upload
//! body is cut after 120 s with a `failed` audit row and the partial spool
//! removed. There is no `Idempotency-Key` deduplication:
//! a retried POST/PUT/DELETE after a 503 replays the whole backend call,
//! so `data.d1.write` callers must make their own retries idempotent
//! (curated writes keyed on stable row keys, raw SQL guarded by
//! preconditions).
//!
//! Every mutation runs with its audit lifecycle: `attempted` is recorded
//! before the backend runs, `ok` / `failed` after — in a spawned task that
//! always completes, even if the client-wait budget drops the handler
//! mid-flight (even a panicking backend still lands `failed`) — and every
//! gate refusal writes `denied`. Who, what, where, and a fixed-word outcome
//! only: never secret values or application data, and a failed append never
//! fails the operation itself. Denials for addresses outside the grant's
//! own project (or with malformed ids) are not audited at all: writing
//! them would let anyone mint rows against arbitrary project ids.

//! Module wiring follows the backend split in [`crate::service::data`]:
//! `d1` (SQLite cells), `durable` (Durable Object probes), `r2` (objects),
//! `kv` (key-values). The router and the shared decode/encode helpers live
//! here; every backend call lives behind the service.

pub mod d1;
pub mod durable;
pub mod kv;
pub mod r2;

use axum::{
    http::Method,
    routing::{get, post},
    Router,
};
use serde::{Deserialize, Serialize};
use std::time::Duration;

use crate::host::storage as host_storage;
use crate::AppState;

/// `?target=` (alias `?target_id=`): the addressed `deployment_target` row.
/// Absent is the production default; a given id must belong to the project,
/// else 404. Never across projects.
#[derive(Debug, Clone, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(rename_all = "camelCase")]
pub struct TargetQuery {
    #[serde(default, alias = "target_id")]
    pub target: Option<String>,
}

/// D1 database names bound in the deployed config.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct D1Databases {
    pub databases: Vec<String>,
}

/// R2 bucket names bound in the deployed config.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct R2Buckets {
    pub buckets: Vec<String>,
}

/// Durable Object class names bound in the deployed config.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DoClasses {
    pub classes: Vec<String>,
}

/// Read-only DO inspection for one class: instance ids plus each handler's
/// own `?read=1` preview. Capped before probing — see
/// [`host_storage::durable::DO_PROBE_CAP`].
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DoInspect {
    pub class_name: String,
    pub instances: Vec<host_storage::durable::DoInstance>,
    pub truncated: bool,
}

/// One curated D1 write or R2 delete-many outcome.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct MutationResult {
    pub ok: bool,
    pub deleted: u64,
}

/// One R2 upload outcome.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UploadResult {
    pub ok: bool,
    pub key: String,
    pub bytes: u64,
}

/// Client-wait budget for D1 mutations: above Cello's own 30 s subprocess
/// cap, so a slow write answers instead of 504ing while it still commits.
pub(crate) const D1_MUTATION_BUDGET: Duration = Duration::from_secs(45);
/// Client-wait budget for one R2 multi-delete call.
pub(crate) const R2_DELETE_BUDGET: Duration = Duration::from_secs(120);
/// Client-wait budget for the default-capped streaming upload: a minute of
/// headroom plus 1 s per MiB of the 100 MiB default cap (160 s). Computed
/// from the default cap because the edge policy has no config: raising
/// `RUNNER_FAROL_R2_UPLOAD_CAP` past this budget 504s the client while the
/// spawned task still completes and audits.
pub(crate) const UPLOAD_BUDGET: Duration = Duration::from_secs(60 + 100);
/// Client-wait budget for a default-capped object download: a minute plus
/// 1 s per MiB of the 64 MiB default download cap (124 s). Same caveat as
/// [`UPLOAD_BUDGET`] when the cap is raised.
pub(crate) const DOWNLOAD_BUDGET: Duration = Duration::from_secs(60 + 64);

/// The `{code, message}` shape every data-route denial renders: the edge
/// policy passes JSON error bodies through untouched, so the 403 code below
/// survives to the dashboard (unlike the generic status-mapped codes).
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DataError {
    pub code: String,
    pub message: String,
}

/// Client-wait budget for one request: the 15 s edge default, except the
/// routes whose backends legitimately run longer. Slow uploads, downloads,
/// and mutations must not be cut at 15 s while their backend still runs.
/// Pure so the mapping stays unit-testable.
pub(crate) fn route_budget(method: &Method, path: &str) -> Duration {
    const DEFAULT: Duration = Duration::from_secs(15);
    let Some(rest) = path
        .strip_prefix("/api/v1/projects/")
        .or_else(|| path.strip_prefix("/v1/projects/"))
    else {
        return DEFAULT;
    };
    // `{project}/data/...`: path params never carry a raw `/`, so the
    // suffix match below cannot be confused by a bucket or table name.
    let Some((_, data)) = rest.split_once("/data/") else {
        return DEFAULT;
    };
    if *method == Method::PUT && data.starts_with("r2/") && data.ends_with("/object") {
        return UPLOAD_BUDGET;
    }
    if *method == Method::GET && data.starts_with("r2/") && data.ends_with("/object/raw") {
        return DOWNLOAD_BUDGET;
    }
    if *method == Method::POST
        && data.starts_with("d1/")
        && (data.ends_with("/write") || data.ends_with("/delete-rows") || data.ends_with("/query"))
    {
        return D1_MUTATION_BUDGET;
    }
    if (*method == Method::DELETE && data.starts_with("r2/") && data.ends_with("/object"))
        || (*method == Method::POST && data.starts_with("r2/") && data.ends_with("/delete"))
    {
        return R2_DELETE_BUDGET;
    }
    if data.starts_with("kv/") {
        return KV_BUDGET;
    }
    DEFAULT
}

/// Client-wait budget for KV routes: a `cello kv` call may find the fleet and
/// reach the namespace cell before answering.
pub(crate) const KV_BUDGET: Duration = Duration::from_secs(30);

/// Route table for this module. The parent merges it into the combined
/// `/api/v1` router under the scoped-grant middleware, which places [`Access`]
/// in `Extension` before these run.
pub fn router() -> Router<AppState> {
    use super::farol::FarolRouteExt;
    Router::new()
        .farol_route(
            "/projects/{project_id}/data/d1",
            get(d1::list_databases_handler),
        )
        .farol_route(
            "/projects/{project_id}/data/d1/{database}/tables",
            get(d1::list_tables_handler),
        )
        .farol_route(
            "/projects/{project_id}/data/d1/{database}/tables/{table}/schema",
            get(d1::table_schema_handler),
        )
        .farol_route(
            "/projects/{project_id}/data/d1/{database}/tables/{table}/rows",
            post(d1::table_rows_handler),
        )
        .farol_route(
            "/projects/{project_id}/data/d1/{database}/write",
            post(d1::d1_write_handler),
        )
        .farol_route(
            "/projects/{project_id}/data/d1/{database}/delete-rows",
            post(d1::d1_delete_rows_handler),
        )
        .farol_route(
            "/projects/{project_id}/data/d1/{database}/query",
            post(d1::d1_query_handler),
        )
        .farol_route(
            "/projects/{project_id}/data/do",
            get(durable::list_classes_handler),
        )
        .farol_route(
            "/projects/{project_id}/data/do/{class}",
            get(durable::inspect_class_handler),
        )
        .farol_route(
            "/projects/{project_id}/data/r2",
            get(r2::list_buckets_handler),
        )
        .farol_route(
            "/projects/{project_id}/data/r2/{bucket}",
            get(r2::list_objects_handler),
        )
        .farol_route(
            "/projects/{project_id}/data/r2/{bucket}/object",
            get(r2::get_object_handler)
                .put(r2::upload_handler)
                .delete(r2::delete_object_handler),
        )
        .farol_route(
            "/projects/{project_id}/data/r2/{bucket}/object/raw",
            get(r2::download_handler),
        )
        .farol_route(
            "/projects/{project_id}/data/r2/{bucket}/delete",
            post(r2::delete_many_handler),
        )
}

// utoipa tags a module-qualified path with its module name; listing bare
// idents keeps openapi/v1.json untagged like every other path.
use d1::__path_d1_delete_rows_handler;
use d1::__path_d1_query_handler;
use d1::__path_d1_write_handler;
use d1::__path_list_databases_handler;
use d1::__path_list_tables_handler;
use d1::__path_table_rows_handler;
use d1::__path_table_schema_handler;
use durable::__path_inspect_class_handler;
use durable::__path_list_classes_handler;
use r2::__path_delete_many_handler;
use r2::__path_delete_object_handler;
use r2::__path_download_handler;
use r2::__path_get_object_handler;
use r2::__path_list_buckets_handler;
use r2::__path_list_objects_handler;
use r2::__path_upload_handler;

/// OpenAPI surface of this module: REST paths plus the schemas they serve.
/// The parent merges it into the combined OpenAPI document and supplies the
/// shared security scheme and error responses.
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(
        list_databases_handler,
        list_tables_handler,
        table_schema_handler,
        table_rows_handler,
        d1_write_handler,
        d1_delete_rows_handler,
        d1_query_handler,
        list_classes_handler,
        inspect_class_handler,
        list_buckets_handler,
        list_objects_handler,
        get_object_handler,
        download_handler,
        upload_handler,
        delete_object_handler,
        delete_many_handler
    ),
    components(schemas(
        DataError,
        R2Buckets,
        DoClasses,
        DoInspect,
        MutationResult,
        UploadResult,
        d1::D1QueryBody,
        r2::R2DeleteManyBody,
        host_storage::d1::D1Tables,
        host_storage::d1::D1TableInfo,
        host_storage::d1::D1TableSchemaRaw,
        host_storage::d1::D1Column,
        host_storage::d1::D1ForeignKey,
        host_storage::d1::D1Index,
        host_storage::d1::D1Rows,
        host_storage::d1::D1RowsBody,
        host_storage::d1::D1Filter,
        host_storage::d1::D1FilterOp,
        host_storage::d1::D1Sort,
        host_storage::d1::D1WriteBody,
        host_storage::d1::D1WriteOp,
        host_storage::d1::D1DeleteRowsBody,
        host_storage::d1::RawQueryResult,
        host_storage::durable::DoInstance,
        host_storage::r2::R2Preview,
        host_storage::r2::R2Folder,
        host_storage::r2::R2Object,
        host_storage::r2::R2File
    ))
)]
pub(super) struct DataApi;

#[cfg(test)]
pub(crate) mod test_support {
    use crate::api::tests::Harness;
    use crate::api_error::ApiError;
    use crate::authority;
    use crate::authority::grants::{self, NewGrant};
    use crate::authority::{Access, Scope};
    use crate::deployment_target;
    use crate::models::{App, Environment};
    use crate::service::data as svc;
    use std::future::Future;

    pub(crate) fn tokio_test_block_on<F>(future: F) -> F::Output
    where
        F: Future,
    {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
            .block_on(future)
    }

    pub(crate) static LANE_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    /// A real grant minted in runner SQLite, authenticated back to an
    /// [`Access`] exactly as the bearer middleware resolves it.
    pub(crate) async fn grant_access(
        pool: &sqlx::SqlitePool,
        scopes: &[Scope],
        resource: authority::Resource,
    ) -> Access {
        let principal = crate::models::new_id();
        authority::create_principal(pool, &principal, "operator", "test")
            .await
            .expect("seed principal");
        let (_, bearer) = grants::create_grant(
            pool,
            &NewGrant {
                principal_id: principal,
                label: "test".into(),
                scopes: scopes.to_vec(),
                resource,
                expires_at: None,
            },
        )
        .await
        .expect("mint grant");
        authority::authenticate(pool, &bearer)
            .await
            .expect("authenticate")
            .expect("grant authenticates")
    }

    pub(crate) async fn seed_app(pool: &sqlx::SqlitePool, slug: &str, port: i64) -> App {
        let cfg = crate::config::config_for_tests();
        crate::db::create_app(
            pool,
            &cfg,
            crate::db::NewApp {
                name: slug,
                slug,
                user_id: "local",
                subdomain: &format!("{slug}.localhost"),
                listen: port,
                internal: port + 1,
            },
        )
        .await
        .expect("seed app")
    }

    pub(crate) async fn harness_with_targets() -> (Harness, App, String, String) {
        let harness = Harness::new().await;
        crate::deployment_target::store::apply_schema(&harness.state.pool)
            .await
            .expect("targets schema");
        let app = seed_app(&harness.state.pool, "shop", 31000).await;
        let production = deployment_target::ensure_production_target(&harness.state.pool, &app.id)
            .await
            .expect("production target");
        let preview = deployment_target::ensure_preview_target(
            &harness.state.pool,
            &app.id,
            "refs/heads/feat",
        )
        .await
        .expect("preview target");
        (harness, app, production.id, preview.id)
    }

    pub(crate) async fn guard(
        harness: &Harness,
        app: &App,
        env: Option<&Environment>,
    ) -> Result<Option<tokio::sync::OwnedRwLockReadGuard<()>>, ApiError> {
        svc::live_env_guard(&harness.state.procs, &harness.state.pool, &app.id, env).await
    }

    pub(crate) async fn seed_preview_env(
        pool: &sqlx::SqlitePool,
        cfg: &crate::config::Config,
        app: &App,
        label: &str,
        git_ref: &str,
    ) -> crate::models::Environment {
        crate::db::create_environment(
            pool,
            cfg,
            crate::db::NewEnvironment {
                app_id: &app.id,
                slug: &app.slug,
                label,
                kind: crate::models::EnvironmentKind::Branch,
                git_ref,
                created_by: "test",
                listen: 31020,
                internal: 31021,
            },
        )
        .await
        .expect("preview environment")
    }

    pub(crate) fn data_scopes() -> Vec<Scope> {
        vec![Scope::ProjectDataRead, Scope::ProjectDataWrite]
    }

    /// A process that exits 0 on SIGTERM while advertising the strict drain
    /// proof, so quiesce's Preserve-request fallback certifies the stop.
    pub(crate) async fn drain_child() -> tokio::process::Child {
        use tokio::io::AsyncBufReadExt;
        let mut child = tokio::process::Command::new("sh")
            .args([
                "-c",
                "trap 'exit 0' TERM; echo ready; while :; do sleep 0.1; done",
            ])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("drain child");
        let stdout = child.stdout.take().expect("piped stdout");
        let mut lines = tokio::io::BufReader::new(stdout).lines();
        assert_eq!(
            lines.next_line().await.expect("ready read").as_deref(),
            Some("ready")
        );
        child
    }

    /// The committed `cello` seam fixture, linked into its own dir so each
    /// invocation is recorded. With a `hold` fifo armed, a put/delete writes
    /// `held` and blocks inside the verb until the test releases it.
    pub(crate) struct FakeBackend {
        dir: std::path::PathBuf,
    }

    impl FakeBackend {
        pub(crate) fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("noite-fake-r2-{}", crate::models::new_id()));
            std::fs::create_dir_all(&dir).expect("fake backend dir");
            let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/fake-cello-r2.sh");
            #[cfg(unix)]
            std::os::unix::fs::symlink(fixture, dir.join("cello")).expect("cello link");
            #[cfg(not(unix))]
            std::fs::copy(fixture, dir.join("cello")).expect("cello copy");
            Self { dir }
        }

        pub(crate) fn bin(&self) -> String {
            self.dir.join("cello").to_string_lossy().into_owned()
        }

        /// Make the next invocation fail with `message` on stderr and exit 1:
        /// the child ran, so its remote outcome is not a positive
        /// acknowledgement and the durable intent must stay armed.
        pub(crate) fn fail_next(&self, message: &str) {
            std::fs::write(self.dir.join("fail-next"), message).expect("fail-next fixture");
        }

        /// Arm the in-call barrier for the next fake put/delete.
        pub(crate) fn hold(&self) {
            let path = self.dir.join("hold");
            let raw = std::ffi::CString::new(path.to_str().expect("utf8")).expect("fifo path");
            // SAFETY: `raw` is a NUL-terminated path in an existing dir.
            assert_eq!(unsafe { libc::mkfifo(raw.as_ptr(), 0o600) }, 0);
        }

        /// The fake entered a held put/delete: it wrote `held` and closed.
        pub(crate) async fn wait_held(&self) {
            let path = self.dir.join("hold");
            tokio::task::spawn_blocking(move || std::fs::read_to_string(path).expect("held line"))
                .await
                .expect("held read task");
        }

        /// Let the held fake finish the verb.
        pub(crate) async fn release(&self) {
            let path = self.dir.join("hold");
            tokio::task::spawn_blocking(move || {
                std::fs::write(path, b"x\n").expect("release line")
            })
            .await
            .expect("release task");
        }

        /// Verbs the fake completed successfully (`<verb> ok` lines).
        pub(crate) fn completed(&self) -> String {
            std::fs::read_to_string(self.dir.join("completed.log")).unwrap_or_default()
        }

        pub(crate) fn invocations(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.join("invocations.log"))
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }
    }

    impl Drop for FakeBackend {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    pub(crate) async fn harness_with_fake(fake: &FakeBackend) -> Harness {
        Harness::with_config(|cfg| {
            cfg.cello_bin = fake.bin();
            cfg.credentials = crate::host::credentials::Credentials::Root {
                reason: "the fake cello owns the backend".into(),
            };
        })
        .await
    }

    pub(crate) async fn seed_owned_app(
        pool: &sqlx::SqlitePool,
        slug: &str,
        owner: &str,
        listen: i64,
    ) -> App {
        let cfg = crate::config::config_for_tests();
        crate::db::create_app(
            pool,
            &cfg,
            crate::db::NewApp {
                name: slug,
                slug,
                user_id: owner,
                subdomain: &format!("{slug}.localhost"),
                listen,
                internal: listen + 1,
            },
        )
        .await
        .expect("seed app")
    }

    pub(crate) async fn quiesce_or_panic(
        h: &Harness,
        admin: &Access,
        project: &str,
        key: &str,
    ) -> crate::service::fence::QuiesceOutcome {
        crate::service::fence::quiesce(&h.state, admin, project, key)
            .await
            .expect("quiesce call")
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use crate::api_error::ApiError;
    use crate::authority;
    use crate::authority::Scope;
    use crate::deployment_target;
    use crate::service::data::scope::{audit_data, resolve_scope};
    use crate::service::data::{run_mutation, take_mutation_slot, MUTATION_PER_OWNER};

    #[tokio::test]
    async fn live_env_guard_fails_closed() {
        let (harness, app, _production, _preview) = harness_with_targets().await;
        let env = seed_preview_env(
            &harness.state.pool,
            &harness.state.config,
            &app,
            "feat",
            "refs/heads/feat",
        )
        .await;
        // Live row, no mark: a held guard.
        assert!(guard(&harness, &app, Some(&env)).await.is_ok());
        // Production needs no lock.
        assert!(guard(&harness, &app, None).await.expect("prod").is_none());
        // The teardown mark refuses even with the row present.
        crate::host::supervisor::mark_env_teardown(&harness.state.procs, &env.id).await;
        assert!(matches!(
            guard(&harness, &app, Some(&env)).await,
            Err(ApiError::NotFound(_))
        ));
        harness.finish().await;
    }

    #[tokio::test]
    async fn live_env_guard_refuses_a_deleted_row() {
        let (harness, app, _production, _preview) = harness_with_targets().await;
        let env = seed_preview_env(
            &harness.state.pool,
            &harness.state.config,
            &app,
            "feat",
            "refs/heads/feat",
        )
        .await;
        assert!(guard(&harness, &app, Some(&env)).await.is_ok());
        crate::db::delete_environment_row(&harness.state.pool, &env.id)
            .await
            .expect("delete row");
        assert!(matches!(
            guard(&harness, &app, Some(&env)).await,
            Err(ApiError::NotFound(_))
        ));
        harness.finish().await;
    }

    #[test]
    fn route_budgets_cover_slow_backends() {
        use axum::http::Method;
        // Slow bodies and mutations get budgets above the 15 s default on canonical /api/v1
        // and legacy /v1.
        for prefix in ["/v1", "/api/v1"] {
            assert_eq!(
                route_budget(
                    &Method::PUT,
                    &format!("{prefix}/projects/p/data/r2/b/object")
                ),
                UPLOAD_BUDGET
            );
            assert_eq!(
                route_budget(
                    &Method::GET,
                    &format!("{prefix}/projects/p/data/r2/b/object/raw")
                ),
                DOWNLOAD_BUDGET
            );
            assert_eq!(
                route_budget(
                    &Method::POST,
                    &format!("{prefix}/projects/p/data/d1/db/write")
                ),
                D1_MUTATION_BUDGET
            );
            assert_eq!(
                route_budget(
                    &Method::POST,
                    &format!("{prefix}/projects/p/data/d1/db/delete-rows")
                ),
                D1_MUTATION_BUDGET
            );
            assert_eq!(
                route_budget(
                    &Method::POST,
                    &format!("{prefix}/projects/p/data/d1/db/query")
                ),
                D1_MUTATION_BUDGET
            );
            assert_eq!(
                route_budget(
                    &Method::DELETE,
                    &format!("{prefix}/projects/p/data/r2/b/object")
                ),
                R2_DELETE_BUDGET
            );
            assert_eq!(
                route_budget(
                    &Method::POST,
                    &format!("{prefix}/projects/p/data/r2/b/delete")
                ),
                R2_DELETE_BUDGET
            );
        }
        assert!(UPLOAD_BUDGET.as_secs() > 15);
        assert!(DOWNLOAD_BUDGET.as_secs() > 15);
        // … everything else keeps the 15 s edge default.
        assert_eq!(
            route_budget(&Method::GET, "/api/v1/projects/p/data/d1"),
            Duration::from_secs(15)
        );
        assert_eq!(
            route_budget(&Method::POST, "/api/v1/mcp"),
            Duration::from_secs(15)
        );
        assert_eq!(
            route_budget(&Method::GET, "/api/v1/projects/p/data/r2/b/object"),
            Duration::from_secs(15)
        );
    }

    #[tokio::test]
    async fn project_grant_reaches_every_target_with_its_own_storage() {
        let (harness, app, production, preview) = harness_with_targets().await;
        let other = seed_app(&harness.state.pool, "other", 31010).await;
        let seeded = seed_preview_env(
            &harness.state.pool,
            &harness.state.config,
            &app,
            "feat",
            "refs/heads/feat",
        )
        .await;
        let access = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDataRead],
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let state = &harness.state;
        // The production default resolves without a target pin; the explicit
        // production row resolves pinned to it.
        let resolved = resolve_scope(
            state,
            &access,
            &app.id,
            None,
            Scope::ProjectDataRead,
            "data.d1.read",
        )
        .await
        .expect("project grant resolves production");
        assert_eq!(resolved.app.id, app.id);
        assert_eq!(resolved.target_id, None);
        let resolved = resolve_scope(
            state,
            &access,
            &app.id,
            Some(production.as_str()),
            Scope::ProjectDataRead,
            "data.d1.read",
        )
        .await
        .expect("explicit production row resolves");
        assert_eq!(resolved.target_id.as_deref(), Some(production.as_str()));
        // A preview row resolves pinned to the preview's own storage
        // (stack spec §4.2): never the production bucket.
        let resolved = resolve_scope(
            state,
            &access,
            &app.id,
            Some(preview.as_str()),
            Scope::ProjectDataRead,
            "data.d1.read",
        )
        .await
        .expect("project grant resolves its preview");
        assert_eq!(resolved.target_id.as_deref(), Some(preview.as_str()));
        let env = resolved.env.expect("preview pins its environment");
        assert_eq!(env.id, seeded.id);
        assert_ne!(env.fleet_bucket, app.fleet_bucket);
        assert!(env.fleet_bucket.contains("envs/shop/feat"));
        // A sibling project is outside this grant's resource: 403, never a
        // scope oracle and never the sibling's data.
        let missing = resolve_scope(
            state,
            &access,
            &other.id,
            None,
            Scope::ProjectDataRead,
            "data.d1.read",
        )
        .await;
        assert!(matches!(missing, Err(ApiError::Forbidden(_))));
        // A target id owned by the sibling project reads as 404 too.
        let other_target =
            deployment_target::ensure_production_target(&harness.state.pool, &other.id)
                .await
                .expect("sibling target");
        let cross = resolve_scope(
            state,
            &access,
            &app.id,
            Some(other_target.id.as_str()),
            Scope::ProjectDataRead,
            "data.d1.read",
        )
        .await;
        assert!(matches!(cross, Err(ApiError::NotFound(_))));
        harness.finish().await;
    }

    #[tokio::test]
    async fn target_grants_reach_only_their_own_target() {
        let (harness, app, production, preview) = harness_with_targets().await;
        let seeded = seed_preview_env(
            &harness.state.pool,
            &harness.state.config,
            &app,
            "feat",
            "refs/heads/feat",
        )
        .await;
        let access = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDataRead, Scope::ProjectDataWrite],
            authority::Resource::Target {
                project_id: app.id.clone(),
                target_id: preview.clone(),
            },
        )
        .await;
        let state = &harness.state;
        // Its own preview target resolves to the preview's own storage —
        // for reads and writes alike (stack spec §4.2).
        for (scope, action) in [
            (Scope::ProjectDataRead, "data.d1.read"),
            (Scope::ProjectDataWrite, "data.d1.query"),
        ] {
            let resolved = resolve_scope(
                state,
                &access,
                &app.id,
                Some(preview.as_str()),
                scope,
                action,
            )
            .await
            .expect("own target resolves");
            assert_eq!(resolved.target_id.as_deref(), Some(preview.as_str()));
            assert_eq!(resolved.env.expect("own target pins storage").id, seeded.id);
        }
        // The production default and the production row never reach the
        // sharing check: a target grant names neither, so the scope gate
        // fires first with a plain 403.
        for target in [None, Some(production.as_str())] {
            let denied = resolve_scope(
                state,
                &access,
                &app.id,
                target,
                Scope::ProjectDataRead,
                "data.d1.read",
            )
            .await;
            assert!(matches!(denied, Err(ApiError::Forbidden(_))));
        }
        // … and naming another project is 403, not a scope oracle.
        let denied = resolve_scope(
            state,
            &access,
            "someone-else",
            Some(preview.as_str()),
            Scope::ProjectDataRead,
            "data.d1.read",
        )
        .await;
        assert!(matches!(denied, Err(ApiError::Forbidden(_))));
        harness.finish().await;
    }

    #[tokio::test]
    async fn scope_is_verified_before_existence() {
        let (harness, app, _production, _preview) = harness_with_targets().await;
        let reader = grant_access(
            &harness.state.pool,
            &[Scope::ProjectRead],
            authority::Resource::Instance,
        )
        .await;
        // project:read is not project:data:read: 403 even for a real row.
        let denied = resolve_scope(
            &harness.state,
            &reader,
            &app.id,
            None,
            Scope::ProjectDataRead,
            "data.d1.read",
        )
        .await;
        assert!(matches!(denied, Err(ApiError::Forbidden(_))));
        // … and 403 for a project that does not exist, never a 404 oracle.
        let denied = resolve_scope(
            &harness.state,
            &reader,
            "missing-project",
            None,
            Scope::ProjectDataRead,
            "data.d1.read",
        )
        .await;
        assert!(matches!(denied, Err(ApiError::Forbidden(_))));
        // … while an instance grant carrying the scope reads a missing
        // project as 404: the gate passed, the row is simply absent.
        let instance = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDataRead],
            authority::Resource::Instance,
        )
        .await;
        let missing = resolve_scope(
            &harness.state,
            &instance,
            "missing-project",
            None,
            Scope::ProjectDataRead,
            "data.d1.read",
        )
        .await;
        assert!(matches!(missing, Err(ApiError::NotFound(_))));
        // Both instance-grant denials above audited: the gate only skips
        // rows for foreign or malformed addresses, never for its own.
        let denied: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_log WHERE grant_id = ? AND outcome = 'denied'",
        )
        .bind(&reader.grant_id)
        .fetch_one(&harness.state.pool)
        .await
        .expect("audit count");
        assert_eq!(denied, 2);
        harness.finish().await;
    }

    #[tokio::test]
    async fn mutation_audit_writes_attempted_then_terminal() {
        let _serial = LANE_SERIAL.lock().await;
        let (harness, app, _production, _preview) = harness_with_targets().await;
        let access = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDataWrite],
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        // A succeeding mutation records attempted then ok …
        let ok: Result<u64, ApiError> = run_mutation(
            &harness.state,
            &access,
            "data.d1.write",
            &app.id,
            "owner-test",
            None,
            || async { Ok(7u64) },
        )
        .await;
        assert_eq!(ok.unwrap(), 7);
        // … and a failing backend records attempted then failed.
        let failed: Result<u64, ApiError> = run_mutation(
            &harness.state,
            &access,
            "data.d1.write",
            &app.id,
            "owner-test",
            None,
            || async { Err::<u64, ApiError>(ApiError::internal("boom")) },
        )
        .await;
        assert!(matches!(failed, Err(ApiError::Internal(_))));
        let outcomes: Vec<String> =
            sqlx::query_scalar("SELECT outcome FROM audit_log WHERE grant_id = ? ORDER BY rowid")
                .bind(&access.grant_id)
                .fetch_all(&harness.state.pool)
                .await
                .expect("audit rows");
        assert_eq!(outcomes, vec!["attempted", "ok", "attempted", "failed"]);
        harness.finish().await;
    }

    #[tokio::test]
    async fn denied_scopes_write_denied_rows() {
        let (harness, app, _production, _preview) = harness_with_targets().await;
        let reader = grant_access(
            &harness.state.pool,
            &[Scope::ProjectRead],
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let denied = resolve_scope(
            &harness.state,
            &reader,
            &app.id,
            None,
            Scope::ProjectDataRead,
            "data.d1.read",
        )
        .await;
        assert!(matches!(denied, Err(ApiError::Forbidden(_))));
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT action, outcome FROM audit_log WHERE grant_id = ?")
                .bind(&reader.grant_id)
                .fetch_all(&harness.state.pool)
                .await
                .expect("audit rows");
        assert_eq!(
            rows,
            vec![("data.d1.read".to_string(), "denied".to_string())]
        );
        harness.finish().await;
    }

    #[tokio::test]
    async fn denied_rows_skip_foreign_and_malformed_addresses() {
        let (harness, app, _production, _preview) = harness_with_targets().await;
        let reader = grant_access(
            &harness.state.pool,
            &[Scope::ProjectRead],
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        // A well-formed but foreign project: refused, but no audit row
        // mints against another project's id.
        let foreign = crate::models::new_id();
        let denied = resolve_scope(
            &harness.state,
            &reader,
            &foreign,
            None,
            Scope::ProjectDataRead,
            "data.d1.read",
        )
        .await;
        assert!(matches!(denied, Err(ApiError::Forbidden(_))));
        // Malformed ids never audit either — neither a grant on this
        // project nor an instance grant may mint rows for them.
        for bad in ["!!!", &"x".repeat(200)] {
            let denied = resolve_scope(
                &harness.state,
                &reader,
                bad,
                None,
                Scope::ProjectDataRead,
                "data.d1.read",
            )
            .await;
            assert!(matches!(denied, Err(ApiError::Forbidden(_))), "{bad:?}");
        }
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE grant_id = ?")
            .bind(&reader.grant_id)
            .fetch_one(&harness.state.pool)
            .await
            .expect("audit count");
        assert_eq!(count, 0, "foreign and malformed denials audit nothing");
        harness.finish().await;
    }

    #[tokio::test]
    async fn mutation_lane_sheds_with_503() {
        let _serial = LANE_SERIAL.lock().await;
        let (harness, app, _production, _preview) = harness_with_targets().await;
        let writer = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDataWrite],
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        // Same shape as the transfer lane: per-owner share first, then
        // the global cap across owners.
        let mut held = Vec::new();
        for _ in 0..MUTATION_PER_OWNER {
            held.push(take_mutation_slot("owner-a").expect("share slot"));
        }
        let shed: Result<u64, ApiError> = run_mutation(
            &harness.state,
            &writer,
            "data.d1.write",
            &app.id,
            "owner-a",
            None,
            || async { Ok(1u64) },
        )
        .await;
        match shed {
            Err(ApiError::Busy { code, .. }) => assert_eq!(code, "mutation_busy"),
            other => panic!("expected 503 shed, got {other:?}"),
        }
        for project in ["q2", "q3", "q4"] {
            for _ in 0..MUTATION_PER_OWNER {
                held.push(take_mutation_slot(project).expect("global slot"));
            }
        }
        assert!(take_mutation_slot("q5").is_err(), "global lane sheds");
        drop(held);
        harness.finish().await;
    }

    #[tokio::test]
    async fn every_data_mutation_writes_its_audit_row() {
        let (harness, app, production, _preview) = harness_with_targets().await;
        let access = grant_access(
            &harness.state.pool,
            &data_scopes(),
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        // Exercise the audit helper the mutation paths share (the store calls
        // below would shell out to cello, so the helper is covered directly).
        for action in [
            "data.d1.write",
            "data.d1.delete_rows",
            "data.d1.query",
            "data.r2.put",
            "data.r2.delete",
        ] {
            audit_data(
                &harness.state.pool,
                &access,
                action,
                &app.id,
                Some(production.as_str()),
                "ok",
            )
            .await;
        }
        type AuditCheckRow = (String, Option<String>, Option<String>, String, String);
        let rows: Vec<AuditCheckRow> = sqlx::query_as(
            "SELECT action, project_id, target_id, scopes, outcome FROM audit_log WHERE grant_id = ? ORDER BY rowid",
        )
        .bind(&access.grant_id)
        .fetch_all(&harness.state.pool)
        .await
        .expect("audit rows");
        assert_eq!(rows.len(), 5);
        for (action, project_id, target_id, scopes, outcome) in &rows {
            assert_eq!(project_id.as_deref(), Some(app.id.as_str()));
            assert_eq!(target_id.as_deref(), Some(production.as_str()));
            assert_eq!(outcome, "ok");
            assert!(scopes.contains("project:data:read"));
            assert!(scopes.contains("project:data:write"));
            assert!(action.starts_with("data."));
        }
        harness.finish().await;
    }
}
