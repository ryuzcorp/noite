//! Per-app limits (the settings panel's source): edge rate
//! limits and the fleet memory cap override.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::api_error::ApiError;
use crate::config::{Config, MAX_SLEEP_AFTER_S};
use crate::db;
use crate::models::AppLimit;
use crate::AppState;

use super::environments::role_ok;
use super::projects::app_or_404;

/// Enforce the one admin gate. A missing role is a refusal, never a default:
/// the caller (the control UI) always knows its role, and an unknown caller
/// must not inherit rights. Same semantics as `service::domains::require`.
fn require(role: Option<&str>, need: &str) -> Result<(), ApiError> {
    match role {
        Some(role) if role_ok(role, need) => Ok(()),
        Some(role) => Err(ApiError::forbidden(format!(
            "role {role:?} may not {need} this app's limits"
        ))),
        None => Err(ApiError::forbidden(format!(
            "the {need} role is required for this operation"
        ))),
    }
}

/// Ceiling on a per-app edge limit (requests per minute): past this the
/// module's per-client ring buffer stops being small.
const MAX_EDGE_RPM: i64 = 600_000;

/// Cap on live rate-limit buckets: attacker-chosen keys must not grow memory
/// without bound (expired entries drop first, then one arbitrary entry —
/// buckets only throttle, so exact eviction order is not load-bearing).
const MAX_BUCKETS: usize = 4096;

struct Bucket {
    count: u32,
    reset_at: Instant,
}

/// Per-key intake bound: decisions never touch another key's counter, and the
/// map is capped so attacker-chosen keys cannot grow it without bound.
/// Bucket keys are key digests, never attacker bytes.
pub(crate) struct KeyRateLimiter {
    buckets: Mutex<HashMap<[u8; 32], Bucket>>,
    budget: u32,
    window: Duration,
}

impl KeyRateLimiter {
    pub(crate) fn with_budget(budget: u32, window: Duration) -> Self {
        Self {
            buckets: Mutex::new(HashMap::new()),
            budget,
            window,
        }
    }

    /// Non-spending read of one key's budget: `Some(retry_after)` when a
    /// live bucket is already over budget, `None` otherwise. Never creates
    /// or advances a bucket, so a spent caller can be refused before any
    /// validation, database, or audit work. A poisoned lock fails open
    /// (the bound is an abuse backstop, not an auth decision).
    pub(crate) fn exceeded(&self, key: &str, now: Instant) -> Option<Duration> {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(key.as_bytes());
        let mut id = [0u8; 32];
        id.copy_from_slice(&digest);
        let buckets = self.buckets.lock().unwrap_or_else(|p| p.into_inner());
        let bucket = buckets.get(&id)?;
        if bucket.reset_at > now && bucket.count > self.budget {
            return Some(bucket.reset_at.saturating_duration_since(now));
        }
        None
    }

    /// `Ok(remaining)` when the request may proceed, `Err(retry_after)` when
    /// the key is over budget. A poisoned lock fails open (the bound is an
    /// abuse backstop, not an auth decision); auth stays fail-closed.
    pub(crate) fn decision(&self, key: &str, now: Instant) -> Result<u32, Duration> {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(key.as_bytes());
        let mut id = [0u8; 32];
        id.copy_from_slice(&digest);
        let mut buckets = self.buckets.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(b) = buckets.get_mut(&id) {
            if b.reset_at > now {
                b.count += 1;
                if b.count > self.budget {
                    return Err(b.reset_at.saturating_duration_since(now));
                }
                return Ok(self.budget - b.count);
            }
        }
        if buckets.len() >= MAX_BUCKETS {
            buckets.retain(|_, b| b.reset_at > now);
            if buckets.len() >= MAX_BUCKETS {
                if let Some(oldest) = buckets.keys().next().cloned() {
                    buckets.remove(&oldest);
                }
            }
        }
        buckets.insert(
            id,
            Bucket {
                count: 1,
                reset_at: now + self.window,
            },
        );
        Ok(self.budget - 1)
    }
}

/// Bounds on a per-app fleet memory cap in MiB: below the floor cello cannot
/// boot, so a typo'd `1` refuses loudly instead of OOM-looping the fleet.
const MIN_FLEET_MEMORY_MB: i64 = 64;
const MAX_FLEET_MEMORY_MB: i64 = 1_048_576;

/// Bounds on a per-app CPU ceiling, in percent of one core (100 = a full
/// core; the cgroup `cpu.max` quota is rendered on the install's period).
/// Below 1% a quota rounds under the kernel's 1000 us minimum; the absolute
/// max is 64 cores. The install's `RUNNER_FLEET_CPU_MAX` is the real ceiling:
/// a project can only lower the quota.
pub const MIN_FLEET_CPU_PERCENT: i64 = 1;
pub const MAX_FLEET_CPU_PERCENT: i64 = 6_400;

/// Bounds on a per-app `pids.max` (processes and threads): below 64 the
/// runtime cannot start its own threads, so a typo refuses instead of
/// crash-looping the fleet. The install ceiling is the same
/// `FLEET_PIDS_MAX` every fleet carries today.
pub const MIN_FLEET_PIDS: i64 = 64;
pub const MAX_FLEET_PIDS: i64 = crate::fleet::cgroups::FLEET_PIDS_MAX as i64;

/// Bounds on `log_retention_days` through limits: at least a day (the sweep
/// below coarsens to whole days), at most a year. `None` keeps the platform
/// default (`RUNNER_TELEMETRY_RETENTION_DAYS`).
pub const MIN_LOG_RETENTION_DAYS: i64 = 1;
pub const MAX_LOG_RETENTION_DAYS: i64 = 365;
/// Snapshots kept per database when the project sets no `backups_keep`.
pub const DEFAULT_BACKUPS_KEEP: i64 = 7;
/// Bounds on `backups_keep` through limits: at least one (the restore safety
/// net), at most a month of daily dumps.
pub const MIN_BACKUPS_KEEP: i64 = 1;
pub const MAX_BACKUPS_KEEP: i64 = 31;

/// Bounds on a per-app idle-sleep override in seconds: below a minute the
/// sweep would park an app between two normal requests, so a typo'd `5`
/// refuses loudly instead of flapping the fleet. `0` means never sleep; the
/// platform-wide ceiling is `config::MAX_SLEEP_AFTER_S`.
const MIN_SLEEP_AFTER_S: i64 = 60;

/// Whether a per-app sleep override is storable: `None` clears back to the
/// platform default, `Some(0)` means never, otherwise a real threshold.
fn check_sleep_override(sleep_after_s: Option<i64>) -> Result<(), ApiError> {
    if sleep_after_s.is_none_or(|v| v == 0 || (MIN_SLEEP_AFTER_S..=MAX_SLEEP_AFTER_S).contains(&v))
    {
        return Ok(());
    }
    Err(ApiError::bad(format!(
        "sleep threshold must be 0 (never) or between {MIN_SLEEP_AFTER_S} and {MAX_SLEEP_AFTER_S} seconds"
    )))
}

/// The platform defaults an app's limits fall back to, plus the per-app
/// memory ceiling the Settings input enforces.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitDefaults {
    pub client_rpm: u32,
    pub app_rpm: u32,
    pub memory_mb: u32,
    /// `Some` ceiling in `multi` (a tenant can only lower its cap);
    /// `None` in `single`, where the operator is the only admin.
    pub memory_max_mb: Option<u32>,
    /// Install CPU ceiling in percent of one core; `None` when
    /// `RUNNER_FLEET_CPU_MAX` is `max <period>` (uncapped).
    pub cpu_max_percent: Option<u32>,
    /// Largest accepted `cpuMax` on this install (the ceiling, or the
    /// absolute 64-core bound when the install is uncapped).
    pub cpu_max_percent_max: u32,
    /// Install `pids.max` (also its ceiling: a project can only lower it).
    pub pids_max: u64,
    pub pids_max_max: u64,
    /// Platform idle-sleep threshold in seconds (`RUNNER_SLEEP_AFTER_MIN`
    /// or `RUNNER_SLEEP_AFTER_H`, derived from detected memory when unset).
    pub default_sleep_after_s: u64,
}

/// An app's limits as the settings panel shows them: its own values
/// (null = default) beside the platform defaults they fall back to.
/// `perClient` is false behind a proxy the edge does not trust, where
/// per-client limits cannot apply (`Config::edge_sees_clients`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitsView {
    pub client_rpm: Option<i64>,
    pub app_rpm: Option<i64>,
    pub memory_mb: Option<i64>,
    /// This app's CPU quota as percent of one core (`None` = the install
    /// `RUNNER_FLEET_CPU_MAX`).
    pub cpu_max_percent: Option<i64>,
    /// This app's `pids.max` (`None` = `FLEET_PIDS_MAX`).
    pub pids_max: Option<i64>,
    /// This app's own idle-sleep threshold in seconds (`None` = platform
    /// default, `Some(0)` = never).
    pub sleep_after_s: Option<i64>,
    /// Indexing policy (`index` default, `noindex` unindexable).
    pub index_policy: String,
    /// Monthly request cap (`None` = off).
    pub monthly_cap: Option<i64>,
    /// Log retention in days (`None` = platform default). Caps how long
    /// per-project logs, errors and hourly rollups survive the sweep.
    pub log_retention_days: Option<i64>,
    /// D1 snapshots kept per database (`None` = 7). The oldest dumps past
    /// the keep count are deleted, object first, then the row.
    pub backups_keep: Option<i64>,
    pub per_client: bool,
    pub defaults: LimitDefaults,
}

/// One project's retention overrides (`None` = platform default), as the
/// `project_retention` row holds them.
#[derive(Debug, Clone, Copy, Default)]
pub struct Retention {
    pub log_retention_days: Option<i64>,
    pub backups_keep: Option<i64>,
}

/// Read one project's retention overrides. No row (or NULL columns) means
/// platform defaults; out-of-range stored values clamp rather than fail the
/// read, so an old row never breaks the settings page.
pub async fn get_retention(pool: &sqlx::SqlitePool, app_id: &str) -> Retention {
    let row: Option<(Option<i64>, Option<i64>)> = sqlx::query_as(
        "SELECT log_retention_days, backups_keep FROM project_retention WHERE app_id = ?",
    )
    .bind(app_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    let (days, keep) = row.unwrap_or((None, None));
    Retention {
        log_retention_days: days
            .filter(|v| (MIN_LOG_RETENTION_DAYS..=MAX_LOG_RETENTION_DAYS).contains(v)),
        backups_keep: keep.filter(|v| (MIN_BACKUPS_KEEP..=MAX_BACKUPS_KEEP).contains(v)),
    }
}

/// Effective log retention in days: the project's override, else the
/// platform default. Always at least one.
pub async fn effective_log_days(state: &AppState, app_id: &str) -> i64 {
    let retention = get_retention(&state.pool, app_id).await;
    retention
        .log_retention_days
        .unwrap_or(state.config.telemetry_retention_days)
        .max(1)
}

/// Effective keep from an already-read [`Retention`]: the pool-level read
/// the snapshot keep and the retention sweep share, so the two never
/// diverge.
pub fn effective_backups_keep_for(retention: Retention) -> i64 {
    retention
        .backups_keep
        .unwrap_or(DEFAULT_BACKUPS_KEEP)
        .clamp(MIN_BACKUPS_KEEP, MAX_BACKUPS_KEEP)
}

fn limits_view(
    cfg: &Config,
    limit: &AppLimit,
    edge: &crate::models::ProjectEdge,
    retention: Retention,
) -> LimitsView {
    LimitsView {
        client_rpm: limit.client_rpm,
        app_rpm: limit.app_rpm,
        memory_mb: limit.memory_mb,
        cpu_max_percent: limit.cpu_max_percent,
        pids_max: limit.pids_max,
        sleep_after_s: limit.sleep_after_s,
        index_policy: edge.index_policy.clone(),
        monthly_cap: edge.monthly_cap,
        log_retention_days: retention.log_retention_days,
        backups_keep: retention.backups_keep,
        per_client: cfg.edge_sees_clients(),
        defaults: LimitDefaults {
            client_rpm: cfg.edge.client_rpm,
            app_rpm: cfg.edge.app_rpm,
            memory_mb: cfg.fleet_memory_mb,
            memory_max_mb: cfg
                .tenancy
                .enforces_isolation()
                .then_some(cfg.fleet_memory_max_mb),
            cpu_max_percent: cfg.fleet_cpu_percent(),
            cpu_max_percent_max: cfg
                .fleet_cpu_percent()
                .unwrap_or(MAX_FLEET_CPU_PERCENT as u32),
            pids_max: crate::fleet::cgroups::FLEET_PIDS_MAX,
            pids_max_max: crate::fleet::cgroups::FLEET_PIDS_MAX,
            default_sleep_after_s: cfg.sleep_after_s,
        },
    }
}

/// Whether a per-app memory override is storable: the shared 64 MiB floor
/// everywhere, and in `multi`/`cloud` the operator's ceiling (a tenant can
/// only lower its cap, never raise it past this). `None` clears back to the
/// platform default in both modes.
fn check_memory_override(
    tenancy: &crate::config::Tenancy,
    memory_mb: Option<i64>,
    ceiling_mb: u32,
) -> Result<(), ApiError> {
    let Some(v) = memory_mb else {
        return Ok(());
    };
    if !(MIN_FLEET_MEMORY_MB..=MAX_FLEET_MEMORY_MB).contains(&v) {
        return Err(ApiError::bad(format!(
            "memory must be between {MIN_FLEET_MEMORY_MB} and {MAX_FLEET_MEMORY_MB} MiB"
        )));
    }
    if tenancy.enforces_isolation() && (v as u64) > u64::from(ceiling_mb) {
        return Err(ApiError::bad(format!(
            "memory must be at most {ceiling_mb} MiB in multi/cloud-tenant mode (operator ceiling RUNNER_FLEET_MEMORY_MAX_MB)"
        )));
    }
    Ok(())
}

/// Whether a per-app CPU override is storable: `None` clears to the
/// install's `RUNNER_FLEET_CPU_MAX`, otherwise a percent of one core between
/// the floor and the install ceiling (the absolute 64-core bound when the
/// install is uncapped). A project can only lower the install quota.
fn check_cpu_override(cfg: &Config, cpu_max_percent: Option<i64>) -> Result<(), ApiError> {
    let Some(v) = cpu_max_percent else {
        return Ok(());
    };
    let ceiling = cfg
        .fleet_cpu_percent()
        .map(i64::from)
        .unwrap_or(MAX_FLEET_CPU_PERCENT)
        .min(MAX_FLEET_CPU_PERCENT);
    if !(MIN_FLEET_CPU_PERCENT..=ceiling).contains(&v) {
        return Err(ApiError::bad(format!(
            "cpuMaxPercent must be between {MIN_FLEET_CPU_PERCENT} and {ceiling} percent of one core (ceiling from RUNNER_FLEET_CPU_MAX)"
        )));
    }
    // The kernel refuses a quota under 1000 us; on an install with a period
    // short enough that 1% rounds under it, refuse rather than write a value
    // the cgroup silently cannot hold.
    let period = cfg.fleet_cpu_quota().map(|(_, p)| p).unwrap_or(100_000);
    let quota = u128::from(v as u64) * u128::from(period) / 100;
    if quota < 1_000 {
        return Err(ApiError::bad(format!(
            "cpuMaxPercent {v} percent is below the kernel's 1000 us minimum quota on this install's {period} us period"
        )));
    }
    Ok(())
}

/// Whether a per-app `pids.max` override is storable: `None` clears to
/// `FLEET_PIDS_MAX`, otherwise 64..=FLEET_PIDS_MAX (the install ceiling).
fn check_pids_override(pids_max: Option<i64>) -> Result<(), ApiError> {
    let Some(v) = pids_max else {
        return Ok(());
    };
    if !(MIN_FLEET_PIDS..=MAX_FLEET_PIDS).contains(&v) {
        return Err(ApiError::bad(format!(
            "pidsMax must be between {MIN_FLEET_PIDS} and {MAX_FLEET_PIDS} processes/threads (FLEET_PIDS_MAX)"
        )));
    }
    Ok(())
}

/// Validate one limits write exactly as `PUT .../limits` accepts it. Shared
/// with the service-plane create, which validates its initial policy before
/// it creates any row, so a bad limit never leaves a project behind. No
/// database access.
#[allow(clippy::too_many_arguments)]
pub fn validate_set(
    state: &AppState,
    client_rpm: Option<i64>,
    app_rpm: Option<i64>,
    memory_mb: Option<i64>,
    cpu_max_percent: Option<i64>,
    pids_max: Option<i64>,
    sleep_after_s: Option<i64>,
    monthly_cap: Option<i64>,
    index_policy: Option<&str>,
    log_retention_days: Option<i64>,
    backups_keep: Option<i64>,
) -> Result<(), ApiError> {
    // Requests per minute; null = the platform default, 0 = off.
    let in_range = |v: Option<i64>| v.is_none_or(|v| (0..=MAX_EDGE_RPM).contains(&v));
    if !in_range(client_rpm) || !in_range(app_rpm) {
        return Err(ApiError::bad(format!(
            "limits must be between 0 and {MAX_EDGE_RPM} requests per minute"
        )));
    }
    check_sleep_override(sleep_after_s)?;
    check_memory_override(
        &state.config.tenancy,
        memory_mb,
        state.config.fleet_memory_max_mb,
    )?;
    check_cpu_override(&state.config, cpu_max_percent)?;
    check_pids_override(pids_max)?;
    if monthly_cap.is_some_and(|v| v < 0) {
        return Err(ApiError::bad("monthly_cap must be non-negative"));
    }
    if let Some(other) = index_policy {
        if other != "index" && other != "noindex" {
            return Err(ApiError::bad(format!(
                "index_policy must be `index` or `noindex`, not {other:?}"
            )));
        }
    }
    if let Some(v) = log_retention_days {
        if !(MIN_LOG_RETENTION_DAYS..=MAX_LOG_RETENTION_DAYS).contains(&v) {
            return Err(ApiError::bad(format!(
                "log_retention_days must be between {MIN_LOG_RETENTION_DAYS} and {MAX_LOG_RETENTION_DAYS}"
            )));
        }
    }
    if let Some(v) = backups_keep {
        if !(MIN_BACKUPS_KEEP..=MAX_BACKUPS_KEEP).contains(&v) {
            return Err(ApiError::bad(format!(
                "backups_keep must be between {MIN_BACKUPS_KEEP} and {MAX_BACKUPS_KEEP}"
            )));
        }
    }
    Ok(())
}

pub async fn get(state: &AppState, id: &str) -> Result<LimitsView, ApiError> {
    let app = app_or_404(state, id).await?;
    let limit = db::get_app_limit(&state.pool, &app.id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let edge = db::get_project_edge(&state.pool, &app.id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let retention = get_retention(&state.pool, &app.id).await;
    Ok(limits_view(&state.config, &limit, &edge, retention))
}

/// The limit fields ride as one argument each: they map 1:1 onto the
/// `PUT .../limits` body and the call sites pass them straight through.
#[allow(clippy::too_many_arguments)]
pub async fn set(
    state: &AppState,
    id: &str,
    client_rpm: Option<i64>,
    app_rpm: Option<i64>,
    memory_mb: Option<i64>,
    cpu_max_percent: Option<i64>,
    pids_max: Option<i64>,
    sleep_after_s: Option<i64>,
    monthly_cap: Option<i64>,
    index_policy: Option<String>,
    log_retention_days: Option<i64>,
    backups_keep: Option<i64>,
    role: Option<&str>,
) -> Result<LimitsView, ApiError> {
    require(role, "admin")?;
    validate_set(
        state,
        client_rpm,
        app_rpm,
        memory_mb,
        cpu_max_percent,
        pids_max,
        sleep_after_s,
        monthly_cap,
        index_policy.as_deref(),
        log_retention_days,
        backups_keep,
    )?;
    // Absent edge fields keep the stored policy: an unrelated limits write
    // must never silently clear a `noindex` or reset the month count.
    let app = app_or_404(state, id).await?;
    let window = db::current_month_window();
    // One transaction over the three policy tables: a failure halfway
    // cannot leave memory capped but indexing open (or vice versa), which
    // matters doubly when create applies the initial policy.
    //
    // `BEGIN IMMEDIATE` + the fence read inside it is the migration barrier:
    // this commit either serializes ahead of `mark_quiesced` (so the policy
    // is part of the certified snapshot) or reads the committed live fence
    // and writes nothing.
    let mut tx = db::fence::begin_write(&state.pool, &app.id)
        .await
        .map_err(super::fence::write_refusal)?;
    // The merge input is the committed row read *under this transaction's
    // write lock*, not a pre-lock snapshot: a concurrent limits or edge-count
    // commit either landed before it (so it is merged) or waits behind this
    // commit (so its own merge sees ours). Reading before the lock let two
    // writers overwrite each other's policy and the month baseline.
    let stored = db::get_project_edge(&mut *tx, &app.id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    // Test-only observation point: the read above has completed while this
    // transaction holds the write lock. A test waits here to probe the lock.
    #[cfg(test)]
    test_gate::edge_read_inside_tx(&app.id).await;
    let index_policy = match index_policy.as_deref() {
        Some("index") => "index".to_string(),
        Some(_) => "noindex".to_string(),
        None => stored.index_policy.clone(),
    };
    let monthly_cap = monthly_cap.or(stored.monthly_cap);
    let month_used = if stored.month_window == window {
        stored.month_used.max(0)
    } else {
        0
    };
    let limit = AppLimit {
        app_id: app.id.clone(),
        client_rpm,
        app_rpm,
        memory_mb,
        cpu_max_percent,
        pids_max,
        sleep_after_s,
    };
    let edge = crate::models::ProjectEdge {
        app_id: app.id.clone(),
        index_policy,
        monthly_cap,
        month_used,
        month_window: window,
        updated_at: crate::models::now_iso(),
    };
    db::set_app_limit(&mut *tx, &limit)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    db::set_project_edge(&mut *tx, &edge)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    db::set_project_retention(&mut *tx, &app.id, log_retention_days, backups_keep)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    tx.commit()
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    if let Err(e) = crate::edge::edge_table::push_routes(&state.pool, &state.config).await {
        tracing::warn!(app_id = %app.id, error = %format!("{e:#}"), "edge push after limits change");
    }
    let retention = Retention {
        log_retention_days,
        backups_keep,
    };
    Ok(limits_view(&state.config, &limit, &edge, retention))
}

/// Test-only handshake for the edge-policy merge: lets one test observe that
/// the stored row was read while the writer holds SQLite's write lock, without
/// sleeps, polls, or paused time.
///
/// Armed for one app id only, so the rest of the suite's `set` calls pass
/// straight through even when they run in parallel.
#[cfg(test)]
pub(crate) mod test_gate {
    use std::sync::{Mutex, OnceLock};

    use tokio::sync::{Notify, Semaphore};

    static READ: OnceLock<Notify> = OnceLock::new();
    static RELEASE: OnceLock<Semaphore> = OnceLock::new();
    static ARMED_APP: OnceLock<Mutex<Option<String>>> = OnceLock::new();

    fn armed_app() -> &'static Mutex<Option<String>> {
        ARMED_APP.get_or_init(|| Mutex::new(None))
    }

    /// Arm the gate for one project and return the handles the test waits on.
    pub fn arm(app_id: &str) -> (&'static Notify, &'static Semaphore) {
        let read = READ.get_or_init(Notify::new);
        let release = RELEASE.get_or_init(|| Semaphore::new(0));
        *armed_app().lock().expect("gate lock") = Some(app_id.to_string());
        (read, release)
    }

    /// The merge read finished inside the write transaction: wake the armed
    /// test, then wait until it releases the writer.
    pub async fn edge_read_inside_tx(app_id: &str) {
        let hit = {
            let mut slot = armed_app().lock().expect("gate lock");
            let hit = slot.as_deref() == Some(app_id);
            if hit {
                *slot = None;
            }
            hit
        };
        if !hit {
            return;
        }
        READ.get().expect("armed read gate").notify_one();
        let _ = RELEASE.get().expect("armed release gate").acquire().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Tenancy;
    use std::sync::Arc;

    /// The tests act as the control UI: every `set` carries the role the UI
    /// resolved and passes.
    const ADMIN: Option<&str> = Some("admin");

    async fn test_state(tenancy: Tenancy) -> (AppState, crate::testutil::TempDir) {
        let guard = crate::testutil::TempDir::new(&format!("noite-limits-{tenancy:?}"));
        let mut cfg = crate::config::config_for_tests();
        cfg.database_url = format!(
            "sqlite:{}?mode=rwc",
            guard.path().join("noite.sqlite").display()
        );
        cfg.tenancy = tenancy;
        let config = Arc::new(cfg);
        let pool = crate::db::connect(&config.database_url)
            .await
            .expect("connect db");
        let (tip_tx, _tip_rx) = crate::git::tips::channel();
        let (log_notify, _log_rx) = tokio::sync::watch::channel(0u64);
        let state = AppState {
            pool,
            config: config.clone(),
            procs: crate::fleet::supervisor::new_procs(),
            logs: crate::telemetry::logs::new_state(),
            deploying: crate::deploy::new_deploying(),
            log_notify,
            wal: crate::git::git_store::build_wal(&config),
            tip_tx,
            ready: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            isolation: Arc::new(tokio::sync::RwLock::new(
                crate::host::isolation::IsolationStatus::default(),
            )),
            state_sync: crate::host::state::StateSync::new(),
            dns: Arc::new(crate::dns::FakeResolver::default()),
            bucket_ok: Arc::new(tokio::sync::RwLock::new((
                true,
                String::new(),
                std::time::Instant::now(),
            ))),
            started_at: chrono::Utc::now(),
            source_maps: Default::default(),
        };
        (state, guard)
    }

    async fn seed_app(state: &AppState, slug: &str) -> crate::models::App {
        db::create_app(
            &state.pool,
            &state.config,
            db::NewApp {
                name: slug,
                slug,
                user_id: "local",
                subdomain: &format!("{slug}.localhost"),
                listen: 30000,
                internal: 30001,
            },
        )
        .await
        .expect("seed app")
    }

    #[tokio::test]
    async fn role_gates_hold_without_a_control_ui() {
        let (state, _guard) = test_state(Tenancy::Multi).await;
        let app = seed_app(&state, "gated").await;
        // No role is a refusal, never a default.
        assert!(matches!(
            set(&state, &app.id, None, None, None, None, None, None, None, None, None, None, None)
                .await,
            Err(ApiError::Forbidden(_))
        ));
        // A viewer or pusher writes nothing here.
        for role in [Some("view"), Some("push")] {
            assert!(matches!(
                set(
                    &state, &app.id, None, None, None, None, None, None, None, None, None, None,
                    role
                )
                .await,
                Err(ApiError::Forbidden(_))
            ));
        }
        // An admin passes, and the stored values round-trip through get.
        let view = set(
            &state,
            &app.id,
            Some(100),
            Some(200),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            ADMIN,
        )
        .await
        .expect("admin sets");
        assert_eq!(view.client_rpm, Some(100));
        assert_eq!(view.app_rpm, Some(200));
        assert_eq!(view.sleep_after_s, None);
        assert_eq!(
            view.defaults.default_sleep_after_s,
            state.config.sleep_after_s
        );
        let reread = get(&state, &app.id).await.expect("get stays role-free");
        assert_eq!(reread.client_rpm, Some(100));
    }

    #[test]
    fn exceeded_reads_without_spending() {
        let limiter = KeyRateLimiter::with_budget(2, Duration::from_secs(60));
        let now = Instant::now();
        assert!(
            limiter.exceeded("k", now).is_none(),
            "an empty key is not exceeded"
        );
        assert!(limiter.decision("k", now).is_ok());
        assert!(limiter.decision("k", now).is_ok());
        assert!(
            limiter.exceeded("k", now).is_none(),
            "exactly at budget is not over"
        );
        assert!(
            limiter.decision("k", now).is_err(),
            "the third spend breaks the budget"
        );
        let retry = limiter
            .exceeded("k", now)
            .expect("a spent key reads exceeded");
        assert!(retry <= Duration::from_secs(60));
        // The reads spent nothing: a fresh key mints its own bucket, and
        // the spent key is still exactly one past the budget.
        assert!(limiter.decision("other", now).is_ok());
        assert!(limiter.decision("k", now).is_err());
    }

    #[test]
    fn multi_refuses_overrides_above_the_ceiling() {
        // 600 MiB over a 512 MiB ceiling: refused in multi, stored in single.
        let err = check_memory_override(&Tenancy::Multi, Some(600), 512)
            .expect_err("multi must refuse above-ceiling overrides");
        let msg = format!("{err}");
        assert!(msg.contains("512"), "names the ceiling: {msg}");
        assert!(
            msg.contains("RUNNER_FLEET_MEMORY_MAX_MB"),
            "names the knob: {msg}"
        );
        check_memory_override(&Tenancy::Single, Some(600), 512).expect("single has no ceiling");
    }

    #[test]
    fn memory_floor_and_clearing_hold_in_both_modes() {
        for tenancy in [Tenancy::Multi, Tenancy::Single] {
            assert!(
                check_memory_override(&tenancy, Some(16), 512).is_err(),
                "below-floor refused in {tenancy:?}"
            );
            check_memory_override(&tenancy, None, 512).expect("clearing always allowed");
            check_memory_override(&tenancy, Some(64), 512).expect("floor accepted");
            check_memory_override(&tenancy, Some(512), 512).expect("ceiling itself accepted");
        }
    }

    #[test]
    fn sleep_override_range_holds() {
        check_sleep_override(None).expect("clearing always allowed");
        check_sleep_override(Some(0)).expect("0 means never");
        check_sleep_override(Some(60)).expect("floor accepted");
        check_sleep_override(Some(2_592_000)).expect("30 days accepted");
        assert!(
            check_sleep_override(Some(1)).is_err(),
            "below-floor refused"
        );
        assert!(
            check_sleep_override(Some(59)).is_err(),
            "below-floor refused"
        );
        assert!(
            check_sleep_override(Some(2_592_001)).is_err(),
            "above-ceiling refused"
        );
        assert!(check_sleep_override(Some(-5)).is_err(), "negative refused");
    }

    #[tokio::test]
    async fn sleep_override_round_trips_through_set() {
        let (state, _guard) = test_state(Tenancy::Single).await;
        let app = seed_app(&state, "sleepy").await;
        let view = set(
            &state,
            &app.id,
            None,
            None,
            None,
            None,
            None,
            Some(3600),
            None,
            None,
            None,
            None,
            ADMIN,
        )
        .await
        .expect("admin sets sleep");
        assert_eq!(view.sleep_after_s, Some(3600));
        let reread = get(&state, &app.id).await.expect("get");
        assert_eq!(reread.sleep_after_s, Some(3600));
        // Clearing returns the row to all-defaults (deleted).
        let cleared = set(
            &state, &app.id, None, None, None, None, None, None, None, None, None, None, ADMIN,
        )
        .await
        .expect("admin clears");
        assert_eq!(cleared.sleep_after_s, None);
        assert!(
            set(
                &state,
                &app.id,
                None,
                None,
                None,
                None,
                None,
                Some(30),
                None,
                None,
                None,
                None,
                ADMIN
            )
            .await
            .is_err(),
            "set refuses below-floor sleep"
        );
    }

    #[tokio::test]
    async fn retention_overrides_round_trip_through_set() {
        let (state, _guard) = test_state(Tenancy::Single).await;
        let app = seed_app(&state, "retained").await;
        // Unset reads as platform defaults.
        let fresh = get(&state, &app.id).await.expect("get");
        assert_eq!(fresh.log_retention_days, None);
        assert_eq!(fresh.backups_keep, None);
        assert_eq!(
            effective_log_days(&state, &app.id).await,
            state.config.telemetry_retention_days
        );
        // Set persists and reads back.
        let view = set(
            &state,
            &app.id,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(7),
            Some(3),
            ADMIN,
        )
        .await
        .expect("admin sets retention");
        assert_eq!(view.log_retention_days, Some(7));
        assert_eq!(view.backups_keep, Some(3));
        let reread = get(&state, &app.id).await.expect("get");
        assert_eq!(reread.log_retention_days, Some(7));
        assert_eq!(reread.backups_keep, Some(3));
        assert_eq!(effective_log_days(&state, &app.id).await, 7);
        assert_eq!(
            effective_backups_keep_for(get_retention(&state.pool, &app.id).await),
            3
        );
        // Clearing returns to platform defaults.
        let cleared = set(
            &state, &app.id, None, None, None, None, None, None, None, None, None, None, ADMIN,
        )
        .await
        .expect("admin clears");
        assert_eq!(cleared.log_retention_days, None);
        assert_eq!(cleared.backups_keep, None);
    }

    #[tokio::test]
    async fn retention_bounds_hold() {
        let (state, _guard) = test_state(Tenancy::Single).await;
        let app = seed_app(&state, "bounded").await;
        for (days, keep) in [
            (Some(0), None),
            (Some(366), None),
            (None, Some(0)),
            (None, Some(32)),
        ] {
            assert!(
                set(
                    &state, &app.id, None, None, None, None, None, None, None, None, days, keep,
                    ADMIN
                )
                .await
                .is_err(),
                "set refuses out-of-range retention (days={days:?}, keep={keep:?})"
            );
        }
        set(
            &state,
            &app.id,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(1),
            Some(31),
            ADMIN,
        )
        .await
        .expect("edges accepted");
        // A failed write stores nothing.
        let reread = get(&state, &app.id).await.expect("get");
        assert_eq!(reread.log_retention_days, Some(1));
    }

    #[tokio::test]
    async fn project_cpu_and_pids_caps_are_distinct_and_defaults_hold() {
        let (state, _guard) = test_state(Tenancy::Single).await;
        let alpha = seed_app(&state, "caps-alpha").await;
        let beta = seed_app(&state, "caps-beta").await;
        // Untouched projects keep today's install values: no override, and
        // the defaults report the install ceiling and pids cap.
        let fresh = get(&state, &alpha.id).await.expect("get fresh");
        assert_eq!(fresh.cpu_max_percent, None);
        assert_eq!(fresh.pids_max, None);
        assert_eq!(fresh.defaults.cpu_max_percent, Some(50));
        assert_eq!(fresh.defaults.cpu_max_percent_max, 50);
        assert_eq!(fresh.defaults.pids_max, 4096);
        assert_eq!(fresh.defaults.pids_max_max, 4096);
        // Two projects carry their own distinct ceilings.
        let a = set(
            &state,
            &alpha.id,
            None,
            None,
            Some(256),
            Some(20),
            Some(512),
            None,
            None,
            None,
            None,
            None,
            ADMIN,
        )
        .await
        .expect("alpha caps");
        assert_eq!(a.cpu_max_percent, Some(20));
        assert_eq!(a.pids_max, Some(512));
        let b = set(
            &state,
            &beta.id,
            None,
            None,
            Some(512),
            Some(40),
            Some(2048),
            None,
            None,
            None,
            None,
            None,
            ADMIN,
        )
        .await
        .expect("beta caps");
        assert_eq!(b.cpu_max_percent, Some(40));
        assert_eq!(b.pids_max, Some(2048));
        let a = get(&state, &alpha.id).await.expect("alpha reread");
        let b = get(&state, &beta.id).await.expect("beta reread");
        assert_eq!((a.cpu_max_percent, a.pids_max), (Some(20), Some(512)));
        assert_eq!((b.cpu_max_percent, b.pids_max), (Some(40), Some(2048)));
        // The defaults side is unchanged by an override.
        assert_eq!(a.defaults.cpu_max_percent, Some(50));
        assert_eq!(a.defaults.pids_max, 4096);
        // Clearing both returns to the install values.
        let cleared = set(
            &state, &alpha.id, None, None, None, None, None, None, None, None, None, None, ADMIN,
        )
        .await
        .expect("clear caps");
        assert_eq!(cleared.cpu_max_percent, None);
        assert_eq!(cleared.pids_max, None);
    }

    #[tokio::test]
    async fn project_cpu_and_pids_caps_refuse_invalid_and_oversized_values() {
        let (state, _guard) = test_state(Tenancy::Single).await;
        let app = seed_app(&state, "caps-bounds").await;
        for (cpu, pids) in [
            (Some(0), None),
            (Some(51), None), // above the default install ceiling (50%)
            (Some(6_401), None),
            (None, Some(63)),
            (None, Some(4_097)),
            (None, Some(-1)),
        ] {
            assert!(
                set(
                    &state, &app.id, None, None, None, cpu, pids, None, None, None, None, None,
                    ADMIN
                )
                .await
                .is_err(),
                "cpu={cpu:?} pids={pids:?} refused"
            );
        }
        // The floor and the ceiling itself are accepted.
        set(
            &state,
            &app.id,
            None,
            None,
            None,
            Some(1),
            Some(64),
            None,
            None,
            None,
            None,
            None,
            ADMIN,
        )
        .await
        .expect("floor accepted");
        set(
            &state,
            &app.id,
            None,
            None,
            None,
            Some(50),
            Some(4_096),
            None,
            None,
            None,
            None,
            None,
            ADMIN,
        )
        .await
        .expect("ceiling accepted");
        // A failed write stores nothing new.
        assert!(set(
            &state,
            &app.id,
            None,
            None,
            None,
            Some(80),
            None,
            None,
            None,
            None,
            None,
            None,
            ADMIN
        )
        .await
        .is_err());
        let reread = get(&state, &app.id).await.expect("get");
        assert_eq!(reread.cpu_max_percent, Some(50));
        assert_eq!(reread.pids_max, Some(4_096));
    }

    /// Limits are part of the export's `project.json`, so a limits write is
    /// fence-bound like env: one admitted before the fence is in the certified
    /// snapshot, and every write after certification is the typed 409 without
    /// storing anything. Resume releases it.
    #[tokio::test]
    async fn limits_write_refuses_a_live_fence_and_admits_after_resume() {
        let (state, _guard) = test_state(Tenancy::Single).await;
        let app = seed_app(&state, "fence-limits").await;
        set(
            &state,
            &app.id,
            Some(25),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            ADMIN,
        )
        .await
        .expect("admitted before the fence");
        let _ = crate::db::fence::begin(&state.pool, &app.id, "f1", "k1", "svc")
            .await
            .expect("begin");
        assert!(
            crate::db::fence::mark_quiesced(&state.pool, &app.id, "f1", "stopped")
                .await
                .unwrap()
                .is_some()
        );
        let snapshot = get(&state, &app.id).await.expect("get");
        assert_eq!(
            snapshot.client_rpm,
            Some(25),
            "the admitted limit is in the certified snapshot"
        );

        let refused = match set(
            &state,
            &app.id,
            Some(50),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            ADMIN,
        )
        .await
        {
            Err(error) => error,
            Ok(_) => panic!("fenced limits write must refuse"),
        };
        match &refused {
            ApiError::ConflictCode { code, .. } => assert_eq!(code.as_str(), "project_quiesced"),
            other => panic!("expected the typed fence conflict, got {other:?}"),
        }
        assert_eq!(get(&state, &app.id).await.unwrap().client_rpm, Some(25));

        assert!(crate::db::fence::begin_resume(&state.pool, &app.id, "f1")
            .await
            .unwrap());
        assert!(
            crate::db::fence::finish_resume(&state.pool, &app.id, "f1", "active", "running")
                .await
                .unwrap()
        );
        let view = set(
            &state,
            &app.id,
            Some(50),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            ADMIN,
        )
        .await
        .expect("resume releases the barrier");
        assert_eq!(view.client_rpm, Some(50));
    }

    /// A transfer destination cannot be changed through the ordinary limits
    /// writer while its embargo is live: the fence refuses it and stores
    /// nothing. Create is the only path that writes a destination's initial
    /// limits, and it does so in the create transaction.
    #[tokio::test]
    async fn limits_write_refuses_a_live_transfer_embargo() {
        let (state, _guard) = test_state(Tenancy::Single).await;
        let app = seed_app(&state, "embargo-limits").await;
        set(
            &state,
            &app.id,
            Some(25),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            ADMIN,
        )
        .await
        .expect("admitted before the embargo");
        sqlx::query(
            "INSERT INTO project_write_embargo \
             (app_id, kind, generation, operation_key, phase, created_at, updated_at) \
             VALUES (?, 'transfer_destination', 'gen-1', 'op-1', 'quarantine', 't', 't')",
        )
        .bind(&app.id)
        .execute(&state.pool)
        .await
        .expect("seed embargo");
        let refused = match set(
            &state,
            &app.id,
            Some(50),
            None,
            Some(512),
            None,
            None,
            None,
            None,
            None,
            Some(30),
            Some(4),
            ADMIN,
        )
        .await
        {
            Err(error) => error,
            Ok(_) => panic!("an embargoed limits write must refuse"),
        };
        match &refused {
            ApiError::ConflictCode { code, .. } => {
                assert_eq!(code.as_str(), "project_write_embargoed")
            }
            other => panic!("expected the typed embargo conflict, got {other:?}"),
        }
        let view = get(&state, &app.id).await.expect("get");
        assert_eq!(
            view.client_rpm,
            Some(25),
            "the refused write stored nothing"
        );
        assert_eq!(view.memory_mb, None);
        assert_eq!(view.log_retention_days, None);
        assert_eq!(view.backups_keep, None);
    }

    /// The edge-policy merge must read the row *inside* the write transaction.
    /// A writer whose snapshot was taken before the lock overwrites whatever
    /// another writer committed in between; this holds the lock while a `set`
    /// is already waiting, commits the other writer's policy, and proves the
    /// waiting `set` merged it instead of reverting it to the stale defaults.
    #[tokio::test]
    async fn a_waiting_limits_write_merges_the_policy_it_blocked_on() {
        let (state, _guard) = test_state(Tenancy::Single).await;
        let app = seed_app(&state, "lockmerge").await;
        let window = db::current_month_window();
        // A concurrent limits write already holds the write lock, its edge
        // policy staged one statement before commit.
        let mut held = crate::authority::begin_immediate(&state.pool)
            .await
            .expect("hold the write lock");
        db::set_project_edge(
            &mut *held,
            &crate::models::ProjectEdge {
                app_id: app.id.clone(),
                index_policy: "noindex".into(),
                monthly_cap: Some(500),
                month_used: 0,
                month_window: window.clone(),
                updated_at: crate::models::now_iso(),
            },
        )
        .await
        .expect("stage the policy");
        // The gate fires right after the waiting writer's in-transaction read,
        // so it is a real signal that the read happened, not a settle.
        let (read, release) = super::test_gate::arm(&app.id);
        let waiter = {
            let state = state.clone();
            let id = app.id.clone();
            tokio::spawn(async move {
                set(
                    &state,
                    &id,
                    Some(10),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    ADMIN,
                )
                .await
            })
        };
        // The waiting writer blocks on the write lock; commit the competing
        // policy under it. It must merge what it reads after taking the lock.
        held.commit().await.expect("the concurrent policy commits");
        read.notified().await;
        // At the gate the waiting writer owns SQLite's write lock. A second
        // connection with no busy-wait must be refused: if the merge read had
        // run before `begin_write`, the writer would pause here holding no
        // transaction and this probe would take the lock.
        let mut probe = state.pool.acquire().await.expect("probe connection");
        sqlx::query("PRAGMA busy_timeout = 0;")
            .execute(&mut *probe)
            .await
            .expect("probe busy timeout");
        let probe_lock = sqlx::query("BEGIN IMMEDIATE").execute(&mut *probe).await;
        assert!(
            probe_lock
                .as_ref()
                .is_err_and(|e| e.to_string().contains("locked")),
            "the merge read did not hold the write lock: {probe_lock:?}"
        );
        sqlx::query("PRAGMA busy_timeout = 5000;")
            .execute(&mut *probe)
            .await
            .expect("restore probe busy timeout");
        drop(probe);
        release.add_permits(1);

        let view = waiter
            .await
            .expect("join the waiting write")
            .expect("the waiting write succeeds");
        assert_eq!(view.client_rpm, Some(10));
        let edge = db::get_project_edge(&state.pool, &app.id).await.unwrap();
        assert_eq!(
            edge.index_policy, "noindex",
            "the waiting write reverted a committed policy"
        );
        assert_eq!(
            edge.monthly_cap,
            Some(500),
            "the waiting write reverted a committed cap"
        );
        assert_eq!(edge.month_window, window);
    }

    /// Admitted limits writes compose: an absent edge field keeps what another
    /// call stored, and the edge pull's exported month baseline survives a
    /// policy-only write.
    #[tokio::test]
    async fn sequential_limits_writes_keep_policy_and_baseline() {
        let (state, _guard) = test_state(Tenancy::Single).await;
        let app = seed_app(&state, "compose").await;
        set(
            &state,
            &app.id,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(500),
            Some("noindex".into()),
            None,
            None,
            ADMIN,
        )
        .await
        .expect("policy write");
        // The edge pull advances the exported baseline under its own barrier.
        let window = db::current_month_window();
        let mut tx = db::fence::begin_write(&state.pool, &app.id).await.unwrap();
        db::advance_month_used(&mut *tx, &app.id, &window, 42)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        // An unrelated memory write carries no edge fields: both survive.
        set(
            &state,
            &app.id,
            None,
            None,
            Some(256),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            ADMIN,
        )
        .await
        .expect("memory write");
        let edge = db::get_project_edge(&state.pool, &app.id).await.unwrap();
        assert_eq!(edge.index_policy, "noindex");
        assert_eq!(edge.monthly_cap, Some(500));
        assert_eq!(edge.month_used, 42, "the month baseline was reset");
        assert_eq!(edge.month_window, window);
    }
}
