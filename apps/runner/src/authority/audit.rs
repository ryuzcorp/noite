//! Secret-free audit writes (stack spec §4.2).
//!
//! Every mutation writes who (`actor_id` / `grant_id`), what (`action`),
//! where (`project_id` / `target_id`), which commit (`sha`, when the
//! mutation pins one), the granted scopes (`scopes`, over the same validated
//! vocabulary as grants) and a fixed-word `outcome`. There is deliberately
//! no free-text field: caller-supplied descriptions and messages are where
//! secrets and application data leak into audit trails.

use super::{scopes_json, Scope};

use crate::models::now_iso;

/// One audit row. `scopes` carries the granted scopes over the validated
/// scope vocabulary (never caller-supplied text); `outcome` is a fixed
/// machine word chosen by the writer (`ok`, `refused`, …).
pub struct AuditEntry {
    pub actor_id: String,
    pub grant_id: String,
    pub action: String,
    pub project_id: Option<String>,
    pub target_id: Option<String>,
    pub sha: Option<String>,
    pub scopes: Vec<Scope>,
    pub outcome: String,
}

/// Append one audit row, timestamped at write time. Takes any executor so
/// mutation paths write their audit row in the same `BEGIN IMMEDIATE`
/// transaction as the mutation itself.
pub async fn write_audit<'e, E>(executor: E, entry: &AuditEntry) -> Result<(), sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    write_audit_with_extra_scopes(executor, entry, &[]).await
}

/// Append one audit row with fixed extra scope words appended after the
/// validated [`Scope`] set. Used for OAuth's `offline_access` refresh-family
/// marker: it is not a grant scope, never validates into one, but the audit
/// row records whether a refresh family was minted.
pub async fn write_audit_with_extra_scopes<'e, E>(
    executor: E,
    entry: &AuditEntry,
    extra_scopes: &[&str],
) -> Result<(), sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let scopes = if extra_scopes.is_empty() {
        scopes_json(&entry.scopes)
    } else {
        let mut words: Vec<String> = entry
            .scopes
            .iter()
            .map(|s| s.as_str().to_string())
            .collect();
        words.extend(extra_scopes.iter().map(|s| (*s).to_string()));
        serde_json::json!(words).to_string()
    };
    sqlx::query(
        "INSERT INTO audit_log (ts, actor_id, grant_id, action, project_id, target_id, sha, scopes, outcome) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(now_iso())
    .bind(&entry.actor_id)
    .bind(&entry.grant_id)
    .bind(&entry.action)
    .bind(&entry.project_id)
    .bind(&entry.target_id)
    .bind(&entry.sha)
    .bind(scopes)
    .bind(&entry.outcome)
    .execute(executor)
    .await?;
    Ok(())
}
/// One `audit_log` row as the tests read it back: identity, action, scope
/// columns, then the stored scopes JSON and the outcome word.
#[cfg(test)]
type AuditRow = (
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    String,
);

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::SqlitePool;

    use crate::db::connect;

    async fn pool() -> (SqlitePool, crate::testutil::TempDir) {
        let guard = crate::testutil::TempDir::new("noite-authority-audit");
        let url = format!("sqlite:{}/noite.sqlite?mode=rwc", guard.path().display());
        (connect(&url).await.expect("connect"), guard)
    }

    #[tokio::test]
    async fn audit_row_carries_context_but_no_secrets() {
        let (pool, _guard) = pool().await;
        write_audit(
            &pool,
            &AuditEntry {
                actor_id: "admin:local".to_string(),
                grant_id: "grant-1".to_string(),
                action: "grant.revoke".to_string(),
                project_id: Some("proj-a".to_string()),
                target_id: None,
                sha: Some("abc123".to_string()),
                scopes: vec![Scope::ProjectRead],
                outcome: "ok".to_string(),
            },
        )
        .await
        .expect("write");
        let row: AuditRow = sqlx::query_as(
            "SELECT actor_id, grant_id, action, project_id, target_id, sha, scopes, outcome \
                 FROM audit_log ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(&pool)
        .await
        .expect("read");
        assert_eq!(row.5.as_deref(), Some("abc123"));
        assert_eq!(row.6, "[\"project:read\"]");
        assert_eq!(row.7, "ok");
        // Ten columns, none of them a secret or a message.
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pragma_table_info('audit_log')")
            .fetch_one(&pool)
            .await
            .expect("columns");
        assert_eq!(count, 10);
    }
}
