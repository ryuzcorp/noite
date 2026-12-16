//! Shared operator-API helpers: principal/user/project/deployment/build
//! projections and the small authority checks every operator family uses.
//!
//! Everything here reads the same runner database the rest of the API uses;
//! there is no second identity or tenant store.

use std::collections::HashSet;

use serde_json::{json, Value};
use sqlx::{SqliteConnection, SqlitePool};

use crate::authority::{self, NewEntitlement, Resource, Scope};
use crate::deployment_target::TargetDeployStatus;
use crate::models::{self, App};
use crate::AppState;

pub(super) const PRINCIPAL_COLS: &str = "id, kind, display, created_at, disabled_at";

#[derive(Debug, Clone, sqlx::FromRow)]
pub(super) struct PrincipalRow {
    pub id: String,
    pub kind: String,
    pub display: String,
    pub created_at: String,
    pub disabled_at: Option<String>,
}

impl PrincipalRow {
    pub(super) fn login(&self) -> String {
        login_for(&self.display, &self.id)
    }
}

/// The operator-visible login string: the principal's display name when it
/// has one, otherwise its id. Never empty.
pub(super) fn login_for(display: &str, id: &str) -> String {
    let trimmed = display.trim();
    if trimmed.is_empty() {
        id.trim().to_string()
    } else {
        trimmed.to_string()
    }
}

pub(super) async fn get_principal(
    pool: &SqlitePool,
    id: &str,
) -> sqlx::Result<Option<PrincipalRow>> {
    let sql = format!("SELECT {PRINCIPAL_COLS} FROM principal WHERE id = ?");
    sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id.trim())
        .fetch_optional(pool)
        .await
}

/// Discovery's boolean capability map, with every key the operator session
/// contract names explicitly present (Images stays off in Noite; the slice-1
/// baseline advertises it as false).
pub(crate) fn capabilities_json(state: &AppState) -> Value {
    let mut map = serde_json::Map::new();
    for (name, on) in crate::api::void_platform::discovery::CAPABILITIES {
        let on = if *name == "sandbox" {
            !state.config.sandbox_disabled
        } else if *name == "email" {
            state.config.void_proxy.email_enabled()
        } else {
            *on
        };
        map.insert((*name).to_string(), Value::Bool(on));
    }
    map.entry("images".to_string())
        .or_insert(Value::Bool(false));
    Value::Object(map)
}

/// Whether a principal currently holds independent instance-admin standing: a
/// live operator principal with an instance-scoped `instance:admin`
/// entitlement or a live non-operator bearer grant. Operator-session grants
/// are excluded so an elevated token cannot sustain its own standing (or
/// survive an admin-socket entitlement revocation until expiry).
pub(super) async fn principal_admin_standing(
    pool: &SqlitePool,
    principal_id: &str,
) -> sqlx::Result<bool> {
    let row: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT kind, disabled_at FROM principal WHERE id = ?")
            .bind(principal_id)
            .fetch_optional(pool)
            .await?;
    let Some((kind, disabled_at)) = row else {
        return Ok(false);
    };
    if kind != "operator" || disabled_at.is_some() {
        return Ok(false);
    }
    let mut conn = pool.acquire().await?;
    admin_standing_conn(&mut conn, principal_id).await
}

fn is_operator_session_label(label: &str) -> bool {
    label == super::OPERATOR_SESSION_LABEL
}

fn scopes_have_instance_admin(scopes_json: &str) -> bool {
    authority::parse_scopes(scopes_json).contains(&Scope::InstanceAdmin)
}

/// Every principal currently holding live `instance:admin` standing, for a
/// page of principals (one entitlements query + one grants query).
pub(super) async fn admin_standing_map(
    pool: &SqlitePool,
    ids: &[String],
) -> sqlx::Result<HashSet<String>> {
    let mut out = HashSet::new();
    if ids.is_empty() {
        return Ok(out);
    }
    let marks = vec!["?"; ids.len()].join(",");
    let ent_sql = format!(
        "SELECT principal_id, scopes FROM entitlement \
         WHERE revoked_at IS NULL AND resource_type = 'instance' AND principal_id IN ({marks})"
    );
    let grant_sql = format!(
        "SELECT principal_id, scopes, label FROM grant \
         WHERE revoked_at IS NULL AND resource_type = 'instance' \
         AND (expires_at IS NULL OR expires_at > ?) AND principal_id IN ({marks})"
    );
    let now = models::now_iso();
    let mut q = sqlx::query_as::<_, (String, String)>(sqlx::AssertSqlSafe(ent_sql));
    for id in ids {
        q = q.bind(id);
    }
    for (principal_id, scopes) in q.fetch_all(pool).await? {
        if scopes_have_instance_admin(&scopes) {
            out.insert(principal_id);
        }
    }
    let mut q = sqlx::query_as::<_, (String, String, String)>(sqlx::AssertSqlSafe(grant_sql));
    q = q.bind(&now);
    for id in ids {
        q = q.bind(id);
    }
    for (principal_id, scopes, label) in q.fetch_all(pool).await? {
        if !is_operator_session_label(&label) && scopes_have_instance_admin(&scopes) {
            out.insert(principal_id);
        }
    }
    Ok(out)
}

/// Live active administrators (enabled operator principals holding
/// `instance:admin` standing), used by the last-admin guard.
pub(super) async fn active_admin_ids(conn: &mut SqliteConnection) -> sqlx::Result<Vec<String>> {
    let now = models::now_iso();
    let mut ids = HashSet::new();
    let entitlements: Vec<(String, String)> = sqlx::query_as(
        "SELECT e.principal_id, e.scopes FROM entitlement e \
         JOIN principal p ON p.id = e.principal_id \
         WHERE e.revoked_at IS NULL AND e.resource_type = 'instance' \
         AND p.disabled_at IS NULL AND p.kind = 'operator'",
    )
    .fetch_all(&mut *conn)
    .await?;
    for (principal_id, scopes) in entitlements {
        if scopes_have_instance_admin(&scopes) {
            ids.insert(principal_id);
        }
    }
    let grants: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT g.principal_id, g.scopes, g.label FROM grant g \
         JOIN principal p ON p.id = g.principal_id \
         WHERE g.revoked_at IS NULL AND g.resource_type = 'instance' \
         AND (g.expires_at IS NULL OR g.expires_at > ?) \
         AND p.disabled_at IS NULL AND p.kind = 'operator'",
    )
    .bind(&now)
    .fetch_all(&mut *conn)
    .await?;
    for (principal_id, scopes, label) in grants {
        if !is_operator_session_label(&label) && scopes_have_instance_admin(&scopes) {
            ids.insert(principal_id);
        }
    }
    let mut out: Vec<String> = ids.into_iter().collect();
    out.sort();
    Ok(out)
}

/// True when removing `target_id` (who holds admin standing) would leave no
/// other active administrator. Callers only invoke this for a target whose
/// standing role is `admin`, matching upstream's last-active-admin guard.
pub(super) async fn would_remove_last_admin(
    conn: &mut SqliteConnection,
    target_id: &str,
) -> sqlx::Result<bool> {
    let admins = active_admin_ids(conn).await?;
    Ok(!admins.iter().any(|id| id != target_id))
}

pub(super) async fn has_other_active_admin_pool(
    pool: &SqlitePool,
    target_id: &str,
) -> sqlx::Result<bool> {
    let admins = active_admin_ids_pool(pool).await?;
    Ok(admins.iter().any(|id| id != target_id))
}

pub(super) async fn active_admin_ids_pool(pool: &SqlitePool) -> sqlx::Result<Vec<String>> {
    let mut conn = pool.acquire().await?;
    active_admin_ids(&mut conn).await
}

/// Revoke a principal's live `instance:admin` standing (entitlements and
/// bearer grants) and every operator session row that depended on it. Other
/// scopes and the principal row itself stay.
pub(super) async fn revoke_instance_admin_standing(
    conn: &mut SqliteConnection,
    principal_id: &str,
) -> sqlx::Result<()> {
    let now = models::now_iso();
    let ents: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, scopes FROM entitlement \
         WHERE principal_id = ? AND revoked_at IS NULL AND resource_type = 'instance'",
    )
    .bind(principal_id)
    .fetch_all(&mut *conn)
    .await?;
    for (id, scopes) in ents {
        if scopes_have_instance_admin(&scopes) {
            sqlx::query(
                "UPDATE entitlement SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL",
            )
            .bind(&now)
            .bind(&id)
            .execute(&mut *conn)
            .await?;
        }
    }
    let grants: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, scopes FROM grant \
         WHERE principal_id = ? AND revoked_at IS NULL AND resource_type = 'instance'",
    )
    .bind(principal_id)
    .fetch_all(&mut *conn)
    .await?;
    for (id, scopes) in grants {
        if scopes_have_instance_admin(&scopes) {
            sqlx::query("UPDATE grant SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL")
                .bind(&now)
                .bind(&id)
                .execute(&mut *conn)
                .await?;
        }
    }
    sqlx::query(
        "UPDATE void_operator_session SET revoked_at = ? \
         WHERE principal_id = ? AND revoked_at IS NULL",
    )
    .bind(&now)
    .bind(principal_id)
    .execute(&mut *conn)
    .await?;
    crate::authority::oauth::revoke_principal_refresh_families(&mut *conn, principal_id).await?;
    Ok(())
}

/// Grant a live `instance:admin` entitlement when the principal has none.
pub(super) async fn grant_instance_admin_standing(
    conn: &mut SqliteConnection,
    principal_id: &str,
) -> sqlx::Result<()> {
    let ents: Vec<(String,)> = sqlx::query_as(
        "SELECT scopes FROM entitlement \
         WHERE principal_id = ? AND revoked_at IS NULL AND resource_type = 'instance'",
    )
    .bind(principal_id)
    .fetch_all(&mut *conn)
    .await?;
    if ents
        .iter()
        .any(|(scopes,)| scopes_have_instance_admin(scopes))
    {
        return Ok(());
    }
    authority::create_entitlement(
        &mut *conn,
        &NewEntitlement {
            principal_id: principal_id.to_string(),
            label: "operator role".to_string(),
            scopes: vec![Scope::InstanceAdmin],
            resource: Resource::Instance,
        },
    )
    .await?;
    Ok(())
}

pub(super) async fn suspended_reason_map(
    pool: &SqlitePool,
    ids: &[String],
) -> sqlx::Result<std::collections::HashMap<String, String>> {
    let mut out = std::collections::HashMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    let marks = vec!["?"; ids.len()].join(",");
    let sql = format!(
        "SELECT principal_id, suspended_reason FROM void_operator_user \
         WHERE suspended_reason IS NOT NULL AND principal_id IN ({marks})"
    );
    let mut q = sqlx::query_as::<_, (String, String)>(sqlx::AssertSqlSafe(sql));
    for id in ids {
        q = q.bind(id);
    }
    for (principal_id, reason) in q.fetch_all(pool).await? {
        out.insert(principal_id, reason);
    }
    Ok(out)
}

pub(super) async fn suspended_reason_for(
    pool: &SqlitePool,
    principal: &PrincipalRow,
) -> sqlx::Result<Option<String>> {
    if principal.disabled_at.is_none() {
        return Ok(None);
    }
    let stored: Option<String> = sqlx::query_scalar(
        "SELECT suspended_reason FROM void_operator_user WHERE principal_id = ?",
    )
    .bind(&principal.id)
    .fetch_optional(pool)
    .await?
    .flatten();
    Ok(Some(
        stored
            .filter(|reason| !reason.trim().is_empty())
            .unwrap_or_else(|| "admin_suspended".to_string()),
    ))
}

pub(super) fn user_json(
    principal: &PrincipalRow,
    is_admin: bool,
    suspended_reason: Option<&str>,
) -> Value {
    let display = principal.display.trim();
    let email = if display.contains('@') {
        Value::String(display.to_string())
    } else {
        Value::Null
    };
    let suspended = if principal.disabled_at.is_some() {
        Value::String(suspended_reason.unwrap_or("admin_suspended").to_string())
    } else {
        Value::Null
    };
    json!({
        "id": principal.id,
        "provider": "noite",
        "provider_id": principal.id,
        "login": principal.login(),
        "email": email,
        "plan": "noite",
        "role": if is_admin { "admin" } else { "user" },
        "admin_session_generation": Value::Null,
        "billing_cycle_start": principal.created_at,
        "suspended_reason": suspended,
        "created_at": principal.created_at,
        "kind": principal.kind,
    })
}

pub(super) fn parse_target_status(status: &str) -> Option<TargetDeployStatus> {
    Some(match status {
        "queued" => TargetDeployStatus::Queued,
        "building" => TargetDeployStatus::Building,
        "checking" => TargetDeployStatus::Checking,
        "staging" => TargetDeployStatus::Staging,
        "migrating" => TargetDeployStatus::Migrating,
        "activating" => TargetDeployStatus::Activating,
        "serving" => TargetDeployStatus::Serving,
        "superseded" => TargetDeployStatus::Superseded,
        "failed" => TargetDeployStatus::Failed,
        "cancelled" => TargetDeployStatus::Cancelled,
        "stopped" => TargetDeployStatus::Stopped,
        _ => return None,
    })
}

/// The Void deployment status vocabulary for an operator read.
pub(super) fn deployment_status_word(status: TargetDeployStatus) -> &'static str {
    match status {
        TargetDeployStatus::Queued => "pending",
        TargetDeployStatus::Building
        | TargetDeployStatus::Checking
        | TargetDeployStatus::Staging => "uploading",
        TargetDeployStatus::Migrating => "migrating",
        TargetDeployStatus::Activating => "prerendering",
        TargetDeployStatus::Serving | TargetDeployStatus::Superseded => "live",
        TargetDeployStatus::Failed => "failed",
        TargetDeployStatus::Cancelled | TargetDeployStatus::Stopped => "canceled",
    }
}

pub(super) fn deployment_status_word_str(status: &str) -> &'static str {
    parse_target_status(status)
        .map(deployment_status_word)
        .unwrap_or("failed")
}

pub(super) fn target_status_from_word(word: &str) -> &'static [&'static str] {
    match word {
        "pending" => &["queued"],
        "uploading" => &["building", "checking", "staging"],
        "migrating" => &["migrating"],
        "prerendering" => &["activating"],
        "canceling" => &[],
        "cutover" | "compensating" => &[],
        "live" => &["serving", "superseded"],
        "failed" => &["failed"],
        "canceled" => &["cancelled", "stopped"],
        _ => &[],
    }
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub(super) struct DeploymentRecord {
    pub id: String,
    pub target_id: String,
    pub app_id: String,
    pub app_slug: String,
    pub app_user_id: String,
    pub serving_deployment_id: Option<String>,
    pub target_kind: String,
    pub source_ref: String,
    pub sha: String,
    pub intent: String,
    pub status: String,
    pub error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub client_sha: Option<String>,
    pub manifest_json: Option<String>,
    pub served_at: Option<String>,
}

pub(super) const DEPLOYMENT_SELECT: &str = "SELECT d.id, d.target_id, t.app_id, a.slug AS app_slug, \
    a.user_id AS app_user_id, t.serving_deployment_id, t.kind AS target_kind, \
    t.source_ref, d.sha, d.intent, d.status, d.error, d.created_at, d.updated_at, \
    m.client_sha, \
    CASE WHEN length(m.manifest_json) <= 524288 THEN m.manifest_json ELSE NULL END AS manifest_json, \
    (SELECT served_at FROM deployment_served s WHERE s.deployment_id = d.id) AS served_at \
    FROM target_deployment d \
    JOIN deployment_target t ON t.id = d.target_id \
    JOIN app a ON a.id = t.app_id \
    LEFT JOIN void_deployment_meta m ON m.deployment_id = d.id";

pub(super) fn deployment_json(record: &DeploymentRecord, with_project: bool) -> Value {
    let status = parse_target_status(&record.status);
    let word = status.map(deployment_status_word).unwrap_or("failed");
    let live = matches!(
        status,
        Some(TargetDeployStatus::Serving) | Some(TargetDeployStatus::Superseded)
    );
    let commit = if record.intent == "upload" {
        record.client_sha.clone()
    } else {
        record
            .client_sha
            .clone()
            .or_else(|| Some(record.sha.clone()))
    };
    let deployed_at = if let Some(served) = &record.served_at {
        Value::String(served.clone())
    } else if live && status == Some(TargetDeployStatus::Serving) {
        Value::String(record.updated_at.clone())
    } else {
        Value::Null
    };
    let mut out = json!({
        "id": record.id,
        "project_id": record.app_id,
        "status": word,
        "manifest": match &record.manifest_json {
            Some(raw) => Value::String(raw.clone()),
            None => Value::Null,
        },
        "source": record.intent,
        "commit": commit,
        "repository_url": Value::Null,
        "commit_url": Value::Null,
        "git_ref": Value::Null,
        "cli_version": Value::Null,
        // Noite has no Void admission-protocol column; keep the upstream
        // shape with the legacy column default.
        "admission_protocol": 0,
        "error_message": record.error,
        "asset_hashes": Value::Null,
        "created_at": record.created_at,
        "updated_at": record.updated_at,
        "deployed_at": deployed_at,
        "retained": true,
        "applied_migrations": Value::Null,
        "bundle_stored": true,
        "billing_user_id": record.app_user_id,
        "initiated_by_user_id": record.app_user_id,
        "proxy_token_gen": 0,
    });
    if with_project {
        if let Some(obj) = out.as_object_mut() {
            obj.insert(
                "project_slug".to_string(),
                Value::String(record.app_slug.clone()),
            );
            obj.insert(
                "active_deployment_id".to_string(),
                match &record.serving_deployment_id {
                    Some(id) => Value::String(id.clone()),
                    None => Value::Null,
                },
            );
        }
    }
    out
}

pub(super) async fn load_deployment(
    pool: &SqlitePool,
    id: &str,
) -> sqlx::Result<Option<DeploymentRecord>> {
    let sql = format!("{DEPLOYMENT_SELECT} WHERE d.id = ? LIMIT 1");
    sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id.trim())
        .fetch_optional(pool)
        .await
}

pub(super) fn build_status_word(raw: &str) -> &'static str {
    match raw {
        "queued" => "queued",
        "running" => "building",
        "success" => "complete",
        "failed" => "failed",
        "stale" => "cancelled",
        _ => "failed",
    }
}

pub(super) fn build_is_terminal(raw: &str) -> bool {
    matches!(raw, "success" | "failed" | "stale")
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub(super) struct BuildRecord {
    pub id: String,
    pub project_id: String,
    pub source_ref: String,
    pub sha: String,
    pub status: String,
    pub error: Option<String>,
    pub log: String,
    pub created_at: String,
    pub updated_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
}

pub(super) const BUILD_SELECT: &str = "SELECT id, project_id, source_ref, sha, status, \
    error, log, created_at, updated_at, started_at, finished_at FROM project_build";

pub(super) async fn load_build(pool: &SqlitePool, id: &str) -> sqlx::Result<Option<BuildRecord>> {
    let sql = format!("{BUILD_SELECT} WHERE id = ? LIMIT 1");
    sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id.trim())
        .fetch_optional(pool)
        .await
}

pub(super) async fn project_builds(
    pool: &SqlitePool,
    project_id: &str,
    user_id: &str,
    limit: i64,
) -> sqlx::Result<Vec<Value>> {
    let sql =
        format!("{BUILD_SELECT} WHERE project_id = ? ORDER BY created_at DESC, id DESC LIMIT ?");
    let rows: Vec<BuildRecord> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(project_id)
        .bind(limit)
        .fetch_all(pool)
        .await?;
    Ok(rows
        .iter()
        .map(|row| build_json(row, Some(user_id)))
        .collect())
}

pub(super) fn build_json(row: &BuildRecord, user_id: Option<&str>) -> Value {
    let branch = row
        .source_ref
        .strip_prefix("refs/heads/")
        .unwrap_or(&row.source_ref)
        .to_string();
    json!({
        "id": row.id,
        "project_id": row.project_id,
        "user_id": user_id.unwrap_or(""),
        "executor": "container",
        "status": build_status_word(&row.status),
        "commit_sha": row.sha,
        "branch": branch,
        "deployment_id": Value::Null,
        "github_run_id": Value::Null,
        "github_run_attempt": Value::Null,
        "logs_url": Value::Null,
        "check_run_id": Value::Null,
        "error": row.error,
        "exit_code": Value::Null,
        "instance_type": Value::Null,
        "started_at": row.started_at,
        "completed_at": row.finished_at,
        "created_at": row.created_at,
    })
}

/// Project row shape the operator API reads (matching Void's `projects`
/// table columns Noite can back, plus the joined owner/last-deploy fields).
pub(super) fn project_json(
    app: &App,
    active_deployment_id: Option<&str>,
    owner_login: Option<&str>,
    last_deploy: Option<(&str, &str, &str)>,
) -> Value {
    let (last_deploy_at, last_deploy_id, last_deploy_status) = match last_deploy {
        Some((at, id, status)) => (
            Value::String(at.to_string()),
            Value::String(id.to_string()),
            Value::String(status.to_string()),
        ),
        None => (Value::Null, Value::Null, Value::Null),
    };
    json!({
        "id": app.id,
        "user_id": app.user_id,
        "slug": app.slug,
        "name": app.name,
        "type": "void",
        "status": "active",
        "active_deployment_id": match active_deployment_id {
            Some(id) => Value::String(id.to_string()),
            None => Value::Null,
        },
        "created_at": app.created_at,
        "updated_at": app.updated_at,
        "owner_login": match owner_login {
            Some(login) => Value::String(login.to_string()),
            None => Value::Null,
        },
        "last_deploy": last_deploy_at,
        "last_deploy_id": last_deploy_id,
        "last_deploy_status": last_deploy_status,
    })
}

pub(super) async fn get_principal_conn(
    conn: &mut SqliteConnection,
    id: &str,
) -> sqlx::Result<Option<PrincipalRow>> {
    let sql = format!("SELECT {PRINCIPAL_COLS} FROM principal WHERE id = ?");
    sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id.trim())
        .fetch_optional(&mut *conn)
        .await
}

pub(super) async fn admin_standing_conn(
    conn: &mut SqliteConnection,
    principal_id: &str,
) -> sqlx::Result<bool> {
    let now = models::now_iso();
    let ents: Vec<(String,)> = sqlx::query_as(
        "SELECT scopes FROM entitlement \
         WHERE principal_id = ? AND revoked_at IS NULL AND resource_type = 'instance'",
    )
    .bind(principal_id)
    .fetch_all(&mut *conn)
    .await?;
    if ents
        .iter()
        .any(|(scopes,)| scopes_have_instance_admin(scopes))
    {
        return Ok(true);
    }
    let grants: Vec<(String, String)> = sqlx::query_as(
        "SELECT scopes, label FROM grant \
         WHERE principal_id = ? AND revoked_at IS NULL AND resource_type = 'instance' \
         AND (expires_at IS NULL OR expires_at > ?)",
    )
    .bind(principal_id)
    .bind(&now)
    .fetch_all(&mut *conn)
    .await?;
    Ok(grants.iter().any(|(scopes, label)| {
        !is_operator_session_label(label) && scopes_have_instance_admin(scopes)
    }))
}

pub(super) async fn apps_for_user(pool: &SqlitePool, user_id: &str) -> sqlx::Result<Vec<App>> {
    let sql = format!(
        "SELECT {} FROM app WHERE user_id = ? ORDER BY created_at DESC, id DESC",
        crate::db::APP_COLS
    );
    sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(user_id)
        .fetch_all(pool)
        .await
}

fn in_placeholders(n: usize) -> String {
    vec!["?"; n].join(",")
}

/// Batch-project app rows into the operator project JSON shape (owner login,
/// active deployment, latest deployment) with fixed queries for the page.
pub(super) async fn project_values(pool: &SqlitePool, apps: &[App]) -> sqlx::Result<Vec<Value>> {
    if apps.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<&str> = apps.iter().map(|app| app.id.as_str()).collect();
    let marks = in_placeholders(ids.len());
    let mut serving = std::collections::HashMap::new();
    let serving_sql = format!(
        "SELECT app_id, serving_deployment_id FROM deployment_target \
         WHERE source_ref = 'production' AND app_id IN ({marks})"
    );
    let mut q = sqlx::query_as::<_, (String, Option<String>)>(sqlx::AssertSqlSafe(serving_sql));
    for id in &ids {
        q = q.bind(*id);
    }
    for (app_id, serving_id) in q.fetch_all(pool).await? {
        serving.insert(app_id, serving_id);
    }
    let mut owners = std::collections::HashMap::new();
    let mut owner_ids: Vec<String> = apps
        .iter()
        .map(|app| app.user_id.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    owner_ids.sort();
    if !owner_ids.is_empty() {
        let owner_marks = in_placeholders(owner_ids.len());
        let owner_sql = format!("SELECT id, display FROM principal WHERE id IN ({owner_marks})");
        let mut q = sqlx::query_as::<_, (String, String)>(sqlx::AssertSqlSafe(owner_sql));
        for id in &owner_ids {
            q = q.bind(id);
        }
        for (id, display) in q.fetch_all(pool).await? {
            owners.insert(id.clone(), login_for(&display, &id));
        }
    }
    let mut last_deploy: std::collections::HashMap<String, (String, String, String)> =
        std::collections::HashMap::new();
    // One row per app: the latest deployment, picked by SQLite's window
    // function instead of loading the full unbounded deployment history.
    let deploy_sql = format!(
        "SELECT r.app_id, r.created_at, r.id, r.status FROM ( \
             SELECT t.app_id AS app_id, d.created_at AS created_at, d.id AS id, \
                    d.status AS status, ROW_NUMBER() OVER ( \
                        PARTITION BY t.app_id ORDER BY d.created_at DESC, d.id DESC \
                    ) AS rn \
             FROM target_deployment d \
             JOIN deployment_target t ON t.id = d.target_id \
             WHERE t.app_id IN ({marks}) \
         ) r WHERE r.rn = 1"
    );
    let mut q =
        sqlx::query_as::<_, (String, String, String, String)>(sqlx::AssertSqlSafe(deploy_sql));
    for id in &ids {
        q = q.bind(*id);
    }
    for (app_id, created_at, deploy_id, status) in q.fetch_all(pool).await? {
        last_deploy.insert(
            app_id,
            (
                created_at,
                deploy_id,
                deployment_status_word_str(&status).to_string(),
            ),
        );
    }
    Ok(apps
        .iter()
        .map(|app| {
            let last = last_deploy
                .get(&app.id)
                .map(|(at, id, status)| (at.as_str(), id.as_str(), status.as_str()));
            project_json(
                app,
                serving.get(&app.id).and_then(|id| id.as_deref()),
                owners.get(&app.user_id).map(String::as_str),
                last,
            )
        })
        .collect())
}
