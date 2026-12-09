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
            let mut next = policy;
            next.month_used = edge_total;
            db::set_project_edge(pool, &next).await?;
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
