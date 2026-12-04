//! Noite runner — the control UI talks bearer REST; this process owns fleets, Caddy, and S3.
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
mod db;
mod deployment_target;
mod dns;
mod host;
mod lifecycle;
mod models;
mod recover;
mod replay_scenario;
mod schema_version;
mod service;
mod setup_code;
mod telemetry;
#[cfg(test)]
mod testutil;
mod void_cmd;

use std::collections::HashSet;
use std::sync::{atomic::AtomicBool, Arc};

use sqlx::SqlitePool;

use crate::config::Config;
use crate::host::logs::LogState;
use crate::host::supervisor::ProcMap;
use crate::lifecycle::DEPLOY_STUCK_MS;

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
    Cgroups(String),
    Control(String),
    Caddy(String),
}

impl ReadyFailure {
    pub fn message(&self) -> String {
        match self {
            Self::Reconcile => "reconcile".to_string(),
            Self::Bucket(detail) => format!("bucket: {detail}"),
            Self::Isolation(detail) => format!("isolation: {detail}"),
            Self::Cgroups(detail) => format!("cgroups: {detail}"),
            Self::Control(detail) => format!("control: {detail}"),
            Self::Caddy(detail) => format!("caddy: {detail}"),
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
            .any(|f| matches!(f, ReadyFailure::Isolation(_)))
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
    pub deploying: host::deploy::Deploying,
    /// Broadcast when the ingest tick appends OTel log rows: the log stream
    /// wakes on this instead of polling (spec T3.3).
    pub log_notify: tokio::sync::watch::Sender<u64>,
    pub wal: host::git_store::GitWal,
    /// Push-driven tip notifications (T2.2): the Git adapter and web commits
    /// send here, the reconcile loop drains every tick and deploys.
    pub tip_tx: host::tips::TipSender,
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
    /// (`host::sourcemaps::SourceMapCache`).
    pub source_maps: host::sourcemaps::SourceMapCache,
    /// Why the control fleet failed to come up (deploy or migrations), or
    /// `None`: /ready reports it whenever set — even when the fleet answers
    /// its health probe, which it does through a migration outage — so a red
    /// lane names its cause instead of only failing, and never reads green
    /// while the UI serves its 503 "migrating" page.
    pub control_boot: Arc<std::sync::Mutex<Option<String>>>,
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
    if argv.first().map(String::as_str) == Some("recover") {
        let config = Config::from_env()?;
        return recover::run(&config, &argv[1..]).await;
    }
    if argv.first().map(String::as_str) == Some("setup-code") {
        let config = Config::from_env()?;
        return setup_code::run(&config, &argv[1..]).await;
    }
    if argv.first().map(String::as_str) == Some("telemetry") {
        let config = Config::from_env()?;
        return telemetry::run(&config, &argv[1..]).await;
    }
    if argv.first().map(String::as_str) == Some("void") {
        let config = Config::from_env()?;
        return void_cmd::run(&config, &argv[1..]).await;
    }
    // The sandbox relay runs from this same binary in its own container: no
    // config, no logging setup, nothing started — it must not need runner env.
    if argv.first().map(String::as_str) == Some("sandbox-relay") {
        return host::sandbox::relay::run_standalone(&argv[1..]).await;
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "noite_runner=info,tower_http=info".into()),
        )
        .init();

    let mut config = Arc::new(Config::from_env()?);
    let _volume_lock = schema_version::lock_volume(&config.database_url)?;
    schema_version::check_existing(&config.database_url).await?;
    tokio::fs::create_dir_all(&config.work_dir).await.ok();
    // A killed runner skips every spool `Drop`: clear the push-spool
    // leftovers before serving, so they cannot pile up across crashes.
    let swept =
        crate::host::git_http::sweep_orphaned_spools(&crate::host::git_http::spool_dir(&config))
            .await;
    if swept > 0 {
        tracing::info!(swept, "swept orphaned push spools on boot");
    }
    // Config strips `S3_ENDPOINT` userinfo; say so rather than drop it
    // silently (the store authenticates with the access keys).
    if config.s3_endpoint_as_configured != config.s3_endpoint {
        tracing::warn!(
            "S3_ENDPOINT credentials ignored: the store authenticates with \
             AWS_ACCESS_KEY_ID/AWS_SECRET_ACCESS_KEY; remove them from the URL"
        );
    }

    // Before anything writes to /data: private by default (SPEC, Data directory).
    host::isolation::harden_data_dir(&config);

    // Instance KEK root (SPEC-V2 §2, §4.2): `NOITE_MASTER_KEY` or a generated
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
        host::master_key::PriorState::Fresh
    } else {
        host::master_key::PriorState::HasEncryptedData
    };
    let loaded_key = host::master_key::load_or_init(&data_dir, prior)?;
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
    // Wall clock for the boot-phase log lines below (fleet start vs control UI).
    let boot = std::time::Instant::now();
    // Process start, for the instance heartbeat's whole-hours uptime.
    let started_at = chrono::Utc::now();

    // Signal handling before anything is spawned or uploaded: Caddy, the
    // control fleet and every tenant fleet below are children of this process,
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
    // Farol v2 tables (SPEC-V2 §3.1, §6.1), FK order: `schema.sql` (above, in
    // `db::connect`) owns `app`; targets reference it, the delivery log is
    // standalone. Idempotent CREATEs on every boot, like the metrics schema.
    crate::deployment_target::store::apply_schema(&pool).await?;
    crate::api::github_webhook::ensure_schema(&pool).await?;
    host::reconcile::ensure_schema(&pool).await?;
    // Farol project sandboxes (SPEC-V2 §8.2): the two tables `sandbox_mgr`
    // owns. Idempotent CREATEs, like the schemas above; entry points also
    // re-apply it so no request depends on boot order.
    host::sandbox_mgr::ensure_schema(&pool).await?;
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
    if !config.credentials.is_scoped() && config.tenancy == crate::config::Tenancy::Multi {
        tracing::warn!(
            "multi-tenant install runs fleets with the root bucket keys: \
             a compromised fleet process can reach every prefix (SPEC, Scoped credentials)"
        );
    }

    let state_sync = host::state::StateSync::new();
    if let Err(e) = state_sync.claim(&config).await {
        tracing::warn!(error = %e, "could not claim runner state in the bucket; snapshots keep trying");
    }

    let admin_snapshot = state_sync.clone();
    let admin = authority::launch_admin_socket(pool.clone(), &admin_dir, move || {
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
        crate::host::auto_deploy::note_stalled(&pool, &swept).await;
    }

    // Install identity for the instance heartbeat: created on first boot and
    // snapshotted with the database, so a container recreation keeps the same
    // install id. A failure here is not fatal — the status API retries it.
    match db::ensure_identity(&pool).await {
        Ok((install_id, _)) => tracing::debug!(install_id = %install_id, "instance identity"),
        Err(e) => tracing::warn!(error = %e, "could not read the instance identity"),
    }

    // Isolation: nft egress policy first, then self-checks (SPEC, Egress policy + Tenancy mode).
    // Only in multi tenancy: the single tenant is trusted, and the policy
    // would also cut single-tenant release commands off from the bucket.
    // The table covers the build range only (Worker egress lives in Cello);
    // with no range there is nothing to install (builds are refused
    // separately).
    let build_uids = config.build_uid_base.map(|b| (b, config.build_uid_range));
    let nft_installed = match (config.tenancy, build_uids) {
        (config::Tenancy::Multi, Some(_)) => {
            let storage = host::netisolation::storage_target(&config.s3_endpoint).await;
            let ok = host::netisolation::ensure(build_uids, &storage).await;
            if ok {
                host::netisolation::spawn_policy_refresh(build_uids, config.s3_endpoint.clone());
            }
            ok
        }
        (config::Tenancy::Multi, None) => {
            host::netisolation::skip("uid drops disabled: no build range to police");
            false
        }
        _ => {
            host::netisolation::skip("single tenancy: egress policy not installed");
            false
        }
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
    // This install's id scopes the sandbox container labels, so the sweeps
    // below never touch another install's containers on a shared engine.
    host::sandbox::set_install(host::credentials::install_tag(
        &config.s3_endpoint,
        &config.s3_bucket,
        &config.aws_region,
    ));
    // Before any fleet starts (so it cannot remove a container a fresh fleet
    // just created): the previous run's fleet containers are orphans now —
    // their fleets died with the runner. Also with sandboxing switched off,
    // so turning it off leaves nothing running. Bounded, so a sick engine
    // delays boot by at most the bound. Reading this container's image here
    // too lets the engine proxy run Cello's fence from it from the start.
    let boot_pass = async {
        let swept = host::sandbox::engine::sweep_boot().await;
        if !config.sandbox_disabled {
            host::sandbox::plane::own_container().await;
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
        // gateway's degraded unattributed-allow path; multi refuses.
        let single = config.tenancy == crate::config::Tenancy::Single;
        Some(tokio::spawn(async move {
            let first = host::sandbox::plane::ensure_networks().await;
            if first.engine {
                tracing::info!(subnets = ?first.subnets, "sandbox plane ensured");
                let relay_ok = host::sandbox::relay::ensure().await;
                host::sandbox::gateway::spawn(fleet_ids, single);
                let table_ok = host::sandbox::gateway::ensure_table(
                    &first.subnets,
                    fleet_ids.map(|(uid, _)| uid),
                )
                .await;
                let relay_healthy = relay_ok && host::sandbox::relay::healthy().await;
                host::sandbox::plane::record(true, first.subnets, relay_healthy, table_ok);
            } else {
                tracing::debug!("no engine; sandbox plane not ensured");
                host::sandbox::plane::record(false, Vec::new(), false, false);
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
                let nets = host::sandbox::plane::ensure_networks().await;
                if !nets.engine {
                    host::sandbox::plane::record(false, Vec::new(), false, false);
                    continue;
                }
                let relay_ok = host::sandbox::relay::ensure().await;
                let table_ok = host::sandbox::gateway::ensure_table(
                    &nets.subnets,
                    fleet_ids.map(|(uid, _)| uid),
                )
                .await;
                let relay_healthy = relay_ok && host::sandbox::relay::healthy().await;
                host::sandbox::plane::record(true, nets.subnets, relay_healthy, table_ok);
            }
        }))
    } else {
        None
    };
    // Per-fleet cgroups before any child is spawned: setup drains the
    // runner's own cgroup (tini stays reaped, cgroups do not affect that)
    // into a leaf, so children spawned after it inherit the leaf and tenant
    // fleets can each move to their own group (SPEC, Tenant isolation).
    host::cgroups::setup(&config.cgroup_root);
    // Builds move into their own capped leaf: a Vite/Rolldown build peaks
    // above a small box's spare memory, and the build — not a fleet — must be
    // the thing that dies when it outgrows its budget.
    host::cgroups::setup_build(
        config.build_memory_mb,
        config.build_swap_mb,
        config.build_concurrency,
    );
    let isolation = host::isolation::self_check(&config, nft_installed).await;
    if isolation.blocked() {
        tracing::error!(detail = %isolation.detail, "multi-tenant isolation checks failed; /ready stays 503");
    }

    // The edge first: Caddy as a supervised child, on the Caddyfile the volume
    // already has (or a placeholder until the first reconcile writes the real
    // one). It starts before the control deploy and before the fleets, so the
    // route a visitor hits is live — or answering the starting page — for the
    // whole boot, and nothing below it can hold the tenants up.
    host::children::ensure_bootstrap_caddyfile(&config.caddyfile_path).await?;
    // The edge config is static after boot: write it from platform config
    // (never from app rows), then start Caddy from it. App events push the
    // route table through the admin API and never reload. No `/load` here:
    // Caddy boots from the file just written.
    host::caddy::write_static_caddyfile(&config).await?;
    // A routes file written by an older runner can carry a kind this build's
    // closed set no longer knows (the retired `preview` pod route). Caddy
    // validates the file when it provisions, so it would refuse the whole
    // table and answer 503 for every host until the first push. Rebuild the
    // file from the rows first; a failure here leaves the old file for the
    // reconcile loop's first tick.
    if let Err(e) = host::edge_table::push_routes(&pool, &config).await {
        tracing::warn!(error = %format!("{e:#}"), "edge routes rebuild before Caddy boot");
    }
    let caddy_child = host::children::supervise_caddy(&config);
    // Outbound Cloudflare Tunnel (SPEC-V2 §5.1): dumb pipe to the loopback
    // edge Caddy just started; every routing/TLS/grant decision stays in
    // Caddy and the runner. Off unless `NOITE_INGRESS=tunnel`; a bad tunnel
    // config fails the boot closed rather than serving half an edge.
    let tunnel_child = match host::tunnel::TunnelConfig::from_env() {
        Err(e) => {
            return Err(anyhow::anyhow!("tunnel ingress misconfigured: {e}"));
        }
        Ok(None) => None,
        Ok(Some(cfg)) => Some(host::tunnel::supervise_tunnel(&cfg).await?),
    };

    let procs = host::supervisor::new_procs();
    let logs = host::logs::new_state();
    // Before the first fleet spawns (the loop's first tick spawns them all,
    // the control fleet is supervised below): reap the previous run's fleet
    // processes. A runner restart without a container restart — dev's
    // cargo-watch, and any in-container relaunch — orphans the old run's
    // fleets in their own process groups, and the new ProcMap knows nothing
    // about them; every new spawn on their ports would then crash-loop on
    // EADDRINUSE. Bounded and never fatal: a failure only logs, and the
    // existing crash-restart path still reports. This mirrors the sandbox
    // boot sweep above, which reaps the previous run's fleet containers.
    host::fleet_orphans::reap_previous_run(&config).await;
    // Rebuild bare mirrors from S3 tip bundles when the work dir is fresh.
    host::rehydrate::rehydrate_all(&pool, &config).await;
    let deploying = host::deploy::new_deploying();
    let mut metrics = host::metrics::new_state();
    // Resume telemetry aggregation where the last snapshot left off.
    match db::get_metric_watermarks(&pool).await {
        Ok(marks) => host::metrics::set_watermarks(&mut metrics, marks),
        Err(e) => tracing::warn!(error = %e, "watermark restore"),
    }
    // Resume compaction where it left off (spec T3.5): hours due while the
    // runner was down compact on the next passes, bounded per pass.
    match db::get_compacted_hours(&pool).await {
        Ok(marks) => host::metrics::set_compacted(&mut metrics, marks),
        Err(e) => tracing::warn!(error = %e, "compaction restore"),
    }
    let ready = Arc::new(AtomicBool::new(false));
    // Pid of the running control node (0 when none). The reconcile loop's
    // metrics ingest samples its CPU and treats it as a live telemetry source,
    // exactly like a tenant fleet — the control fleet has no app row, so this
    // slot is how it reaches the loop.
    let control_pid = Arc::new(std::sync::atomic::AtomicU32::new(0));
    // Push-driven tips (T2.2): the Git adapter notifies, the loop drains.
    let (tip_tx, tip_rx) = host::tips::channel();
    // Ingest "new logs" signal for the log stream (spec T3.3).
    let (log_tx, _log_rx) = tokio::sync::watch::channel(0u64);
    let log_tx_loop = log_tx.clone();
    host::state::spawn_sync_task(state_sync.clone(), pool.clone(), (*config).clone());
    let control_boot = Arc::new(std::sync::Mutex::new(None::<String>));
    let state = AppState {
        pool: pool.clone(),
        config: config.clone(),
        procs: procs.clone(),
        logs: logs.clone(),
        deploying: deploying.clone(),
        wal: host::git_store::build_wal(&config),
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
        source_maps: host::sourcemaps::SourceMapCache::new(),
        control_boot: control_boot.clone(),
    };

    // Retired workspace previews (`source.preview`, removed): an upgraded
    // install still holds their rows, fleets and bucket prefixes, and the
    // environment model no longer decodes one. Tear them down before the
    // reconcile loop (or any request) lists environments; a failure aborts the
    // boot so the next start retries instead of running on a database whose
    // next environment read would fail.
    let retired = host::env_teardown::retire_workspace_environments(&state).await?;
    if retired > 0 {
        tracing::info!(retired, "removed retired workspace preview environments");
        // The route table is rebuilt from the rows; land the removal before
        // the first request instead of waiting for the loop's first tick.
        if let Err(e) = host::edge_table::push_routes(&state.pool, &state.config).await {
            tracing::warn!(error = %format!("{e:#}"), "edge push after retiring workspace previews");
        }
    }

    // A runner that died mid-wipe — or a shutdown between the ref move's
    // manifest flip and the queued teardown — leaves a branch environment
    // whose ref is gone; the reconcile loop would otherwise respawn its fleet
    // for a deleted branch. Non-fatal: a failed read or wipe logs and leaves
    // the row for the next boot.
    let swept = host::env_teardown::sweep_orphan_branch_environments(&state).await;
    if swept > 0 {
        tracing::info!(swept, "removed branch environments whose ref is gone");
        if let Err(e) = host::edge_table::push_routes(&state.pool, &state.config).await {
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
            let report = host::purge::resume_pending(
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
            let resumed = host::rename::resume_pending_renames(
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
            let removed = host::purge::reconcile_ci_caches(&state.config, &state.pool).await;
            if removed > 0 {
                tracing::info!(removed, "removed orphaned CI cache volumes");
            }
        });
    }
    // Credential rows whose app row is gone (a delete that died before the
    // atomic mark, or a database from an older build) are marked/dropped
    // before anything can be minted on a re-created slug's prefix. Local-only
    // and non-fatal: the loop's first `sweep` does the store side.
    match host::credentials::reconcile_orphans(&state.pool).await {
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

    let cfg_loop = (*config).clone();
    let shutdown_loop = shutdown.clone();
    tokio::spawn(host::loop_::run_forever(
        pool.clone(),
        cfg_loop,
        procs.clone(),
        control_pid.clone(),
        logs.clone(),
        deploying.clone(),
        state.wal.sync().clone(),
        metrics,
        ready.clone(),
        shutdown_loop,
        tip_rx,
        log_tx_loop,
    ));
    // GitHub reconcile loop (SPEC-V2 §6.1): 60 s tick plus the delivery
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
            host::reconcile::run_forever(pool, cfg, reconcile_rx, shutdown).await;
        });
    }
    {
        // Runner-managed opt-in workspaces (SPEC Farol v2.2): the sweep is a
        // no-op while the instance policy disables sandboxes. The handle is
        // owned here and aborted with the process; in-flight execs die with it.
        let sandbox_mgr = host::sandbox_mgr::SandboxManager::new(pool.clone(), config.clone());
        let _sandbox_sweep =
            host::sandbox_mgr::spawn_maintenance(sandbox_mgr, std::time::Duration::from_secs(60));
    }
    // REMAINDER (Replay): the queue worker
    // (`replay_scenario::service::replay_worker`) is not spawned yet — no
    // Cello-backed `SideProvisioner` exists, and a worker with no fenced
    // provisioner would execute replays unfenced. Enqueue/status/diff paths
    // are live; execution waits on the provisioner slice.
    // Tenant fleets boot from here (the loop's first tick spawns them all, in
    // this same millisecond). The control UI is deployed after them on purpose:
    // on an upgrade the baked UI bundle carries a new revision, so
    // `ensure_deployed` uploads it — measured 0.66 s against a local store and
    // more against a remote one — and that upload must not delay a tenant.
    tracing::info!(
        ms = boot.elapsed().as_millis(),
        "tenant fleets booting; control UI deploys next"
    );

    // The socket is listening while the control deploy below runs (a proxied
    // request waits in the backlog instead of failing to connect); signal
    // handling is already installed above, before any child was spawned.
    let listener = tokio::net::TcpListener::bind(&config.bind).await?;
    tracing::info!(bind = %config.bind, "noite-runner listening");

    // Instance heartbeat, off the boot critical path: the task sleeps ten
    // minutes before its first attempt, then checks hourly, and is a no-op
    // once the instance opts out (SPEC, telemetry).
    tokio::spawn(host::telemetry_report::run_scheduler(
        pool.clone(),
        config.clone(),
        started_at,
    ));
    // Opt-out update check, off the boot critical path: the task sleeps five
    // minutes before its first attempt, then checks hourly, and is a no-op
    // once the admin opts out (SPEC, update check).
    tokio::spawn(host::update_check::run_scheduler(
        pool.clone(),
        config.clone(),
    ));

    // Control fleet #0: deploy the bundle baked into the image, then run it.
    // The dev image has no bundle: `vite dev` serves the UI on the same port
    // (docker/dev.sh), so there is nothing to deploy or supervise.
    let control_child = if host::control::bundle_present(&config) {
        // The control node's operator token: minted once and snapshotted
        // with the database, so an overlapping redeploy's new node agrees
        // with the old one on peer traffic. Retried like the control
        // deploy below; still missing, the control fleet does not run at
        // all — failing closed, never an open internal listener on :8091 —
        // and the stale published token (if any) is deleted so `make
        // doctor` fails loudly instead of probing with a dead token.
        let mut control_token = String::new();
        let control_master = config.require_master_key();
        for attempt in 1..=3 {
            let attempt_result = match &control_master {
                Ok(master) => {
                    host::credentials::operator_token(
                        &pool,
                        master,
                        host::credentials::CONTROL_OPERATOR_SCOPE,
                        "_control",
                    )
                    .await
                }
                Err(e) => Err(anyhow::anyhow!("{e:#}")),
            };
            match attempt_result {
                Ok(token) => {
                    control_token = token;
                    break;
                }
                Err(e) => {
                    tracing::warn!(attempt, error = %format!("{e:#}"), "control operator token unavailable; retrying");
                    if attempt < 3 {
                        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    }
                }
            }
        }
        if control_token.is_empty() {
            tracing::error!(
                "control operator token unavailable; not supervising the control fleet"
            );
            host::control::remove_operator_token_file(&config.work_dir);
            None
        } else {
            if let Err(e) = host::control::ensure_deployed(&config).await {
                let reason = format!("{e:#}");
                tracing::warn!(error = %reason, "control fleet deploy failed; continuing");
                *control_boot.lock().unwrap_or_else(|p| p.into_inner()) =
                    Some(format!("deploy failed: {reason}"));
            }
            let child =
                host::control::supervise(&config, control_pid.clone(), logs.clone(), control_token);
            // The migration endpoints are served by the control worker, so
            // the first attempt waits for the fleet to adopt the pointer. A
            // failure retries in the background with capped backoff (a slow
            // Cello start or a briefly unreachable store needs no operator
            // restart); while it fails the control UI answers 503 and
            // /ready names the cause.
            match host::control::migrate(&config).await {
                Ok(()) => {
                    tracing::info!("control migrations applied");
                }
                Err(e) => {
                    let reason = format!("{e:#}");
                    tracing::warn!(error = %reason, "control migrations failed; retrying in the background");
                    *control_boot.lock().unwrap_or_else(|p| p.into_inner()) =
                        Some(format!("migrations failed: {reason}"));
                    host::control::spawn_migration_retries(&config, control_boot.clone());
                }
            }
            tracing::info!(ms = boot.elapsed().as_millis(), "control bundle ready");
            // First-run proof (audit N-3): on a public base with no admin
            // yet, make sure the one-time setup code exists and print it —
            // the operator's only copy until they register. Never rotates
            // (a restart must not kill a printed code), never fails the
            // boot: the lazy issue on the signup-policy route covers a miss.
            // Localhost keeps today's behaviour (no code at all).
            if !crate::config::is_localhost_domain(&config.base_domain) {
                match setup_code::ensure_at_boot(&config).await {
                    setup_code::SetupStatus::Generated(code) => {
                        tracing::warn!("{}", setup_code::generated_banner(&code));
                    }
                    setup_code::SetupStatus::Pending => {
                        tracing::info!(
                            "first admin pending: the setup code is in the control log; `noite-runner setup-code` prints a fresh one"
                        );
                    }
                    setup_code::SetupStatus::Claimed => {}
                    setup_code::SetupStatus::Unreachable(reason) => {
                        tracing::warn!(error = %reason, "setup code not ensured at boot; the signup page issues it lazily");
                    }
                }
            }
            Some(child)
        }
    } else {
        if std::path::Path::new(&config.control_bundle_dir).exists() {
            // The directory is there, the config is not: a build layout the
            // deploy cannot read. /ready would only say "fleet not healthy",
            // so record it.
            let reason = format!("no wrangler config under {}", config.control_bundle_dir);
            tracing::error!(%reason, "control bundle unreadable; not deploying it");
            *control_boot.lock().unwrap_or_else(|p| p.into_inner()) = Some(reason);
        } else {
            tracing::info!("no control bundle (dev image): the UI is served by vite dev");
        }
        None
    };

    // Webhook HMAC secret from the sealed GitHub App config (owner-provisioned
    // via the setup flow). Absent until then: the receiver refuses every
    // delivery fail-closed (see `github_webhook::router`). A corrupt sealed
    // row fails the boot rather than serving with half an App config.
    let webhook_secret =
        match host::reconcile::load_app(&state.pool, config.require_master_key()?).await? {
            Some(app) => crate::api::github_webhook::WebhookSecret::new(app.webhook_secret),
            None => crate::api::github_webhook::WebhookSecret::new(Vec::new()),
        };
    let app = api::router::router_with_github(state, webhook_secret, reconcile_waker);

    let budget = std::time::Duration::from_millis(config.stop_budget_ms);
    axum::serve(listener, app)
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

    // Reconcile loop observes the flag and stops spawning. Tenant fleets and
    // the control fleet stop together under the one budget; Caddy goes last
    // so requests already in flight drain through it. The tunnel child stops
    // with Caddy: it is a dumb outbound pipe, so draining it needs no budget
    // of its own beyond Caddy's.
    let control_stop = async {
        if let Some(control) = &control_child {
            control.stop(budget).await;
        }
    };
    // The sandbox relay belongs to this container: remove it under the same
    // budget (a leftover is replaced on the next boot, but a clean shutdown
    // leaves no orphan for the next install to sweep).
    let relay_stop = host::sandbox::relay::remove_ours();
    tokio::join!(
        host::supervisor::stop_all(&procs, budget),
        control_stop,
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
