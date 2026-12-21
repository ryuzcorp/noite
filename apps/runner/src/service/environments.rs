//! Preview environments (ROADMAP, Preview environments): list, create from a
//! branch, delete, toggle public, redeploy, and variable overrides.
//!
//! Role gates mirror `crate::service::prs`: the control UI resolves the caller's app
//! role and passes it, and the runner re-checks it here. `view` reads, `push`
//! creates / deploys / sets variables, `admin` deletes and flips an
//! environment public. `environments.*`, `domains.*` and `env.*` predate the
//! role-carrying surfaces and gate only in the UI; these are new, so they gate
//! here too.

use serde::{Deserialize, Serialize};

use crate::api_error::ApiError;
use crate::authority::{Access, Scope};
use crate::db;
use crate::deploy::{self, DeployTarget, DeployTrigger};
use crate::deployment_target::TargetKind;
use crate::edge::env_label;
use crate::git::git_identity::Actor;
use crate::models::{App, AppEnv, Environment, EnvironmentKind};
use crate::AppState;
use crate::{git::forge, transfer::env_teardown};

use super::deployments::{TargetAttempt, TargetSummary};
use super::env::name_valid;
use super::projects::app_or_404;

/// Well-formed id for audit-denial gating. Mirrors
/// `crate::api::v1::data::auditable_id` (the data-route rule): kept as a
/// local copy so the service layer never imports the API layer.
pub(crate) fn auditable_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Whether `role` satisfies `need`. `admin` implies `push` implies `view`.
pub fn role_ok(role: &str, need: &str) -> bool {
    match need {
        "view" => matches!(role, "view" | "push" | "admin"),
        "push" => matches!(role, "push" | "admin"),
        "admin" => role == "admin",
        _ => false,
    }
}

/// Enforce one gate. A missing role is a refusal, never a default: the caller
/// (the control UI) always knows its role, and an unknown caller must not
/// inherit `push`.
fn require(role: Option<&str>, need: &str) -> Result<(), ApiError> {
    match role {
        Some(role) if role_ok(role, need) => Ok(()),
        Some(role) => Err(ApiError::forbidden(format!(
            "role {role:?} may not {need} this app's environments"
        ))),
        None => Err(ApiError::forbidden(format!(
            "the {need} role is required for this operation"
        ))),
    }
}

pub async fn list(
    state: &AppState,
    id: &str,
    role: Option<&str>,
) -> Result<Vec<Environment>, ApiError> {
    require(role, "view")?;
    let app = app_or_404(state, id).await?;
    let mut envs = db::list_environments(&state.pool, &app.id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    annotate_auto_deploy(state, &mut envs).await;
    Ok(envs)
}

/// Fill each environment's automatic-deploy state from its own deploy rows.
/// An environment's budget is its own: production's failures never pause it.
async fn annotate_auto_deploy(state: &AppState, envs: &mut [Environment]) {
    crate::deploy::auto_deploy::annotate_environments(&state.pool, envs).await;
}

/// Load one environment of one app, or 404.
/// The push gate an environment-target operation shares with `deploy`.
pub(crate) fn require_push(role: Option<&str>) -> Result<(), ApiError> {
    require(role, "push")
}

pub(crate) async fn env_or_404(
    state: &AppState,
    app_id: &str,
    env_id: &str,
) -> Result<Environment, ApiError> {
    match db::get_environment(&state.pool, env_id).await {
        Ok(Some(env)) if env.app_id == app_id => Ok(env),
        Ok(_) => Err(ApiError::not_found("environment not found")),
        Err(e) => Err(ApiError::internal(e.to_string())),
    }
}

/// How many environments this app (and this install) may still create.
pub(crate) async fn check_caps(state: &AppState, app_id: &str) -> Result<(), ApiError> {
    let per_app = db::count_environments_for_app(&state.pool, app_id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    if per_app >= i64::from(state.config.max_environments_per_app) {
        return Err(ApiError::conflict(format!(
            "environment limit reached ({} per app)",
            state.config.max_environments_per_app
        )));
    }
    let total = db::count_environments(&state.pool)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    if total >= i64::from(state.config.max_environments) {
        return Err(ApiError::conflict(format!(
            "this install is at its environment limit ({}); delete one first",
            state.config.max_environments
        )));
    }
    Ok(())
}

/// The labels already taken in one app (the unique `(app_id, label)` index's
/// input, read before the insert so a collision gets a suffix instead of an
/// error). Raw, kind-independent: a retired row still holds its label in the
/// index even though model reads skip it.
pub(crate) async fn taken_labels(state: &AppState, app_id: &str) -> Result<Vec<String>, ApiError> {
    db::list_environment_labels(&state.pool, app_id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))
}

/// Create an environment from a branch and deploy its head. `main` is the app
/// itself and is refused.
pub async fn create(
    state: &AppState,
    id: &str,
    branch: &str,
    actor: Option<&Actor>,
    role: Option<&str>,
) -> Result<Environment, ApiError> {
    require(role, "push")?;
    let app = app_or_404(state, id).await?;
    let branch = branch.trim();
    if branch == forge::DEFAULT_BRANCH {
        return Err(ApiError::bad("main is the app itself, not an environment"));
    }
    // A caller-supplied branch, never a full ref: `refs/…` would resolve under
    // `refs/heads/refs/…`, shadowing the runner's reserved namespaces.
    if !forge::valid_user_branch_name(branch) {
        return Err(ApiError::bad(format!("invalid branch name {branch:?}")));
    }
    let git_ref = format!("refs/heads/{branch}");
    // Caps first: they are a plain count, and a user at the limit should hear
    // that rather than "no such branch" for one they were about to create.
    check_caps(state, &app.id).await?;
    // The branch must exist: an environment tracks a real ref, and this also
    // proves the mirror has its objects for the deploy below.
    let bare = forge::read_mirror(state, &app.slug)
        .await
        .map_err(ApiError::from_anyhow)?;
    // The branch is caller input: `resolve_user_ref` refuses the runner's own
    // ref namespaces (a hidden preview snapshot must not be leaked by the
    // existence check here).
    let sha = forge::resolve_user_ref(&bare, branch).await.map_err(|e| {
        let msg = format!("{e:#}");
        if msg.contains("not found") {
            ApiError::not_found(msg)
        } else {
            ApiError::bad(msg)
        }
    })?;
    // Ports are claimed, not just picked: the claim holds the allocator lock
    // until the row below lands, so a concurrent app or environment create
    // cannot take the same pair (SPEC, Ports).
    let ports = db::alloc::claim_ports_in(
        &state.pool,
        state.config.fleet_port_min,
        state.config.fleet_port_max,
    )
    .await
    .map_err(|e| match e {
        db::alloc::AllocError::Exhausted { .. } => ApiError::conflict(format!(
            "fleet port range {}-{} exhausted; raise NOITE_FLEET_PORTS",
            state.config.fleet_port_min, state.config.fleet_port_max
        )),
        other => ApiError::internal(other.to_string()),
    })?;
    // The label is computed under the claim: a concurrent same-branch create
    // sees this row's label once it lands and takes a suffix instead of
    // failing the unique insert.
    let label = env_label::unique_label(
        &env_label::sanitize_label(branch),
        &taken_labels(state, &app.id).await?,
    );
    let created_by = actor.map(|a| a.user_id.clone()).unwrap_or_default();
    let env = db::create_environment(
        &state.pool,
        &state.config,
        db::NewEnvironment {
            app_id: &app.id,
            slug: &app.slug,
            label: &label,
            kind: EnvironmentKind::Branch,
            git_ref: &git_ref,
            created_by: &created_by,
            listen: ports.listen,
            internal: ports.internal,
        },
    )
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;
    drop(ports);
    // The new site has to exist before the fleet does, so the first request
    // reaches a route instead of the app's wildcard fallback.
    if let Err(e) = crate::edge::edge_table::push_routes(&state.pool, &state.config).await {
        tracing::warn!(error = %format!("{e:#}"), "caddy rewrite after environment create");
    }
    spawn_deploy(state, &app, env.clone(), &sha, None).await?;
    let mut envs = [env];
    annotate_auto_deploy(state, &mut envs).await;
    let [env] = envs;
    Ok(env)
}

pub async fn delete(
    state: &AppState,
    id: &str,
    env_id: &str,
    role: Option<&str>,
) -> Result<(), ApiError> {
    // Like app delete: a dropped HTTP handler must not cancel the teardown
    // halfway and leave the fleet, the prefix or the row behind (see
    // `crate::service::detached`).
    let state = state.clone();
    let id = id.to_string();
    let env_id = env_id.to_string();
    let role = role.map(str::to_string);
    super::detached::run(format!("env:{env_id}"), async move {
        delete_inner(&state, &id, &env_id, role.as_deref()).await
    })
    .await
}

async fn delete_inner(
    state: &AppState,
    id: &str,
    env_id: &str,
    role: Option<&str>,
) -> Result<(), ApiError> {
    require(role, "admin")?;
    let app = app_or_404(state, id).await?;
    let env = env_or_404(state, &app.id, env_id).await?;
    // Every runner metadata writer is fenced. Refusing here keeps the wipe
    // (fleet stop, prefix clear) from starting under a live hold; the row
    // delete at the end of the teardown repeats the check inside its own
    // transaction, so a fence that starts mid-wipe still cannot be reverted
    // by this deletion.
    crate::service::fence::require_writable(&state.pool, &app.id).await?;
    // Same id-keyed wipe as the ref-driven path: it re-reads the row under the
    // app's push guard (so a queued ref teardown and this delete cannot wipe
    // the environment twice, and a recycle of the slug is never touched) and
    // is a no-op if that task already removed the row.
    match env_teardown::teardown_env_by_id(state, &env.app_id, &env.id).await {
        Ok(_) => {}
        Err(e) => {
            return Err(match e.downcast::<db::fence::WriteRefusal>() {
                Ok(refusal) => super::fence::write_refusal(refusal),
                Err(e) => ApiError::internal(format!("{e:#}")),
            })
        }
    }
    // Sealed override values and the row were removed by the teardown's
    // fenced delete (one transaction, so the pair cannot split).
    if let Err(e) = crate::edge::edge_table::push_routes(&state.pool, &state.config).await {
        tracing::warn!(error = %format!("{e:#}"), "caddy rewrite after environment delete");
    }
    Ok(())
}

/// Toggle members-only / public.
pub async fn update(
    state: &AppState,
    id: &str,
    env_id: &str,
    public: bool,
    role: Option<&str>,
) -> Result<Environment, ApiError> {
    require(role, "admin")?;
    let app = app_or_404(state, id).await?;
    env_or_404(state, &app.id, env_id).await?;
    let env = db::set_environment_public(&state.pool, env_id, public)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        .ok_or_else(|| ApiError::not_found("environment not found"))?;
    if let Err(e) = crate::edge::edge_table::push_routes(&state.pool, &state.config).await {
        tracing::warn!(error = %format!("{e:#}"), "caddy rewrite after environment update");
    }
    let mut envs = [env];
    annotate_auto_deploy(state, &mut envs).await;
    let [env] = envs;
    Ok(env)
}

/// Re-deploy an environment at its ref's current head (explicit: the same sha
/// rebuilds). Returns the deploy row id and the sha; progress follows on the
/// deploy stream filtered by this environment.
pub async fn deploy(
    state: &AppState,
    id: &str,
    env_id: &str,
    role: Option<&str>,
    actor: Option<&str>,
) -> Result<(String, String), ApiError> {
    require(role, "push")?;
    let app = app_or_404(state, id).await?;
    crate::service::fence::require_writable(&state.pool, &app.id).await?;
    let env = env_or_404(state, &app.id, env_id).await?;
    let bare = forge::read_mirror(state, &app.slug)
        .await
        .map_err(ApiError::from_anyhow)?;
    // The stored row's ref is a branch env's `refs/heads/*` (`create` is the
    // only writer now that previews are gone); it still goes through the
    // caller-reference guard so a row can never resolve a reserved namespace.
    let sha = forge::resolve_user_ref(&bare, &env.git_ref)
        .await
        .map_err(|e| {
            let msg = format!("{e:#}");
            if msg.contains("not found") {
                ApiError::not_found(msg)
            } else {
                ApiError::bad(msg)
            }
        })?;
    let deploy_id = spawn_deploy(state, &app, env, &sha, actor).await?;
    Ok((deploy_id, sha))
}

/// The object key an environment deploy fetches: the sha named the way
/// receiver tips name it (`artifacts/<repo>/<sha>`), so the fetch resolves
/// on the platform path (warm deploy mirror, else the node by hash).
pub(crate) fn env_deploy_key(app_id: &str, sha: &str) -> String {
    format!(
        "artifacts/{}/{}",
        crate::source::identity::repo_name(app_id),
        sha
    )
}

/// Deploy the environment's head sha off the platform path, with the deploy
/// row pre-created so a caller learns its id immediately: the build itself
/// runs on its own task.
async fn spawn_deploy(
    state: &AppState,
    app: &App,
    env: Environment,
    sha: &str,
    actor: Option<&str>,
) -> Result<String, ApiError> {
    // The platform node owns source now and no tip bundle is written for the
    // ref: fetch the sha off the platform path (see `env_deploy_key`). The
    // legacy `git/<slug>/<ref>/<sha>.bundle` key would fall back to an S3
    // download of a bundle nothing writes (`object not found`), leaving the
    // environment undeployed until the tip sweep heals it.
    let key = env_deploy_key(&app.id, sha);
    // An environment deploy is the Redeploy action (UI, MCP
    // `deploy_environment`): the row records that trigger.
    let deploy_id = db::queue_deploy(
        &state.pool,
        &app.id,
        Some(&env.id),
        crate::models::DeployIntent::Redeploy,
        sha,
        actor,
    )
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;
    let pool = state.pool.clone();
    let cfg = state.config.clone();
    let procs = state.procs.clone();
    let logs = state.logs.clone();
    let deploying = state.deploying.clone();
    let app_row = app.clone();
    let deploy_id_for_task = deploy_id.clone();
    let sha = sha.to_string();
    tokio::spawn(async move {
        deploy::deploy_app(
            &pool,
            &cfg,
            &procs,
            &logs,
            &deploying,
            app_row,
            DeployTarget::Environment(Box::new(env)),
            &key,
            Some(&sha),
            DeployTrigger::Explicit,
            Some(&deploy_id_for_task),
        )
        .await;
    });
    Ok(deploy_id)
}

/// One environment's own variables (previews never inherit the app's).
pub async fn vars(
    state: &AppState,
    id: &str,
    env_id: &str,
    role: Option<&str>,
) -> Result<Vec<AppEnv>, ApiError> {
    require(role, "view")?;
    let app = app_or_404(state, id).await?;
    env_or_404(state, &app.id, env_id).await?;
    db::list_env_override(&state.pool, env_id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))
}

pub async fn vars_set(
    state: &AppState,
    id: &str,
    env_id: &str,
    name: &str,
    value: &str,
    role: Option<&str>,
) -> Result<String, ApiError> {
    require(role, "push")?;
    let name = name.trim().to_string();
    if !name_valid(&name) {
        return Err(ApiError::bad(
            "name must match [A-Za-z_][A-Za-z0-9_]* (≤64)",
        ));
    }
    if value.len() > 32 * 1024 {
        return Err(ApiError::bad("value exceeds 32 KiB"));
    }
    let app = app_or_404(state, id).await?;
    env_or_404(state, &app.id, env_id).await?;
    // The db writer takes the owning project's fence barrier and clears the
    // sealed twin in the same transaction.
    db::set_env_override(&state.pool, env_id, &name, value)
        .await
        .map_err(super::fence::write_refusal)?;
    Ok(name)
}

pub async fn vars_delete(
    state: &AppState,
    id: &str,
    env_id: &str,
    name: &str,
    role: Option<&str>,
) -> Result<(), ApiError> {
    require(role, "push")?;
    if !name_valid(name) {
        return Err(ApiError::bad("invalid name"));
    }
    let app = app_or_404(state, id).await?;
    env_or_404(state, &app.id, env_id).await?;
    // One guarded transaction clears both rows, like every other env writer.
    db::delete_env_override(&state.pool, env_id, name)
        .await
        .map_err(super::fence::write_refusal)
}

/// One env row as the API serves it: the name always travels, the value only
/// when it is not a secret. Masked rows carry `value: ""` with
/// `secret: true`, so a missing value and a redacted one read the same.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvVarView {
    pub name: String,
    pub value: String,
    pub secret: bool,
    pub updated_at: String,
}

/// A `FLAG_*` toggle holding `1`/`0` renders as a switch, so its value
/// travels; every other variable is a secret and reads masked. Mirrors the
/// control worker's `redactEnv` rule runner-side, so no caller can widen it.
fn mask_value(name: &str, value: &str) -> (String, bool) {
    if name.starts_with("FLAG_") && (value == "0" || value == "1") {
        (value.to_string(), false)
    } else {
        (String::new(), true)
    }
}

fn mask_row(row: &crate::models::AppEnv) -> EnvVarView {
    let (value, secret) = mask_value(&row.name, &row.value);
    EnvVarView {
        name: row.name.clone(),
        value,
        secret,
        updated_at: row.updated_at.clone(),
    }
}

/// Which rows one env-route call addresses: the project-level `app_env`
/// rows, or one preview environment's own `environment_env` overrides
/// (stack spec §4.2 — previews never inherit production values).
enum EnvAddress {
    Project { target_id: Option<String> },
    Preview { target_id: String, env_id: String },
}

/// Resolve the env rows addressed by one call: scope gate (403) before any
/// existence lookup (404), so a grant that cannot touch the address learns
/// nothing about which rows exist. A preview target without a deployed
/// environment row has no overrides yet and reads as 404.
async fn resolve_env_address(
    state: &AppState,
    access: &Access,
    action: &'static str,
    scope: Scope,
    project: &str,
    target: Option<&str>,
) -> Result<(String, EnvAddress), ApiError> {
    let project = project.trim();
    let target = match target {
        None => None,
        Some(t) if t.trim().is_empty() => None,
        Some(t) => Some(t),
    };
    let resolved = match super::projects::resolve_project(&state.pool, project).await {
        Ok(app) => Some(app),
        Err(ApiError::NotFound(_)) => None,
        Err(error) => return Err(super::projects::scrub(error)),
    };
    let canonical = resolved
        .as_ref()
        .map(|app| app.id.as_str())
        .unwrap_or(project);
    if !access.allows(scope, Some(canonical), target) {
        // Denials audit only for well-formed ids on the grant's own
        // project (the data-route rule): a refused attempt cannot mint
        // rows against arbitrary project or target strings.
        if super::projects::resource_owns_project(access, canonical)
            && auditable_id(canonical)
            && !target.is_some_and(|t| !auditable_id(t))
        {
            super::projects::audit_mutation(
                &state.pool,
                access,
                action,
                canonical,
                target,
                None,
                "denied",
            )
            .await;
        }
        return Err(ApiError::forbidden("grant does not allow this operation"));
    }
    let Some(app) = resolved else {
        return Err(ApiError::not_found("project not found"));
    };
    let Some(tid) = target else {
        return Ok((app.id, EnvAddress::Project { target_id: None }));
    };
    let row = match crate::deployment_target::get_target(&state.pool, tid).await {
        Ok(Some(row)) if row.app_id == app.id => row,
        Ok(_) => return Err(ApiError::not_found("target not found")),
        Err(e) => {
            return Err(super::projects::scrub(ApiError::internal(format!(
                "target lookup failed: {e:#}"
            ))));
        }
    };
    if row.kind != TargetKind::Preview {
        return Ok((
            app.id,
            EnvAddress::Project {
                target_id: Some(row.id),
            },
        ));
    }
    let env = crate::db::get_environment_by_ref(&state.pool, &app.id, &row.source_ref)
        .await
        .map_err(|e| {
            super::projects::scrub(ApiError::internal(format!(
                "environment lookup failed: {e:#}"
            )))
        })?;
    match env {
        Some(env) => Ok((
            app.id,
            EnvAddress::Preview {
                target_id: row.id,
                env_id: env.id,
            },
        )),
        None => Err(ApiError::not_found("preview environment not deployed")),
    }
}

/// Overlay sealed names onto masked plaintext rows: sealed wins (a name is
/// either secret or plaintext, never both — the writers keep it that way,
/// this does not trust it). Sealed rows always render `value: ""` with
/// `secret: true`, even for `FLAG_*` names: the sealed value never travels.
fn overlay_sealed_views(
    views: Vec<EnvVarView>,
    sealed: &[crate::db::SealedEnv],
) -> Vec<EnvVarView> {
    if sealed.is_empty() {
        return views;
    }
    let mut by_name: std::collections::BTreeMap<String, EnvVarView> =
        views.into_iter().map(|v| (v.name.clone(), v)).collect();
    for row in sealed {
        by_name.insert(
            row.name.clone(),
            EnvVarView {
                name: row.name.clone(),
                value: String::new(),
                secret: true,
                updated_at: row.updated_at.clone(),
            },
        );
    }
    by_name.into_values().collect()
}

/// MCP/HTTP shared read: the addressed env names with masked values.
/// Needs `project:read` on the project, or on the named target for a
/// target-scoped grant; a preview-only grant (no read scope) reads as 403,
/// so preview grants never reach production secrets through this API.
/// Sealed names (stack spec §4.8) render `value: ""` with `secret: true`;
/// secret values never appear in any response, log, audit or error body.
pub async fn list_env_masked(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
) -> Result<Vec<EnvVarView>, ApiError> {
    let (project_id, address) = resolve_env_address(
        state,
        access,
        "env.list",
        Scope::ProjectRead,
        project,
        target,
    )
    .await?;
    let (views, sealed) = match address {
        EnvAddress::Project { .. } => {
            let rows = crate::service::env::list(state, &project_id)
                .await
                .map_err(super::projects::scrub)?;
            let sealed =
                crate::db::list_sealed_env(&state.pool, crate::db::SecretOwner::App, &project_id)
                    .await
                    .map_err(|e| {
                        super::projects::scrub(ApiError::internal(format!(
                            "sealed env list failed: {e}"
                        )))
                    })?;
            (rows.iter().map(mask_row).collect(), sealed)
        }
        EnvAddress::Preview { env_id, .. } => {
            let rows = crate::db::list_env_override(&state.pool, &env_id)
                .await
                .map_err(|e| {
                    super::projects::scrub(ApiError::internal(format!(
                        "override list failed: {e:#}"
                    )))
                })?;
            let sealed = crate::db::list_sealed_env(
                &state.pool,
                crate::db::SecretOwner::Environment,
                &env_id,
            )
            .await
            .map_err(|e| {
                super::projects::scrub(ApiError::internal(format!("sealed env list failed: {e}")))
            })?;
            (rows.iter().map(mask_row).collect(), sealed)
        }
    };
    Ok(overlay_sealed_views(views, &sealed))
}

/// MCP/HTTP shared mutation: write one variable on the addressed rows
/// (project-level, or one preview's overrides via `?target=`). Needs
/// `project:deploy` on the project, or on the named target for a
/// target-scoped grant. The audit row names the variable, never its value.
/// `secret: true` seals under the instance master key (stack spec §4.8)
/// and the response carries the masked row, never the value.
pub async fn set_env_var(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    name: &str,
    value: &str,
    secret: bool,
) -> Result<EnvVarView, ApiError> {
    let (project_id, address) = resolve_env_address(
        state,
        access,
        "env.set",
        Scope::ProjectDeploy,
        project,
        target,
    )
    .await?;
    let outcome_target = match &address {
        EnvAddress::Project { target_id } => target_id.clone(),
        EnvAddress::Preview { target_id, .. } => Some(target_id.clone()),
    };
    let outcome_target = outcome_target.as_deref();
    // Validation runs after the scope gate so a failed write audits like
    // any other failed mutation, under the addressed target.
    let name = name.trim().to_string();
    if !crate::service::env::name_valid(&name) {
        let error = ApiError::bad("name must match [A-Za-z_][A-Za-z0-9_]* (≤64)");
        super::projects::audit_mutation(
            &state.pool,
            access,
            "env.set",
            &project_id,
            outcome_target,
            None,
            "failed",
        )
        .await;
        return Err(error);
    }
    if value.len() > 32 * 1024 {
        let error = ApiError::bad("value exceeds 32 KiB");
        super::projects::audit_mutation(
            &state.pool,
            access,
            "env.set",
            &project_id,
            outcome_target,
            None,
            "failed",
        )
        .await;
        return Err(error);
    }
    // Every writer keeps the exclusivity invariant (a name is either secret
    // or plaintext, never both): the service setters clear the other row.
    let write = match address {
        EnvAddress::Project { .. } if secret => crate::service::env::set_secret(
            state,
            crate::db::SecretOwner::App,
            &project_id,
            &name,
            value,
        )
        .await
        .map_err(super::projects::scrub),
        EnvAddress::Project { .. } => crate::service::env::set(state, &project_id, &name, value)
            .await
            .map_err(super::projects::scrub),
        EnvAddress::Preview { env_id, .. } if secret => crate::service::env::set_secret(
            state,
            crate::db::SecretOwner::Environment,
            &env_id,
            &name,
            value,
        )
        .await
        .map_err(super::projects::scrub),
        EnvAddress::Preview { env_id, .. } => {
            // The db writer takes the owning project's fence barrier and
            // clears the sealed twin in one transaction.
            crate::db::set_env_override(&state.pool, &env_id, &name, value)
                .await
                .map_err(crate::service::fence::write_refusal)
                .map_err(super::projects::scrub)?;
            Ok(name.clone())
        }
    };
    match write {
        Ok(name) => {
            super::projects::audit_mutation(
                &state.pool,
                access,
                "env.set",
                &project_id,
                outcome_target,
                None,
                "ok",
            )
            .await;
            let updated_at = crate::models::now_iso();
            if secret {
                Ok(EnvVarView {
                    name,
                    value: String::new(),
                    secret: true,
                    updated_at,
                })
            } else {
                let (value, is_secret) = mask_value(&name, value);
                Ok(EnvVarView {
                    name,
                    value,
                    secret: is_secret,
                    updated_at,
                })
            }
        }
        Err(error) => {
            super::projects::audit_mutation(
                &state.pool,
                access,
                "env.set",
                &project_id,
                outcome_target,
                None,
                "failed",
            )
            .await;
            Err(error)
        }
    }
}

/// HTTP shared mutation: delete one variable on the addressed rows. Needs
/// `project:deploy` on the project, or on the named target for a
/// target-scoped grant.
pub async fn delete_env_var(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    name: &str,
) -> Result<(), ApiError> {
    let (project_id, address) = resolve_env_address(
        state,
        access,
        "env.delete",
        Scope::ProjectDeploy,
        project,
        target,
    )
    .await?;
    let outcome_target = match &address {
        EnvAddress::Project { target_id } => target_id.clone(),
        EnvAddress::Preview { target_id, .. } => Some(target_id.clone()),
    };
    let outcome_target = outcome_target.as_deref();
    let name = name.trim();
    if !crate::service::env::name_valid(name) {
        let error = ApiError::bad("invalid name");
        super::projects::audit_mutation(
            &state.pool,
            access,
            "env.delete",
            &project_id,
            outcome_target,
            None,
            "failed",
        )
        .await;
        return Err(error);
    }
    // Delete clears both rows (a name is either secret or plaintext: a
    // stale sealed value must never resurface under a re-set name).
    let write = match address {
        EnvAddress::Project { .. } => crate::service::env::delete(state, &project_id, name)
            .await
            .map_err(super::projects::scrub),
        EnvAddress::Preview { env_id, .. } => {
            crate::db::delete_env_override(&state.pool, &env_id, name)
                .await
                .map_err(crate::service::fence::write_refusal)
                .map_err(super::projects::scrub)
        }
    };
    match write {
        Ok(()) => {
            super::projects::audit_mutation(
                &state.pool,
                access,
                "env.delete",
                &project_id,
                outcome_target,
                None,
                "ok",
            )
            .await;
            Ok(())
        }
        Err(error) => {
            super::projects::audit_mutation(
                &state.pool,
                access,
                "env.delete",
                &project_id,
                outcome_target,
                None,
                "failed",
            )
            .await;
            Err(error)
        }
    }
}

/// POST body: what to preview — a branch as `refs/heads/<branch>` or a bare
/// branch name (`main` for `refs/heads/main`), or a draft as
/// `refs/drafts/<id>` (the stack-spec commit → draft → preview build path).
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CreatePreviewBody {
    pub source_ref: String,
}

/// One preview target plus the deploy the create queued (or coalesced onto)
/// and the flat hostnames the preview serves once the attempt activates.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Preview {
    pub target: TargetSummary,
    pub deployment: TargetAttempt,
    /// Canonical flat hostname URL (`https://<label>.<base>`).
    pub url: String,
    /// One URL per tenant base; `url` is the first.
    pub urls: Vec<String>,
}

/// One preview target with its flat hostnames, without queueing anything.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PreviewDetail {
    pub target: TargetSummary,
    /// Canonical flat hostname URL (`https://<label>.<base>`).
    pub url: String,
    /// One URL per tenant base; `url` is the first.
    pub urls: Vec<String>,
}

/// `DELETE .../previews/{target_id}` outcome, for the MCP delete tool (the
/// REST route answers 204 with no body).
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PreviewDeleted {
    pub target_id: String,
    pub deleted: bool,
}

fn require_project_preview(access: &Access, project_id: &str) -> Result<(), ApiError> {
    if access.allows(Scope::ProjectPreview, Some(project_id), None) {
        Ok(())
    } else {
        Err(ApiError::forbidden(
            "grant cannot manage previews of this project",
        ))
    }
}

fn can_read_preview(access: &Access, project_id: &str, target_id: &str) -> bool {
    access.allows(Scope::ProjectRead, Some(project_id), None)
        || access.allows(Scope::ProjectPreview, Some(project_id), None)
        || access.allows(Scope::ProjectPreview, Some(project_id), Some(target_id))
}

fn can_delete_preview(access: &Access, project_id: &str, target_id: &str) -> bool {
    access.allows(Scope::ProjectPreview, Some(project_id), None)
        || access.allows(Scope::ProjectPreview, Some(project_id), Some(target_id))
}

#[derive(Debug, Clone, sqlx::FromRow)]
struct TargetRow {
    id: String,
    app_id: String,
    kind: String,
    source_ref: String,
    desired_sha: Option<String>,
    current_generation: i64,
    serving_sha: Option<String>,
    serving_deployment_id: Option<String>,
    pinned_sha: Option<String>,
    pinned_reason: Option<String>,
    created_at: String,
    updated_at: String,
    last_status: Option<String>,
    last_deployment_id: Option<String>,
}

async fn target_summary(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    target_id: &str,
) -> Result<TargetSummary, ApiError> {
    let row: Option<TargetRow> = sqlx::query_as(
        "SELECT t.id, t.app_id, t.kind, t.source_ref, t.desired_sha, \
         t.current_generation, t.serving_sha, t.serving_deployment_id, \
         t.pinned_sha, t.pinned_reason, t.created_at, t.updated_at, \
         (SELECT d.status FROM target_deployment d WHERE d.target_id = t.id \
          ORDER BY d.created_at DESC, d.id DESC LIMIT 1) AS last_status, \
         (SELECT d.id FROM target_deployment d WHERE d.target_id = t.id \
          ORDER BY d.created_at DESC, d.id DESC LIMIT 1) AS last_deployment_id \
         FROM deployment_target t WHERE t.id = ? AND t.app_id = ?",
    )
    .bind(target_id)
    .bind(project_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;
    let row = row.ok_or_else(|| ApiError::not_found("preview target not found"))?;
    Ok(TargetSummary {
        id: row.id,
        project_id: row.app_id,
        kind: row.kind,
        source_ref: row.source_ref,
        desired_sha: row.desired_sha,
        serving_sha: row.serving_sha,
        serving_deployment_id: row.serving_deployment_id,
        current_generation: row.current_generation,
        pinned_sha: row.pinned_sha,
        pinned_reason: row.pinned_reason,
        last_status: row.last_status,
        last_deployment_id: row.last_deployment_id,
        created_at: row.created_at,
        updated_at: row.updated_at,
    })
}

fn preview_urls(
    slug: &str,
    project_id: &str,
    source_ref: &str,
    bases: &[String],
) -> (String, Vec<String>) {
    let urls: Vec<String> = bases
        .iter()
        .map(|base| {
            format!(
                "https://{}",
                crate::edge::preview_auth::flat_preview_hostname(
                    slug, project_id, source_ref, base
                )
            )
        })
        .collect();
    let url = urls.first().cloned().unwrap_or_default();
    (url, urls)
}

/// Best-effort mutation audit: a failure to append never fails the mutation
/// itself, it only logs.
async fn audit_mutation(
    pool: &sqlx::SqlitePool,
    access: &Access,
    action: &str,
    project_id: &str,
    target_id: Option<&str>,
    sha: Option<&str>,
    outcome: &str,
) {
    use crate::authority::audit::{write_audit, AuditEntry};
    let entry = AuditEntry {
        actor_id: access.principal_id.clone(),
        grant_id: access.grant_id.clone(),
        action: action.to_string(),
        project_id: Some(project_id.to_string()),
        target_id: target_id.map(str::to_string),
        sha: sha.map(str::to_string),
        scopes: access.scopes.clone(),
        outcome: outcome.to_string(),
    };
    if let Err(e) = write_audit(pool, &entry).await {
        tracing::warn!(%e, action, "preview mutation audit write failed");
    }
}

/// Normalize the create body to a `(label_seed, source_ref)` pair: a bare
/// branch name gains the `refs/heads/` prefix. `production` and `main` (bare
/// or full) are refused — production deploys keep their own endpoint and own
/// `refs/heads/main`. A draft arrives as its full `refs/drafts/<id>` ref and
/// keeps it; the label seeds from `draft-<id>` so the flat hostname names
/// the draft, not a branch.
fn normalize_branch(raw: &str) -> Result<(String, String), ApiError> {
    let trimmed = raw.trim();
    if let Some(id) = trimmed.strip_prefix(crate::git::git_http::DRAFT_REF_PREFIX) {
        if !crate::git::forge::valid_draft_id(id) {
            return Err(ApiError::bad(format!("invalid draft ref {trimmed:?}")));
        }
        return Ok((format!("draft-{id}"), trimmed.to_string()));
    }
    let branch = trimmed
        .strip_prefix("refs/heads/")
        .unwrap_or(trimmed)
        .to_string();
    if branch == "main" {
        return Err(ApiError::bad(
            "sourceRef must not be main (production owns refs/heads/main)",
        ));
    }
    match crate::fleet::reconcile::branch_source_ref(&branch) {
        Some(source_ref) => Ok((branch, source_ref)),
        None => Err(ApiError::bad(
            "sourceRef must be a branch name (refs/heads/<branch>) or a draft ref (refs/drafts/<id>); production is not a preview",
        )),
    }
}

/// Find-or-create the preview's environment row — the deploy driver drops
/// preview attempts with no environment (`prepare_attempt` maps the target's
/// `source_ref` through `get_environment_by_ref`), so the target advance
/// below only means something once this row exists. Same shape as the v1
/// environment create (caps, claimed ports, unique label, edge route push),
/// minus its legacy-path deploy spawn: the unified target advance drives.
pub(crate) async fn ensure_preview_environment(
    state: &AppState,
    access: &Access,
    app_id: &str,
    slug: &str,
    branch: &str,
    source_ref: &str,
) -> Result<crate::models::Environment, ApiError> {
    if let Some(env) = crate::db::get_environment_by_ref(&state.pool, app_id, source_ref)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
    {
        return Ok(env);
    }
    let ports = crate::db::alloc::claim_ports_in(
        &state.pool,
        state.config.fleet_port_min,
        state.config.fleet_port_max,
    )
    .await
    .map_err(|e| match e {
        crate::db::alloc::AllocError::Exhausted { .. } => ApiError::conflict(format!(
            "fleet port range {}-{} exhausted; raise NOITE_FLEET_PORTS",
            state.config.fleet_port_min, state.config.fleet_port_max
        )),
        other => ApiError::internal(other.to_string()),
    })?;
    // Re-check under the port claim: two concurrent creates for the same ref
    // both miss the lookup above, but the claim serializes them, so the
    // second sees the first's row here instead of minting a duplicate whose
    // ports and `envs/` prefix would leak (only the newest row is torn down).
    if let Some(env) = crate::db::get_environment_by_ref(&state.pool, app_id, source_ref)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
    {
        return Ok(env);
    }
    let label = crate::edge::env_label::unique_label(
        &crate::edge::env_label::sanitize_label(branch),
        &crate::service::environments::taken_labels(state, app_id).await?,
    );
    let env = crate::db::create_environment(
        &state.pool,
        &state.config,
        crate::db::NewEnvironment {
            app_id,
            slug,
            label: &label,
            kind: crate::models::EnvironmentKind::Branch,
            git_ref: source_ref,
            created_by: &access.principal_id,
            listen: ports.listen,
            internal: ports.internal,
        },
    )
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;
    drop(ports);
    // The new site has to exist before the fleet does, so the first request
    // reaches a route instead of the app's wildcard fallback.
    if let Err(e) = crate::edge::edge_table::push_routes(&state.pool, &state.config).await {
        tracing::warn!(error = %format!("{e:#}"), "caddy rewrite after preview environment create");
    }
    Ok(env)
}

/// MCP/HTTP shared mutation: provision (idempotently) the preview's
/// environment row, get-or-create the unified preview target for
/// `(project, source_ref)`, and queue a deploy of the ref's current tip.
/// Needs `project:preview` on the project. The ref is resolved before any
/// row is created, so unknown refs leave no orphan targets behind; repeating
/// the same ref returns the same target and coalesces onto the in-flight
/// attempt.
pub async fn create_preview(
    state: &AppState,
    access: &Access,
    project: &str,
    source_ref: &str,
) -> Result<Preview, ApiError> {
    use crate::deployment_target::{
        advance_desired, ensure_preview_target, get_deployment, open_deployment, AdvanceOutcome,
        TargetIntent,
    };
    let app = super::projects::resolve_scoped_project(
        &state.pool,
        access,
        project,
        require_project_preview,
    )
    .await?;
    let (branch, source_ref) = normalize_branch(source_ref)?;
    // Idempotent first: re-creating an existing preview reports the queued
    // tip even at the cap — a 409 here would wedge redeploys of a preview
    // that already exists. Caps gate only genuinely new rows.
    let existing = crate::db::get_environment_by_ref(&state.pool, &app.id, &source_ref)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    if existing.is_none() {
        // Caps before git: a user at the environment limit hears that rather
        // than "no such branch".
        crate::service::environments::check_caps(state, &app.id).await?;
    }
    if existing.is_none() {
        // A flat hostname taken by a tenant slug host or a verified custom
        // domain serves the tenant on the edge — the preview row would keep
        // the host but lose it, and a grant bounce could land on the tenant.
        // Refuse before any row exists (re-creating an existing preview
        // stays idempotent: the collision postdates the row there, and the
        // resolvers already skip the lost host).
        for base in state.config.tenant_bases() {
            let flat = crate::edge::preview_auth::flat_preview_hostname(
                &app.slug,
                &app.id,
                &source_ref,
                &base,
            );
            let taken = crate::edge::preview_auth::flat_host_shadowed(
                &state.pool,
                &state.config.tenant_bases(),
                &flat,
            )
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;
            if taken {
                return Err(ApiError::conflict(format!(
                    "preview hostname {flat} is taken by an existing site (app slug or custom domain); rename the app or remove the domain first"
                )));
            }
        }
    }
    // Native-git tip, manifest-exact: the ref must exist before any row does.
    // A ref nobody pushed is a 404, never an invented SHA. Drafts resolve
    // through the draft-aware resolver (invalid ids are a 400, never a
    // probe); branches keep the caller-side resolver, which refuses the
    // runner's hidden namespaces.
    let bare = crate::git::forge::read_mirror(state, &app.slug)
        .await
        .map_err(|e| ApiError::internal(format!("preview mirror unavailable: {e:#}")))?;
    let sha = crate::git::forge::resolve_api_ref(&bare, &source_ref)
        .await
        .map_err(|e| {
            let msg = format!("{e:#}");
            if msg.contains("not found") {
                ApiError::not_found(
                    "unknown ref (push the branch to the project's git remote first)",
                )
            } else {
                ApiError::bad(msg)
            }
        })?;
    // The driver's preview gate: no environment row, no deploy.
    ensure_preview_environment(state, access, &app.id, &app.slug, &branch, &source_ref).await?;
    crate::deployment_target::store::apply_schema(&state.pool)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let target = ensure_preview_target(&state.pool, &app.id, &source_ref)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let outcome = advance_desired(&state.pool, &target.id, &sha, TargetIntent::Deploy)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let (row, outcome_word) = match outcome {
        AdvanceOutcome::Advanced {
            deployment_id,
            generation: _,
        } => (
            get_deployment(&state.pool, &deployment_id)
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?
                .ok_or_else(|| ApiError::internal("queued preview attempt vanished"))?,
            "ok",
        ),
        AdvanceOutcome::CoalescedSameSha { generation } => (
            open_deployment(&state.pool, &target.id, generation)
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?
                .ok_or_else(|| ApiError::internal("coalesced preview attempt vanished"))?,
            "coalesced",
        ),
        AdvanceOutcome::RefusedPinned { pinned_sha } => {
            audit_mutation(
                &state.pool,
                access,
                "preview.create",
                &app.id,
                Some(&target.id),
                Some(&sha),
                "refused",
            )
            .await;
            return Err(ApiError::conflict(format!(
                "preview target is pinned{}; resume it or push a newer sha",
                pinned_sha
                    .map(|s| format!(" (pinned: {s})"))
                    .unwrap_or_default(),
            )));
        }
        // Unreachable through the superseding entry point (only the upload
        // path refuses in-flight); a conflict is the truthful shape if it
        // ever fires.
        AdvanceOutcome::RefusedInFlight { .. } => {
            audit_mutation(
                &state.pool,
                access,
                "preview.create",
                &app.id,
                Some(&target.id),
                Some(&sha),
                "refused",
            )
            .await;
            return Err(ApiError::conflict(
                "another deployment is already driving this target; wait for it to settle",
            ));
        }
    };
    audit_mutation(
        &state.pool,
        access,
        "preview.create",
        &app.id,
        Some(&target.id),
        Some(&sha),
        outcome_word,
    )
    .await;
    if outcome_word == "ok" {
        if let Err(e) = crate::deployment_target::store::record_deployment_actor(
            &state.pool,
            &row.id,
            &access.principal_id,
        )
        .await
        {
            tracing::warn!(error = %e, "preview deployment actor record failed");
        }
    }
    let summary = target_summary(&state.pool, &app.id, &target.id).await?;
    let (url, urls) = preview_urls(
        &app.slug,
        &app.id,
        &source_ref,
        &state.config.tenant_bases(),
    );
    let deployment = TargetAttempt {
        id: row.id,
        project_id: app.id.clone(),
        target_id: Some(row.target_id),
        source_ref: source_ref.clone(),
        generation: row.generation,
        sha: row.sha,
        intent: row.intent.as_str().to_string(),
        status: row.status.as_str().to_string(),
        error: row.error,
        created_at: row.created_at,
        updated_at: row.updated_at,
        commit_message: None,
        commit_author: None,
        actor: None,
        started_at: None,
        finished_at: None,
        duration_ms: None,
        // A just-created attempt drives nothing yet: no deploy row, no identity.
        workload_identity: None,
    };
    let mut attempts = [deployment];
    super::deployments::enrich_attempts(state, &app, access, &mut attempts).await?;
    let deployment = attempts.into_iter().next().expect("one preview attempt");
    Ok(Preview {
        target: summary,
        deployment,
        url,
        urls,
    })
}

/// MCP/HTTP shared read: one preview target with its flat hostnames.
/// Admits `project:read`, `project:preview`, or a target-scoped preview
/// grant naming the target. A missing row and a row owned by another
/// project both read as 404.
pub async fn get_preview(
    state: &AppState,
    access: &Access,
    project: &str,
    target_id: &str,
) -> Result<PreviewDetail, ApiError> {
    let target_id = target_id.trim();
    // Scope before existence: a denied grant learns nothing about the row.
    let app = super::projects::resolve_scoped_project(
        &state.pool,
        access,
        project,
        |access, canonical| {
            if can_read_preview(access, canonical, target_id) {
                Ok(())
            } else {
                Err(ApiError::forbidden(
                    "grant cannot read previews of this project",
                ))
            }
        },
    )
    .await?;
    let summary = target_summary(&state.pool, &app.id, target_id).await?;
    if summary.kind != "preview" {
        return Err(ApiError::bad(
            "target is not a preview (production has no preview URL)",
        ));
    }
    let (url, urls) = preview_urls(
        &app.slug,
        &app.id,
        &summary.source_ref,
        &state.config.tenant_bases(),
    );
    Ok(PreviewDetail {
        target: summary,
        url,
        urls,
    })
}

/// MCP/HTTP shared read: the project's preview targets only (production is
/// excluded). Needs `project:read` on the project.
pub async fn list_previews(
    state: &AppState,
    access: &Access,
    project: &str,
) -> Result<Vec<TargetSummary>, ApiError> {
    let targets = super::deployments::list_targets(state, access, project).await?;
    Ok(targets
        .into_iter()
        .filter(|t| t.kind == "preview")
        .collect())
}

/// MCP/HTTP shared mutation: tear a preview target down — its environment
/// fleet and `envs/` storage first, then its target row, attempts, and
/// target-scoped grants. Needs `project:preview` on the project, or a
/// target-scoped preview grant naming the target. Production targets are
/// refused. The teardown runs detached from the request handler (a dropped
/// client cannot stop it partway), like the v1 environment delete.
pub async fn delete_preview(
    state: &AppState,
    access: &Access,
    project: &str,
    target_id: &str,
) -> Result<PreviewDeleted, ApiError> {
    let target_id = target_id.trim();
    // Scope before existence: a denied grant learns nothing about the
    // project or its targets (no 403/404 oracle either way).
    let app = super::projects::resolve_scoped_project(
        &state.pool,
        access,
        project,
        |access, canonical| {
            if can_delete_preview(access, canonical, target_id) {
                Ok(())
            } else {
                Err(ApiError::forbidden(
                    "grant cannot delete previews of this project",
                ))
            }
        },
    )
    .await?;
    let summary = target_summary(&state.pool, &app.id, target_id).await?;
    if summary.kind != "preview" {
        return Err(ApiError::bad("refusing to delete the production target"));
    }
    // Fleet + storage first (same guarded teardown the ref-deleted path
    // uses), target row last. An environment that was never deployed simply
    // has no row to tear down.
    let work_state = state.clone();
    let work_app = app.id.clone();
    let work_ref = summary.source_ref.clone();
    let work_target = target_id.to_string();
    let outcome = crate::service::detached::run(format!("preview:{work_target}"), async move {
        if let Some(env) = crate::db::get_environment_by_ref(&work_state.pool, &work_app, &work_ref)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?
        {
            crate::transfer::env_teardown::teardown_env_by_id(&work_state, &work_app, &env.id)
                .await
                .map_err(|e| ApiError::internal(format!("preview teardown failed: {e:#}")))?;
        }
        if let Err(e) =
            crate::edge::edge_table::push_routes(&work_state.pool, &work_state.config).await
        {
            tracing::warn!(error = %format!("{e:#}"), "caddy rewrite after preview delete");
        }
        if !crate::deployment_target::delete_target(&work_state.pool, &work_target)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?
        {
            return Err(ApiError::not_found("preview target not found"));
        }
        Ok(())
    })
    .await;
    let outcome_word = match &outcome {
        Ok(()) => "ok",
        Err(ApiError::NotFound(_)) => "missing",
        Err(_) => "failed",
    };
    audit_mutation(
        &state.pool,
        access,
        "preview.delete",
        &app.id,
        Some(target_id),
        None,
        outcome_word,
    )
    .await;
    outcome?;
    Ok(PreviewDeleted {
        target_id: target_id.to_string(),
        deleted: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An environment deploy fetches off the platform path: its key must
    /// resolve to the head sha through `fetch::artifact_sha`. A legacy
    /// `git/<slug>/<ref>/<sha>.bundle` key falls back to an S3 download of
    /// a bundle nothing writes (`object not found`), leaving the
    /// environment undeployed until the tip sweep heals it (private preview
    /// answers 404 instead of the sign-in challenge meanwhile).
    #[test]
    fn env_deploy_key_resolves_on_the_platform_path() {
        let sha = "efd9ba8f240f027d597516e84c6bbd9504536a25";
        let key = env_deploy_key("app-1", sha);
        assert_eq!(
            crate::deploy::fetch::artifact_sha(&key).as_deref(),
            Some(sha),
            "env deploy key fetches from the mirror/node, never S3: {key}"
        );
    }
}
