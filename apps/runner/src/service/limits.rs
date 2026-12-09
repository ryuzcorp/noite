//! Per-app limits (the settings panel's source): edge rate
//! limits and the fleet memory cap override.

use serde::Serialize;

use crate::api_error::ApiError;
use crate::config::{Config, MAX_SLEEP_AFTER_S};
use crate::db;
use crate::models::AppLimit;
use crate::AppState;

use super::apps::app_or_404;
use super::environments::role_ok;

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

/// Bounds on a per-app fleet memory cap in MiB: below the floor cello cannot
/// boot, so a typo'd `1` refuses loudly instead of OOM-looping the fleet.
const MIN_FLEET_MEMORY_MB: i64 = 64;
const MAX_FLEET_MEMORY_MB: i64 = 1_048_576;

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
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitDefaults {
    pub client_rpm: u32,
    pub app_rpm: u32,
    pub memory_mb: u32,
    /// `Some` ceiling in `multi` (a tenant can only lower its cap);
    /// `None` in `single`, where the operator is the only admin.
    pub memory_max_mb: Option<u32>,
    /// Platform idle-sleep threshold in seconds (`RUNNER_SLEEP_AFTER_MIN`
    /// or `RUNNER_SLEEP_AFTER_H`, derived from detected memory when unset).
    pub default_sleep_after_s: u64,
}

/// An app's limits as the settings panel shows them: its own values
/// (null = default) beside the platform defaults they fall back to.
/// `perClient` is false behind a proxy the edge does not trust, where
/// per-client limits cannot apply (`Config::edge_sees_clients`).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitsView {
    pub client_rpm: Option<i64>,
    pub app_rpm: Option<i64>,
    pub memory_mb: Option<i64>,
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
            default_sleep_after_s: cfg.sleep_after_s,
        },
    }
}

/// Whether a per-app memory override is storable: the shared 64 MiB floor
/// everywhere, and in `multi`/`hosted` the operator's ceiling (a tenant can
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
            "memory must be at most {ceiling_mb} MiB in multi/hosted-tenant mode (operator ceiling RUNNER_FLEET_MEMORY_MAX_MB)"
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
    let stored = db::get_project_edge(&state.pool, &app.id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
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
    // One transaction over the three policy tables: a failure halfway
    // cannot leave memory capped but indexing open (or vice versa), which
    // matters doubly when create applies the initial policy.
    let mut tx = state
        .pool
        .begin()
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    db::set_app_limit(&mut *tx, &limit)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    db::set_project_edge(&mut *tx, &edge)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    sqlx::query(
        "INSERT INTO project_retention (app_id, log_retention_days, backups_keep, updated_at)          VALUES (?, ?, ?, ?)          ON CONFLICT (app_id) DO UPDATE SET log_retention_days = excluded.log_retention_days,          backups_keep = excluded.backups_keep, updated_at = excluded.updated_at",
    )
    .bind(&app.id)
    .bind(log_retention_days)
    .bind(backups_keep)
    .bind(crate::models::now_iso())
    .execute(&mut *tx)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;
    tx.commit()
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    if let Err(e) = crate::host::edge_table::push_routes(&state.pool, &state.config).await {
        tracing::warn!(app_id = %app.id, error = %format!("{e:#}"), "edge push after limits change");
    }
    let retention = Retention {
        log_retention_days,
        backups_keep,
    };
    Ok(limits_view(&state.config, &limit, &edge, retention))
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
        let (tip_tx, _tip_rx) = crate::host::tips::channel();
        let (log_notify, _log_rx) = tokio::sync::watch::channel(0u64);
        let state = AppState {
            pool,
            config: config.clone(),
            procs: crate::host::supervisor::new_procs(),
            logs: crate::host::logs::new_state(),
            deploying: crate::host::deploy::new_deploying(),
            log_notify,
            wal: crate::host::git_store::build_wal(&config),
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
            set(&state, &app.id, None, None, None, None, None, None, None, None, None).await,
            Err(ApiError::Forbidden(_))
        ));
        // A viewer or pusher writes nothing here.
        for role in [Some("view"), Some("push")] {
            assert!(matches!(
                set(&state, &app.id, None, None, None, None, None, None, None, None, role).await,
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
            &state, &app.id, None, None, None, None, None, None, None, None, ADMIN,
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
            &state, &app.id, None, None, None, None, None, None, None, None, ADMIN,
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
                set(&state, &app.id, None, None, None, None, None, None, days, keep, ADMIN)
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
}
