//! Preview environments (ROADMAP, Preview environments): list, create from a
//! branch, delete, toggle public, redeploy, and variable overrides.
//!
//! Role gates mirror `service::prs`: the control UI resolves the caller's app
//! role and passes it, and the runner re-checks it here. `view` reads, `push`
//! creates / deploys / sets variables, `admin` deletes and flips an
//! environment public. `environments.*`, `domains.*` and `env.*` predate the
//! role-carrying surfaces and gate only in the UI; these are new, so they gate
//! here too.

use crate::api_error::ApiError;
use crate::db;
use crate::host::deploy::{self, DeployTarget, DeployTrigger};
use crate::host::env_label;
use crate::host::git_identity::Actor;
use crate::host::{env_teardown, forge};
use crate::models::{App, AppEnv, Environment, EnvironmentKind};
use crate::AppState;

use super::apps::app_or_404;
use super::env::name_valid;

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
    crate::host::auto_deploy::annotate_environments(&state.pool, envs).await;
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
    if let Err(e) = crate::host::edge_table::push_routes(&state.pool, &state.config).await {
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
    // `service::detached`).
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
    // Same id-keyed wipe as the ref-driven path: it re-reads the row under the
    // app's push guard (so a queued ref teardown and this delete cannot wipe
    // the environment twice, and a recycle of the slug is never touched) and
    // is a no-op if that task already removed the row.
    env_teardown::teardown_env_by_id(state, &env.app_id, &env.id)
        .await
        .map_err(|e| ApiError::internal(format!("{e:#}")))?;
    // Sealed override values go with the environment (stack spec §4.8):
    // the rows are keyed by environment id with no FK cascade, and a
    // re-created name must never resurrect a dead secret.
    if let Err(e) =
        db::delete_sealed_for_owner(&state.pool, db::SecretOwner::Environment, &env.id).await
    {
        tracing::warn!(env_id = %env.id, error = %e, "environment deleted but its sealed env rows remain");
    }
    if let Err(e) = crate::host::edge_table::push_routes(&state.pool, &state.config).await {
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
    if let Err(e) = crate::host::edge_table::push_routes(&state.pool, &state.config).await {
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

/// The ref-isolated head of a bundle written by a push (or a web commit) for
/// this environment, with the deploy row pre-created so a caller learns its id
/// immediately: the build itself runs on its own task.
async fn spawn_deploy(
    state: &AppState,
    app: &App,
    env: Environment,
    sha: &str,
    actor: Option<&str>,
) -> Result<String, ApiError> {
    // Mirror the hidden-ref shape: `git/<slug>/<ref>/<sha>.bundle`, written by
    // `after_receive` for every ref a write moved.
    let key = format!("git/{}/{}/{sha}.bundle", app.slug, env.git_ref);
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
    db::set_env_override(&state.pool, env_id, &name, value)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    // Plaintext and sealed are exclusive: a plaintext write clears the
    // sealed twin so it can never resurface under a re-set name.
    db::delete_sealed_env(&state.pool, db::SecretOwner::Environment, env_id, &name)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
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
    db::delete_env_override(&state.pool, env_id, name)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    // Delete clears both rows, like every other env writer.
    db::delete_sealed_env(&state.pool, db::SecretOwner::Environment, env_id, name)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))
}
