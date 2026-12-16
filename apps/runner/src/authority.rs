//! Runner-native identity, grants & audit (SPEC-V2 §§4.1–4.2).
//!
//! The runner is the sole authority for identity: a bearer presented on the
//! public API authenticates here, synchronously against runner.sqlite, on
//! every request — including offline. Bearers are opaque random strings;
//! only their SHA-256 digest is stored, so a database or bucket snapshot is
//! not a credential dump.
//!
//! [`Scope`] is the closed least-privilege vocabulary, [`Resource`] the
//! typed instance/project/target restriction, and [`Access::allows`] the one
//! policy every route and MCP tool checks. Grants never widen: a
//! project-scoped grant authorizes only its project, a target-scoped grant
//! only its target. Multi-statement mutations (approval redemption) run in
//! one transaction; [`write_audit`] records every mutation without secrets.

pub mod admin;
pub mod approve;
pub mod audit;
pub mod grants;
pub mod oauth;
pub mod oidc;
pub mod passkey;
pub mod session;
pub mod webauthn;

pub use admin::{launch_admin_socket, run_admin};
pub use approve::{
    consume_approval, consume_approval_for_challenge, peek_approval_resource_for_challenge,
    ConsumeError,
};
#[cfg(test)]
pub use approve::{create_approval, NewApproval};
pub use audit::{write_audit, write_audit_with_extra_scopes, AuditEntry};
pub use grants::{
    create_entitlement, create_grant, get_grant, held_access, held_refresh_access,
    is_project_token, list_grants, mark_project_token, project_token_ids, revoke_grant,
    revoke_grant_by_digest, revoke_grant_match, revoke_principal_grants, GrantMeta, NewEntitlement,
    NewGrant, RevokeResolution,
};
pub use passkey::{
    credential_for_auth, encode_cred_id, list_credentials, record_assertion, record_user_handle,
    register_credential, remove_all_credentials, remove_credential, NewCredential, RegisterError,
};
// Slice-2 seam types (`ChallengeView`, `PrincipalInfo`, `SessionInfo`,
// `TokenView`, `live_grants_for_principal`, …) stay path-addressable through
// the `passkey`/`session` modules above; only names used outside `authority`
// today are re-exported here.
pub use session::{
    consume_challenge, consume_token, create_challenge, create_session, disable_principal,
    enable_principal, load_session, mint_token, peek_challenge, peek_token, principal_info,
    revoke_principal_sessions, revoke_session, ChallengeError, ChallengeKind, TokenError,
    TokenKind, TokenView, ENROLL_TTL_SECS, INVITE_TTL_SECS, RECOVER_TTL_SECS,
    SESSION_ABSOLUTE_SECS, SESSION_COOKIE,
};

use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use crate::models::now_iso;

/// The closed least-privilege scope vocabulary (SPEC-V2 §4.2, stack spec
/// §4.3). Scopes never imply each other: holding `project:deploy` does not
/// grant `project:read`. The one wildcard is [`Scope::InstanceAdmin`] on an
/// instance-scoped grant (see [`Access::allows`]): it still implies every
/// scope after the service-principal slices below landed.
///
/// The `instance:*` family (except `instance:admin`) is the closed
/// service-principal set: each names exactly one instance-level operation
/// (`projects` create/delete/labels, `limits`, `state`, `domains`, `usage`,
/// `grants` minting, `audit` reads). They match exactly, only on
/// instance-scoped grants — a project-scoped grant carrying one authorizes
/// nothing — and they never imply each other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scope {
    ProjectRead,
    ProjectPreview,
    ProjectReplay,
    ProjectDeploy,
    ProjectDataRead,
    ProjectDataWrite,
    /// Opt-in interactive workspace access (SPEC-V2 §8.2). Never implied by
    /// `preview`, `replay`, `deploy`, or any other scope: `allows` matches
    /// exactly, so a grant carries this only when minted with it. Never
    /// mintable for or held by a `service` principal.
    ProjectSandbox,
    InstanceAdmin,
    /// Project lifecycle: create, delete, and label projects (`POST`/`DELETE
    /// `/api/v1/projects`, label patches). Held by the service principal.
    InstanceProjects,
    /// Per-project limit overrides (`PUT …/limits`).
    InstanceLimits,
    /// Project lifecycle state (`PUT …/state`). Consumed by the hosted-state
    /// slice; defined here so the vocabulary stays in one place.
    InstanceState,
    /// Custom-domain claims (`POST`/`DELETE …/domains`).
    InstanceDomains,
    /// Usage metering reads (`GET /api/v1/usage`).
    InstanceUsage,
    /// Minting short-lived project-scoped grants (`POST /api/v1/grants`).
    InstanceGrants,
    /// Reading the audit trail (`GET /api/v1/audit`).
    InstanceAudit,
}

impl Scope {
    /// The wire name stored in `grant.scopes` JSON.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ProjectRead => "project:read",
            Self::ProjectPreview => "project:preview",
            Self::ProjectReplay => "project:replay",
            Self::ProjectDeploy => "project:deploy",
            Self::ProjectDataRead => "project:data:read",
            Self::ProjectDataWrite => "project:data:write",
            Self::ProjectSandbox => "project:sandbox",
            Self::InstanceAdmin => "instance:admin",
            Self::InstanceProjects => "instance:projects",
            Self::InstanceLimits => "instance:limits",
            Self::InstanceState => "instance:state",
            Self::InstanceDomains => "instance:domains",
            Self::InstanceUsage => "instance:usage",
            Self::InstanceGrants => "instance:grants",
            Self::InstanceAudit => "instance:audit",
        }
    }

    /// Parse a wire name. Unknown names are rejected, never defaulted.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "project:read" => Some(Self::ProjectRead),
            "project:preview" => Some(Self::ProjectPreview),
            "project:replay" => Some(Self::ProjectReplay),
            "project:deploy" => Some(Self::ProjectDeploy),
            "project:data:read" => Some(Self::ProjectDataRead),
            "project:data:write" => Some(Self::ProjectDataWrite),
            "project:sandbox" => Some(Self::ProjectSandbox),
            "instance:admin" => Some(Self::InstanceAdmin),
            "instance:projects" => Some(Self::InstanceProjects),
            "instance:limits" => Some(Self::InstanceLimits),
            "instance:state" => Some(Self::InstanceState),
            "instance:domains" => Some(Self::InstanceDomains),
            "instance:usage" => Some(Self::InstanceUsage),
            "instance:grants" => Some(Self::InstanceGrants),
            "instance:audit" => Some(Self::InstanceAudit),
            _ => None,
        }
    }

    /// Every valid wire name, for CLI parsing errors and listings.
    pub const ALL: &[&str] = &[
        "project:read",
        "project:preview",
        "project:replay",
        "project:deploy",
        "project:data:read",
        "project:data:write",
        "project:sandbox",
        "instance:admin",
        "instance:projects",
        "instance:limits",
        "instance:state",
        "instance:domains",
        "instance:usage",
        "instance:grants",
        "instance:audit",
    ];

    /// Whether this is an `instance:*` scope. The whole family (including
    /// `instance:admin`) lives on instance-scoped grants only: a
    /// project/target grant carrying one authorizes nothing (see
    /// [`Access::allows`]), and `create_grant` refuses to mint such rows.
    pub fn is_instance(&self) -> bool {
        matches!(
            self,
            Self::InstanceAdmin
                | Self::InstanceProjects
                | Self::InstanceLimits
                | Self::InstanceState
                | Self::InstanceDomains
                | Self::InstanceUsage
                | Self::InstanceGrants
                | Self::InstanceAudit
        )
    }

    /// The closed set a `service` principal's instance grant may carry
    /// (stack spec §4.3): project lifecycle, quotas, state, ingress,
    /// metering, grant minting, and audit reads. Never `instance:admin`,
    /// never `project:sandbox` (enforced in `admin.rs` and at mint time).
    pub const SERVICE_INSTANCE_SCOPES: &[Scope] = &[
        Scope::InstanceProjects,
        Scope::InstanceLimits,
        Scope::InstanceState,
        Scope::InstanceDomains,
        Scope::InstanceUsage,
        Scope::InstanceGrants,
        Scope::InstanceAudit,
    ];

    /// Project scopes a minted grant may carry: the readable/runnable set.
    /// `project:sandbox` is never mintable through `POST /api/v1/grants`.
    pub const MINTABLE_PROJECT_SCOPES: &[Scope] = &[
        Scope::ProjectRead,
        Scope::ProjectPreview,
        Scope::ProjectReplay,
        Scope::ProjectDeploy,
        Scope::ProjectDataRead,
        Scope::ProjectDataWrite,
    ];
}

/// What a grant is restricted to. Typed so a target grant structurally
/// cannot widen: it names its project and target, and [`Access::allows`]
/// refuses anything outside them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resource {
    Instance,
    Project {
        project_id: String,
    },
    Target {
        project_id: String,
        target_id: String,
    },
}

impl Resource {
    /// The `(resource_type, project_id, target_id)` triple stored on the row.
    pub(crate) fn parts(&self) -> (&'static str, Option<&str>, Option<&str>) {
        match self {
            Self::Instance => ("instance", None, None),
            Self::Project { project_id } => ("project", Some(project_id), None),
            Self::Target {
                project_id,
                target_id,
            } => ("target", Some(project_id), Some(target_id)),
        }
    }

    pub(crate) fn read(
        resource_type: &str,
        project_id: Option<String>,
        target_id: Option<String>,
    ) -> Option<Self> {
        match resource_type {
            "instance" => Some(Self::Instance),
            "project" => project_id.map(|project_id| Self::Project { project_id }),
            "target" => match (project_id, target_id) {
                (Some(project_id), Some(target_id)) => Some(Self::Target {
                    project_id,
                    target_id,
                }),
                _ => None,
            },
            _ => None,
        }
    }
}

/// What an authenticated bearer may do: the grant's scopes plus its
/// resource restriction, plus the grant's own expiry (so a mint capped at
/// "the caller's expiry" can read it without a second lookup). Built only
/// by [`authenticate`].
#[derive(Debug, Clone)]
pub struct Access {
    pub grant_id: String,
    pub principal_id: String,
    pub scopes: Vec<Scope>,
    pub resource: Resource,
    /// The granting row's `expires_at` (`None` = never expires).
    pub expires_at: Option<String>,
}

impl Access {
    /// The one authorization policy. Exact-scope match plus resource
    /// containment, with a single wildcard: `instance:admin` on an
    /// instance-scoped grant allows everything. An `instance:*` scope on a
    /// project/target grant authorizes nothing — the service plane is a
    /// separate privilege from project membership, so a project grant that
    /// somehow carries `instance:projects` still cannot manage projects.
    /// A project grant requires its own `project_id`, for any target
    /// inside it. A target grant never widens: it requires both its own
    /// `project_id` and its own `target_id` — a missing `project_id` does
    /// not skip the project boundary.
    pub fn allows(&self, scope: Scope, project_id: Option<&str>, target_id: Option<&str>) -> bool {
        if self.scopes.contains(&Scope::InstanceAdmin)
            && matches!(self.resource, Resource::Instance)
        {
            return true;
        }
        if !self.scopes.contains(&scope) {
            return false;
        }
        if scope.is_instance() && !matches!(self.resource, Resource::Instance) {
            return false;
        }
        match &self.resource {
            Resource::Instance => true,
            Resource::Project { project_id: own } => project_id == Some(own.as_str()),
            Resource::Target {
                project_id: own_project,
                target_id: own_target,
            } => target_id == Some(own_target.as_str()) && project_id == Some(own_project.as_str()),
        }
    }
}

/// Lowercase hex SHA-256 of a bearer: the only form ever stored. Public so
/// route slices that mint their own non-grant tokens (preview cookies, …)
/// digest them the same way.
pub fn bearer_digest(bearer: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bearer.as_bytes());
    let bytes = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// A fresh opaque bearer. 256 bits of randomness, `nt_`-prefixed so leaked
/// values are recognizable in logs without being searchable secrets.
pub fn mint_bearer() -> String {
    let bytes: [u8; 32] = rand::random();
    let mut out = String::with_capacity(67);
    out.push_str("nt_");
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// The deterministic JSON stored in `grant.scopes` / `approval.scopes`.
/// Built by hand: scope names are fixed strings, so serialization cannot
/// fail and needs no error type.
pub(crate) fn scopes_json(scopes: &[Scope]) -> String {
    let mut out = String::from("[");
    for (i, scope) in scopes.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push('"');
        out.push_str(scope.as_str());
        out.push('"');
    }
    out.push(']');
    out
}

pub(crate) fn parse_scopes(json: &str) -> Vec<Scope> {
    serde_json::from_str::<Vec<String>>(json)
        .unwrap_or_default()
        .iter()
        .filter_map(|s| Scope::parse(s))
        .collect()
}

type StoredGrant = (
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// Authenticate one bearer against runner.sqlite, synchronously: unknown,
/// revoked, expired, and disabled-principal bearers all read as `None`.
/// `Err` is a database failure only, never a credential verdict.
pub async fn authenticate(pool: &SqlitePool, bearer: &str) -> Result<Option<Access>, sqlx::Error> {
    let token = bearer.trim();
    let token = token.strip_prefix("Bearer ").unwrap_or(token);
    if token.is_empty() {
        return Ok(None);
    }
    let digest = bearer_digest(token);
    let now = now_iso();
    let row: Option<StoredGrant> = sqlx::query_as(
        "SELECT g.id, g.principal_id, g.scopes, g.resource_type, g.project_id, g.target_id, g.expires_at \
             FROM grant g JOIN principal p ON p.id = g.principal_id \
             WHERE g.token_digest = ? AND g.revoked_at IS NULL \
             AND (g.expires_at IS NULL OR g.expires_at > ?) AND p.disabled_at IS NULL",
    )
    .bind(&digest)
    .bind(&now)
    .fetch_optional(pool)
    .await?;
    let Some((id, principal_id, scopes_json, resource_type, project_id, target_id, expires_at)) =
        row
    else {
        return Ok(None);
    };
    let resource = Resource::read(&resource_type, project_id, target_id);
    let Some(resource) = resource else {
        // A row the writers cannot produce: fail closed.
        return Ok(None);
    };
    Ok(Some(Access {
        grant_id: id,
        principal_id,
        scopes: parse_scopes(&scopes_json),
        resource,
        expires_at,
    }))
}

/// Mint a principal row. Callers needing the id generate it via
/// [`crate::models::new_id`] first so grant creation can reference it.
/// Takes any executor so bootstrap/recovery write the principal, its first
/// grant, and the audit row in one transaction.
pub async fn create_principal<'e, E>(
    executor: E,
    id: &str,
    kind: &str,
    display: &str,
) -> Result<(), sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    sqlx::query(
        "INSERT INTO principal (id, kind, display, created_at, disabled_at) \
         VALUES (?, ?, ?, ?, NULL)",
    )
    .bind(id)
    .bind(kind)
    .bind(display)
    .bind(now_iso())
    .execute(executor)
    .await?;
    Ok(())
}

/// Serializes every admin-state mutation in this process (init, grant
/// create/revoke, recover, approval issue/consume). One runner owns the
/// database, so one in-process fence plus `BEGIN IMMEDIATE` below is the
/// whole story — no second writer can interleave a check-then-create.
pub(crate) static ADMIN_MUTATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Open a managed `BEGIN IMMEDIATE` transaction: the writer lock is held up
/// front, so a concurrent check-then-create fails fast instead of racing,
/// and the [`sqlx::Transaction`] guard rolls back on drop — a cancelled
/// task can never hand an open transaction back to the pool. Callers run
/// their statements on `&mut tx`, then `tx.commit().await`.
pub(crate) async fn begin_immediate(
    pool: &SqlitePool,
) -> Result<sqlx::Transaction<'static, sqlx::Sqlite>, sqlx::Error> {
    pool.begin_with("BEGIN IMMEDIATE").await
}

/// A fresh principal id for bootstrap/recovery paths.
#[cfg(test)]
pub fn new_principal_id() -> String {
    crate::models::new_id()
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::db::connect;

    async fn pool() -> (SqlitePool, crate::testutil::TempDir) {
        let guard = crate::testutil::TempDir::new("noite-authority");
        let url = format!("sqlite:{}/noite.sqlite?mode=rwc", guard.path().display());
        (connect(&url).await.expect("connect"), guard)
    }

    async fn seed_principal(pool: &SqlitePool, id: &str) {
        create_principal(pool, id, "operator", id)
            .await
            .expect("seed principal");
    }

    async fn seed_grant(
        pool: &SqlitePool,
        principal_id: &str,
        scopes: &[Scope],
        resource: &Resource,
        expires_at: Option<&str>,
        revoked: bool,
    ) -> String {
        let (meta, bearer) = create_grant(
            pool,
            &NewGrant {
                principal_id: principal_id.to_string(),
                label: String::new(),
                scopes: scopes.to_vec(),
                resource: resource.clone(),
                expires_at: expires_at.map(str::to_string),
            },
        )
        .await
        .expect("seed grant");
        if revoked {
            revoke_grant(pool, &meta.id).await.expect("revoke");
        }
        bearer
    }

    fn project(p: &str) -> Resource {
        Resource::Project {
            project_id: p.to_string(),
        }
    }

    fn target(p: &str, t: &str) -> Resource {
        Resource::Target {
            project_id: p.to_string(),
            target_id: t.to_string(),
        }
    }

    #[tokio::test]
    async fn unknown_and_empty_bearers_are_none() {
        let (pool, _guard) = pool().await;
        assert!(authenticate(&pool, "nt_nope").await.expect("db").is_none());
        assert!(authenticate(&pool, "").await.expect("db").is_none());
        assert!(authenticate(&pool, "   ").await.expect("db").is_none());
    }

    #[tokio::test]
    async fn revoked_grant_stops_authenticating() {
        let (pool, _guard) = pool().await;
        seed_principal(&pool, "p1").await;
        let bearer = seed_grant(
            &pool,
            "p1",
            &[Scope::ProjectRead],
            &project("proj-a"),
            None,
            true,
        )
        .await;
        assert!(authenticate(&pool, &bearer).await.expect("db").is_none());
    }

    #[tokio::test]
    async fn expired_grant_stops_authenticating() {
        let (pool, _guard) = pool().await;
        seed_principal(&pool, "p1").await;
        let dead = seed_grant(
            &pool,
            "p1",
            &[Scope::ProjectRead],
            &project("proj-a"),
            Some("2000-01-01T00:00:00.000Z"),
            false,
        )
        .await;
        assert!(authenticate(&pool, &dead).await.expect("db").is_none());
        let live = seed_grant(
            &pool,
            "p1",
            &[Scope::ProjectRead],
            &project("proj-a"),
            Some("2999-01-01T00:00:00.000Z"),
            false,
        )
        .await;
        let access = authenticate(&pool, &live).await.expect("db");
        assert!(access.is_some(), "unexpired grant authenticates");
    }

    #[tokio::test]
    async fn disabled_principal_stops_authenticating() {
        let (pool, _guard) = pool().await;
        seed_principal(&pool, "p1").await;
        let bearer = seed_grant(
            &pool,
            "p1",
            &[Scope::ProjectRead],
            &Resource::Instance,
            None,
            false,
        )
        .await;
        assert!(authenticate(&pool, &bearer).await.expect("db").is_some());
        sqlx::query("UPDATE principal SET disabled_at = ? WHERE id = 'p1'")
            .bind(now_iso())
            .execute(&pool)
            .await
            .expect("disable");
        assert!(authenticate(&pool, &bearer).await.expect("db").is_none());
    }

    #[tokio::test]
    async fn project_grant_cannot_cross_projects() {
        let (pool, _guard) = pool().await;
        seed_principal(&pool, "p1").await;
        let bearer = seed_grant(
            &pool,
            "p1",
            &[Scope::ProjectRead, Scope::ProjectDeploy],
            &project("proj-a"),
            None,
            false,
        )
        .await;
        let access = authenticate(&pool, &bearer)
            .await
            .expect("db")
            .expect("grant");
        assert!(access.allows(Scope::ProjectRead, Some("proj-a"), None));
        assert!(access.allows(Scope::ProjectDeploy, Some("proj-a"), Some("target-1")));
        assert!(!access.allows(Scope::ProjectRead, Some("proj-b"), None));
        assert!(!access.allows(Scope::ProjectRead, None, None));
        // Scopes never imply each other.
        assert!(!access.allows(Scope::ProjectDataWrite, Some("proj-a"), None));
    }

    #[tokio::test]
    async fn target_grant_cannot_widen() {
        let (pool, _guard) = pool().await;
        seed_principal(&pool, "p1").await;
        let bearer = seed_grant(
            &pool,
            "p1",
            &[Scope::ProjectPreview],
            &target("proj-a", "target-1"),
            None,
            false,
        )
        .await;
        let access = authenticate(&pool, &bearer)
            .await
            .expect("db")
            .expect("grant");
        assert!(access.allows(Scope::ProjectPreview, Some("proj-a"), Some("target-1")));
        // A missing project_id never skips the project boundary.
        assert!(!access.allows(Scope::ProjectPreview, None, Some("target-1")));
        assert!(!access.allows(Scope::ProjectPreview, Some("proj-a"), Some("target-2")));
        assert!(!access.allows(Scope::ProjectPreview, Some("proj-a"), None));
        assert!(!access.allows(Scope::ProjectPreview, None, None));
    }

    #[tokio::test]
    async fn instance_admin_allows_everything_but_scoped_admin_does_not() {
        let (pool, _guard) = pool().await;
        seed_principal(&pool, "p1").await;
        let bearer = seed_grant(
            &pool,
            "p1",
            &[Scope::InstanceAdmin],
            &Resource::Instance,
            None,
            false,
        )
        .await;
        let access = authenticate(&pool, &bearer)
            .await
            .expect("db")
            .expect("grant");
        assert!(access.allows(Scope::ProjectDataWrite, Some("any"), Some("any")));
        assert!(access.allows(Scope::InstanceAdmin, None, None));

        // `instance:admin` on a project-scoped grant authorizes nothing — not
        // even its own project. Such rows are unmintable (see
        // `check_scopes_fit_resource`), so the `Access` is hand-built: the
        // policy refuses the pairing however it arose.
        let access = Access {
            grant_id: "narrow".to_string(),
            principal_id: "p1".to_string(),
            scopes: vec![Scope::InstanceAdmin],
            resource: project("proj-a"),
            expires_at: None,
        };
        assert!(!access.allows(Scope::InstanceAdmin, Some("proj-a"), None));
        assert!(!access.allows(Scope::ProjectRead, Some("proj-a"), None));
        assert!(!access.allows(Scope::ProjectRead, Some("proj-b"), None));
    }

    #[tokio::test]
    async fn bearer_prefix_is_accepted() {
        let (pool, _guard) = pool().await;
        seed_principal(&pool, "p1").await;
        let bearer = seed_grant(
            &pool,
            "p1",
            &[Scope::ProjectRead],
            &Resource::Instance,
            None,
            false,
        )
        .await;
        let with_prefix = format!("Bearer {bearer}");
        assert!(authenticate(&pool, &with_prefix)
            .await
            .expect("db")
            .is_some());
    }
}
