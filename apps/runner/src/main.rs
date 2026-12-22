//! Noite runner (Farol) — headless PID 1; this process owns fleets, Caddy, and S3.
//!
//! Lifecycle invariants (see also `lifecycle`):
//! 1. Deploy and purge share `AppLock` — never overlapping S3 writers for a slug.
//! 2. Purge artifacts, then delete the DB row (create is the inverse).
//! 3. `desired_state` is only running|stopped; removal is hard DELETE.
//! 4. Metrics watermark advances only after a successful telemetry agg.
mod api;
mod api_error;
mod auth;
mod authority;
mod config;
mod config_fingerprint;
mod credentials;
mod data;
mod db;
mod deploy;
mod deployment_target;
mod dns;
mod edge;
mod email;
mod fleet;
mod git;
mod host;
mod identity;
mod migrate;
mod models;
mod replay;
mod sandbox;
mod schema_version;
mod service;
mod source;
mod telemetry;
#[cfg(test)]
mod testutil;
mod transfer;
mod void;
mod workflows;

use std::collections::HashSet;
use std::sync::{atomic::AtomicBool, Arc};

use sqlx::SqlitePool;

use crate::config::Config;
use crate::deploy::lifecycle::DEPLOY_STUCK_MS;
use crate::fleet::supervisor::ProcMap;
use crate::telemetry::logs::LogState;

/// Why `/ready` answers 503. One closed type so the four independent signals
/// cannot be combined into an unrepresentable mix: the gate is `Ready` only
/// when every producer succeeded.
///
/// stateDiagram-v2
///   [*] --> Degraded: boot (reconcile has not passed yet)
///   Degraded --> Ready: every probe passes
///   Ready --> Degraded: a probe fails
///   Degraded --> Blocked: isolation refused
///   Blocked --> Degraded: isolation restored
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Readiness {
    Ready,
    Degraded {
        failures: Vec<ReadyFailure>,
    },
    /// Multi-tenant containment failed: `/ready` never recovers on its own.
    Blocked {
        failures: Vec<ReadyFailure>,
    },
}

/// One reason `/ready` is not green. The rendered text is the wire contract
/// (`failing` array), so each variant keeps today's wording.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadyFailure {
    Reconcile,
    Bucket(String),
    Isolation(String),
    Ingress(String),
    Cgroups(String),
    Caddy(String),
    DrainProof(String),
    Source(String),
}

impl ReadyFailure {
    pub fn message(&self) -> String {
        match self {
            Self::Reconcile => "reconcile".to_string(),
            Self::Bucket(detail) => format!("bucket: {detail}"),
            Self::Isolation(detail) => format!("isolation: {detail}"),
            Self::Ingress(detail) => format!("ingress: {detail}"),
            Self::Cgroups(detail) => format!("cgroups: {detail}"),
            Self::Caddy(detail) => format!("caddy: {detail}"),
            Self::DrainProof(detail) => format!("cello drain proof: {detail}"),
            Self::Source(detail) => format!("source: {detail}"),
        }
    }
}

impl Readiness {
    /// The one transition: resolve the current outputs into a state. An
    /// isolation block is terminal (`Blocked`) regardless of the other
    /// probes; the first reconcile pass is prefixed to the failures so the
    /// `failing` array keeps the pre-machine order and wording.
    pub fn resolve(reconciled: bool, mut failures: Vec<ReadyFailure>) -> Self {
        if !reconciled {
            failures.insert(0, ReadyFailure::Reconcile);
        }
        if failures
            .iter()
            .any(|f| matches!(f, ReadyFailure::Isolation(_) | ReadyFailure::Ingress(_)))
        {
            return Self::Blocked { failures };
        }
        match failures.len() {
            0 => Self::Ready,
            _ => Self::Degraded { failures },
        }
    }

    pub fn ok(&self) -> bool {
        matches!(self, Self::Ready)
    }

    /// The `failing` array, byte-identical to the pre-machine response.
    pub fn failing(&self) -> Vec<String> {
        match self {
            Self::Ready => Vec::new(),
            Self::Degraded { failures } | Self::Blocked { failures } => {
                failures.iter().map(ReadyFailure::message).collect()
            }
        }
    }
}

#[derive(Clone)]
pub struct AppState {
    pub pool: SqlitePool,
    pub config: Arc<Config>,
    pub procs: ProcMap,
    pub logs: LogState,
    pub deploying: crate::deploy::Deploying,
    /// Broadcast when the ingest tick appends OTel log rows: the log stream
    /// wakes on this instead of polling (spec T3.3).
    pub log_notify: tokio::sync::watch::Sender<u64>,
    pub wal: crate::git::git_store::GitWal,
    /// Push-driven tip notifications (T2.2): the Git adapter and web commits
    /// send here, the reconcile loop drains every tick and deploys.
    pub tip_tx: crate::git::tips::TipSender,
    /// Set after the first successful reconcile pass (fleets spawned,
    /// Caddyfile written). Gates /ready so the edge never routes to a
    /// runner whose tenants are still cold-booting.
    pub ready: Arc<AtomicBool>,
    /// Isolation self-check result (SPEC, Tenancy mode).
    pub isolation: Arc<tokio::sync::RwLock<host::isolation::IsolationStatus>>,
    /// Bucket state sync (SPEC, Runner state). Marked dirty by mutating
    /// API calls (see snapshot hook in api modules).
    pub state_sync: host::state::StateSync,
    /// Bucket reachability probe (cached 5 s) for /ready.
    pub bucket_ok: Arc<tokio::sync::RwLock<(bool, String, std::time::Instant)>>,
    /// TXT ownership proofs for custom domains (SPEC, Custom domains):
    /// the system resolver in production, a fake in tests.
    pub dns: Arc<dyn crate::dns::TxtResolver>,
    /// Process start (whole hours of uptime go into the instance heartbeat).
    pub started_at: chrono::DateTime<chrono::Utc>,
    /// Parsed per-deploy source maps for error symbolication, bounded
    /// (`crate::telemetry::sourcemaps::SourceMapCache`).
    pub source_maps: crate::telemetry::sourcemaps::SourceMapCache,
}

/// Sleep `duration`, waking early when `shutdown` fires: true when the full
/// sleep elapsed (the caller may tick), false when shutdown fired first.
/// The sandbox refresh loop paces itself through this so shutdown never
/// waits out a full 30 s sleep — and, with the flag checks around it, so no
/// tick starts after shutdown begins.
async fn sleep_unless_shutdown(duration: std::time::Duration, shutdown: &AtomicBool) -> bool {
    tokio::select! {
        biased;
        _ = async {
            while !shutdown.load(std::sync::atomic::Ordering::Relaxed) {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        } => false,
        _ = tokio::time::sleep(duration) => true,
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Operator subcommands run in the same container as the daemon and exit:
    // no boot, no logging setup, nothing started.
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let admin_dir = std::env::var_os("NOITE_ADMIN_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| "/data/run".into());
    if argv.first().map(String::as_str) == Some("admin") {
        return authority::run_admin(&admin_dir, &argv[1..]).await;
    }
    // First-boot bootstrap and break-glass recovery are `admin` subcommands
    // over the local admin socket (`authority::admin`); the worker-backed
    // `recover`/`setup-code` CLIs are gone with the control worker.
    if argv.first().map(String::as_str) == Some("telemetry") {
        let config = Config::from_env()?;
        return telemetry::cli::run(&config, &argv[1..]).await;
    }
    if argv.first().map(String::as_str) == Some("void") {
        let config = Config::from_env()?;
        return void::void_cmd::run(&config, &argv[1..]).await;
    }
    // The sandbox relay runs from this same binary in its own container: no
    // config, no logging setup, nothing started — it must not need runner env.
    if argv.first().map(String::as_str) == Some("sandbox-relay") {
        return crate::sandbox::relay::run_standalone(&argv[1..]).await;
    }
    // GitHub outage cutover gate (stack spec §6.2): drain the mirror
    // queue exactly once, run one reconcile tick, and exit with the pass
    // report (0 clean, 1 blocked/parked, 2 internal error). Needs only the
    // runner env (database + master key via Config), never the daemon.
    if argv.first().map(String::as_str) == Some("reconcile")
        && argv.get(1).map(String::as_str) == Some("--once")
    {
        let config = Config::from_env()?;
        std::process::exit(crate::git::mirror::reconcile_once(&config).await);
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "noite_runner=info,tower_http=info".into()),
        )
        .init();

    let mut config = Arc::new(Config::from_env()?);
    // Cloud project uids must resolve in /etc/passwd before any tenant build
    // or fleet starts (Node's `os.userInfo()` throws without an entry), and
    // before the API reports ready. Root only; a non-root dev runner no-ops.
    crate::fleet::cloud_uids::materialize_for_boot(&config)?;
    let _volume_lock = schema_version::lock_volume(&config.database_url)?;
    schema_version::check_existing(&config.database_url).await?;
    tokio::fs::create_dir_all(&config.work_dir).await.ok();
    // A killed deploy skips every worktree guard: sweep leftover per-run
    // deploy worktrees before any deploy can start, so they cannot pile up
    // across crashes. Only bare per-run names under `builds/` match — app
    // data and live state are never candidates.
    crate::deploy::builds::sweep_leftover_deploy_worktrees(&config).await;
    // A killed runner skips every spool `Drop`: clear the push-spool
    // leftovers before serving, so they cannot pile up across crashes.
    let swept =
        crate::git::git_http::sweep_orphaned_spools(&crate::git::git_http::spool_dir(&config))
            .await;
    if swept > 0 {
        tracing::info!(swept, "swept orphaned push spools on boot");
    }
    // A killed transfer import leaves its spool directory behind; the age
    // sweep reaps those even if no further import arrives.
    let swept = crate::service::transfer::import::sweep_orphaned_spools(&config).await;
    if swept > 0 {
        tracing::info!(swept, "swept orphaned transfer-import spools on boot");
    }
    // A killed transfer export leaves its spool directory (including plaintext
    // `project.json` env) behind; clear orphaned export spools immediately at
    // boot before admitting any requests.
    let swept = crate::service::transfer::export::sweep_orphaned_spools_on_boot(&config).await;
    if swept > 0 {
        tracing::info!(swept, "swept orphaned transfer-export spools on boot");
    }
    // Config strips `S3_ENDPOINT` userinfo; say so rather than drop it
    // silently (the store authenticates with the access keys).
    if config.s3_endpoint_as_configured != config.s3_endpoint {
        tracing::warn!(
            "S3_ENDPOINT credentials ignored: the store authenticates with \
             AWS_ACCESS_KEY_ID/AWS_SECRET_ACCESS_KEY; remove them from the URL"
        );
    }

    // Cloud strangers share base domains, so cookie isolation defaults on
    // there: reaching boot with it off means an explicit opt-out, and app
    // cookies cross apps until the flag is back on (`/ready` reports the
    // opt-out beside the tenancy).
    if config.tenancy.is_cloud() && !config.cookie_isolation {
        tracing::warn!(
            "NOITE_COOKIE_ISOLATION=0 with NOITE_TENANCY=cloud: app cookies \
             are not isolated on shared base domains; /ready reports the opt-out"
        );
    }

    // Before anything writes to /data: private by default (SPEC, Data directory).
    host::isolation::harden_data_dir(&config);

    // Instance KEK root (stack spec §2, §4.2): `NOITE_MASTER_KEY` or a generated
    // `<db-dir>/master.key` (0600). A populated database with no key (or a
    // mismatched env key) refuses the boot instead of stranding sealed rows;
    // a fresh layout generates once. Runs before any bucket mutation, next
    // to the lineage refusal above.
    let db_file = config
        .database_url
        .strip_prefix("sqlite:")
        .and_then(|s| s.split('?').next())
        .unwrap_or("");
    let db_path = std::path::Path::new(db_file);
    let data_dir = db_path.parent().filter(|p| !p.as_os_str().is_empty());
    let data_dir = match data_dir {
        Some(dir) => dir.to_path_buf(),
        None => std::path::PathBuf::from(&config.work_dir),
    };
    if !data_dir.exists() {
        tokio::fs::create_dir_all(&data_dir).await?;
    }
    let fresh_db = std::fs::metadata(db_path)
        .map(|m| m.len() == 0)
        .unwrap_or(true);
    let prior = if fresh_db {
        crate::credentials::master_key::PriorState::Fresh
    } else {
        crate::credentials::master_key::PriorState::HasEncryptedData
    };
    let loaded_key = crate::credentials::master_key::load_or_init(&data_dir, prior)?;
    tracing::info!(
        created = loaded_key.created,
        from_env = loaded_key.from_env,
        "instance master key ready"
    );
    // Into `Config` (hence `AppState`) before any bucket mutation: every
    // sealed-row path fails closed through `require_master_key` while it is
    // absent. The `Clone` keeps the redacted `Debug` — see `MasterKey`.
    Arc::get_mut(&mut config)
        .expect("config uniquely owned at boot")
        .master_key = Some(loaded_key.key);
    // Wall clock for the boot-phase log lines below (tenant fleet start).
    let boot = std::time::Instant::now();
    // Process start, for the instance heartbeat's whole-hours uptime.
    let started_at = chrono::Utc::now();

    // Signal handling before anything is spawned or uploaded: Caddy and every
    // tenant fleet below are children of this process,
    // and a SIGTERM that lands while they are starting must run the whole stop
    // contract (SIGTERM to each child, the stop budget, the final bucket
    // snapshot) instead of the default hard exit, which would SIGKILL them with
    // the container and skip the snapshot. Compose's `stop_grace_period` is the
    // outer bound (SPEC, Shutdown).
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_signal = shutdown.clone();
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            let mut sigterm =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
            let mut sigint =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).ok();
            loop {
                tokio::select! {
                    v = async { match sigterm.as_mut() { Some(s) => s.recv().await, None => std::future::pending().await } } => {
                        if v.is_some() {
                            break;
                        }
                    }
                    v = async { match sigint.as_mut() { Some(s) => s.recv().await, None => std::future::pending().await } } => {
                        if v.is_some() {
                            break;
                        }
                    }
                }
            }
        }
        #[cfg(not(unix))]
        {
            tokio::signal::ctrl_c().await.ok();
        }
        shutdown_signal.store(true, std::sync::atomic::Ordering::Relaxed);
    });

    host::s3::ensure_buckets(&config).await?;

    // Validate the SQLite lineage before probing tenant credentials or
    // claiming the bucket's snapshot writer. An old install must not lose
    // ownership of its state just because a Farol runner attempted to boot.
    host::state::restore_if_missing(&config).await?;
    let pool = db::connect(&config.database_url).await?;
    // Every table `schema.sql` (above, in `db::connect`) does not create
    // (stack spec §3.1, §6.1, §8.2, void-platform, replay, source planes):
    // one idempotent call, before any listener, supervisor or background
    // task starts. A failure fails the boot; nothing later creates tables
    // lazily. FK order: `schema.sql` owns `app`, the rest reference it.
    crate::db::ensure_boot_schema(&pool).await?;
    // One-time durable `log_bytes` aggregates from the surviving log rings
    // (rows captured before the aggregate table existed). Runs before any
    // fleet log reader or metrics tick spawns, so no writer can interleave
    // with the snapshot; the marker makes later boots no-ops.
    db::backfill_log_bytes(&pool).await?;
    // Where tenant keys come from (SPEC, Scoped credentials): `auto` probes
    // an unknown store now that the bucket answers, before any fleet spawns.
    // A store that cannot answer fails the boot rather than guess, because
    // the answer decides what every fleet holds.
    Arc::get_mut(&mut config)
        .expect("config uniquely owned at boot")
        .resolve_credentials()
        .await?;
    tracing::info!(
        credentials = %config.credentials.summary(),
        tenancy = %config.tenancy.as_str(),
        "tenant bucket credentials"
    );
    // Cloud strangers never hold the store's root keys, so a root fallback
    // refuses the boot instead of warning (stack spec §4.4). This is the
    // post-probe re-check for `auto`: `validate` already refused a provider
    // that was root before the bucket answered.
    if let Some(refusal) = config.cloud_credentials_refusal() {
        anyhow::bail!("{refusal}");
    }
    if !config.credentials.is_scoped() && config.tenancy.enforces_isolation() {
        tracing::warn!(
            "multi-tenant install runs fleets with the root bucket keys: \
             a compromised fleet process can reach every prefix (SPEC, Scoped credentials)"
        );
    }

    // The engine-manifest boot gate (stack spec §3): the running cello
    // binary must serve byte-for-byte the vendored manifest the proxy was
    // compiled against. A mismatch (or a failing subcommand) refuses the
    // boot outright — the proxy would otherwise enforce a stale contract.
    // A missing binary refuses only when sandboxes are enabled (fleets
    // spawn through it); with sandboxes off the boot warns and `/ready`
    // reports the pin unverified.
    match crate::sandbox::engine::manifest::boot::run_boot_check(&config.cello_bin) {
        Ok(report) => {
            tracing::info!(
                cello = %report.cello_version,
                sha256 = %report.sha256,
                "engine manifest verified"
            );
            if !report.drain_proof {
                tracing::error!(
                    detail = %report.drain_proof_detail,
                    "cello does not advertise --require-drain-proof; /ready will refuse and migration quiesce cannot certify"
                );
            }
            crate::sandbox::engine::manifest::boot::record(report);
        }
        Err(crate::sandbox::engine::manifest::boot::BootError::Rejected(detail)) => {
            anyhow::bail!("engine manifest rejected: refusing boot: {detail}");
        }
        Err(crate::sandbox::engine::manifest::boot::BootError::Missing(detail)) => {
            if config.sandbox_disabled {
                tracing::warn!("{detail}: sandboxes disabled, continuing unverified");
                crate::sandbox::engine::manifest::boot::record(
                    crate::sandbox::engine::manifest::boot::BootReport {
                        cello_version: "unknown".to_string(),
                        manifest_version: crate::sandbox::engine::manifest::MANIFEST_VERSION
                            .to_string(),
                        sha256: crate::sandbox::engine::manifest::sha256_of(
                            crate::sandbox::engine::manifest::VENDORED.as_bytes(),
                        ),
                        verified: false,
                        detail: detail.clone(),
                        drain_proof: false,
                        drain_proof_detail: detail,
                    },
                );
            } else {
                anyhow::bail!(
                    "cello binary missing: refusing boot with sandboxes enabled: {detail}"
                );
            }
        }
    }

    let state_sync = host::state::StateSync::new();
    if let Err(e) = state_sync.claim(&config).await {
        tracing::warn!(error = %e, "could not claim runner state in the bucket; snapshots keep trying");
    }

    let admin_snapshot = state_sync.clone();
    let admin_origin = config.public_api_origin();
    let admin =
        authority::launch_admin_socket(pool.clone(), &admin_dir, admin_origin, move || {
            admin_snapshot.mark_dirty();
        })?;
    // A dev install that changed its base domain (localhost → noite.localhost)
    // keeps links coherent: the stored subdomain is derived from the slug.
    match db::rebind_local_subdomains(&pool, &config.base_domain).await {
        Ok(0) => {}
        Ok(rewritten) => tracing::info!(
            rewritten,
            base_domain = %config.base_domain,
            "rewrote app subdomains onto the configured base domain"
        ),
        Err(e) => tracing::warn!(error = %e, "could not rebind app subdomains"),
    }
    let swept = db::fail_stuck_deploys(&pool, DEPLOY_STUCK_MS, &HashSet::new())
        .await
        .unwrap_or_default();
    if !swept.is_empty() {
        tracing::info!(swept = swept.len(), "swept stalled deploys on boot");
        // A stalled row spends the automatic-deploy budget like a failure.
        crate::deploy::auto_deploy::note_stalled(&pool, &swept).await;
    }
    // A restart mid-divert left the route hold in the database but not in
    // memory: reactivate the captured pins before the first tick rebuilds
    // the edge table, so the fleet boots the previous version instead of
    // the new, unmigrated generation. Runs before the orphan sweep below —
    // the sweep then closes the interrupted attempt row as usual.
    crate::deploy::restore_interrupted_diverts(&pool, &config).await;
    // Attempts the dead process left in-flight: no live run owns them (the
    // cancel registry starts empty), so every non-queued one closes as
    // failed here instead of 409ing every later upload forever. Queued
    // rows are spared — the driver below claims them on this boot.
    let orphaned = crate::deployment_target::sweep_orphaned_attempts(&pool, 0, None, &|id| {
        crate::deploy::cancel::CANCELS.contains(id)
    })
    .await
    .unwrap_or_default();
    if !orphaned.is_empty() {
        tracing::info!(swept = orphaned.len(), "swept orphaned attempts on boot");
    }
    // Finish the interrupted deploys' records: close their linked legacy
    // deploy rows, mark the target failed, and give a Void deployment's
    // event stream its terminal error event. The attempt rows are already
    // failed by the sweep, so the deploy ends failed-and-retryable.
    crate::deploy::recover_orphaned_deployments(&pool, &orphaned).await;

    // Install identity for the instance heartbeat: created on first boot and
    // snapshotted with the database, so a container recreation keeps the same
    // install id. A failure here is not fatal — the status API retries it.
    match db::ensure_identity(&pool).await {
        Ok((install_id, _)) => tracing::debug!(install_id = %install_id, "instance identity"),
        Err(e) => tracing::warn!(error = %e, "could not read the instance identity"),
    }

    // Isolation: nft egress policy first, then self-checks (SPEC, Egress policy + Tenancy mode).
    // Only in enforcing tenancies: the single tenant is trusted, and the
    // policy would also cut single-tenant release commands off from the
    // bucket. The table covers the build range (Worker egress lives in
    // Cello) plus, in cloud tenancy, the per-project range with each
    // fleet's own loopback ports; with no range there is nothing to install
    // (builds are refused separately).
    let build_uids = config.build_uid_base.map(|b| (b, config.build_uid_range));
    let app_uids = (config.tenancy.is_cloud())
        .then(|| config.app_uid_base.map(|b| (b, config.app_uid_range)))
        .flatten();
    let ingress = if config.external_ingress {
        host::netisolation::ingress_edge(&config.external_ingress_uids, &config.tunnel_edge_bind)
            .ok()
    } else {
        None
    };
    // The platform node runs as its own dedicated uid in enforcing
    // tenancies, so it gets its own default-deny fence: the runner loopback
    // port plus the object store, and the AI upstream only when configured.
    let platform_spec =
        (config.tenancy.enforces_isolation() && config.fleet_uid.is_some()).then(|| {
            host::netisolation::PlatformSpec {
                uid: crate::config::PLATFORM_UID,
                runner_port: crate::source::platform::runner_port(&config),
                listen_port: config.source_listen_port,
                internal_port: config.source_internal_port,
                ai_base_url: config.void_proxy.ai_base_url.clone(),
            }
        });
    // A platform-only table still installs when the tenant ranges are off:
    // `multi` with `RUNNER_BUILD_UID_BASE=none` fences the platform uid
    // alone rather than leaving it unfenced.
    let nft_installed = if host::netisolation::install_needed(
        config.tenancy.enforces_isolation(),
        build_uids.is_some(),
        app_uids.is_some(),
        platform_spec.is_some(),
    ) {
        let storage = host::netisolation::storage_target(&config.s3_endpoint).await;
        let policy = host::netisolation::current_policy(
            &pool,
            build_uids,
            app_uids,
            ingress.clone(),
            platform_spec.clone(),
        )
        .await;
        let ok = host::netisolation::ensure(&policy, &storage).await;
        if ok {
            host::netisolation::spawn_policy_refresh(
                pool.clone(),
                build_uids,
                app_uids,
                ingress.clone(),
                config.s3_endpoint.clone(),
                platform_spec.clone(),
            );
        }
        ok
    } else if config.tenancy.enforces_isolation() {
        host::netisolation::skip(
            "uid drops disabled: no tenant range and no platform fence to police",
        );
        false
    } else {
        host::netisolation::skip("single tenancy: egress policy not installed");
        false
    };
    // The sandbox plane (both tenancies: single has no egress policy but the
    // same relay/gateway path): Cello bridges, relay container, gateway
    // listener, gateway nft table, and the one-time cleanup of what
    // alpha.12–14 left on the host. Best-effort and never blocking: the
    // whole pass runs in a spawned task (sequential engine calls would
    // otherwise stall cgroups, isolation checks, and Caddy behind a sick
    // engine, #120's fix), and a failure only keeps Sandbox classes
    // unreachable. One refresh task re-ensures networks/relay/table every
    // 30 s, jittered; only the storage allowance refreshes separately.
    // Remove a replay egress table left by a previous runner process before
    // any replay worker starts; a missing table is normal.
    crate::replay::nft_egress::reset_on_boot().await;
    // This install's id scopes the sandbox container labels, so the sweeps
    // below never touch another install's containers on a shared engine.
    crate::sandbox::set_install(crate::credentials::install_tag(
        &config.s3_endpoint,
        &config.s3_bucket,
        &config.aws_region,
    ));
    // What `/ready` reports as `sandbox.engineName`: the operator's engine
    // choice (`NOITE_ENGINE`), so lanes can skip engine-specific cases.
    crate::sandbox::plane::set_engine_name(config.sandbox_engine.as_str());
    // Before any fleet starts (so it cannot remove a container a fresh fleet
    // just created): the previous run's fleet containers are orphans now —
    // their fleets died with the runner. Also with sandboxing switched off,
    // so turning it off leaves nothing running. Bounded, so a sick engine
    // delays boot by at most the bound. Reading this container's image here
    // too lets the engine proxy run Cello's fence from it from the start.
    let boot_pass = async {
        let swept = crate::sandbox::engine::sweep_boot().await;
        if !config.sandbox_disabled {
            crate::sandbox::plane::own_container().await;
        }
        swept
    };
    match tokio::time::timeout(std::time::Duration::from_secs(20), boot_pass).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => tracing::warn!(error = %e, "sandbox boot sweep failed"),
        Err(_) => tracing::warn!("sandbox boot sweep timed out"),
    }
    // The refresh task's handle: shutdown waits it out before removing the
    // relay (below), so no tick can recreate the relay mid-shutdown. The
    // task shares the shutdown flag: it never starts a tick after the flag
    // fires, and its pacing sleep races the flag instead of sleeping out a
    // full 30 s into shutdown.
    let sandbox_shutdown = shutdown.clone();
    let sandbox_refresh = if !config.sandbox_disabled {
        let fleet_ids = config
            .fleet_uid
            .map(|uid| (uid, config.fleet_gid.unwrap_or(uid)));
        // Only single tenancy without per-fleet cgroups may take the
        // gateway's degraded unattributed-allow path; multi and cloud refuse.
        let single = config.tenancy == crate::config::Tenancy::Single;
        // Explicit client identity for the gateway: cloud fleets run as
        // per-project uids from the configured range; single/multi fleets
        // share the fleet uid; dev fleets run as the runner user.
        let gateway_source = if config.tenancy.is_cloud() {
            match config.app_uid_base {
                Some(base) => crate::sandbox::gateway::SourceMatch::AppRange {
                    base,
                    range: config.app_uid_range,
                },
                None => crate::sandbox::gateway::SourceMatch::Deny,
            }
        } else {
            match fleet_ids {
                Some((uid, gid)) => crate::sandbox::gateway::SourceMatch::Fleet { uid, gid },
                None => crate::sandbox::gateway::SourceMatch::Any,
            }
        };
        Some(tokio::spawn(async move {
            let first = crate::sandbox::plane::ensure_networks().await;
            if first.engine {
                tracing::info!(subnets = ?first.subnets, "sandbox plane ensured");
                let relay_ok = crate::sandbox::relay::ensure().await;
                crate::sandbox::gateway::spawn(gateway_source, single);
                let table_ok =
                    crate::sandbox::gateway::ensure_table(&first.subnets, gateway_source).await;
                let relay_healthy = relay_ok && crate::sandbox::relay::healthy().await;
                crate::sandbox::plane::record(true, first.subnets, relay_healthy, table_ok);
            } else {
                tracing::debug!("no engine; sandbox plane not ensured");
                crate::sandbox::plane::record(false, Vec::new(), false, false);
            }
            loop {
                if sandbox_shutdown.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                let jitter = rand::random::<u64>() % 5;
                let paced = sleep_unless_shutdown(
                    std::time::Duration::from_secs(30 + jitter),
                    &sandbox_shutdown,
                )
                .await;
                if !paced || sandbox_shutdown.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                let nets = crate::sandbox::plane::ensure_networks().await;
                if !nets.engine {
                    crate::sandbox::plane::record(false, Vec::new(), false, false);
                    continue;
                }
                let relay_ok = crate::sandbox::relay::ensure().await;
                let table_ok =
                    crate::sandbox::gateway::ensure_table(&nets.subnets, gateway_source).await;
                let relay_healthy = relay_ok && crate::sandbox::relay::healthy().await;
                crate::sandbox::plane::record(true, nets.subnets, relay_healthy, table_ok);
            }
        }))
    } else {
        None
    };
    // Per-fleet cgroups before any child is spawned: setup drains the
    // runner's own cgroup (tini stays reaped, cgroups do not affect that)
    // into a leaf, so children spawned after it inherit the leaf and tenant
    // fleets can each move to their own group (SPEC, Tenant isolation).
    crate::fleet::cgroups::setup(&config.cgroup_root);
    // Builds move into their own capped leaf: a Vite/Rolldown build peaks
    // above a small box's spare memory, and the build — not a fleet — must be
    // the thing that dies when it outgrows its budget.
    crate::fleet::cgroups::setup_build(
        config.build_memory_mb,
        config.build_swap_mb,
        config.build_concurrency,
    );
    let isolation = host::isolation::self_check(&config, nft_installed).await;
    if isolation.blocked() {
        tracing::error!(tenancy = %config.tenancy.as_str(), detail = %isolation.detail, "tenant isolation checks failed; /ready stays 503");
    }

    // The edge first: Caddy as a supervised child, on the Caddyfile the volume
    // already has (or a placeholder until the first reconcile writes the real
    // one). It starts before the fleets, so the route a visitor hits is live
    // — or answering the starting page — for the whole boot, and nothing
    // below it can hold the tenants up.
    crate::fleet::children::ensure_bootstrap_caddyfile(&config.caddyfile_path).await?;
    // The edge config is static after boot: write it from platform config
    // (never from app rows), then start Caddy from it. App events push the
    // route table through the admin API and never reload. No `/load` here:
    // Caddy boots from the file just written.
    crate::edge::caddy::write_static_caddyfile(&config).await?;
    // A routes file written by an older runner can carry a kind this build's
    // closed set no longer knows (the retired `preview` pod route). Caddy
    // validates the file when it provisions, so it would refuse the whole
    // table and answer 503 for every host until the first push. Rebuild the
    // file from the rows first; a failure here leaves the old file for the
    // reconcile loop's first tick.
    if let Err(e) = crate::edge::edge_table::push_routes(&pool, &config).await {
        tracing::warn!(error = %format!("{e:#}"), "edge routes rebuild before Caddy boot");
    }
    let caddy_child = crate::fleet::children::supervise_caddy(&config);
    // Outbound Cloudflare Tunnel (stack spec §5.1): dumb pipe to the loopback
    // edge Caddy just started; every routing/TLS/grant decision stays in
    // Caddy and the runner. Off unless `NOITE_INGRESS=tunnel`; a bad tunnel
    // config fails the boot closed rather than serving half an edge.
    let tunnel_child = match crate::edge::tunnel::TunnelConfig::from_env() {
        Err(e) => {
            return Err(anyhow::anyhow!("tunnel ingress misconfigured: {e}"));
        }
        Ok(None) => None,
        Ok(Some(cfg)) => {
            // The one edge address: the cloudflared target and the Caddy
            // listener Caddy just booted from must agree. Both derive from
            // `NOITE_TUNNEL_EDGE_UPSTREAM` through the same parse, so a
            // mismatch means the two paths drifted apart — refuse the boot
            // rather than forwarding the tunnel into a listener that is not
            // there (or binding a listener the tunnel never reaches).
            if cfg.edge_upstream != config.tunnel_edge_bind {
                return Err(anyhow::anyhow!(
                    "tunnel edge mismatch: cloudflared forwards to {} but Caddy binds {}",
                    cfg.edge_upstream,
                    config.tunnel_edge_bind
                ));
            }
            Some(crate::edge::tunnel::supervise_tunnel(&cfg).await?)
        }
    };

    // Credential rows whose app row is gone (a delete that died before the
    // atomic mark, or a database from an older build) are marked/dropped
    // before the platform plane mints its sealed rows below: the sweep must
    // never drop-and-remint a secret under the node this boot spawns (or the
    // router it builds later). Local-only and non-fatal: the loop's first
    // `sweep` does the store side.
    match crate::credentials::reconcile_orphans(&pool).await {
        Ok(rows) if !rows.nothing() => tracing::info!(
            keys_marked = rows.keys_marked,
            tokens_dropped = rows.tokens_dropped,
            "reconciled orphaned credential rows"
        ),
        Ok(_) => {}
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "orphan credential row reconcile failed")
        }
    }
    // Project source plane (one always-on Cello node, loopback only): secrets
    // first (sealed rows, so restarts reuse them), then supervision — in
    // that order, so the router below never serves the webhook route with no
    // secret and the git routes never forward to a node that was never
    // started. The delivery schema is already applied at boot
    // (`db::ensure_boot_schema`); a failed secret, credential, or spawn
    // fails the boot rather than serving half a source plane.
    let _platform_child = {
        let operator_token =
            crate::source::platform::platform_operator_token(&pool, &config).await?;
        let webhook_secret =
            crate::source::platform::platform_webhook_secret(&pool, &config).await?;
        let creds = crate::credentials::fleet_credentials(
            &pool,
            &config,
            &crate::source::platform::platform_scope(),
        )
        .await?;
        // Created and handed to the dedicated platform uid the node runs as
        // (plus its private `tmp/`): a root-owned state dir crash-loops the
        // platform-uid node before it can listen.
        let state_dir = crate::source::platform::ensure_state_dir(&config).await?;
        // The node's own cgroup leaf with the install's fleet memory/cpu
        // caps, like every tenant fleet gets: an overgrowing node is
        // OOM-killed inside its leaf instead of starving its neighbours.
        // Fail-closed in enforcing tenancies (a node without its leaf would
        // run uncapped); single-tenant installs without a cgroup anchor run
        // in the shared group as before.
        let platform_cgroup = match crate::fleet::cgroups::anchor() {
            None => {
                if config.tenancy.enforces_isolation() {
                    anyhow::bail!(
                        "enforcing tenancy requires a cgroup anchor for the platform node (see /ready isolation); refusing to run it uncapped"
                    );
                }
                None
            }
            Some(anchor) => {
                match crate::fleet::cgroups::ensure_fleet_cgroup(
                    &anchor,
                    "source-platform",
                    u64::from(config.fleet_memory_mb),
                    &config.fleet_cpu_max,
                    crate::fleet::cgroups::FLEET_PIDS_MAX,
                ) {
                    Ok(dir) => Some(dir),
                    Err(e) => {
                        if config.tenancy.enforces_isolation() {
                            anyhow::bail!(
                                "platform node could not get its cgroup leaf in enforcing tenancy: {e:#}"
                            );
                        }
                        tracing::warn!(error = %format!("{e:#}"), "platform cgroup unavailable; shared cgroup");
                        None
                    }
                }
            }
        };
        let Some(state_arg) = state_dir.to_str() else {
            anyhow::bail!(
                "platform state dir is not valid UTF-8: {}",
                state_dir.display()
            );
        };
        let env = crate::source::platform::platform_env(
            &config,
            state_arg,
            &creds.access_key,
            &creds.secret_key,
            creds.session_token.as_deref(),
            &operator_token,
            &webhook_secret,
        );
        // The platform proxy Worker (runner-originated `/ai/*` and project
        // mail): deploy the bundle before the node boots so the deployment
        // pointer exists when the serving boot loads it. Content-hashed, so
        // steady-state boots skip `cello` entirely and an operator-config
        // change redeploys onto the pointer the node below adopts.
        let proxy_deploy_env = crate::source::platform_proxy::proxy_deploy_env(
            &config,
            &creds.access_key,
            &creds.secret_key,
            creds.session_token.as_deref(),
        );
        if crate::source::platform_proxy::ensure_platform_proxy(&pool, &config, &proxy_deploy_env)
            .await?
        {
            tracing::info!("deployed the platform proxy Worker");
        }
        tracing::info!(
            listen = config.source_listen_port,
            internal = config.source_internal_port,
            "supervising the platform source node"
        );
        crate::source::platform::supervise(&config, &env, platform_cgroup)
    };

    let procs = crate::fleet::supervisor::new_procs();
    let logs = crate::telemetry::logs::new_state();
    // Before the first fleet spawns (the loop's first tick spawns them all):
    // reap the previous run's fleet processes. A runner restart without a
    // container restart — dev's
    // cargo-watch, and any in-container relaunch — orphans the old run's
    // fleets in their own process groups, and the new ProcMap knows nothing
    // about them; every new spawn on their ports would then crash-loop on
    // EADDRINUSE. Bounded and never fatal: a failure only logs, and the
    // existing crash-restart path still reports. This mirrors the sandbox
    // boot sweep above, which reaps the previous run's fleet containers.
    crate::fleet::fleet_orphans::reap_previous_run(&config).await;
    // Rebuild bare mirrors from S3 tip bundles when the work dir is fresh.
    crate::transfer::rehydrate::rehydrate_all(&pool, &config).await;
    let deploying = crate::deploy::new_deploying();
    let mut metrics = crate::telemetry::metrics::new_state();
    // Resume telemetry aggregation where the last snapshot left off.
    match db::get_metric_watermarks(&pool).await {
        Ok(marks) => crate::telemetry::metrics::set_watermarks(&mut metrics, marks),
        Err(e) => tracing::warn!(error = %e, "watermark restore"),
    }
    // Resume compaction where it left off (spec T3.5): hours due while the
    // runner was down compact on the next passes, bounded per pass.
    match db::get_compacted_hours(&pool).await {
        Ok(marks) => crate::telemetry::metrics::set_compacted(&mut metrics, marks),
        Err(e) => tracing::warn!(error = %e, "compaction restore"),
    }
    let ready = Arc::new(AtomicBool::new(false));
    // Push-driven tips (T2.2): the Git adapter notifies, the loop drains.
    let (tip_tx, tip_rx) = crate::git::tips::channel();
    // Ingest "new logs" signal for the log stream (spec T3.3).
    let (log_tx, _log_rx) = tokio::sync::watch::channel(0u64);
    let log_tx_loop = log_tx.clone();
    host::state::spawn_sync_task(state_sync.clone(), pool.clone(), (*config).clone());
    let state = AppState {
        pool: pool.clone(),
        config: config.clone(),
        procs: procs.clone(),
        logs: logs.clone(),
        deploying: deploying.clone(),
        wal: crate::git::git_store::build_wal(&config),
        tip_tx: tip_tx.clone(),
        log_notify: log_tx.clone(),
        ready: ready.clone(),
        isolation: Arc::new(tokio::sync::RwLock::new(isolation)),
        state_sync: state_sync.clone(),
        dns: crate::dns::system(),
        bucket_ok: Arc::new(tokio::sync::RwLock::new((
            true,
            String::new(),
            std::time::Instant::now(),
        ))),
        started_at,
        source_maps: crate::telemetry::sourcemaps::SourceMapCache::new(),
    };

    // One-shot legacy source migration (import → verify → cutover): for
    // every live project whose repo is missing on the platform node while a
    // legacy `git/` manifest exists, import and verify now — before the
    // first request can push. Per-project failures log loudly and leave
    // that project's git routes refusing; they never fail the boot.
    crate::source::import::run_boot_migration(&state).await;

    // Retired workspace previews (`source.preview`, removed): an upgraded
    // install still holds their rows, fleets and bucket prefixes, and the
    // environment model no longer decodes one. Tear them down before the
    // reconcile loop (or any request) lists environments; a failure aborts the
    // boot so the next start retries instead of running on a database whose
    // next environment read would fail.
    let retired = crate::transfer::env_teardown::retire_workspace_environments(&state).await?;
    if retired > 0 {
        tracing::info!(retired, "removed retired workspace preview environments");
        // The route table is rebuilt from the rows; land the removal before
        // the first request instead of waiting for the loop's first tick.
        if let Err(e) = crate::edge::edge_table::push_routes(&state.pool, &state.config).await {
            tracing::warn!(error = %format!("{e:#}"), "edge push after retiring workspace previews");
        }
    }

    // A runner that died mid-wipe — or a shutdown between the ref move's
    // manifest flip and the queued teardown — leaves a branch environment
    // whose ref is gone; the reconcile loop would otherwise respawn its fleet
    // for a deleted branch. Non-fatal: a failed read or wipe logs and leaves
    // the row for the next boot.
    let swept = crate::transfer::env_teardown::sweep_orphan_branch_environments(&state).await;
    if swept > 0 {
        tracing::info!(swept, "removed branch environments whose ref is gone");
        if let Err(e) = crate::edge::edge_table::push_routes(&state.pool, &state.config).await {
            tracing::warn!(error = %format!("{e:#}"), "edge push after the orphan environment sweep");
        }
    }

    // A delete that committed but never finished its wipe (a crash, a restart
    // or an upgrade mid-wipe, an S3 failure) leaves a durable tombstone in
    // `app_purge`; a wipe a re-create stopped leaves one too when that create
    // aborted. Resume them in the background — non-fatal, like the sweeps
    // above, and paced: each takes its slug's guard and yields to a create
    // that wants the slug back.
    {
        let state = state.clone();
        service::detached::spawn("purge:resume".to_string(), async move {
            let report = crate::transfer::purge::resume_pending(
                &state.pool,
                &state.config,
                &state.procs,
                &state.logs,
                state.wal.sync(),
            )
            .await;
            if report.noteworthy() {
                tracing::info!(
                    pending = report.pending,
                    cleared = report.cleared,
                    failed = report.failed,
                    "resumed pending app purges"
                );
            }
        });
    }
    // An unfinished rename reserves its target slug with a marker that a
    // delete no longer drops (the target can hold the deleted app's moved
    // objects, which belong to nobody). Resuming them at boot — not only on
    // the loop's slow tick — both continues a crashed move and wipes such an
    // orphaned target, so its slug is never blocked by a stale reservation.
    {
        let state = state.clone();
        service::detached::spawn("rename:resume".to_string(), async move {
            let resumed = crate::transfer::rename::resume_pending_renames(
                &state.config,
                &state.pool,
                &state.procs,
                &state.logs,
                &state.deploying,
                state.wal.sync(),
            )
            .await;
            if resumed > 0 {
                tracing::info!(resumed, "resumed unfinished renames");
            }
        });
    }
    // CI cache volumes no live app owns: a legacy slug-keyed name, a deleted
    // app whose wipe died, a rename. Detached and non-fatal, like the sweeps
    // below; the slow loop tick runs it again.
    {
        let state = state.clone();
        service::detached::spawn("ci-cache:sweep".to_string(), async move {
            let removed =
                crate::transfer::purge::reconcile_ci_caches(&state.config, &state.pool).await;
            if removed > 0 {
                tracing::info!(removed, "removed orphaned CI cache volumes");
            }
        });
    }
    let cfg_loop = (*config).clone();
    let shutdown_loop = shutdown.clone();
    tokio::spawn(crate::fleet::loop_::run_forever(
        pool.clone(),
        cfg_loop,
        procs.clone(),
        logs.clone(),
        deploying.clone(),
        state.wal.sync().clone(),
        metrics,
        ready.clone(),
        shutdown_loop,
        tip_rx,
        log_tx_loop,
    ));
    // GitHub reconcile loop (stack spec §6.1): 60 s tick plus the delivery
    // waker (built here so both the router and the loop share it). Boot
    // requeues claims orphaned by a crash before the first drain; a missing
    // GitHub App config parks the loop with a blocking-sync error instead
    // of fabricating tokens.
    let (reconcile_waker, reconcile_rx) = crate::api::github_webhook::ReconcileWaker::new();
    {
        let pool = pool.clone();
        let cfg = (*config).clone();
        let shutdown = shutdown.clone();
        tokio::spawn(async move {
            crate::fleet::reconcile::run_forever(pool, cfg, reconcile_rx, shutdown).await;
        });
    }
    // Target-deployment driver (stack spec §3.2): queued `target_deployment`
    // rows the trigger/reconcile paths advance are driven to activation here,
    // reusing the legacy pipeline under an adopted fence. Own cadence (5 s);
    // exits with the process like the replay/CI workers.
    {
        let pool = pool.clone();
        let cfg = (*config).clone();
        let wal = state.wal.clone();
        let shutdown = shutdown.clone();
        tokio::spawn(crate::deploy::run_target_driver_forever(
            pool,
            cfg,
            wal,
            procs.clone(),
            logs.clone(),
            deploying.clone(),
            shutdown,
        ));
    }
    // Non-serving build checks (stack spec §4.6): queued `project_build` rows
    // run the shared build stage and stop before release/activation. Own
    // cadence; exits with the process like the target driver. Boot recovery
    // inside marks interrupted rows stale and resumes queued ones.
    {
        let pool = pool.clone();
        let cfg = config.clone();
        let deploying = deploying.clone();
        let shutdown = shutdown.clone();
        tokio::spawn(crate::deploy::builds::run_worker_forever(
            pool, cfg, deploying, shutdown,
        ));
    }
    {
        // Runner-managed opt-in workspaces (SPEC Farol v2.2): the sweep is a
        // no-op while the instance policy disables sandboxes. The handle is
        // owned here and aborted with the process; in-flight execs die with it.
        let sandbox_mgr =
            crate::sandbox::sandbox_mgr::SandboxManager::new(pool.clone(), config.clone());
        let _sandbox_sweep = crate::sandbox::sandbox_mgr::spawn_maintenance(
            sandbox_mgr,
            std::time::Duration::from_secs(60),
        );
    }
    // Noite Replay queue worker (stack spec §7.2): claims queued runs through
    // the store's atomic Queued -> Preparing transition (a second worker
    // could never execute the same replay), pins the recorded fixture pack
    // digests before any fleet work, executes both sides on ephemeral
    // Cello namespaces, and tears every side down. One heavy-job permit
    // covers the whole dual-fleet run, sized like the build pool so replays
    // cannot OOM production; the worker exits with the process (shutdown
    // flag) and requeues orphaned Preparing rows on its next boot.
    {
        let pool = pool.clone();
        let provisioner = crate::replay::side_provisioner::CelloSideProvisioner::new(
            pool.clone(),
            config.clone(),
        );
        let admission = Arc::new(tokio::sync::Semaphore::new(
            config.build_concurrency.max(1) as usize
        ));
        let shutdown = shutdown.clone();
        tokio::spawn(replay::service::replay_worker(
            pool,
            provisioner,
            replay::run::ReqwestSender::default(),
            admission,
            shutdown,
        ));
    }
    // Standalone CI worker (stack spec §8.1, v2.1): claims queued workflow runs
    // against the shared heavy-job pool at preview priority. Exits with the
    // process (shutdown flag), like the replay worker above.
    {
        let pool = pool.clone();
        let config = config.clone();
        let shutdown = shutdown.clone();
        tokio::spawn(crate::workflows::run::ci_worker(pool, config, shutdown));
    }
    // Tenant fleets boot from here (the loop's first tick spawns them all, in
    // this same millisecond). Farol runs no local control UI: the runner
    // boots straight to reconcile and serves the public API directly.
    tracing::info!(ms = boot.elapsed().as_millis(), "tenant fleets booting");

    // The socket is listening before the first reconcile tick lands (a proxied
    // request waits in the backlog instead of failing to connect); signal
    // handling is already installed above, before any child was spawned.
    let listener = tokio::net::TcpListener::bind(&config.bind).await?;
    tracing::info!(bind = %config.bind, "noite-runner listening");

    // Instance heartbeat, off the boot critical path: the task sleeps ten
    // minutes before its first attempt, then checks hourly, and is a no-op
    // once the instance opts out (SPEC, telemetry).
    tokio::spawn(crate::telemetry::telemetry_report::run_scheduler(
        pool.clone(),
        config.clone(),
        started_at,
    ));
    // Opt-out update check, off the boot critical path: the task sleeps five
    // minutes before its first attempt, then checks hourly, and is a no-op
    // once the admin opts out (SPEC, update check).
    tokio::spawn(crate::telemetry::update_check::run_scheduler(
        pool.clone(),
        config.clone(),
    ));
    // Authoritative D1 byte meter (stack spec §4.4/§4.7): a bounded sampler
    // asks Cello's signed `d1 size` for every serving project's configured
    // databases and stores one complete sample; `GET /api/v1/usage` serves it as
    // `d1_bytes`. Off the boot path, skips sleeping apps, never measures on
    // a request.
    tokio::spawn(crate::telemetry::d1_usage::run_scheduler(
        pool.clone(),
        config.clone(),
    ));
    // Storage byte gauges (stack spec §4.7): a bounded sampler walks one S3
    // prefix per project and stores one complete sample; `GET /api/v1/usage`
    // serves it as `durable_bytes` / `r2_bytes`. Off the boot path, never
    // measures on a request.
    tokio::spawn(crate::telemetry::storage_usage::run_scheduler(
        pool.clone(),
        config.clone(),
    ));
    // Error spike email alerts (Void error-alert-monitor port): every tick,
    // fire due per-project alerts through the operator SMTP relay.
    tokio::spawn(crate::telemetry::error_alerts::run_scheduler(
        pool.clone(),
        config.clone(),
    ));

    // Farol runs no local control UI: nothing to deploy, supervise, or
    // migrate. First-boot admin bootstrap is the local admin socket
    // (`authority::admin`: `admin init`, `admin grant`, `admin recover`)
    // plus the browser-direct pairing flow — no setup code, no signup page.

    // Webhook HMAC secret from the sealed GitHub App config (owner-provisioned
    // via the setup flow). Absent until then: the receiver refuses every
    // delivery fail-closed (see `github_webhook::router`). A corrupt sealed
    // row fails the boot rather than serving with half an App config.
    let webhook_secret =
        match crate::fleet::reconcile::load_app(&state.pool, config.require_master_key()?).await? {
            Some(app) => crate::api::github_webhook::WebhookSecret::new(app.webhook_secret),
            None => crate::api::github_webhook::WebhookSecret::new(Vec::new()),
        };
    let source_webhook_secret = {
        let secret = crate::source::platform::platform_webhook_secret(&state.pool, &state.config)
            .await
            .map_err(|e| anyhow::anyhow!("platform webhook secret unavailable: {e:#}"))?;
        crate::source::receiver::WebhookSecret::new(secret.into_bytes())
    };
    let app = api::router::router_with_github(
        state,
        webhook_secret,
        reconcile_waker,
        source_webhook_secret,
    );

    let budget = std::time::Duration::from_millis(config.stop_budget_ms);
    // Peer addresses for per-client bounds (the Void login limiter keys by
    // client IP behind the trusted-proxy check): without this every
    // `ConnectInfo` extractor would reject and login pages would 500.
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown({
        let shutdown = shutdown.clone();
        async move {
            while !shutdown.load(std::sync::atomic::Ordering::Relaxed) {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
    })
    .await?;
    admin.abort();
    // Stop the sandbox refresh loop before removing the relay. The loop
    // shares the shutdown flag (already set: the server future above only
    // resolves through it), never starts a tick after the flag fires, and
    // races its pacing sleep against the flag — so awaiting the task means
    // waiting out at most an in-flight tick, never a 30 s sleep. That closes
    // the mid-shutdown recreation that orphaned the relay holding the data
    // volume (the lane teardown's "volume is in use"): by the time the relay
    // is removed below, no relay create can still be running — the create is
    // a `docker run -d` CLI call inside the awaited tick, and the daemon
    // either created the container before this wait ended (then the removal
    // takes it) or the CLI never sent the create (then nothing exists).
    // The wait is bounded by the stop budget: a wedged engine call cannot
    // hang shutdown, and a fired bound is logged — the fallback abort then
    // races a create the old way, and the lane's volume-aware teardown
    // covers the leftover.
    if let Some(mut handle) = sandbox_refresh {
        let stopped = tokio::select! {
            _ = &mut handle => true,
            _ = tokio::time::sleep(budget) => false,
        };
        if !stopped {
            tracing::warn!("sandbox refresh loop did not stop within the stop budget; aborting");
            handle.abort();
            let _ = handle.await;
        }
    }

    // Reconcile loop observes the flag and stops spawning. Tenant fleets stop
    // together under the one budget; Caddy goes last so requests already in
    // flight drain through it. The tunnel child stops with Caddy: it is a
    // dumb outbound pipe, so draining it needs no budget of its own beyond
    // Caddy's.
    // The sandbox relay belongs to this container: remove it under the same
    // budget (a leftover is replaced on the next boot, but a clean shutdown
    // leaves no orphan for the next install to sweep).
    let relay_stop = crate::sandbox::relay::remove_ours();
    tokio::join!(
        crate::fleet::supervisor::stop_all(&procs, budget),
        relay_stop
    );
    if let Some(tunnel) = &tunnel_child {
        tunnel.stop(std::time::Duration::from_secs(5)).await;
    }
    caddy_child.stop(std::time::Duration::from_secs(5)).await;
    host::state::final_snapshot(&state_sync, &pool, &config).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::sleep_unless_shutdown;
    use std::sync::{atomic::AtomicBool, Arc};

    /// A set shutdown flag breaks the pacing sleep at once: the refresh loop
    /// never starts a tick after shutdown begins. Paused time: no wall clock.
    #[tokio::test(start_paused = true)]
    async fn shutdown_set_skips_the_sleep() {
        let shutdown = Arc::new(AtomicBool::new(true));

        assert!(!sleep_unless_shutdown(std::time::Duration::from_secs(30), &shutdown).await);
    }

    /// An unset flag sleeps the whole pacing interval, then ticks. Paused
    /// time: no wall clock.
    #[tokio::test(start_paused = true)]
    async fn unset_flag_sleeps_the_whole_interval() {
        let shutdown = Arc::new(AtomicBool::new(false));

        assert!(sleep_unless_shutdown(std::time::Duration::from_secs(30), &shutdown).await);
    }
}
