//! `POST /api/v1/grants`: the service plane's short-lived project grants
//! (stack spec §4.3).
//!
//! A caller holding `instance:grants` (or `instance:admin`) on an instance
//! grant mints a project-scoped bearer for **its own principal**: TTL at
//! most 15 minutes (default 15), scopes capped at
//! [`Scope::MINTABLE_PROJECT_SCOPES`], never `project:sandbox`, with a
//! required human-meaningful label (for example `mcp:commit`). The bearer
//! is shown once, at mint; the mint is audited, and every later use is
//! audited by the mutation paths themselves.
//!
//! Scope ceiling (stack spec §4.3, "scopes are a subset of the caller's"):
//! the minting privilege *is* the delegation. The service principal holds
//! only `instance:*` scopes and no project scopes at all, so a literal
//! subset-of-held-scopes reading would make service grant issuance
//! impossible; instead a holder of `instance:grants`/`instance:admin` may
//! mint any mintable project scope — the ceiling is the mintable set
//! itself, which excludes `project:sandbox` and every `instance:*` scope
//! for every caller, admins included. A caller without the minting
//! privilege mints nothing, even for a project scope it holds itself.
//!
//! The caller's minting privilege is checked before the project lookup, so
//! a caller that cannot mint learns nothing about whether the project
//! exists; per-scope grantability is checked after, against the existing
//! row (a typo'd project id reads as not-found, not forbidden).
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use axum::{extract::State, routing::post, Extension, Json, Router};
use serde::{Deserialize, Serialize};

use crate::api_error::ApiError;
use crate::authority::{self, Access, NewGrant, Resource, Scope};
use crate::AppState;

use crate::service::limits::KeyRateLimiter;

/// Hard ceiling: 15 minutes (stack spec §4.3).
pub const MAX_GRANT_TTL_SECS: i64 = 900;
/// TTL when the caller names none.
pub const DEFAULT_GRANT_TTL_SECS: i64 = 900;
/// Max mint label length, in bytes.
pub const MAX_GRANT_LABEL_LEN: usize = 64;
/// Mint budget: minting creates credentials, so one principal may not mint
/// without bound on any one project. Same backstop shape as the OAuth token
/// endpoint (`TOKEN_LIMITER`) and the same principal+project split as the
/// commit-mutation and build-admission budgets: 60 mints a minute per
/// principal per project, 429 with `Retry-After` past it — so one service
/// principal fronting many projects (Outer) gets a full budget per
/// project. Attempts that never reach a validated project (no minting
/// privilege, malformed body, unknown project, unmintable scope) share one
/// per-principal fallback bucket at the same budget instead: inventing
/// project ids mints no new buckets, and successful multi-project minting
/// never spends the fallback. Once the fallback is spent, a non-spending
/// pre-check at the top of [`mint_grant`] answers 429 before validation,
/// the project lookup, and audit — a valid and an invented project answer
/// alike, and a flooding caller writes no further audit rows.
static GRANT_MINT_LIMITER: LazyLock<KeyRateLimiter> =
    LazyLock::new(|| KeyRateLimiter::with_budget(60, Duration::from_secs(60)));

/// Limiter key for the grant-mint budget: principal *and* project, the same
/// split as the commit-mutation and build-admission budgets. The project is
/// the validated app id (its row was just read), never the raw body value,
/// so one project mints one bucket no matter the spelling.
pub(crate) fn mint_limit_key(principal_id: &str, project_id: &str) -> String {
    format!("grant-mint:{principal_id}:{project_id}")
}

/// Limiter key for mint attempts that name no validated project: one bucket
/// per principal, so floods of invented ids stay bounded without growing
/// the limiter map (idle keys expire out of `KeyRateLimiter`'s capped map;
/// live keys are bounded by real principals, not attacker input).
fn mint_fallback_key(principal_id: &str) -> String {
    format!("grant-mint:{principal_id}")
}

/// `POST /api/v1/grants` body.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct MintGrantBody {
    /// Project the minted grant is scoped to.
    pub project_id: String,
    /// Project scopes for the minted grant: any of
    /// [`Scope::MINTABLE_PROJECT_SCOPES`] when the caller holds the
    /// minting privilege (`instance:grants`/`instance:admin`); see the
    /// module doc for the ceiling semantics. `project:sandbox` and every
    /// `instance:*` scope are never mintable.
    pub scopes: Vec<String>,
    /// Lifetime in seconds (default 900, capped at 900 and at the caller's
    /// remaining lifetime).
    #[serde(default)]
    pub ttl_secs: Option<i64>,
    /// Human-meaningful label for the audit trail (required, ≤ 64 bytes).
    pub label: String,
}

/// `POST /api/v1/grants` answer. The bearer travels here exactly once.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct MintedGrant {
    /// Grant row id (for revocation and audit joins).
    pub grant_id: String,
    /// The bearer. Only its SHA-256 digest is ever stored.
    pub bearer: String,
    /// When the minted grant stops authenticating (ISO-8601 UTC).
    pub expires_at: String,
}

/// Route table for this module. The parent merges it into the combined
/// `/api/v1` router; it carries no auth of its own — the runner's scoped-grant
/// middleware places [`Access`] in `Extension` before these run.
pub fn router() -> Router<AppState> {
    use crate::api::v1::V1RouteExt;
    Router::new().v1_route("/grants", post(mint_grant_handler))
}

/// OpenAPI surface of this module: REST paths plus the schemas they serve.
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(mint_grant_handler),
    components(schemas(MintGrantBody, MintedGrant))
)]
pub(super) struct GrantsApi;

async fn audit_mint(
    pool: &sqlx::SqlitePool,
    access: &Access,
    project_id: Option<&str>,
    scopes: &[Scope],
    outcome: &str,
) {
    if let Err(e) = authority::write_audit(
        pool,
        &authority::AuditEntry {
            actor_id: access.principal_id.clone(),
            grant_id: access.grant_id.clone(),
            action: "grant.mint".to_string(),
            project_id: project_id.map(str::to_string),
            target_id: None,
            sha: None,
            scopes: scopes.to_vec(),
            outcome: outcome.to_string(),
        },
    )
    .await
    {
        tracing::warn!(error = %format!("{e:#}"), "audit append failed");
    }
}

/// Whether the caller may mint `scope` on `project`: exactly what the
/// caller could do there itself, plus — for a holder of the instance
/// minting privilege — every mintable project scope (the minting privilege
/// is the delegation; the minted scopes stay inside
/// [`Scope::MINTABLE_PROJECT_SCOPES`] regardless).
fn grantable(access: &Access, scope: Scope, project: &str) -> bool {
    if access.allows(scope, Some(project), None) {
        return true;
    }
    let minter = matches!(access.resource, Resource::Instance)
        && (access.allows(Scope::InstanceGrants, None, None)
            || access.allows(Scope::InstanceAdmin, None, None));
    minter && Scope::MINTABLE_PROJECT_SCOPES.contains(&scope)
}

/// Denied mint: audit it (like the commit-mutation and build-admission
/// limiters audit their 429s), then spend the caller's per-principal
/// fallback budget. Past that budget the answer is 429 with `Retry-After`,
/// exactly like the mint budget. The boundary 429 is the last audit row a
/// flooding caller writes: past it the top-of-function pre-check refuses
/// before audit, so the audit log stays bounded per window.
async fn deny(
    state: &AppState,
    access: &Access,
    project_id: Option<&str>,
    scopes: &[Scope],
    error: ApiError,
) -> ApiError {
    audit_mint(&state.pool, access, project_id, scopes, "denied").await;
    if let Err(retry_after) =
        GRANT_MINT_LIMITER.decision(&mint_fallback_key(&access.principal_id), Instant::now())
    {
        return ApiError::rate_limited(retry_after.as_secs().max(1));
    }
    error
}

/// MCP/HTTP shared mutation: mint a short-lived project grant for the
/// caller's own principal.
pub async fn mint_grant(
    state: &AppState,
    access: &Access,
    body: MintGrantBody,
) -> Result<MintedGrant, ApiError> {
    // Spent-fallback fast path: a non-spending read, before validation, the
    // project lookup, and audit. A caller past its per-principal budget
    // costs no SELECT and no INSERT here, and a valid project answers
    // exactly like an invented one.
    if let Some(retry_after) =
        GRANT_MINT_LIMITER.exceeded(&mint_fallback_key(&access.principal_id), Instant::now())
    {
        return Err(ApiError::rate_limited(retry_after.as_secs().max(1)));
    }
    if !matches!(access.resource, Resource::Instance)
        || !access.allows(Scope::InstanceGrants, None, None)
    {
        return Err(deny(
            state,
            access,
            None,
            &[],
            ApiError::forbidden("minting grants requires the instance:grants scope"),
        )
        .await);
    }
    let project = body.project_id.trim().to_string();
    if project.is_empty() {
        return Err(deny(
            state,
            access,
            None,
            &[],
            ApiError::bad("projectId is required"),
        )
        .await);
    }
    let label = body.label.trim().to_string();
    if label.is_empty() || label.len() > MAX_GRANT_LABEL_LEN {
        return Err(deny(
            state,
            access,
            Some(&project),
            &[],
            ApiError::bad("label is required (at most 64 bytes)"),
        )
        .await);
    }
    if body.scopes.is_empty() {
        return Err(deny(
            state,
            access,
            Some(&project),
            &[],
            ApiError::bad("at least one scope is required"),
        )
        .await);
    }
    let mut scopes = Vec::with_capacity(body.scopes.len());
    for raw in &body.scopes {
        match Scope::parse(raw.trim()) {
            Some(scope) if Scope::MINTABLE_PROJECT_SCOPES.contains(&scope) => scopes.push(scope),
            _ => {
                return Err(deny(
                    state,
                    access,
                    Some(&project),
                    &[],
                    ApiError::bad(format!(
                        "scope `{raw}` is not mintable (one of: {})",
                        Scope::MINTABLE_PROJECT_SCOPES
                            .iter()
                            .map(|scope| scope.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )),
                )
                .await);
            }
        }
    }
    // The project must exist: a grant for a missing project authorizes
    // nothing, and minting one would only be a typo made durable.
    let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM app WHERE id = ?)")
        .bind(&project)
        .fetch_one(&state.pool)
        .await
        .map_err(|e| {
            tracing::warn!(error = %format!("{e:#}"), "grant mint: project lookup failed");
            ApiError::internal("internal error")
        })?;
    if !exists {
        return Err(deny(
            state,
            access,
            Some(&project),
            &scopes,
            ApiError::not_found("project not found"),
        )
        .await);
    }
    for scope in &scopes {
        if !grantable(access, *scope, &project) {
            return Err(deny(
                state,
                access,
                Some(&project),
                &scopes,
                ApiError::forbidden(
                    "grant mint is limited to scopes the caller holds on the project",
                ),
            )
            .await);
        }
    }
    let ttl = match body.ttl_secs {
        None => DEFAULT_GRANT_TTL_SECS,
        Some(ttl) if ttl > 0 => ttl.min(MAX_GRANT_TTL_SECS),
        _ => {
            return Err(deny(
                state,
                access,
                Some(&project),
                &scopes,
                ApiError::bad("ttlSecs must be positive"),
            )
            .await);
        }
    };
    // Never outlive the caller's own grant: a minted bearer that survives
    // its minter's revocation window would escape containment. Computed
    // before the project budget is spent, so a caller with no remaining
    // lifetime is refused instead of minting a dead-on-arrival grant.
    let ttl = match access
        .expires_at
        .as_deref()
        .and_then(crate::models::parse_time)
    {
        Some(caller_expires) => {
            let remaining = (caller_expires - chrono::Utc::now()).num_seconds();
            if remaining <= 0 {
                return Err(deny(
                    state,
                    access,
                    Some(&project),
                    &scopes,
                    ApiError::forbidden("the calling grant has expired"),
                )
                .await);
            }
            ttl.min(remaining)
        }
        None => ttl,
    };
    // Per-project budget on the validated project: its row was just read
    // and the caller may mint here, so this key can neither be invented
    // into existence nor shared across projects. 429 carries `Retry-After`,
    // as before — and, like the commit-mutation and build-admission
    // limiters, the refusal is audited.
    if let Err(retry_after) = GRANT_MINT_LIMITER.decision(
        &mint_limit_key(&access.principal_id, &project),
        Instant::now(),
    ) {
        audit_mint(&state.pool, access, Some(&project), &scopes, "denied").await;
        return Err(ApiError::rate_limited(retry_after.as_secs().max(1)));
    }
    let expires_at = (chrono::Utc::now() + chrono::Duration::seconds(ttl))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let mut tx = authority::begin_immediate(&state.pool).await.map_err(|e| {
        tracing::warn!(error = %format!("{e:#}"), "grant mint: transaction failed");
        ApiError::internal("internal error")
    })?;
    let minted = async {
        let (meta, bearer) = authority::grants::create_grant_with_origin(
            &mut *tx,
            &NewGrant {
                principal_id: access.principal_id.clone(),
                label: label.clone(),
                scopes: scopes.clone(),
                resource: Resource::Project {
                    project_id: project.clone(),
                },
                expires_at: Some(expires_at.clone()),
            },
            "derived",
        )
        .await?;
        authority::write_audit(
            &mut *tx,
            &authority::AuditEntry {
                actor_id: access.principal_id.clone(),
                grant_id: meta.id.clone(),
                action: "grant.mint".to_string(),
                project_id: Some(project.clone()),
                target_id: None,
                sha: None,
                scopes: scopes.clone(),
                outcome: "ok".to_string(),
            },
        )
        .await?;
        tx.commit().await?;
        anyhow::Result::<_>::Ok((meta, bearer))
    }
    .await
    .map_err(|e| {
        tracing::warn!(error = %format!("{e:#}"), "grant mint failed");
        ApiError::internal("internal error")
    })?;
    Ok(MintedGrant {
        grant_id: minted.0.id,
        bearer: minted.1,
        expires_at,
    })
}

#[utoipa::path(
    post,
    path = "/api/v1/grants",
    request_body = MintGrantBody,
    responses(
        (status = 201, description = "The minted grant (bearer shown once)", body = MintedGrant),
        (status = 429, description = "Per-principal-per-project mint budget spent; retry after `Retry-After`"),
    ),
    security(("grant" = []))
)]
async fn mint_grant_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Json(body): Json<MintGrantBody>,
) -> Result<(axum::http::StatusCode, Json<MintedGrant>), ApiError> {
    mint_grant(&state, &access, body)
        .await
        .map(|minted| (axum::http::StatusCode::CREATED, Json(minted)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tests::Harness;
    use crate::authority::grants::{self, NewGrant};
    use crate::models::new_id;

    async fn grant_access(
        pool: &sqlx::SqlitePool,
        principal_kind: &str,
        scopes: &[Scope],
        resource: Resource,
        expires_at: Option<String>,
    ) -> Access {
        let principal = new_id();
        authority::create_principal(pool, &principal, principal_kind, "test")
            .await
            .expect("seed principal");
        let (_, bearer) = grants::create_grant(
            pool,
            &NewGrant {
                principal_id: principal,
                label: "test".into(),
                scopes: scopes.to_vec(),
                resource,
                expires_at,
            },
        )
        .await
        .expect("mint grant");
        authority::authenticate(pool, &bearer)
            .await
            .expect("authenticate")
            .expect("grant authenticates")
    }

    fn instance(scopes: &[Scope]) -> (Vec<Scope>, Resource) {
        (scopes.to_vec(), Resource::Instance)
    }

    #[tokio::test]
    async fn mint_needs_the_minting_scope() {
        let harness = Harness::new().await;
        let app = harness.seed_app("mint-gate").await;
        // A project reader cannot mint, even for its own project.
        let reader = grant_access(
            &harness.state.pool,
            "operator",
            &[Scope::ProjectRead],
            Resource::Project {
                project_id: app.id.clone(),
            },
            None,
        )
        .await;
        let denied = mint_grant(
            &harness.state,
            &reader,
            MintGrantBody {
                project_id: app.id.clone(),
                scopes: vec!["project:read".to_string()],
                ttl_secs: None,
                label: "mcp:commit".to_string(),
            },
        )
        .await;
        assert!(matches!(denied, Err(ApiError::Forbidden(_))));
        harness.finish().await;
    }

    #[tokio::test]
    async fn service_mints_a_capped_project_grant() {
        let harness = Harness::new().await;
        let app = harness.seed_app("mint-ok").await;
        let (scopes, resource) = instance(Scope::SERVICE_INSTANCE_SCOPES);
        let service = grant_access(&harness.state.pool, "service", &scopes, resource, None).await;
        let minted = mint_grant(
            &harness.state,
            &service,
            MintGrantBody {
                project_id: app.id.clone(),
                scopes: vec!["project:deploy".to_string(), "project:read".to_string()],
                ttl_secs: Some(3600),
                label: "mcp:commit".to_string(),
            },
        )
        .await
        .expect("mint");
        // TTL caps at 15 minutes, and the bearer authenticates for the
        // project only.
        let minted_access = authority::authenticate(&harness.state.pool, &minted.bearer)
            .await
            .expect("db")
            .expect("minted grant authenticates");
        assert_eq!(minted_access.principal_id, service.principal_id);
        assert!(minted_access.allows(Scope::ProjectDeploy, Some(&app.id), None));
        assert!(!minted_access.allows(Scope::ProjectDeploy, Some("other"), None));
        assert!(!minted_access.allows(Scope::ProjectSandbox, Some(&app.id), None));
        let origin: String = sqlx::query_scalar("SELECT origin FROM `grant` WHERE id = ?")
            .bind(&minted.grant_id)
            .fetch_one(&harness.state.pool)
            .await
            .expect("grant origin");
        assert_eq!(origin, "derived");
        let expires = crate::models::parse_time(&minted.expires_at).expect("expires_at parses");
        let skew = (expires - chrono::Utc::now()).num_seconds();
        assert!(skew > 800 && skew <= 900, "ttl capped at 900s, got {skew}");
        harness.finish().await;
    }

    /// The scope ceiling is the mintable set, delegated by the minting
    /// privilege — not the caller's held project scopes. A service
    /// grant holding only `instance:grants` (no project scope at all)
    /// mints every mintable scope Outer needs, and even `instance:admin`
    /// cannot mint `project:sandbox` or any `instance:*` scope.
    #[tokio::test]
    async fn mint_ceiling_is_the_mintable_set_for_a_grants_holder() {
        let harness = Harness::new().await;
        let app = harness.seed_app("mint-ceiling").await;
        let minter = grant_access(
            &harness.state.pool,
            "service",
            &[Scope::InstanceGrants],
            Resource::Instance,
            None,
        )
        .await;
        for scope in Scope::MINTABLE_PROJECT_SCOPES {
            assert!(
                !minter.allows(*scope, Some(&app.id), None),
                "minter itself holds no project scopes"
            );
            mint_grant(
                &harness.state,
                &minter,
                MintGrantBody {
                    project_id: app.id.clone(),
                    scopes: vec![scope.as_str().to_string()],
                    ttl_secs: None,
                    label: "mcp:commit".to_string(),
                },
            )
            .await
            .unwrap_or_else(|_| panic!("mintable scope {} mints", scope.as_str()));
        }
        for bad in ["project:sandbox", "instance:audit", "instance:admin"] {
            let denied = mint_grant(
                &harness.state,
                &minter,
                MintGrantBody {
                    project_id: app.id.clone(),
                    scopes: vec![bad.to_string()],
                    ttl_secs: None,
                    label: "mcp:commit".to_string(),
                },
            )
            .await;
            assert!(
                matches!(denied, Err(ApiError::BadRequest(_))),
                "{bad} refused for a grants holder"
            );
        }
        let admin = grant_access(
            &harness.state.pool,
            "operator",
            &[Scope::InstanceAdmin],
            Resource::Instance,
            None,
        )
        .await;
        for bad in ["project:sandbox", "instance:grants"] {
            let denied = mint_grant(
                &harness.state,
                &admin,
                MintGrantBody {
                    project_id: app.id.clone(),
                    scopes: vec![bad.to_string()],
                    ttl_secs: None,
                    label: "mcp:commit".to_string(),
                },
            )
            .await;
            assert!(
                matches!(denied, Err(ApiError::BadRequest(_))),
                "{bad} refused even for instance:admin"
            );
        }
        harness.finish().await;
    }

    #[tokio::test]
    async fn mint_refuses_sandbox_unknown_and_wide_scopes() {
        let harness = Harness::new().await;
        let app = harness.seed_app("mint-no").await;
        let (scopes, resource) = instance(Scope::SERVICE_INSTANCE_SCOPES);
        let service = grant_access(&harness.state.pool, "service", &scopes, resource, None).await;
        for bad in [
            vec!["project:sandbox".to_string()],
            vec!["instance:admin".to_string()],
            vec!["project:teleport".to_string()],
        ] {
            let denied = mint_grant(
                &harness.state,
                &service,
                MintGrantBody {
                    project_id: app.id.clone(),
                    scopes: bad,
                    ttl_secs: None,
                    label: "mcp:commit".to_string(),
                },
            )
            .await;
            assert!(matches!(denied, Err(ApiError::BadRequest(_))));
        }
        // Missing label and missing project are refused, not defaulted.
        for body in [
            MintGrantBody {
                project_id: app.id.clone(),
                scopes: vec!["project:read".to_string()],
                ttl_secs: None,
                label: String::new(),
            },
            MintGrantBody {
                project_id: "   ".to_string(),
                scopes: vec!["project:read".to_string()],
                ttl_secs: None,
                label: "mcp:commit".to_string(),
            },
        ] {
            assert!(matches!(
                mint_grant(&harness.state, &service, body).await,
                Err(ApiError::BadRequest(_))
            ));
        }
        harness.finish().await;
    }

    #[tokio::test]
    async fn mint_never_outlives_the_caller() {
        let harness = Harness::new().await;
        let app = harness.seed_app("mint-cap").await;
        let caller_expires = (chrono::Utc::now() + chrono::Duration::seconds(60))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let (scopes, resource) = instance(Scope::SERVICE_INSTANCE_SCOPES);
        let short = grant_access(
            &harness.state.pool,
            "service",
            &scopes,
            resource,
            Some(caller_expires),
        )
        .await;
        let minted = mint_grant(
            &harness.state,
            &short,
            MintGrantBody {
                project_id: app.id.clone(),
                scopes: vec!["project:read".to_string()],
                ttl_secs: None,
                label: "mcp:commit".to_string(),
            },
        )
        .await
        .expect("mint");
        let expires = crate::models::parse_time(&minted.expires_at).expect("parses");
        assert!(
            (expires - chrono::Utc::now()).num_seconds() <= 60,
            "minted grant capped by the caller's remaining lifetime"
        );
        harness.finish().await;
    }

    /// A caller with no remaining lifetime mints nothing: the clamp is
    /// computed before the project budget is spent, so the refusal is 403
    /// instead of a dead-on-arrival grant — and the spent project budget
    /// stays untouched.
    #[tokio::test]
    async fn mint_refuses_an_expired_caller() {
        let harness = Harness::new().await;
        let app = harness.seed_app("mint-expired").await;
        let principal = new_id();
        authority::create_principal(&harness.state.pool, &principal, "service", "test")
            .await
            .expect("seed principal");
        let past = (chrono::Utc::now() - chrono::Duration::seconds(5))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let stale = Access {
            grant_id: "test".to_string(),
            principal_id: principal,
            scopes: Scope::SERVICE_INSTANCE_SCOPES.to_vec(),
            resource: Resource::Instance,
            expires_at: Some(past),
        };
        let body = MintGrantBody {
            project_id: app.id.clone(),
            scopes: vec!["project:read".to_string()],
            ttl_secs: None,
            label: "mcp:commit".to_string(),
        };
        let denied = mint_grant(&harness.state, &stale, body).await;
        assert!(
            matches!(denied, Err(ApiError::Forbidden(_))),
            "expired caller is refused: {denied:?}",
        );
        let grants: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM `grant` WHERE principal_id = ?")
            .bind(&stale.principal_id)
            .fetch_one(&harness.state.pool)
            .await
            .expect("grant rows");
        assert_eq!(grants, 0, "no dead-on-arrival grant is minted");
        harness.finish().await;
    }

    #[tokio::test]
    async fn mint_is_audited_and_project_contained() {
        let harness = Harness::new().await;
        let app = harness.seed_app("mint-audit").await;
        let other = harness.seed_app("mint-other").await;
        let (scopes, resource) = instance(Scope::SERVICE_INSTANCE_SCOPES);
        let service = grant_access(&harness.state.pool, "service", &scopes, resource, None).await;
        // Unknown project: 404, audited as denied.
        let missing = mint_grant(
            &harness.state,
            &service,
            MintGrantBody {
                project_id: "no-such-project".to_string(),
                scopes: vec!["project:read".to_string()],
                ttl_secs: None,
                label: "mcp:commit".to_string(),
            },
        )
        .await;
        assert!(matches!(missing, Err(ApiError::NotFound(_))));
        let minted = mint_grant(
            &harness.state,
            &service,
            MintGrantBody {
                project_id: app.id.clone(),
                scopes: vec!["project:read".to_string()],
                ttl_secs: None,
                label: "mcp:commit".to_string(),
            },
        )
        .await
        .expect("mint");
        // The minted grant reaches its own project and no other.
        let minted_access = authority::authenticate(&harness.state.pool, &minted.bearer)
            .await
            .expect("db")
            .expect("authenticates");
        assert!(minted_access.allows(Scope::ProjectRead, Some(&app.id), None));
        assert!(!minted_access.allows(Scope::ProjectRead, Some(&other.id), None));
        // Both the refusal and the mint left audit rows.
        let rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_log WHERE action = 'grant.mint' AND actor_id = ?",
        )
        .bind(&service.principal_id)
        .fetch_one(&harness.state.pool)
        .await
        .expect("audit rows");
        assert!(rows >= 2, "mint and denial audited, got {rows}");
        harness.finish().await;
    }

    async fn http(
        h: &Harness,
        method: &str,
        path: &str,
        bearer: Option<&str>,
        body: Option<serde_json::Value>,
    ) -> (axum::http::StatusCode, serde_json::Value) {
        use tower::ServiceExt as _;
        let mut builder = axum::http::Request::builder().method(method).uri(path);
        if let Some(token) = bearer {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        let body = match body {
            Some(value) => {
                builder = builder.header("content-type", "application/json");
                axum::body::Body::from(value.to_string())
            }
            None => axum::body::Body::empty(),
        };
        let res = h
            .router
            .clone()
            .oneshot(builder.body(body).expect("request"))
            .await
            .expect("router call");
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .expect("body");
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
        (status, value)
    }

    async fn service_bearer(pool: &sqlx::SqlitePool, scopes: &[Scope]) -> String {
        let principal = new_id();
        authority::create_principal(pool, &principal, "service", "test")
            .await
            .expect("seed service principal");
        let (_, bearer) = grants::create_grant(
            pool,
            &NewGrant {
                principal_id: principal,
                label: "test".into(),
                scopes: scopes.to_vec(),
                resource: Resource::Instance,
                expires_at: None,
            },
        )
        .await
        .expect("mint service grant");
        bearer
    }

    /// The grant plane over HTTP: mint (201), use on the own project
    /// (200), cross-project confinement (403), no re-minting (403),
    /// expiry (401), sandbox refusal (400), and the service's own
    /// ceiling — no instance:admin mint, no invites, no OIDC trust.
    #[tokio::test]
    async fn grants_plane_over_http() {
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let app_a = harness.seed_app("grant-a").await;
        let app_b = harness.seed_app("grant-b").await;
        let service = service_bearer(pool, Scope::SERVICE_INSTANCE_SCOPES).await;
        // Mint over HTTP: 201 with a single-use bearer.
        let (status, minted) = http(
            &harness,
            "POST",
            "/api/v1/grants",
            Some(&service),
            Some(serde_json::json!({
                "projectId": app_a.id,
                "scopes": ["project:read"],
                "ttlSecs": 60,
                "label": "mcp:commit",
            })),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::CREATED);
        let bearer = minted
            .get("bearer")
            .and_then(|v| v.as_str())
            .expect("minted bearer")
            .to_string();
        // The minted grant reads its own project and no other.
        let (status, _) = http(
            &harness,
            "GET",
            &format!("/api/v1/projects/{}", app_a.id),
            Some(&bearer),
            None,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let (status, _) = http(
            &harness,
            "GET",
            &format!("/api/v1/projects/{}", app_b.id),
            Some(&bearer),
            None,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN);
        // A project grant never mints, even for its own project.
        let (status, _) = http(
            &harness,
            "POST",
            "/api/v1/grants",
            Some(&bearer),
            Some(serde_json::json!({
                "projectId": app_a.id,
                "scopes": ["project:read"],
                "label": "mcp:commit",
            })),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN);
        // Sandbox and instance scopes are not mintable, even by the service.
        for scopes in [
            serde_json::json!(["project:sandbox"]),
            serde_json::json!(["instance:admin"]),
        ] {
            let (status, _) = http(
                &harness,
                "POST",
                "/api/v1/grants",
                Some(&service),
                Some(serde_json::json!({
                    "projectId": app_a.id,
                    "scopes": scopes,
                    "label": "mcp:commit",
                })),
            )
            .await;
            assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
        }
        // A service grant without the minting scope cannot mint.
        let narrow = service_bearer(pool, &[Scope::InstanceAudit]).await;
        let (status, _) = http(
            &harness,
            "POST",
            "/api/v1/grants",
            Some(&narrow),
            Some(serde_json::json!({
                "projectId": app_a.id,
                "scopes": ["project:read"],
                "label": "mcp:commit",
            })),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN);
        // An expired grant authenticates as nobody: 401, not 403.
        let past = (chrono::Utc::now() - chrono::Duration::hours(1))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let principal = new_id();
        authority::create_principal(pool, &principal, "service", "test")
            .await
            .expect("seed expired principal");
        let (_, stale) = grants::create_grant(
            pool,
            &NewGrant {
                principal_id: principal,
                label: "test".into(),
                scopes: vec![Scope::ProjectRead],
                resource: Resource::Project {
                    project_id: app_a.id.clone(),
                },
                expires_at: Some(past),
            },
        )
        .await
        .expect("mint expired grant");
        let (status, _) = http(
            &harness,
            "GET",
            &format!("/api/v1/projects/{}", app_a.id),
            Some(&stale),
            None,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::UNAUTHORIZED);
        // The service ceiling: no principals-by-proxy — invites and OIDC
        // trust both need instance:admin, which the service never holds.
        let (status, _) = http(
            &harness,
            "POST",
            "/api/v1/invites",
            Some(&service),
            Some(serde_json::json!({"scopes": ["project:read"]})),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN);
        let (status, _) = http(
            &harness,
            "POST",
            "/api/v1/oidc-trust",
            Some(&service),
            Some(serde_json::json!({
                "repository": "o/r",
                "scopes": ["project:read"],
                "type": "instance",
            })),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN);
        harness.finish().await;
    }

    /// The mint budget over HTTP: one principal mints 60 grants in a
    /// minute on one project, and the 61st is a 429 with `Retry-After` —
    /// same backstop shape as the OAuth token endpoint.
    #[tokio::test]
    async fn grant_mint_is_rate_limited_per_project_over_http() {
        use tower::ServiceExt as _;
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let app = harness.seed_app("mint-limit").await;
        let service = service_bearer(pool, Scope::SERVICE_INSTANCE_SCOPES).await;
        let mut limited = 0;
        for i in 0..65 {
            let res = harness
                .router
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri("/api/v1/grants")
                        .header("authorization", format!("Bearer {service}"))
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(
                            serde_json::json!({
                                "projectId": app.id,
                                "scopes": ["project:read"],
                                "label": format!("mcp:loop-{i}"),
                            })
                            .to_string(),
                        ))
                        .expect("request"),
                )
                .await
                .expect("router call");
            if res.status() == axum::http::StatusCode::TOO_MANY_REQUESTS {
                assert!(
                    res.headers().contains_key(axum::http::header::RETRY_AFTER),
                    "429 carries Retry-After"
                );
                limited += 1;
            } else {
                assert_eq!(res.status(), axum::http::StatusCode::CREATED);
            }
        }
        assert!(limited >= 1, "the 61st mint in a minute is refused");
        harness.finish().await;
    }

    /// The mint budget splits by principal *and* project (grants parity
    /// with the commit-mutation and build-admission budgets): one principal
    /// mints the full 60-grant budget on each of two projects, and the 61st
    /// mint on either project is a 429 — so one service principal fronting
    /// many projects (Outer) no longer 429s one project's handoff against
    /// another's.
    #[tokio::test]
    async fn grant_mint_budget_splits_per_project() {
        // Limiter keys split by project, the same shape as the commit and
        // build budgets.
        assert_eq!(mint_limit_key("p", "a"), mint_limit_key("p", "a"));
        assert_ne!(mint_limit_key("p", "a"), mint_limit_key("p", "b"));
        assert_ne!(mint_limit_key("p", "a"), mint_fallback_key("p"));
        let harness = Harness::new().await;
        let app_a = harness.seed_app("mint-split-a").await;
        let app_b = harness.seed_app("mint-split-b").await;
        let (scopes, resource) = instance(Scope::SERVICE_INSTANCE_SCOPES);
        let service = grant_access(&harness.state.pool, "service", &scopes, resource, None).await;
        let mint = |project_id: &str, i: usize| MintGrantBody {
            project_id: project_id.to_string(),
            scopes: vec!["project:read".to_string()],
            ttl_secs: None,
            label: format!("mcp:loop-{i}"),
        };
        for i in 0..60 {
            mint_grant(&harness.state, &service, mint(&app_a.id, i))
                .await
                .expect("full budget on project A");
            mint_grant(&harness.state, &service, mint(&app_b.id, i))
                .await
                .expect("full budget on project B");
        }
        for app in [&app_a, &app_b] {
            let limited = mint_grant(&harness.state, &service, mint(&app.id, 60)).await;
            assert!(
                matches!(limited, Err(ApiError::RateLimited { .. })),
                "the 61st mint on one project is refused: {limited:?}",
            );
        }
        harness.finish().await;
    }

    /// Attempts that never reach a validated project share one
    /// per-principal fallback bucket instead of minting per-id buckets:
    /// invented project ids, attempts the caller may never make, and
    /// unmintable (instance) scopes all stay bounded per principal.
    /// Successful multi-project minting never spends that bucket.
    /// Once it is spent, the pre-check answers 429 for a valid and an
    /// invented project alike, writing no further audit rows.
    #[tokio::test]
    async fn grant_mint_failures_share_a_per_principal_fallback() {
        let harness = Harness::new().await;
        let app = harness.seed_app("mint-fallback").await;
        let (scopes, resource) = instance(Scope::SERVICE_INSTANCE_SCOPES);
        let service = grant_access(&harness.state.pool, "service", &scopes, resource, None).await;
        // Invented ids never mint buckets: 60 distinct unknown projects read
        // 404, then the shared fallback budget answers 429.
        let mut limited = 0;
        for i in 0..65 {
            let denied = mint_grant(
                &harness.state,
                &service,
                MintGrantBody {
                    project_id: format!("no-such-project-{i}"),
                    scopes: vec!["project:read".to_string()],
                    ttl_secs: None,
                    label: "mcp:commit".to_string(),
                },
            )
            .await;
            match denied {
                Err(ApiError::NotFound(_)) => {}
                Err(ApiError::RateLimited { .. }) => limited += 1,
                other => panic!("invented project id reads 404 until bounded: {other:?}"),
            }
        }
        assert!(
            limited >= 1,
            "invented project ids stay bounded per principal"
        );
        // Past the fallback budget the pre-check refuses before the project
        // lookup and audit: a valid project answers exactly like an
        // invented one, and neither writes an audit row.
        let audits: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_log WHERE action = 'grant.mint' AND actor_id = ?",
        )
        .bind(&service.principal_id)
        .fetch_one(&harness.state.pool)
        .await
        .expect("audit rows");
        for project_id in [app.id.clone(), "no-such-project-precheck".to_string()] {
            let limited = mint_grant(
                &harness.state,
                &service,
                MintGrantBody {
                    project_id,
                    scopes: vec!["project:read".to_string()],
                    ttl_secs: None,
                    label: "mcp:commit".to_string(),
                },
            )
            .await;
            assert!(
                matches!(limited, Err(ApiError::RateLimited { .. })),
                "spent fallback refuses valid and invented projects alike: {limited:?}",
            );
        }
        let after: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_log WHERE action = 'grant.mint' AND actor_id = ?",
        )
        .bind(&service.principal_id)
        .fetch_one(&harness.state.pool)
        .await
        .expect("audit rows");
        assert_eq!(audits, after, "pre-check 429s write no audit row");
        // Attempts the caller may never make spend the same bucket: a
        // project reader without the minting scope reads 403, then 429.
        let reader = grant_access(
            &harness.state.pool,
            "operator",
            &[Scope::ProjectRead],
            Resource::Project {
                project_id: app.id.clone(),
            },
            None,
        )
        .await;
        let mut limited = 0;
        for _ in 0..65 {
            match mint_grant(
                &harness.state,
                &reader,
                MintGrantBody {
                    project_id: app.id.clone(),
                    scopes: vec!["project:read".to_string()],
                    ttl_secs: None,
                    label: "mcp:commit".to_string(),
                },
            )
            .await
            {
                Err(ApiError::Forbidden(_)) => {}
                Err(ApiError::RateLimited { .. }) => limited += 1,
                other => panic!("unprivileged mint reads 403 until bounded: {other:?}"),
            }
        }
        assert!(
            limited >= 1,
            "unauthorized mints stay bounded per principal"
        );
        harness.finish().await;
    }

    /// An instance-scoped mint names no single project, so it stays on the
    /// per-principal fallback bucket: 60 refusals, then 429.
    #[tokio::test]
    async fn grant_mint_instance_scope_stays_per_principal() {
        let harness = Harness::new().await;
        let app = harness.seed_app("mint-instance").await;
        let (scopes, resource) = instance(Scope::SERVICE_INSTANCE_SCOPES);
        let service = grant_access(&harness.state.pool, "service", &scopes, resource, None).await;
        let mut limited = 0;
        for _ in 0..65 {
            match mint_grant(
                &harness.state,
                &service,
                MintGrantBody {
                    project_id: app.id.clone(),
                    scopes: vec!["instance:admin".to_string()],
                    ttl_secs: None,
                    label: "mcp:commit".to_string(),
                },
            )
            .await
            {
                Err(ApiError::BadRequest(_)) => {}
                Err(ApiError::RateLimited { .. }) => limited += 1,
                other => panic!("instance scope is refused until bounded: {other:?}"),
            }
        }
        assert!(
            limited >= 1,
            "instance-scoped mints stay bounded per principal"
        );
        harness.finish().await;
    }

    /// Writers refuse the dead pairing: `create_grant` (and every other
    /// grant creation path through it) rejects `instance:*` scopes on a
    /// project resource instead of storing a privilege that authorizes
    /// nothing.
    #[tokio::test]
    async fn create_grant_refuses_instance_scopes_on_project_resources() {
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let principal = new_id();
        authority::create_principal(pool, &principal, "operator", "test")
            .await
            .expect("seed principal");
        for resource in [
            Resource::Project {
                project_id: "proj-a".to_string(),
            },
            Resource::Target {
                project_id: "proj-a".to_string(),
                target_id: "t-1".to_string(),
            },
        ] {
            let denied = grants::create_grant(
                pool,
                &NewGrant {
                    principal_id: principal.clone(),
                    label: "test".into(),
                    scopes: vec![Scope::InstanceProjects],
                    resource,
                    expires_at: None,
                },
            )
            .await;
            assert!(denied.is_err(), "instance scope on a scoped resource");
        }
        harness.finish().await;
    }
}
