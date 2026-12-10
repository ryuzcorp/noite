//! Pull the edge's exact counters into the runner (stack spec §4.5).
//!
//! The edge counts every admitted request per app zone, per minute and per
//! month. This pull runs on every route push (changed or not): per-minute
//! buckets land in `edge_minute` for the usage feed, and the month total
//! refreshes `project_edge.month_used`, which the next table push carries
//! back as the monthly-cap baseline. A failed pull only warns: the edge
//! keeps counting, and the next tick retries. A retried pull never
//! double-counts — `edge_minute` rows are keyed by `(app_id, minute_ts)`
//! and `month_used` only moves to the edge's cumulative max.

use std::collections::HashMap;

use crate::config::Config;
use crate::db;

/// One pull of `GET /edge/counts`: per-zone minute buckets (unix minutes as
/// JSON string keys) and per-zone month totals.
#[derive(Debug, serde::Deserialize)]
struct CountsPayload {
    #[serde(default)]
    minutes: HashMap<String, HashMap<String, u64>>,
    #[serde(default)]
    months: HashMap<String, HashMap<String, u64>>,
    /// One-time look-token hashes the edge admitted since the last pull.
    #[serde(default)]
    consumed: Vec<String>,
}

fn admin_url(cfg: &Config) -> String {
    format!("{}/edge/counts", cfg.caddy_admin_url.trim_end_matches('/'))
}

/// The app zone of one slug, as `edge_table::app_zone` names it. Parsed
/// back here so the pull attributes each zone to its project: zones the
/// runner did not name (platform zones, unknown slugs) are skipped, never
/// attributed to the wrong app.
fn zone_slug(zone: &str) -> Option<&str> {
    zone.strip_prefix("app:")?.strip_suffix(":all")
}

/// Pull the edge counters and persist them. Best-effort: any failure is a
/// warning, never a push failure.
pub async fn pull_edge_counts(pool: &sqlx::SqlitePool, cfg: &Config) {
    if let Err(err) = pull_inner(pool, cfg).await {
        tracing::warn!(error = %err, "edge counts pull failed; the edge keeps counting");
    }
}

async fn pull_inner(pool: &sqlx::SqlitePool, cfg: &Config) -> anyhow::Result<()> {
    let payload: CountsPayload = reqwest::Client::new()
        .get(admin_url(cfg))
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let apps = db::list_apps(pool).await?;
    let by_slug: HashMap<&str, &str> = apps
        .iter()
        .map(|app| (app.slug.as_str(), app.id.as_str()))
        .collect();
    let window = db::current_month_window();
    for (zone, minutes) in &payload.minutes {
        let Some(slug) = zone_slug(zone) else {
            continue;
        };
        let Some(app_id) = by_slug.get(slug) else {
            continue;
        };
        let mut rows = Vec::with_capacity(minutes.len());
        for (minute_unix, count) in minutes {
            let Ok(unix) = minute_unix.parse::<i64>() else {
                continue;
            };
            let Some(ts) = chrono::DateTime::from_timestamp(unix, 0) else {
                continue;
            };
            rows.push((ts.format("%Y-%m-%dT%H:%MZ").to_string(), *count as i64));
        }
        db::record_edge_minutes(pool, app_id, &rows).await?;
    }
    // The month baseline only moves to the edge's cumulative max within
    // the running window: the edge restarts at zero, the runner never
    // moves the baseline backwards.
    let policies = db::list_project_edges(pool).await?;
    for policy in policies {
        if policy.month_window != window {
            continue;
        }
        let Some(app) = apps.iter().find(|a| a.id == policy.app_id) else {
            continue;
        };
        let zone = format!("app:{}:all", app.slug);
        let edge_total = payload
            .months
            .get(&zone)
            .and_then(|m| m.get(&window))
            .copied()
            .unwrap_or(0) as i64;
        if edge_total > policy.month_used {
            persist_month_baseline(pool, &policy.app_id, &window, edge_total).await?;
        }
    }
    // One-time look admissions are spent: marking them used drops them
    // from the next pushed table (durable single use to back the edge's
    // in-memory first-presentation-wins mark). Runs once per pull, not per
    // policy: the mark is idempotent, but a per-policy call would re-mark
    // (and re-GC) the same set once per project.
    if !payload.consumed.is_empty() {
        db::mark_look_tokens_used(pool, &payload.consumed).await?;
    }
    Ok(())
}

/// Persist one project's monthly baseline under the migration barrier, writing
/// only the derived counter.
///
/// The caller's `list_project_edges` snapshot is pre-lock: another writer may
/// have changed `index_policy`/`monthly_cap` since. So this takes
/// `BEGIN IMMEDIATE` (like every settings writer), and the UPDATE itself is
/// column-scoped (`month_used` only, `MAX`-merged, window-checked), never a
/// whole-row rewrite that would revert that policy change. A fenced project
/// keeps its old baseline; the next pull after resume retries.
async fn persist_month_baseline(
    pool: &sqlx::SqlitePool,
    app_id: &str,
    window: &str,
    month_used: i64,
) -> anyhow::Result<()> {
    let mut tx = match crate::db::fence::begin_write(pool, app_id).await {
        Ok(tx) => tx,
        Err(
            crate::db::fence::WriteRefusal::Fenced(_)
            | crate::db::fence::WriteRefusal::Embargoed(_),
        ) => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    db::advance_month_used(&mut *tx, app_id, window, month_used).await?;
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::persist_month_baseline;
    use crate::db;
    use crate::models::ProjectEdge;

    async fn pool_and_app() -> (
        sqlx::SqlitePool,
        crate::models::App,
        crate::testutil::TempDir,
    ) {
        let guard = crate::testutil::TempDir::new("noite-edge-counts");
        let url = format!(
            "sqlite:{}?mode=rwc",
            guard.path().join("noite.sqlite").display()
        );
        let pool = db::connect(&url).await.expect("boot");
        let cfg = crate::config::config_for_tests();
        let app = db::create_app(
            &pool,
            &cfg,
            db::NewApp {
                name: "counted",
                slug: "counted",
                user_id: "local",
                subdomain: "counted.localhost",
                listen: 30000,
                internal: 30001,
            },
        )
        .await
        .expect("seed app");
        (pool, app, guard)
    }

    /// The pull reads `list_project_edges` before its write transaction. A
    /// whole-row rewrite from that snapshot reverted a policy change committed
    /// in between (and ignored the `MAX` rule); the column-scoped advance
    /// cannot.
    #[tokio::test]
    async fn a_stale_pull_snapshot_cannot_revert_a_policy_change() {
        let (pool, app, _guard) = pool_and_app().await;
        let window = db::current_month_window();
        // What the pull's `list_project_edges` saw: the defaults.
        let stale = db::get_project_edge(&pool, &app.id).await.unwrap();
        assert_eq!(stale.index_policy, "index");
        // A limits write commits after that snapshot and before the pull's
        // own write transaction.
        let mut tx = db::fence::begin_write(&pool, &app.id).await.unwrap();
        db::set_project_edge(
            &mut *tx,
            &ProjectEdge {
                app_id: app.id.clone(),
                index_policy: "noindex".into(),
                monthly_cap: Some(500),
                month_used: 0,
                month_window: window.clone(),
                updated_at: crate::models::now_iso(),
            },
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        // The pull persists its observation from the stale snapshot.
        persist_month_baseline(&pool, &stale.app_id, &window, 42)
            .await
            .unwrap();
        let edge = db::get_project_edge(&pool, &app.id).await.unwrap();
        assert_eq!(edge.index_policy, "noindex", "policy reverted by the pull");
        assert_eq!(edge.monthly_cap, Some(500), "cap reverted by the pull");
        assert_eq!(edge.month_used, 42);
        // A retried or lagging pull never moves the baseline backwards.
        persist_month_baseline(&pool, &stale.app_id, &window, 7)
            .await
            .unwrap();
        assert_eq!(
            db::get_project_edge(&pool, &app.id)
                .await
                .unwrap()
                .month_used,
            42
        );
        // A fenced project keeps its old baseline; the next pull retries.
        let _ = db::fence::begin(&pool, &app.id, "f1", "k1", "svc")
            .await
            .expect("begin fence");
        persist_month_baseline(&pool, &stale.app_id, &window, 99)
            .await
            .expect("a fenced pull is skipped, not an error");
        assert_eq!(
            db::get_project_edge(&pool, &app.id)
                .await
                .unwrap()
                .month_used,
            42
        );
    }
}
