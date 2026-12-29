//! Project labels: the external-owner map Noite never interprets
//! (stack spec §4.3: `outer.owner`, `outer.app`).
//!
//! One row per entry in `project_label`; the app row's `DELETE` cascades,
//! so a deleted project's labels go with it. Key/value shapes are enforced
//! by these writers, not `CHECK`s, so a widened vocabulary never needs a
//! table rebuild: key `[a-z0-9.-]{1,64}`, value ≤ 128 bytes, at most 16
//! entries per project. Values never reach the audit trail (the audit
//! writers only name the action, never the map).

use sqlx::SqlitePool;
use std::collections::BTreeMap;

/// At most this many entries per project (stack spec §4.3).
pub const MAX_LABELS_PER_PROJECT: usize = 16;
/// Key shape `[a-z0-9.-]`, this many bytes at most.
pub const MAX_LABEL_KEY_LEN: usize = 64;
/// Value size cap, in bytes.
pub const MAX_LABEL_VALUE_LEN: usize = 128;

/// Reject a label key outside `[a-z0-9.-]{1,64}`.
pub fn validate_label_key(key: &str) -> Result<(), String> {
    if key.is_empty() || key.len() > MAX_LABEL_KEY_LEN {
        return Err(format!(
            "label key must be 1-{MAX_LABEL_KEY_LEN} bytes of [a-z0-9.-]"
        ));
    }
    if key
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
    {
        Ok(())
    } else {
        Err("label key must be 1-64 bytes of [a-z0-9.-]".to_string())
    }
}

/// Reject a label value over 128 bytes.
pub fn validate_label_value(value: &str) -> Result<(), String> {
    if value.len() > MAX_LABEL_VALUE_LEN {
        return Err(format!(
            "label value must be at most {MAX_LABEL_VALUE_LEN} bytes"
        ));
    }
    Ok(())
}

/// Reject a whole map: bad keys, oversized values, or more than 16 entries.
pub fn validate_labels(labels: &BTreeMap<String, String>) -> Result<(), String> {
    if labels.len() > MAX_LABELS_PER_PROJECT {
        return Err(format!(
            "at most {MAX_LABELS_PER_PROJECT} labels per project"
        ));
    }
    for (key, value) in labels {
        validate_label_key(key)?;
        validate_label_value(value)?;
    }
    Ok(())
}

/// The project's labels as an ordered map.
pub async fn list_labels(
    pool: &SqlitePool,
    project_id: &str,
) -> Result<BTreeMap<String, String>, sqlx::Error> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT key, value FROM project_label WHERE project_id = ? ORDER BY key")
            .bind(project_id)
            .fetch_all(pool)
            .await?;
    Ok(rows.into_iter().collect())
}

/// Labels for several projects in one query, keyed by project id.
pub async fn list_labels_for(
    pool: &SqlitePool,
    project_ids: &[String],
) -> Result<std::collections::HashMap<String, BTreeMap<String, String>>, sqlx::Error> {
    let mut out: std::collections::HashMap<String, BTreeMap<String, String>> =
        std::collections::HashMap::new();
    if project_ids.is_empty() {
        return Ok(out);
    }
    let placeholders = project_ids
        .iter()
        .map(|_| "?")
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "SELECT project_id, key, value FROM project_label \
         WHERE project_id IN ({placeholders}) ORDER BY project_id, key"
    );
    let mut query = sqlx::query_as::<_, (String, String, String)>(sqlx::AssertSqlSafe(sql));
    for id in project_ids {
        query = query.bind(id);
    }
    for (project_id, key, value) in query.fetch_all(pool).await? {
        out.entry(project_id).or_default().insert(key, value);
    }
    Ok(out)
}

/// Replace the project's whole label map (create path and full rewrites).
pub async fn replace_labels(
    pool: &SqlitePool,
    project_id: &str,
    labels: &BTreeMap<String, String>,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM project_label WHERE project_id = ?")
        .bind(project_id)
        .execute(&mut *tx)
        .await?;
    for (key, value) in labels {
        sqlx::query("INSERT INTO project_label (project_id, key, value) VALUES (?, ?, ?)")
            .bind(project_id)
            .bind(key)
            .bind(value)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Merge outcome: the final map plus whether any row changed. Lets the
/// caller skip its own writes (audit rows, `data_version` bumps) when a
/// patch is a no-op, while the compare and the write still share one
/// transaction.
pub struct MergeOutcome {
    /// The project's labels after the patch.
    pub labels: BTreeMap<String, String>,
    /// False when the patch changed nothing: no row was written.
    pub changed: bool,
}

/// Merge a label patch inside the caller's transaction: read the current
/// map, fold the patch over it in memory, and write only when the result
/// differs — an upsert of identical values would otherwise dirty the
/// database (and the snapshotter) on every no-op call.
pub async fn merge_labels_in(
    tx: &mut sqlx::SqliteConnection,
    project_id: &str,
    set: &BTreeMap<String, String>,
    unset: &[String],
) -> Result<MergeOutcome, sqlx::Error> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT key, value FROM project_label WHERE project_id = ? ORDER BY key")
            .bind(project_id)
            .fetch_all(&mut *tx)
            .await?;
    let current: BTreeMap<String, String> = rows.into_iter().collect();
    let mut merged = current.clone();
    for key in unset {
        merged.remove(key);
    }
    for (key, value) in set {
        merged.insert(key.clone(), value.clone());
    }
    if merged == current {
        return Ok(MergeOutcome {
            labels: merged,
            changed: false,
        });
    }
    for key in unset {
        sqlx::query("DELETE FROM project_label WHERE project_id = ? AND key = ?")
            .bind(project_id)
            .bind(key)
            .execute(&mut *tx)
            .await?;
    }
    for (key, value) in set {
        sqlx::query(
            "INSERT INTO project_label (project_id, key, value) VALUES (?, ?, ?) \
             ON CONFLICT (project_id, key) DO UPDATE SET value = excluded.value",
        )
        .bind(project_id)
        .bind(key)
        .bind(value)
        .execute(&mut *tx)
        .await?;
    }
    Ok(MergeOutcome {
        labels: merged,
        changed: true,
    })
}

/// Project ids (of the given id set) carrying `key = value`. Used by the
/// `?label=k=v` list filter.
pub async fn projects_with_label(
    pool: &SqlitePool,
    key: &str,
    value: &str,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT project_id FROM project_label WHERE key = ? AND value = ?")
        .bind(key)
        .bind(value)
        .fetch_all(pool)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::connect;

    async fn pool() -> (SqlitePool, crate::testutil::TempDir) {
        let guard = crate::testutil::TempDir::new("noite-labels");
        let url = format!("sqlite:{}/noite.sqlite?mode=rwc", guard.path().display());
        (connect(&url).await.expect("connect"), guard)
    }

    async fn seed_app(pool: &SqlitePool, slug: &str) -> String {
        crate::db::create_app(
            pool,
            &crate::config::config_for_tests(),
            crate::db::NewApp {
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
        .id
    }

    #[test]
    fn label_keys_are_closed() {
        assert!(validate_label_key("outer.owner").is_ok());
        assert!(validate_label_key("a-1.b2").is_ok());
        assert!(validate_label_key("").is_err());
        assert!(validate_label_key("UPPER").is_err());
        assert!(validate_label_key("has space").is_err());
        assert!(validate_label_key("under_score").is_err());
        assert!(validate_label_key(&"k".repeat(64)).is_ok());
        assert!(validate_label_key(&"k".repeat(65)).is_err());
        assert!(validate_label_value(&"v".repeat(128)).is_ok());
        assert!(validate_label_value(&"v".repeat(129)).is_err());
        let mut too_many = BTreeMap::new();
        for i in 0..17 {
            too_many.insert(format!("k{i}"), "v".to_string());
        }
        assert!(validate_labels(&too_many).is_err());
    }

    #[tokio::test]
    async fn labels_round_trip_merge_and_cascade() {
        let (pool, _guard) = pool().await;
        let id = seed_app(&pool, "labeled").await;
        let mut first = BTreeMap::new();
        first.insert("outer.owner".to_string(), "u-1".to_string());
        first.insert("outer.app".to_string(), "a-1".to_string());
        replace_labels(&pool, &id, &first).await.expect("replace");
        assert_eq!(list_labels(&pool, &id).await.expect("list"), first);
        // Merge: one upsert, one delete.
        let mut set = BTreeMap::new();
        set.insert("outer.owner".to_string(), "u-2".to_string());
        let mut tx = pool.begin().await.expect("tx");
        let merged = merge_labels_in(&mut tx, &id, &set, &["outer.app".to_string()])
            .await
            .expect("merge")
            .labels;
        tx.commit().await.expect("commit");
        assert_eq!(merged.len(), 1);
        assert_eq!(merged.get("outer.owner").map(String::as_str), Some("u-2"));
        // The app delete cascades: no orphan rows survive.
        crate::db::delete_app(&pool, &id).await.expect("delete");
        assert!(list_labels(&pool, &id).await.expect("list").is_empty());
    }

    /// Moves when another connection writes, so every read uses `conn`.
    async fn data_version(conn: &mut sqlx::SqliteConnection) -> i64 {
        sqlx::query_scalar("PRAGMA data_version")
            .fetch_one(conn)
            .await
            .expect("data version")
    }

    /// A patch that changes nothing writes nothing: `changed` is false and
    /// the database version does not move, so the snapshotter stays idle.
    /// A real change still writes and reports the merged map.
    #[tokio::test]
    async fn noop_merge_writes_nothing() {
        let (pool, _guard) = pool().await;
        let id = seed_app(&pool, "noop").await;
        let mut first = BTreeMap::new();
        first.insert("outer.owner".to_string(), "u-1".to_string());
        replace_labels(&pool, &id, &first).await.expect("replace");

        let mut watcher = pool.acquire().await.expect("watcher");
        let version = data_version(&mut watcher).await;
        let mut tx = pool.begin().await.expect("tx");
        let outcome = merge_labels_in(&mut tx, &id, &first, &[])
            .await
            .expect("noop merge");
        assert!(!outcome.changed);
        assert_eq!(outcome.labels, first);
        tx.rollback().await.expect("rollback");
        assert_eq!(data_version(&mut watcher).await, version);

        // Unsetting an unknown key is a no-op too.
        let mut tx = pool.begin().await.expect("tx");
        let outcome = merge_labels_in(&mut tx, &id, &BTreeMap::new(), &["no.such".to_string()])
            .await
            .expect("noop unset");
        assert!(!outcome.changed);
        tx.rollback().await.expect("rollback");
        assert_eq!(data_version(&mut watcher).await, version);

        // A real change writes.
        let mut set = BTreeMap::new();
        set.insert("outer.owner".to_string(), "u-2".to_string());
        let mut tx = pool.begin().await.expect("tx");
        let outcome = merge_labels_in(&mut tx, &id, &set, &[])
            .await
            .expect("merge");
        assert!(outcome.changed);
        tx.commit().await.expect("commit");
        assert!(data_version(&mut watcher).await > version);
        assert_eq!(
            list_labels(&pool, &id).await.expect("list")["outer.owner"],
            "u-2"
        );
    }
}
