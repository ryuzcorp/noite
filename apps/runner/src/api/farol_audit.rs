//! `GET /api/v1/audit`: the cursor-paged audit trail (stack spec §4.3).
//!
//! Rows are served exactly as stored — secret-free by construction (the
//! writers record who, what, where, and a fixed-word outcome, never a
//! bearer, key, datum, or caller message) — plus each row's `label`: the
//! label of the grant named by `grant_id`, resolved by a `LEFT JOIN` on
//! `grant` at read time (for a minted project grant, the label Outer
//! passed at mint, e.g. `mcp:commit`). Only the label is joined; the
//! grant's digest never leaves the database. Callers need
//! `instance:audit` (or `instance:admin`). The read itself is audited
//! (`audit.read`).

use axum::{
    extract::{Query, State},
    routing::get,
    Extension, Json, Router,
};
use serde::{Deserialize, Serialize};

use crate::api_error::ApiError;
use crate::authority::{self, Access, Resource, Scope};
use crate::AppState;

/// Default page size for `GET /api/v1/audit`.
const DEFAULT_LIMIT: u16 = 50;
/// Hard cap: one page never carries more than this many entries.
const MAX_LIMIT: u16 = 100;

/// One stored audit row, exactly as the writers left it.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AuditEntryView {
    /// Monotonic row id; the paging cursor.
    pub id: i64,
    /// When the row was written (ISO-8601 UTC).
    pub ts: String,
    /// Minting principal (empty for unauthenticated bootstrap rows).
    pub actor_id: String,
    /// Grant used (empty for admin-socket rows).
    pub grant_id: String,
    /// Label of the grant named by `grant_id`, when that grant row is
    /// known and labeled: for a minted project grant, the label passed
    /// at mint (e.g. `mcp:commit`); for the mint row itself, the minted
    /// grant's label. Omitted when the grant is unknown (deleted, or a
    /// non-grant id such as an OAuth client) or carries no label. Never
    /// a bearer or digest.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// What happened (`grant.mint`, `project.create`, …).
    pub action: String,
    /// Project the mutation acted on, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// Target the mutation acted on, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    /// Commit the mutation pinned, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha: Option<String>,
    /// Scopes the grant carried.
    pub scopes: Vec<String>,
    /// Fixed-word outcome (`ok`, `denied`, `failed`, `accepted`).
    pub outcome: String,
}

/// Keyset page of [`AuditEntryView`]: `next_cursor` carries the next page's
/// `cursor`, and is `None` when this page is the last one.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AuditPage {
    /// Entries in id order, at most the requested limit.
    pub entries: Vec<AuditEntryView>,
    /// Cursor for the next page, if more entries remain.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<i64>,
}

/// Query shape of `GET /api/v1/audit`.
#[derive(Debug, Clone, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(rename_all = "camelCase")]
pub struct AuditQuery {
    /// Last id of the previous page; absent/empty starts from the first
    /// entry. Must be a non-negative integer when present.
    #[serde(default)]
    #[param(required = false)]
    pub cursor: Option<String>,
    /// Max entries to return; defaults to 50, clamps to 1–100.
    #[serde(default)]
    #[param(required = false, minimum = 1, maximum = 100)]
    pub limit: Option<u16>,
    /// Narrow to one project. A value naming nothing reads as an empty
    /// page, never an error.
    #[serde(default)]
    #[param(required = false)]
    pub project: Option<String>,
}

/// v2 route table for this module. The parent merges it into the combined
/// `/api/v1` router; it carries no auth of its own — the runner's scoped-grant
/// middleware places [`Access`] in `Extension` before these run.
pub fn router() -> Router<AppState> {
    use super::farol::FarolRouteExt;
    Router::new().farol_route("/audit", get(audit_handler))
}

/// OpenAPI surface of this module: REST paths plus the schemas they serve.
#[derive(utoipa::OpenApi)]
#[openapi(paths(audit_handler), components(schemas(AuditEntryView, AuditPage)))]
pub(super) struct AuditApi;

/// MCP/HTTP shared read: cursor-paged audit rows, optionally narrowed to
/// one project. Scope first (403): a grant that cannot read the audit
/// learns nothing about its contents.
pub async fn read_audit(
    state: &AppState,
    access: &Access,
    query: AuditQuery,
) -> Result<AuditPage, ApiError> {
    if !matches!(access.resource, Resource::Instance)
        || !access.allows(Scope::InstanceAudit, None, None)
    {
        audit_read(&state.pool, access, query.project.as_deref(), "denied").await;
        return Err(ApiError::forbidden(
            "reading the audit trail requires the instance:audit scope",
        ));
    }
    let cursor: i64 = match query.cursor.as_deref().filter(|c| !c.is_empty()) {
        None => 0,
        Some(raw) => match raw.parse::<i64>() {
            Ok(n) if n >= 0 => n,
            _ => return Err(ApiError::bad("cursor must be a non-negative integer")),
        },
    };
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT) as i64;
    let project = query.project.as_deref().filter(|p| !p.is_empty());
    let rows: Vec<StoredAudit> = if let Some(project) = project {
        sqlx::query_as(
            "SELECT a.id, a.ts, a.actor_id, a.grant_id, g.label AS grant_label, a.action, \
             a.project_id, a.target_id, a.sha, a.scopes, a.outcome \
             FROM audit_log a LEFT JOIN grant g ON g.id = a.grant_id \
             WHERE a.id > ? AND a.project_id = ? ORDER BY a.id ASC LIMIT ?",
        )
        .bind(cursor)
        .bind(project)
        .bind(limit + 1)
        .fetch_all(&state.pool)
        .await
    } else {
        sqlx::query_as(
            "SELECT a.id, a.ts, a.actor_id, a.grant_id, g.label AS grant_label, a.action, \
             a.project_id, a.target_id, a.sha, a.scopes, a.outcome \
             FROM audit_log a LEFT JOIN grant g ON g.id = a.grant_id \
             WHERE a.id > ? ORDER BY a.id ASC LIMIT ?",
        )
        .bind(cursor)
        .bind(limit + 1)
        .fetch_all(&state.pool)
        .await
    }
    .map_err(|e| {
        tracing::warn!(error = %format!("{e:#}"), "audit read failed");
        ApiError::internal("internal error")
    })?;
    let has_more = rows.len() as i64 > limit;
    let mut entries: Vec<AuditEntryView> = rows
        .into_iter()
        .take(limit as usize)
        .map(AuditEntryView::from)
        .collect();
    // The read's own audit row lands after the page is cut, so a page never
    // contains its own read and a cursor never skips it.
    let next_cursor = has_more
        .then(|| entries.last().map(|entry| entry.id))
        .flatten();
    audit_read(&state.pool, access, project, "ok").await;
    // Re-sort defensively: the query already orders, this is the page
    // invariant in one place.
    entries.sort_by_key(|entry| entry.id);
    Ok(AuditPage {
        entries,
        next_cursor,
    })
}

async fn audit_read(
    pool: &sqlx::SqlitePool,
    access: &Access,
    project: Option<&str>,
    outcome: &str,
) {
    if let Err(e) = authority::write_audit(
        pool,
        &authority::AuditEntry {
            actor_id: access.principal_id.clone(),
            grant_id: access.grant_id.clone(),
            action: "audit.read".to_string(),
            project_id: project.map(str::to_string),
            target_id: None,
            sha: None,
            scopes: access.scopes.clone(),
            outcome: outcome.to_string(),
        },
    )
    .await
    {
        tracing::warn!(error = %format!("{e:#}"), "audit append failed");
    }
}

#[derive(Debug, sqlx::FromRow)]
struct StoredAudit {
    id: i64,
    ts: String,
    actor_id: String,
    grant_id: String,
    grant_label: Option<String>,
    action: String,
    project_id: Option<String>,
    target_id: Option<String>,
    sha: Option<String>,
    scopes: String,
    outcome: String,
}

impl From<StoredAudit> for AuditEntryView {
    fn from(row: StoredAudit) -> Self {
        let scopes: Vec<String> = serde_json::from_str(&row.scopes).unwrap_or_default();
        AuditEntryView {
            id: row.id,
            ts: row.ts,
            actor_id: row.actor_id,
            grant_id: row.grant_id,
            label: row.grant_label.filter(|s| !s.is_empty()),
            action: row.action,
            project_id: row.project_id.filter(|s| !s.is_empty()),
            target_id: row.target_id.filter(|s| !s.is_empty()),
            sha: row.sha.filter(|s| !s.is_empty()),
            scopes,
            outcome: row.outcome,
        }
    }
}

#[utoipa::path(
    get,
    path = "/api/v1/audit",
    params(AuditQuery),
    responses((status = 200, description = "Audit rows, id-paged", body = AuditPage)),
    security(("grant" = []))
)]
async fn audit_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Query(query): Query<AuditQuery>,
) -> Result<Json<AuditPage>, ApiError> {
    read_audit(&state, &access, query).await.map(Json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tests::Harness;
    use crate::authority::grants::{self, NewGrant};
    use crate::authority::Resource;
    use crate::models::new_id;

    async fn grant_access(pool: &sqlx::SqlitePool, scopes: &[Scope], resource: Resource) -> Access {
        let principal = new_id();
        authority::create_principal(pool, &principal, "operator", "test")
            .await
            .expect("seed principal");
        let (_, bearer) = grants::create_grant(
            pool,
            &NewGrant {
                principal_id: principal,
                label: "test".into(),
                scopes: scopes.to_vec(),
                resource,
                expires_at: None,
            },
        )
        .await
        .expect("mint grant");
        authority::authenticate(pool, &bearer)
            .await
            .expect("authenticate")
            .expect("grant authenticates")
    }

    /// Seed audit rows through the real writers, the way production rows
    /// land (secret-free by construction).
    async fn seed_rows(pool: &sqlx::SqlitePool, actor: &str, grant: &str, n: i64) {
        for i in 0..n {
            authority::write_audit(
                pool,
                &authority::AuditEntry {
                    actor_id: actor.to_string(),
                    grant_id: grant.to_string(),
                    action: "project.create".to_string(),
                    project_id: Some(format!("proj-{i}")),
                    target_id: None,
                    sha: None,
                    scopes: vec![Scope::InstanceProjects],
                    outcome: "ok".to_string(),
                },
            )
            .await
            .expect("seed audit");
        }
    }

    #[tokio::test]
    async fn audit_read_needs_the_audit_scope() {
        let harness = Harness::new().await;
        let reader = grant_access(
            &harness.state.pool,
            &[Scope::ProjectRead],
            Resource::Instance,
        )
        .await;
        let denied = read_audit(&harness.state, &reader, AuditQuery::default()).await;
        assert!(matches!(denied, Err(ApiError::Forbidden(_))));
        harness.finish().await;
    }

    /// The resource half of the gate: even a grant carrying
    /// `instance:audit` reads nothing when it is project-scoped — the
    /// audit trail is the service/admin plane only.
    #[tokio::test]
    async fn audit_read_needs_instance_resource_even_with_scope() {
        let harness = Harness::new().await;
        let app = harness.seed_app("audit-resource").await;
        let project_grant = Access {
            grant_id: "g-project".to_string(),
            principal_id: new_id(),
            scopes: vec![Scope::InstanceAudit],
            resource: Resource::Project {
                project_id: app.id.clone(),
            },
            expires_at: None,
        };
        let denied = read_audit(&harness.state, &project_grant, AuditQuery::default()).await;
        assert!(matches!(denied, Err(ApiError::Forbidden(_))));
        harness.finish().await;
    }

    /// `GET /api/v1/audit` exposes the label of the grant each row names:
    /// the mint row carries the minted grant's label, and a later
    /// project action made with that grant carries the same label, so
    /// Outer can attribute every action to the operation it minted for.
    /// Unknown grants and unlabeled grants omit `label`, and neither
    /// the bearer nor its digest ever appears.
    #[tokio::test]
    async fn audit_entries_carry_the_grant_label_without_secrets() {
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let app = harness.seed_app("audit-label").await;
        let (scopes, resource) = (Scope::SERVICE_INSTANCE_SCOPES.to_vec(), Resource::Instance);
        let service = grant_access(pool, &scopes, resource).await;
        let minted = crate::api::farol_grants::mint_grant(
            &harness.state,
            &service,
            crate::api::farol_grants::MintGrantBody {
                project_id: app.id.clone(),
                scopes: vec!["project:read".to_string()],
                ttl_secs: None,
                label: "mcp:commit".to_string(),
            },
        )
        .await
        .expect("mint");
        // A project action with the minted grant, written the way the
        // mutation paths write it (actor/grant/scopes from `Access`).
        let minted_access = authority::authenticate(pool, &minted.bearer)
            .await
            .expect("db")
            .expect("minted grant authenticates");
        authority::write_audit(
            pool,
            &authority::AuditEntry {
                actor_id: minted_access.principal_id.clone(),
                grant_id: minted_access.grant_id.clone(),
                action: "commit.create".to_string(),
                project_id: Some(app.id.clone()),
                target_id: None,
                sha: None,
                scopes: minted_access.scopes.clone(),
                outcome: "ok".to_string(),
            },
        )
        .await
        .expect("seed project action");
        // Rows naming no real grant, and a real grant with no label.
        seed_rows(pool, "op-1", "g-unknown", 1).await;
        let principal = new_id();
        authority::create_principal(pool, &principal, "operator", "test")
            .await
            .expect("seed principal");
        let (unlabeled_meta, _) = grants::create_grant(
            pool,
            &NewGrant {
                principal_id: principal,
                label: String::new(),
                scopes: vec![Scope::ProjectRead],
                resource: Resource::Project {
                    project_id: app.id.clone(),
                },
                expires_at: None,
            },
        )
        .await
        .expect("mint unlabeled grant");
        authority::write_audit(
            pool,
            &authority::AuditEntry {
                actor_id: "op-1".to_string(),
                grant_id: unlabeled_meta.id.clone(),
                action: "project.read".to_string(),
                project_id: Some(app.id.clone()),
                target_id: None,
                sha: None,
                scopes: vec![Scope::ProjectRead],
                outcome: "ok".to_string(),
            },
        )
        .await
        .expect("seed unlabeled action");
        let page = read_audit(
            &harness.state,
            &service,
            AuditQuery {
                project: Some(app.id.clone()),
                ..Default::default()
            },
        )
        .await
        .expect("reads");
        let mint_row = page
            .entries
            .iter()
            .find(|e| e.action == "grant.mint" && e.outcome == "ok")
            .expect("mint row");
        assert_eq!(mint_row.grant_id, minted.grant_id);
        assert_eq!(mint_row.label.as_deref(), Some("mcp:commit"));
        let action_row = page
            .entries
            .iter()
            .find(|e| e.action == "commit.create")
            .expect("project action row");
        assert_eq!(action_row.label.as_deref(), Some("mcp:commit"));
        let unlabeled_row = page
            .entries
            .iter()
            .find(|e| e.grant_id == unlabeled_meta.id)
            .expect("unlabeled row");
        assert_eq!(unlabeled_row.label, None);
        let text = serde_json::to_string(&page).expect("serializes");
        assert!(!text.contains(&minted.bearer), "audit leaks the bearer");
        assert!(
            !text.contains(&authority::bearer_digest(&minted.bearer)),
            "audit leaks the token digest"
        );
        // The unknown-grant row (unfiltered) omits `label` entirely.
        let all = read_audit(&harness.state, &service, AuditQuery::default())
            .await
            .expect("reads all");
        let unknown = all
            .entries
            .iter()
            .find(|e| e.grant_id == "g-unknown")
            .expect("unknown-grant row");
        assert_eq!(unknown.label, None);
        let unknown_json = serde_json::to_value(unknown).expect("serializes");
        assert!(
            unknown_json.get("label").is_none(),
            "label omitted, not empty"
        );
        harness.finish().await;
    }

    #[tokio::test]
    async fn audit_pages_by_cursor_and_filters_by_project() {
        let harness = Harness::new().await;
        let auditor = grant_access(
            &harness.state.pool,
            &[Scope::InstanceAudit],
            Resource::Instance,
        )
        .await;
        // Unauthorized projects read as empty, never as an error.
        let empty = read_audit(
            &harness.state,
            &auditor,
            AuditQuery {
                project: Some("no-such-project".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("reads");
        // The read itself audited, but under no project — the filter stays
        // empty.
        assert!(empty.entries.is_empty());
        assert_eq!(empty.next_cursor, None);
        // 70 seeded rows + the 1 audit.read for the empty page above.
        seed_rows(&harness.state.pool, "op-1", "g-1", 70).await;
        let first = read_audit(&harness.state, &auditor, AuditQuery::default())
            .await
            .expect("reads");
        assert_eq!(first.entries.len(), 50);
        let cursor = first.next_cursor.expect("more pages");
        let second = read_audit(
            &harness.state,
            &auditor,
            AuditQuery {
                cursor: Some(cursor.to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("reads");
        assert!(!second.entries.is_empty());
        assert!(second.entries.iter().all(|entry| entry.id > cursor));
        // Every served row is secret-free: no bearer-shaped value anywhere.
        for entry in first.entries.iter().chain(second.entries.iter()) {
            let text = serde_json::to_string(entry).expect("serializes");
            assert!(!text.contains("nt_"), "audit row leaks a bearer: {text}");
        }
        // Project filter narrows; other projects' rows stay out.
        let filtered = read_audit(
            &harness.state,
            &auditor,
            AuditQuery {
                project: Some("proj-3".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("reads");
        assert!(!filtered.entries.is_empty());
        assert!(filtered
            .entries
            .iter()
            .all(|entry| entry.project_id.as_deref() == Some("proj-3")));
        harness.finish().await;
    }

    async fn http(
        h: &Harness,
        path: &str,
        bearer: Option<&str>,
    ) -> (axum::http::StatusCode, serde_json::Value) {
        use tower::ServiceExt as _;
        let mut builder = axum::http::Request::builder().method("GET").uri(path);
        if let Some(token) = bearer {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        let res = h
            .router
            .clone()
            .oneshot(builder.body(axum::body::Body::empty()).expect("request"))
            .await
            .expect("router call");
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .expect("body");
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
        (status, value)
    }

    /// The audit trail over HTTP: the service reads it (200), paging
    /// cursors advance, the project filter narrows, every served row is
    /// secret-free, and anything without `instance:audit` gets 403 (401
    /// with no bearer at all).
    #[tokio::test]
    async fn audit_plane_over_http() {
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let principal = new_id();
        authority::create_principal(pool, &principal, "service", "test")
            .await
            .expect("seed service principal");
        let (_, service) = grants::create_grant(
            pool,
            &NewGrant {
                principal_id: principal,
                label: "test".into(),
                scopes: Scope::SERVICE_INSTANCE_SCOPES.to_vec(),
                resource: Resource::Instance,
                expires_at: None,
            },
        )
        .await
        .expect("mint service grant");
        // Leave rows through the real writers: two audited mints and the
        // audited reads below.
        let app = harness.seed_app("audit-http").await;
        for label in ["mcp:commit", "mcp:ship"] {
            crate::api::farol_grants::mint_grant(
                &harness.state,
                &authority::authenticate(pool, &service)
                    .await
                    .expect("db")
                    .expect("service authenticates"),
                crate::api::farol_grants::MintGrantBody {
                    project_id: app.id.clone(),
                    scopes: vec!["project:read".to_string()],
                    ttl_secs: None,
                    label: label.to_string(),
                },
            )
            .await
            .expect("mint");
        }
        let (status, first) = http(&harness, "/api/v1/audit?limit=1", Some(&service)).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert_eq!(
            first
                .get("entries")
                .and_then(|v| v.as_array())
                .map(|v| v.len()),
            Some(1)
        );
        let cursor = first
            .get("nextCursor")
            .and_then(|v| v.as_i64())
            .expect("more rows remain");
        let (status, second) = http(
            &harness,
            &format!("/api/v1/audit?cursor={cursor}"),
            Some(&service),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let second_entries = second
            .get("entries")
            .and_then(|v| v.as_array())
            .expect("entries");
        assert!(!second_entries.is_empty());
        assert!(second_entries
            .iter()
            .all(|e| e.get("id").and_then(|v| v.as_i64()).unwrap_or(0) > cursor));
        // Served rows are secret-free: fixed vocabulary, no bearer-shaped
        // values, no bearer/token/secret keys.
        for entry in second_entries {
            let text = serde_json::to_string(entry).expect("serializes");
            assert!(!text.contains("nt_"), "audit row leaks a bearer: {text}");
            let keys: Vec<&str> = entry
                .as_object()
                .map(|o| o.keys().map(String::as_str).collect())
                .unwrap_or_default();
            for forbidden in ["bearer", "token", "secret", "ciphertext"] {
                assert!(!keys.contains(&forbidden), "audit row carries {forbidden}");
            }
        }
        // The project filter narrows to the project's own mints.
        let (status, filtered) = http(
            &harness,
            &format!("/api/v1/audit?project={}", app.id),
            Some(&service),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let filtered_entries = filtered
            .get("entries")
            .and_then(|v| v.as_array())
            .expect("entries");
        assert!(!filtered_entries.is_empty());
        assert!(filtered_entries
            .iter()
            .all(|e| { e.get("projectId").and_then(|v| v.as_str()) == Some(app.id.as_str()) }));
        // The mint rows carry the labels Outer passed at mint.
        let mint_labels: Vec<&str> = filtered_entries
            .iter()
            .filter(|e| e.get("action").and_then(|v| v.as_str()) == Some("grant.mint"))
            .filter_map(|e| e.get("label").and_then(|v| v.as_str()))
            .collect();
        assert!(mint_labels.contains(&"mcp:commit"), "{mint_labels:?}");
        assert!(mint_labels.contains(&"mcp:ship"), "{mint_labels:?}");
        // A grant without the audit scope learns nothing; no bearer is 401.
        let narrow_principal = new_id();
        authority::create_principal(pool, &narrow_principal, "service", "test")
            .await
            .expect("seed narrow principal");
        let (_, narrow) = grants::create_grant(
            pool,
            &NewGrant {
                principal_id: narrow_principal,
                label: "test".into(),
                scopes: vec![Scope::InstanceProjects],
                resource: Resource::Instance,
                expires_at: None,
            },
        )
        .await
        .expect("mint narrow grant");
        let (status, _) = http(&harness, "/api/v1/audit", Some(&narrow)).await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN);
        let (status, _) = http(&harness, "/api/v1/audit", None).await;
        assert_eq!(status, axum::http::StatusCode::UNAUTHORIZED);
        harness.finish().await;
    }
}
