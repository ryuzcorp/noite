//! Per-project Void access protection (`void project zero-trust` and the
//! `/api/v1/projects/{id}/protection` surface).
//!
//! ProjectProtection is a Noite-hosted replacement for Cloudflare Access on a
//! project's hostnames: when on, every request on the project's hosts goes
//! through Noite ID (`id.<base>`) before reaching the Worker, and the Worker
//! receives the dispatch identity headers (`Void-Access-*`). `allowed_groups`
//! narrows who may enter: empty means every active Noite ID user; otherwise
//! the visitor must belong to at least one listed Noite ID group.
//!
//! Storage is one row per project in `project_protection`; absent means
//! public with no group restriction. The edge route table carries a live
//! `void_access` flag for Void projects so the runner decides per request
//! from these rows — toggling protection never redeploys a Worker.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv6Addr};

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

/// Maximum number of group ids one project may require.
pub const MAX_ALLOWED_GROUPS: usize = 64;
/// Maximum length of one Noite ID group id.
pub const MAX_GROUP_ID_LEN: usize = 128;
/// Maximum pending login states retained per project host before the oldest
/// entries are dropped on the next navigation.
pub const MAX_PENDING_STATES_PER_HOST: i64 = 64;
/// Maximum pending login states retained per client IP on one project host,
/// inside the per-host cap, so one anonymous client cannot evict other
/// visitors' pending sign-ins.
pub const MAX_PENDING_STATES_PER_CLIENT: i64 = 8;

/// The project's protection settings. `allowed_groups` empty admits every
/// active Noite ID user.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProjectProtection {
    pub protected: bool,
    #[serde(default, alias = "allowed_groups")]
    pub allowed_groups: Vec<String>,
}

/// Validate and normalize group ids for storage: trimmed non-empty ids, no
/// duplicates, bounded count and length. Order is preserved.
pub fn normalize_groups(raw: &[String]) -> Result<Vec<String>, String> {
    if raw.len() > MAX_ALLOWED_GROUPS {
        return Err(format!(
            "at most {MAX_ALLOWED_GROUPS} allowed groups may be listed"
        ));
    }
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(raw.len());
    for value in raw {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return Err("allowedGroups entries must be non-empty group ids".to_string());
        }
        if trimmed.len() > MAX_GROUP_ID_LEN {
            return Err(format!(
                "allowedGroups entries must be at most {MAX_GROUP_ID_LEN} characters"
            ));
        }
        if trimmed.chars().any(char::is_control) {
            return Err("allowedGroups entries must not contain control characters".to_string());
        }
        if seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
        }
    }
    Ok(out)
}

fn parse_groups(raw: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(raw).unwrap_or_default()
}

fn serialize_groups(groups: &[String]) -> String {
    serde_json::to_string(groups).unwrap_or_else(|_| "[]".to_string())
}

/// Read a project's protection settings; an absent row is public with no
/// group restriction.
pub async fn get(pool: &SqlitePool, app_id: &str) -> sqlx::Result<ProjectProtection> {
    let row: Option<(i64, String)> = sqlx::query_as(
        "SELECT protected, allowed_groups_json FROM project_protection WHERE app_id = ?",
    )
    .bind(app_id)
    .fetch_optional(pool)
    .await?;
    Ok(match row {
        Some((protected, groups)) => ProjectProtection {
            protected: protected != 0,
            allowed_groups: parse_groups(&groups),
        },
        None => ProjectProtection::default(),
    })
}

/// Store a project's protection settings (upsert). `groups` must already be
/// normalized by [`normalize_groups`].
pub async fn set(
    pool: &SqlitePool,
    app_id: &str,
    settings: &ProjectProtection,
) -> sqlx::Result<()> {
    let now = crate::models::now_iso();
    sqlx::query(
        "INSERT INTO project_protection (app_id, protected, allowed_groups_json, updated_at) \
         VALUES (?, ?, ?, ?) \
         ON CONFLICT(app_id) DO UPDATE SET \
         protected = excluded.protected, \
         allowed_groups_json = excluded.allowed_groups_json, \
         updated_at = excluded.updated_at",
    )
    .bind(app_id)
    .bind(i64::from(settings.protected))
    .bind(serialize_groups(&settings.allowed_groups))
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

/// Why a protection change did not land consistently on the edge.
#[derive(Debug)]
pub enum SetProtectionError {
    Db(sqlx::Error),
    Edge,
}

/// Apply a protection setting and make the edge agree before returning
/// success: store the new row, purge the project's edge ISR entries, and push
/// the route table (which carries the protected bit). If either edge step
/// fails, roll the DB back to `previous` and return the error so the DB and
/// edge never disagree. Purge runs before the push, and a failed push leaves
/// the edge table unchanged; the only side effect is an empty cache.
pub async fn set_with_edge(
    state: &crate::AppState,
    app_id: &str,
    previous: &ProjectProtection,
    next: &ProjectProtection,
) -> Result<(), SetProtectionError> {
    set(&state.pool, app_id, next)
        .await
        .map_err(SetProtectionError::Db)?;
    if let Err(error) =
        crate::host::edge_table::purge_edge_isr(&state.config, app_id, true, &[]).await
    {
        tracing::warn!(%error, project = app_id, "edge ISR purge after protection change failed");
        if let Err(rollback) = set(&state.pool, app_id, previous).await {
            tracing::error!(%rollback, project = app_id, "protection rollback failed after purge failure");
        }
        return Err(SetProtectionError::Edge);
    }
    let pushed = crate::host::edge_table::push_routes(&state.pool, &state.config).await;
    match pushed {
        Ok(crate::host::edge_table::Pushed::Accepted) => return Ok(()),
        Ok(other) => {
            tracing::warn!(
                ?other,
                project = app_id,
                "edge route push after protection change failed"
            );
        }
        Err(error) => {
            tracing::warn!(%error, project = app_id, "edge route push after protection change failed");
        }
    }
    if let Err(rollback) = set(&state.pool, app_id, previous).await {
        tracing::error!(%rollback, project = app_id, "protection rollback failed after route push failure");
    } else if let Err(error) =
        crate::host::edge_table::push_routes(&state.pool, &state.config).await
    {
        tracing::error!(%error, project = app_id, "route table restore after protection rollback failed");
    }
    Err(SetProtectionError::Edge)
}

/// Every project id whose protection is switched on (including a stale row
/// that carries group ids while public — only `protected = 1` counts).
pub async fn protected_ids(pool: &SqlitePool) -> sqlx::Result<Vec<String>> {
    let rows: Vec<(String,)> =
        sqlx::query_as("SELECT app_id FROM project_protection WHERE protected != 0")
            .fetch_all(pool)
            .await?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}

/// Collapse a client address for the per-client pending-state cap: IPv6 is
/// grouped by /64 (one subscriber controls a whole /64), IPv4-mapped IPv6
/// canonicalizes to IPv4, and non-address test keys pass through trimmed.
pub fn client_cap_key(raw: &str) -> String {
    let trimmed = raw.trim();
    match trimmed.parse::<IpAddr>() {
        Ok(ip) => match ip.to_canonical() {
            IpAddr::V4(v4) => v4.to_string(),
            IpAddr::V6(v6) => {
                let mut octets = v6.octets();
                for byte in &mut octets[8..] {
                    *byte = 0;
                }
                Ipv6Addr::from(octets).to_string()
            }
        },
        Err(_) => trimmed.to_string(),
    }
}

/// Store one pending login state for the edge callback (digest of the
/// opaque state token). Expired states are pruned on insert, then the newest
/// rows are kept within the per-host cap and, when the edge can identify
/// clients, within the per-client-IP cap.
pub async fn put_access_state(
    pool: &SqlitePool,
    state_digest: &str,
    project_id: &str,
    host: &str,
    client_ip: Option<&str>,
    return_to: &str,
    expires_at: &str,
) -> sqlx::Result<()> {
    let now = crate::models::now_iso();
    let client_key = client_ip.map(client_cap_key);
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    // Drop expired rows, then keep the newest `MAX_PENDING_STATES_PER_HOST - 1`
    // rows for this host so the insert below never exceeds the cap.
    sqlx::query("DELETE FROM project_access_state WHERE expires_at <= ?")
        .bind(&now)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "DELETE FROM project_access_state \
         WHERE host = ? AND state_digest NOT IN ( \
           SELECT state_digest FROM project_access_state \
           WHERE host = ? ORDER BY expires_at DESC, rowid DESC LIMIT ? \
         )",
    )
    .bind(host)
    .bind(host)
    .bind(MAX_PENDING_STATES_PER_HOST - 1)
    .execute(&mut *tx)
    .await?;
    if let Some(client_key) = client_key.as_deref() {
        // Inside the host cap, one client IP (or IPv6 /64) may hold at most
        // `MAX_PENDING_STATES_PER_CLIENT - 1` rows before this insert.
        sqlx::query(
            "DELETE FROM project_access_state \
             WHERE host = ? AND client_ip = ? AND state_digest NOT IN ( \
               SELECT state_digest FROM project_access_state \
               WHERE host = ? AND client_ip = ? \
               ORDER BY expires_at DESC, rowid DESC LIMIT ? \
             )",
        )
        .bind(host)
        .bind(client_key)
        .bind(host)
        .bind(client_key)
        .bind(MAX_PENDING_STATES_PER_CLIENT - 1)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        "INSERT OR REPLACE INTO project_access_state \
         (state_digest, project_id, host, client_ip, return_to, expires_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(state_digest)
    .bind(project_id)
    .bind(host)
    .bind(client_key.as_deref().unwrap_or(""))
    .bind(return_to)
    .bind(expires_at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Consume a pending login state atomically: it must match the exact
/// digest, project and host and not be expired. Any mismatch or replay
/// reads as `None`; a matched row is deleted so it can never be reused.
pub async fn take_access_state(
    pool: &SqlitePool,
    state_digest: &str,
    project_id: &str,
    host: &str,
) -> sqlx::Result<Option<String>> {
    let now = crate::models::now_iso();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let row: Option<(String,)> = sqlx::query_as(
        "SELECT return_to FROM project_access_state \
         WHERE state_digest = ? AND project_id = ? AND host = ? AND expires_at > ?",
    )
    .bind(state_digest)
    .bind(project_id)
    .bind(host)
    .bind(&now)
    .fetch_optional(&mut *tx)
    .await?;
    // Delete whether or not it matched (an expired row for this digest is
    // dead too; a mismatched binding must not stay usable).
    sqlx::query("DELETE FROM project_access_state WHERE state_digest = ?")
        .bind(state_digest)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(row.map(|(return_to,)| return_to))
}

/// Idempotent schema for request paths and tests that do not apply
/// `schema.sql` first.
pub async fn apply_schema(pool: &SqlitePool) -> sqlx::Result<()> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS project_protection (
            app_id TEXT PRIMARY KEY NOT NULL,
            protected INTEGER NOT NULL DEFAULT 0,
            allowed_groups_json TEXT NOT NULL DEFAULT '[]',
            updated_at TEXT NOT NULL
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS project_access_state (
            state_digest TEXT PRIMARY KEY NOT NULL,
            project_id TEXT NOT NULL,
            host TEXT NOT NULL,
            client_ip TEXT NOT NULL DEFAULT '',
            return_to TEXT NOT NULL,
            expires_at TEXT NOT NULL
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_project_access_state_expires \
         ON project_access_state(expires_at)",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_project_access_state_host \
         ON project_access_state(host, expires_at)",
    )
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_normalization_trims_dedupes_and_bounds() {
        assert_eq!(
            normalize_groups(&["  g1 ".into(), "g2".into(), "g1".into()]).unwrap(),
            vec!["g1".to_string(), "g2".to_string()]
        );
        assert!(normalize_groups(&["".into()]).is_err());
        assert!(normalize_groups(&["   ".into()]).is_err());
        assert!(normalize_groups(&["a\nb".into()]).is_err());
        assert!(normalize_groups(&vec!["g".to_string(); MAX_ALLOWED_GROUPS + 1]).is_err());
        assert!(normalize_groups(&["x".repeat(MAX_GROUP_ID_LEN + 1)]).is_err());
    }

    #[tokio::test]
    async fn pending_access_states_are_pruned_and_capped_per_host() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("pool");
        apply_schema(&pool).await.expect("schema");
        let future = "2999-01-01T00:00:00.000Z";
        for i in 0..MAX_PENDING_STATES_PER_HOST + 5 {
            let client = format!("192.0.2.{}", i % 250);
            put_access_state(
                &pool,
                &format!("digest-{i}"),
                "app_1",
                "app.example",
                Some(&client),
                "/",
                future,
            )
            .await
            .unwrap();
        }
        put_access_state(
            &pool,
            "other-host",
            "app_2",
            "other.example",
            Some("192.0.2.1"),
            "/",
            future,
        )
        .await
        .unwrap();
        // Expired rows are pruned (and do not consume the host's cap).
        sqlx::query(
            "INSERT INTO project_access_state \
             (state_digest, project_id, host, client_ip, return_to, expires_at) \
             VALUES ('expired', 'app_1', 'app.example', '192.0.2.1', '/', '2000-01-01T00:00:00.000Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        put_access_state(
            &pool,
            "newest",
            "app_1",
            "app.example",
            Some("192.0.2.250"),
            "/",
            future,
        )
        .await
        .unwrap();
        let count: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM project_access_state WHERE host = 'app.example'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(count.0, MAX_PENDING_STATES_PER_HOST);
        let other: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM project_access_state WHERE host = 'other.example'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(other.0, 1);
        assert!(
            take_access_state(&pool, "digest-0", "app_1", "app.example")
                .await
                .unwrap()
                .is_none(),
            "oldest state should have been evicted"
        );
        assert!(
            take_access_state(&pool, "newest", "app_1", "app.example")
                .await
                .unwrap()
                .is_some(),
            "newest state remains usable"
        );
    }

    #[tokio::test]
    async fn one_client_cannot_evict_other_clients_pending_states() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("pool");
        apply_schema(&pool).await.expect("schema");
        let future = "2999-01-01T00:00:00.000Z";
        for i in 0..MAX_PENDING_STATES_PER_CLIENT + 2 {
            put_access_state(
                &pool,
                &format!("noisy-{i}"),
                "app_1",
                "app.example",
                Some("203.0.113.9"),
                "/",
                future,
            )
            .await
            .unwrap();
        }
        put_access_state(
            &pool,
            "other-client",
            "app_1",
            "app.example",
            Some("198.51.100.7"),
            "/",
            future,
        )
        .await
        .unwrap();
        let noisy: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM project_access_state \
             WHERE host = 'app.example' AND client_ip = '203.0.113.9'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(noisy.0, MAX_PENDING_STATES_PER_CLIENT);
        let other: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM project_access_state \
             WHERE host = 'app.example' AND client_ip = '198.51.100.7'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            other.0, 1,
            "the noisy client cannot evict another client's state"
        );
        assert!(
            take_access_state(&pool, "other-client", "app_1", "app.example")
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            take_access_state(&pool, "noisy-0", "app_1", "app.example")
                .await
                .unwrap()
                .is_none(),
            "the noisy client's oldest state was evicted at its own cap"
        );
    }

    #[tokio::test]
    async fn pending_state_cap_groups_ipv6_clients_by_64() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("pool");
        apply_schema(&pool).await.expect("schema");
        let future = "2999-01-01T00:00:00.000Z";
        for i in 0..MAX_PENDING_STATES_PER_CLIENT + 2 {
            let client = format!("2001:db8:abcd:1234::{i:x}");
            put_access_state(
                &pool,
                &format!("v6-{i}"),
                "app_1",
                "app.example",
                Some(&client),
                "/",
                future,
            )
            .await
            .unwrap();
        }
        put_access_state(
            &pool,
            "v6-other-prefix",
            "app_1",
            "app.example",
            Some("2001:db8:abcd:1235::1"),
            "/",
            future,
        )
        .await
        .unwrap();
        let same_prefix: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM project_access_state \
             WHERE host = 'app.example' AND client_ip = '2001:db8:abcd:1234::'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(same_prefix.0, MAX_PENDING_STATES_PER_CLIENT);
        let other_prefix: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM project_access_state \
             WHERE host = 'app.example' AND client_ip = '2001:db8:abcd:1235::'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(other_prefix.0, 1);
        assert!(
            take_access_state(&pool, "v6-0", "app_1", "app.example")
                .await
                .unwrap()
                .is_none(),
            "oldest state in the /64 was evicted at the shared cap"
        );
        assert!(
            take_access_state(&pool, "v6-other-prefix", "app_1", "app.example")
                .await
                .unwrap()
                .is_some(),
            "a different /64 keeps its own state"
        );
    }

    #[tokio::test]
    async fn per_client_cap_is_skipped_without_a_client_key() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("pool");
        apply_schema(&pool).await.expect("schema");
        let future = "2999-01-01T00:00:00.000Z";
        for i in 0..MAX_PENDING_STATES_PER_CLIENT + 2 {
            put_access_state(
                &pool,
                &format!("uncapped-{i}"),
                "app_1",
                "app.example",
                None,
                "/",
                future,
            )
            .await
            .unwrap();
        }
        let count: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM project_access_state WHERE host = 'app.example'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(count.0, MAX_PENDING_STATES_PER_CLIENT + 2);
    }

    #[tokio::test]
    async fn absent_row_reads_public_and_set_upserts() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("pool");
        apply_schema(&pool).await.expect("schema");
        assert_eq!(
            get(&pool, "app_1").await.unwrap(),
            ProjectProtection::default()
        );
        assert!(!get(&pool, "app_1").await.unwrap().protected);
        set(
            &pool,
            "app_1",
            &ProjectProtection {
                protected: true,
                allowed_groups: vec!["staff".into()],
            },
        )
        .await
        .unwrap();
        assert_eq!(
            get(&pool, "app_1").await.unwrap(),
            ProjectProtection {
                protected: true,
                allowed_groups: vec!["staff".into()]
            }
        );
        assert_eq!(
            protected_ids(&pool).await.unwrap(),
            vec!["app_1".to_string()]
        );
        set(
            &pool,
            "app_1",
            &ProjectProtection {
                protected: false,
                allowed_groups: vec!["staff".into()],
            },
        )
        .await
        .unwrap();
        assert!(!get(&pool, "app_1").await.unwrap().protected);
        assert!(protected_ids(&pool).await.unwrap().is_empty());
    }
}
