//! App CRUD + sleep: the operations behind the `/v1/apps` routes.

use std::collections::BTreeMap;
use std::sync::LazyLock;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::api_error::ApiError;
use crate::authority::{self, Access, Resource, Scope};
use crate::db;
use crate::db::labels as project_labels;
use crate::deploy::lifecycle::slug_ok;
use crate::models::{App, AppSource, AppStateFrame, AppStatus, DesiredState, WriteGuard};
use crate::AppState;
use crate::{
    deploy,
    fleet::{sleep, supervisor},
    git::git_http,
    telemetry::logs,
    transfer::{import, purge, rename},
};

/// Serializes the per-account quota decision with the row insert (NOITE-APPS-001):
/// the quota is a count-then-insert, so two creates for one account could both
/// slip under the limit. It is deliberately the *only* thing this lock covers,
/// and it is taken after the slug lock — nothing acquires a slug guard while
/// holding it, so a create for slug A can never wait on a create or delete for
/// slug B. Slug exclusivity needs no global lock: create, rename and delete all
/// hold that slug's `push_guard`. Lock order: `AppLock` → slug guard →
/// `QUOTA_LOCK`.
static QUOTA_LOCK: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(|| tokio::sync::Mutex::new(()));

/// What a failing operation tells its caller: the step, a failure class in
/// tenant words, and a short ref whose full chain (store error text, bucket,
/// work-dir path, stderr) is in the runner log. The raw detail is never part of
/// the client message: prefixes, bucket names and local paths are internals,
/// and a transport error can carry a presigned URL (review finding, 2026-11-12).
fn step_failure(step: &str, detail: &str) -> String {
    let id = crate::models::new_id();
    let reference = &id[..8];
    tracing::warn!(reference, step, error = detail, "app request step failed");
    format!("{step}: {} (ref {reference})", failure_class(detail))
}

/// The failure class a step reports, from the raw chain. Kept coarse on
/// purpose: it tells the tenant what they can do (retry now, retry later, ask
/// the operator), never which path or bucket broke.
fn failure_class(detail: &str) -> &'static str {
    let text = detail.to_ascii_lowercase();
    if text.contains("timed out") || text.contains("timeout") {
        "timed out"
    } else if text.contains("accessdenied")
        || text.contains("access denied")
        || text.contains("forbidden")
        || text.contains("403")
    {
        "the storage service denied the request"
    } else if text.contains("notempty") || text.contains("not empty") {
        "the data is not empty yet"
    } else if text.contains("nosuchbucket") || text.contains("not found") || text.contains("404") {
        "the storage service could not find the data"
    } else if text.contains("connect")
        || text.contains("transport")
        || text.contains("unavailable")
        || text.contains("slowdown")
        || text.contains("503")
        || text.contains("502")
    {
        "the storage service is unavailable"
    } else {
        "an internal error"
    }
}

/// Fill the derived fields of a row on its way out: [`App::fleet_hold`] (the
/// supervisor's crash or OOM backoff, process state) and [`App::auto_deploy`]
/// (the automatic-deploy budget, derived from the deploy rows). Neither is a
/// column, so every read that answers a client annotates here — one helper so
/// the API and the state stream cannot disagree about whether an app is
/// held or paused.
async fn with_hold(state: &AppState, mut app: App) -> App {
    crate::fleet::supervisor::annotate_holds(&state.procs, std::slice::from_mut(&mut app)).await;
    annotate_auto_deploy(state, std::slice::from_mut(&mut app)).await;
    app
}

/// Fill each app's automatic-deploy state from its production deploy rows.
async fn annotate_auto_deploy(state: &AppState, apps: &mut [App]) {
    crate::deploy::auto_deploy::annotate_apps(&state.pool, apps).await;
}

/// The single "load the app or answer 404" helper every domain uses, so the
/// not-found body is uniform across every route.
pub async fn app_or_404(state: &AppState, id: &str) -> Result<App, ApiError> {
    match db::get_app(&state.pool, id).await {
        Ok(Some(app)) => Ok(with_hold(state, app).await),
        Ok(None) => Err(ApiError::not_found("app not found")),
        Err(e) => Err(ApiError::internal(e.to_string())),
    }
}

pub async fn list(state: &AppState) -> Result<Vec<App>, ApiError> {
    let mut apps: Vec<App> = db::list_apps(&state.pool)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        .into_iter()
        .filter(|app| !deleting(&app.id))
        .collect();
    crate::fleet::supervisor::annotate_holds(&state.procs, &mut apps).await;
    annotate_auto_deploy(state, &mut apps).await;
    Ok(apps)
}

pub async fn get(state: &AppState, id: &str) -> Result<App, ApiError> {
    let app = app_or_404(state, id).await?;
    if deleting(&app.id) {
        return Err(ApiError::not_found("app not found"));
    }
    Ok(app)
}

pub async fn get_by_slug(state: &AppState, slug: &str) -> Result<App, ApiError> {
    match db::get_app_by_slug(&state.pool, slug).await {
        Ok(Some(app)) if !deleting(&app.id) => Ok(with_hold(state, app).await),
        Ok(_) => Err(ApiError::not_found("app not found")),
        Err(e) => Err(ApiError::internal(e.to_string())),
    }
}

/// The service-plane create identity stored with the app row: enough for a
/// same-key retry (after a crash or a dropped caller) to finish that exact
/// project instead of adopting another.
#[derive(Debug, Clone)]
pub struct CreateIdentity {
    pub idem_key: String,
    pub principal_id: String,
    pub body_hash: String,
}

/// The destination embargo a create may ask for. The generation is
/// server-generated once per committed create and stays in the guard row; a
/// replay returns that project, never a new generation.
#[derive(Debug, Clone)]
pub struct CreateEmbargo {
    pub kind: String,
    pub operation_key: String,
    pub generation: String,
}

pub async fn create(
    state: &AppState,
    name: &str,
    slug: &str,
    user_id: Option<&str>,
    source: Option<&AppSource>,
) -> Result<App, ApiError> {
    create_with_identity(state, name, slug, user_id, source, None, None, None, None).await
}

/// [`create`] with the service-plane create identity stored atomically with
/// the app row, for a retry to reconcile against after a crash.
#[allow(clippy::too_many_arguments)]
pub async fn create_with_identity(
    state: &AppState,
    name: &str,
    slug: &str,
    user_id: Option<&str>,
    source: Option<&AppSource>,
    identity: Option<CreateIdentity>,
    initial_state: Option<&str>,
    embargo: Option<CreateEmbargo>,
    initial_limits: Option<&crate::db::NewLimits>,
) -> Result<App, ApiError> {
    let name = name.trim().to_string();
    let slug = slug.trim().to_lowercase();
    if name.is_empty() || !slug_ok(&state.config, &slug) {
        return Err(ApiError::bad("invalid name/slug"));
    }
    match crate::email::alias_taken(&state.pool, &slug, None).await {
        Ok(true) => return Err(ApiError::conflict("slug already taken as an email alias")),
        Ok(false) => {}
        Err(e) => return Err(ApiError::internal(format!("check email alias: {e}"))),
    }
    if let Some(state) = initial_state {
        if !db::PROJECT_STATES.contains(&state) {
            return Err(ApiError::bad(format!(
                "unknown state {state:?}: expected one of {}",
                db::PROJECT_STATES.join(", ")
            )));
        }
    }
    // The purge of a reused slug can outlast the control plane's lifecycle
    // bound (a deleted app with a large D1/telemetry history), and a caller
    // that aborts must not cancel the create halfway: the row would never
    // land while the prefix was partly deleted. Run it as its own task; a
    // dropped caller only drops the waiter, and the retry finds the row.
    let state = state.clone();
    let user_id = user_id.map(str::to_string);
    let source = source.cloned();
    let initial_state = initial_state.map(str::to_string);
    let initial_limits = initial_limits.cloned();
    super::detached::run(format!("create:{slug}"), async move {
        let out = create_inner(
            &state,
            &name,
            &slug,
            user_id.as_deref(),
            source.as_ref(),
            identity.as_ref(),
            initial_state.as_deref(),
            embargo.as_ref(),
            initial_limits.as_ref(),
        )
        .await;
        if let Err(e) = &out {
            tracing::warn!(slug = %slug, error = %e, "app create failed");
        }
        out
    })
    .await
}

#[allow(clippy::too_many_arguments)]
async fn create_inner(
    state: &AppState,
    name: &str,
    slug: &str,
    user_id: Option<&str>,
    source: Option<&AppSource>,
    identity: Option<&CreateIdentity>,
    initial_state: Option<&str>,
    embargo: Option<&CreateEmbargo>,
    initial_limits: Option<&crate::db::NewLimits>,
) -> Result<App, ApiError> {
    // A2/A3: refuse a bad import URL before anything is created — the async
    // task only ever runs a source this validated.
    let git_source = match source {
        Some(AppSource::Git(git)) => {
            import::github_url(&git.url).map_err(ApiError::bad)?;
            if let Some(reference) = &git.reference {
                import::import_ref(reference).map_err(ApiError::bad)?;
            }
            if let Some(path) = &git.path {
                import::import_path(path).map_err(ApiError::bad)?;
            }
            Some(git)
        }
        Some(AppSource::Blank) | None => None,
    };
    // A background purge of this slug (the app that held it was just deleted)
    // asks to end before we queue on the slug lock: the wipe yields at its next
    // batch, so a re-create never waits out a heavy wipe. We run the wipe
    // ourselves below, under the lock, so nothing is skipped.
    purge::stop(slug);
    // R-12: the purge destroys the same `git/<slug>/` + `fleets/<slug>/`
    // prefixes pushes write under the slug lock, so the guard is held across
    // purge → init → insert (lock order: slug guard → QUOTA_LOCK). A push to a
    // half-created slug either lands fully before the purge or waits for the
    // row. The guard is also what serializes two creates for one slug — and it
    // is per slug, so a slow create or delete of another app is never in the
    // way (a process-wide create lock used to stall every create behind one
    // slow purge: owner report, 2026-11-12).
    let _push = state.wal.lock(slug).await;
    match db::get_app_by_slug(&state.pool, slug).await {
        Ok(Some(_)) => return Err(ApiError::conflict("slug already taken")),
        Ok(None) => {}
        Err(e) => {
            let step = step_failure("could not check the slug", &e.to_string());
            return Err(ApiError::internal(format!("create {slug}: {step}")));
        }
    }
    // An unfinished rename reserves this slug: its target prefix may hold the
    // only copy of the app's moved objects, so wiping it here would destroy
    // them. Refuse with a distinct conflict that names the way out — the
    // owner's own app can retry that rename or cancel it, another account's
    // marker is simply not theirs to resolve.
    if crate::transfer::rename::target_reserved(&state.config, slug).await {
        let label = match crate::transfer::rename::reserved_target(&state.config, slug).await {
            Some(marker) => {
                let owner = user_id
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .unwrap_or("local");
                let own_app = owner != "local"
                    && db::get_app(&state.pool, &marker.app_id)
                        .await
                        .ok()
                        .flatten()
                        .is_some_and(|app| app.user_id == owner);
                if own_app {
                    format!(
                        "this app has an unfinished rename to {slug}; retry it or rename back to {} to cancel",
                        marker.from
                    )
                } else {
                    "the slug is reserved by an unfinished rename of another app".to_string()
                }
            }
            // The file reserves the slug even when it cannot be read; the
            // resume pass removes a truly malformed marker.
            None => "the slug is reserved by an unfinished rename of another app".to_string(),
        };
        return Err(ApiError::conflict(label));
    }
    // Always wipe leftover S3/local data for this slug before the new row lands
    // — safe now: no row exists for it (checked just above, under this guard).
    // Callers of `purge_slug` hold the slug's push guard (see its docs); the
    // `_push` guard above is that holder for this path.
    match purge::purge_slug(
        &state.config,
        &state.procs,
        &state.logs,
        state.wal.sync(),
        slug,
        supervisor::StopGrace::NORMAL,
        None,
        false,
    )
    .await
    {
        Ok(purge::Purged::Done) => {
            // The prefixes are empty and no row owns the slug (checked under
            // this guard). The dead generation's telemetry and fleet marks go
            // before the row lands: once it exists nothing retries them, and
            // a reused slug or label would inherit the dead fleet's position.
            // A failure fails the create — the tombstones stay for the resume
            // pass, which re-checks the row and converges.
            if let Err(e) =
                purge::clear_app_telemetry_and_purges(&state.config, &state.pool, slug).await
            {
                let step = step_failure(
                    "could not clear the slug's leftover telemetry",
                    &format!("{e:#}"),
                );
                return Err(ApiError::internal(format!("create {slug}: {step}")));
            }
        }
        Ok(purge::Purged::Stopped) => {
            return Err(ApiError::internal(format!(
                "create {slug}: the leftover wipe was stopped before it finished; retry the create"
            )))
        }
        Err(e) => {
            let step = step_failure("could not clear the deleted app's data", &format!("{e:#}"));
            return Err(ApiError::internal(format!("create {slug}: {step}")));
        }
    }
    let subdomain = format!("{slug}.{}", state.config.base_domain);
    let owner = user_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("local");
    if owner != "local" {
        match db::count_apps_for_user(&state.pool, owner).await {
            Ok(count) if count >= i64::from(state.config.max_apps_per_user) => {
                return Err(ApiError::conflict(format!(
                    "app limit reached ({} per account)",
                    state.config.max_apps_per_user
                )));
            }
            Ok(_) => {}
            Err(e) => {
                let step = step_failure("could not count the account's apps", &e.to_string());
                return Err(ApiError::internal(format!("create {slug}: {step}")));
            }
        }
    }
    // A0: both bare mirrors exist, HEAD at `main`, before the app row does — a
    // failure here leaves no half-created app behind.
    if let Err(e) = git_http::init_repos(state, slug).await {
        let step = step_failure(
            "could not initialize the git repositories",
            &format!("{e:#}"),
        );
        return Err(ApiError::internal(format!("create {slug}: {step}")));
    }
    // No credential row: only a scoped provider (Phase 4) mints one.
    // Ports are claimed, not just picked: the claim holds the allocator lock
    // until the row below lands, so a concurrent environment create cannot
    // take the same pair (SPEC, Ports).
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
        other => ApiError::internal(format!("create {slug}: no fleet ports: {other}")),
    })?;
    let app = {
        // The quota count and the insert are one decision: the early check
        // above fails fast, this one makes the limit exact when two creates for
        // one account land together.
        let _quota = QUOTA_LOCK.lock().await;
        if owner != "local" {
            match db::count_apps_for_user(&state.pool, owner).await {
                Ok(count) if count >= i64::from(state.config.max_apps_per_user) => {
                    return Err(ApiError::conflict(format!(
                        "app limit reached ({} per account)",
                        state.config.max_apps_per_user
                    )));
                }
                Ok(_) => {}
                Err(e) => {
                    let step = step_failure("could not count the account's apps", &e.to_string());
                    return Err(ApiError::internal(format!("create {slug}: {step}")));
                }
            }
        }
        let new = db::NewApp {
            internal: ports.internal,
            listen: ports.listen,
            name,
            slug,
            subdomain: &subdomain,
            user_id: owner,
        };
        let stored = match (identity, initial_state, embargo, initial_limits) {
            // Preserve the legacy/default paths byte for byte.
            (None, None, None, None) => db::create_app(&state.pool, &state.config, new).await,
            (Some(identity), None, None, None) => {
                let pending = db::NewCreatePending {
                    idem_key: &identity.idem_key,
                    principal_id: &identity.principal_id,
                    body_hash: &identity.body_hash,
                };
                db::create_app_with_pending(&state.pool, &state.config, new, Some(&pending)).await
            }
            _ => {
                let pending = identity.map(|identity| db::NewCreatePending {
                    idem_key: &identity.idem_key,
                    principal_id: &identity.principal_id,
                    body_hash: &identity.body_hash,
                });
                let new_embargo = embargo.map(|embargo| db::NewWriteEmbargo {
                    kind: &embargo.kind,
                    operation_key: &embargo.operation_key,
                    generation: &embargo.generation,
                });
                db::create_app_initial(
                    &state.pool,
                    &state.config,
                    new,
                    pending.as_ref(),
                    initial_state,
                    new_embargo.as_ref(),
                    initial_limits,
                )
                .await
            }
        };
        stored.map_err(|e| {
            let step = step_failure("could not store the app", &e.to_string());
            ApiError::internal(format!("create {slug}: {step}"))
        })?
    };
    drop(ports);
    // The project's source repo on the platform node, keyed by the immutable
    // project id the insert just generated: a retried create converges
    // (`ALREADY_EXISTS` reads as success) instead of forking a second
    // incarnation. A failure removes the row again so the retry is clean
    // (leftover rows trap it on "slug taken"); if that removal fails, the
    // tip sweep still heals the missing repo.
    if let Err(e) = crate::source::platform::ensure_repo(&state.pool, &state.config, &app.id).await
    {
        let _ = db::delete_app(&state.pool, &app.id).await;
        let step = step_failure(
            "could not create the project's source repository",
            &format!("{e:#}"),
        );
        return Err(ApiError::internal(format!("create {slug}: {step}")));
    }
    // The state row committed with the app row, so the edge table can be
    // rebuilt before the response. Best-effort: the reconcile tick pushes the
    // same table, and a failed push must not turn a committed create into an
    // error (the row and its state are already authoritative).
    if initial_state.is_some_and(|state| state != "active") {
        if let Err(e) = crate::edge::edge_table::push_routes(&state.pool, &state.config).await {
            tracing::warn!(
                slug = %app.slug,
                error = %format!("{e:#}"),
                "edge push after creating a non-active project"
            );
        }
    }
    let Some(git) = git_source else {
        return Ok(with_hold(state, app).await);
    };
    // An import is a background job (A2): store the source so it can be retried,
    // flip the status, and answer at once.
    let stored = serde_json::to_string(&AppSource::Git(git.clone()))
        .map_err(|e| ApiError::internal(e.to_string()))?;
    db::set_app_import_source(&state.pool, &app.id, Some(&stored))
        .await
        .map_err(|e| {
            let step = step_failure("could not store the import source", &e.to_string());
            ApiError::internal(format!("create {slug}: {step}"))
        })?;
    db::write_app_status(
        &state.pool,
        &app.id,
        AppStatus::Importing,
        None,
        None,
        WriteGuard::Table,
    )
    .await
    .map_err(|e| {
        let step = step_failure("could not mark the app as importing", &e.to_string());
        ApiError::internal(format!("create {slug}: {step}"))
    })?;
    let app = app_or_404(state, &app.id).await?;
    // A row created a moment ago cannot be held by another attempt, so the
    // claim always succeeds here.
    let _ = import::spawn(state, app.clone(), git.clone());
    Ok(app)
}

/// Retry a failed import (A2) with the source stored on the app row.
pub async fn retry_import(state: &AppState, id: &str) -> Result<App, ApiError> {
    ensure_not_deleting(id)?;
    let app = app_or_404(state, id).await?;
    crate::service::fence::require_writable(&state.pool, &app.id).await?;
    let Some(stored) = app.import_source.clone() else {
        return Err(ApiError::bad("this app was not created from an import"));
    };
    let source: AppSource = serde_json::from_str(&stored)
        .map_err(|e| ApiError::internal(format!("stored import source is unreadable: {e}")))?;
    let AppSource::Git(git) = source else {
        return Err(ApiError::bad("this app was not created from an import"));
    };
    // The status write is the gate: only a state an import can start from
    // (pending, provisioned, error, stopped, failed) moves to `importing`, so
    // Retry can no longer drag a running or deploying app back to
    // `importing` while its fleet keeps serving.
    let written = db::write_app_status(
        &state.pool,
        &app.id,
        AppStatus::Importing,
        None,
        None,
        WriteGuard::Table,
    )
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;
    if let crate::models::StatusWrite::Refused { current } = written {
        return Err(ApiError::conflict(match current {
            AppStatus::Running | AppStatus::Sleeping => {
                "the app is deployed; an import cannot replace it"
            }
            _ => "the app is busy; retry after its current operation",
        }));
    }
    // The claim is the gate against a second concurrent retry: `spawn`
    // takes it atomically, so exactly one attempt runs and the loser answers
    // the same conflict a live import does. An `importing` row with no claim
    // is an import interrupted by a restart — what Retry is for.
    let app = app_or_404(state, &app.id).await?;
    if !import::spawn(state, app.clone(), git) {
        return Err(ApiError::conflict("an import is already running"));
    }
    Ok(app)
}

pub async fn patch(state: &AppState, id: &str, desired: Option<&str>) -> Result<App, ApiError> {
    ensure_not_deleting(id)?;
    if let Some(desired) = desired {
        // A transfer destination owns the lifecycle until release. Neither a
        // start nor a stop may move past the embargo on the operator path.
        crate::service::fence::require_writable(&state.pool, id).await?;
        let Some(ds) = DesiredState::parse(desired) else {
            return Err(ApiError::bad("desiredState must be running|stopped"));
        };
        let applied = db::patch_app_desired_guarded(&state.pool, id, ds)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;
        if !applied {
            return Err(ApiError::conflict_code(
                crate::service::fence::CODE_QUIESCED,
                "project is quiesced for migration; resume it before starting it",
            ));
        }
        // A stop parks the route (and a start restores it): push now.
        if let Err(e) = crate::edge::edge_table::push_routes(&state.pool, &state.config).await {
            tracing::warn!(app_id = %id, error = %format!("{e:#}"), "edge push after desired-state patch");
        }
    }
    app_or_404(state, id).await
}

pub async fn rename(
    state: &AppState,
    id: &str,
    name: Option<&str>,
    slug: Option<&str>,
) -> Result<App, ApiError> {
    let name = name.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let slug = slug
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty());
    if name.is_none() && slug.is_none() {
        return Err(ApiError::bad("name or slug required"));
    }
    // The move (local dirs, three S3 prefixes, then the row) can outlast the
    // control plane's call bound on a store with real data. Run it as its own
    // task: a timed-out caller only drops the waiter, and the rename still
    // finishes; a retry with the same slug then sees it already applied.
    let state = state.clone();
    let id = id.to_string();
    super::detached::run(format!("rename:{id}"), async move {
        let out = match ensure_not_deleting(&id) {
            Ok(()) => rename_inner(&state, &id, name.as_deref(), slug.as_deref()).await,
            Err(e) => Err(e),
        };
        if let Err(e) = &out {
            tracing::warn!(app_id = %id, error = %e, "app rename failed");
        }
        out
    })
    .await
}

async fn rename_inner(
    state: &AppState,
    id: &str,
    name: Option<&str>,
    slug: Option<&str>,
) -> Result<App, ApiError> {
    // A migration fence owns the source layout: renaming moves git/,
    // fleets/ and envs/ prefixes, which a mover's copy may be reading.
    let app = app_or_404(state, id).await?;
    crate::service::fence::require_writable(&state.pool, &app.id).await?;
    // R-03: two apps renaming onto one slug must not both move prefixes. The
    // slug's `push_guard` is what serializes them now (`rename_app` takes both
    // slugs' guards and re-checks the target under them), so no process-wide
    // lock is involved: a rename of app A never delays a create or another
    // rename of app B. This check is only the cheap, early 409.
    if let Some(s) = &slug {
        if !slug_ok(&state.config, s) {
            return Err(ApiError::bad("invalid slug"));
        }
        match crate::email::alias_taken(&state.pool, s, Some(id)).await {
            Ok(true) => return Err(ApiError::conflict("slug already taken as an email alias")),
            Ok(false) => {}
            Err(e) => {
                return Err(ApiError::internal(format!("check email alias: {e}")));
            }
        }
        match db::get_app_by_slug(&state.pool, s).await {
            Ok(Some(other)) if other.id != id => {
                return Err(ApiError::conflict("slug already taken"))
            }
            Ok(_) => {}
            Err(e) => {
                let step = step_failure("could not check the slug", &e.to_string());
                return Err(ApiError::internal(format!("rename {id}: {step}")));
            }
        }
    }
    match rename::rename_app(
        &state.config,
        &state.pool,
        &state.procs,
        &state.logs,
        &state.deploying,
        state.wal.sync(),
        id,
        name,
        slug,
    )
    .await
    {
        Ok(app) => Ok(with_hold(state, app).await),
        // `rename_app` reports intent as anyhow strings; keep the mapping here
        // so the routes cannot drift on it.
        Err(e) => {
            let msg = format!("{e:#}");
            if msg.contains(crate::transfer::rename::FENCE_BLOCKED) {
                Err(ApiError::conflict_code(
                    crate::service::fence::CODE_QUIESCED,
                    "the project is fenced for migration; resume it before renaming",
                ))
            } else if msg.contains("deploy in flight") {
                Err(ApiError::conflict(msg))
            } else if msg.contains("reserved by an unfinished rename")
                || msg.contains("has an unfinished rename")
                || msg.contains("the pending rename")
            {
                // A reserved target (or this app's own unfinished move) is a
                // conflict the client resolves by retrying or cancelling.
                Err(ApiError::conflict(msg))
            } else if msg.contains("invalid slug") || msg.contains("app not found") {
                Err(ApiError::bad(msg))
            } else if msg.contains("slug already taken") || msg.contains("UNIQUE constraint") {
                // Late loser of a slug race: the row write refused it after
                // the moves. Still a 409, never a 500.
                Err(ApiError::conflict("slug already taken"))
            } else {
                // The raw chain can carry a presigned URL (the store's
                // transport errors do); only the log gets it.
                let step = step_failure("could not move the app", &msg);
                Err(ApiError::internal(format!("rename {id}: {step}")))
            }
        }
    }
}

/// What a delete call reports: finished, or still running in the background
/// (a deploy in flight holds the app; the row, slug and data wipe are done).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Deletion {
    Done,
    InProgress,
}

/// How long a delete call waits for the row to be gone before answering
/// [`Deletion::InProgress`]: under the control plane's 5 s bound on every
/// runner call, so a delete that has to wait
/// out an in-flight deploy never surfaces as a timeout.
const DELETE_ANSWER_WITHIN: Duration = Duration::from_secs(3);

/// How long the best-effort cleanup after the row delete may take. The app
/// row, the slug's push guard and the data wipe are all already released when
/// it starts, so a hung provider call can only delay this task; the bound also
/// stops a permanently stuck provider from leaking the detached task and its
/// in-memory delete marker.
const DELETE_CLEANUP_WITHIN: Duration = Duration::from_secs(30);

/// How long the delete may spend revoking the app's store keys before it
/// releases the slug. The row transaction already marked them `revoking`; this
/// bound is only so a hung provider cannot keep the slug unusable.
const REVOKE_BEFORE_RELEASE_WITHIN: Duration = Duration::from_secs(5);

/// Where one app's delete is (RDEP-6). There is no DB column for it on
/// purpose (a hard DELETE is the only removal path): the phases live in the
/// process, and a runner restart mid-delete leaves the app stopped and
/// listed again, which a second delete finishes.
///
/// ```mermaid
/// stateDiagram-v2
///   [*] --> Stopping: DELETE claims the app (hidden from list/get)
///   Stopping --> Cleanup: the fleets are stopped, the row is gone and the slug is free
///   Cleanup --> [*]: routes, credential revoke and tokens done (bounded)
///   Stopping --> [*]: stopping failed; the row stays stopped and listed again
/// ```
///
/// The data wipe (local dirs + S3 prefixes) is deliberately *not* a phase: it
/// runs as a background chore after the slug is free, and the caller's answer
/// never waits for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeletePhase {
    /// Claimed: the fleet is stopping and the row is about to go.
    Stopping,
    /// The row is deleted and the slug released; only best-effort cleanup
    /// (routes, scoped credentials, operator tokens) is still running.
    Cleanup,
}

/// The in-process delete registry: one phase per app being deleted. The
/// phase is the only state; every read and write goes through this type, so
/// "is this app being deleted" has one answer.
#[derive(Default)]
struct Deletions {
    phases: std::sync::Mutex<std::collections::HashMap<String, DeletePhase>>,
}

impl Deletions {
    fn guard(&self) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, DeletePhase>> {
        self.phases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Claim `id` for a delete. `false` = one is already running (the caller
    /// reports [`Deletion::InProgress`] instead of starting a second one).
    fn begin(&self, id: &str) -> bool {
        self.guard()
            .insert(id.to_string(), DeletePhase::Stopping)
            .is_none()
    }

    /// Move a claimed app on. Only ever Stopping → Cleanup, and only while the
    /// app is still claimed.
    fn advance(&self, id: &str, next: DeletePhase) {
        if let Some(phase) = self.guard().get_mut(id) {
            *phase = next;
        }
    }

    fn phase(&self, id: &str) -> Option<DeletePhase> {
        self.guard().get(id).copied()
    }

    /// Release the claim: the delete finished (or failed, and a retry may
    /// start again).
    fn finish(&self, id: &str) {
        self.guard().remove(id);
    }
}

static DELETIONS: LazyLock<Deletions> = LazyLock::new(Deletions::default);

/// An app is hidden from every caller from the moment its delete starts
/// ([`list`], [`get`], [`get_by_slug`]), and every other mutation refuses it
/// (the row is about to be purged; a late write would land on a freed slug).
pub(crate) fn deleting(id: &str) -> bool {
    DELETIONS.phase(id).is_some()
}

/// Claim `id` for a delete, for tests outside this module that need the
/// registry in a known phase.
#[cfg(test)]
pub(crate) fn deleting_claim_for_test(id: &str) -> bool {
    DELETIONS.begin(id)
}

/// Release a claim taken by [`deleting_claim_for_test`].
#[cfg(test)]
pub(crate) fn deleting_release_for_test(id: &str) {
    DELETIONS.finish(id);
}

/// Refuse a mutation of an app whose delete is running. Reuses the delete's
/// own conflict vocabulary: the caller retries once it is gone.
fn ensure_not_deleting(id: &str) -> Result<(), ApiError> {
    if deleting(id) {
        return Err(ApiError::conflict("app is being deleted"));
    }
    Ok(())
}

/// A delete's row read: keep the 404/conflict vocabulary, but a DB failure is
/// a step with a failure class and a `ref`, never the raw driver chain.
fn delete_read_error(id: &str, error: ApiError) -> ApiError {
    match error {
        ApiError::Internal(detail) => {
            let step = step_failure("could not read the app", &detail);
            ApiError::internal(format!("delete {id}: {step}"))
        }
        other => other,
    }
}

/// An app's delete claim, released on drop — however the task ends, a panic
/// included, so a marker can never hide an app from every listing until a
/// restart.
struct DeletionGuard(String);

impl Drop for DeletionGuard {
    fn drop(&mut self) {
        DELETIONS.finish(&self.0);
    }
}

pub async fn delete(state: &AppState, id: &str) -> Result<Deletion, ApiError> {
    let app = app_or_404(state, id)
        .await
        .map_err(|e| delete_read_error(id, e))?;
    // A delete purges the very prefixes a mover copies: a fenced project
    // must be resumed (or the fence abandoned) before it can be destroyed.
    // A destination embargo allows only its settled delete phases; an active
    // staged import must be abandoned first. This admission is re-checked
    // after the deploy claim and the project lifecycle lock below.
    crate::service::fence::require_deletable(&state.pool, &app.id).await?;
    if !DELETIONS.begin(&app.id) {
        return Ok(Deletion::InProgress);
    }
    // A dropped HTTP handler must not cancel the purge halfway (see
    // `crate::service::detached`): the work runs as its own task, and the timeout
    // below only stops waiting for it.
    let state = state.clone();
    let id = app.id;
    let work = super::detached::run(format!("app:{id}"), async move {
        // Released however the task ends (a panic included): a marker left
        // behind would hide the app from every listing until a restart.
        let _marker = DeletionGuard(id.clone());
        let out = delete_inner(&state, &id).await;
        if let Err(e) = &out {
            // The caller may be long gone: the log and the row are where a
            // failed delete shows. The app stays stopped; deleting it again
            // retries.
            tracing::warn!(app_id = %id, error = %e, "app delete failed");
            let note = format!("{e}; delete the app again to retry");
            if let Err(db_error) = db::write_app_status(
                &state.pool,
                &id,
                AppStatus::Stopped,
                Some(&note),
                None,
                WriteGuard::Table,
            )
            .await
            {
                tracing::warn!(app_id = %id, error = %db_error, "could not record the failed delete");
            }
        }
        out
    });
    match tokio::time::timeout(DELETE_ANSWER_WITHIN, work).await {
        Ok(out) => out.map(|()| Deletion::Done),
        Err(_) => Ok(Deletion::InProgress),
    }
}

async fn delete_inner(state: &AppState, id: &str) -> Result<(), ApiError> {
    let app = app_or_404(state, id)
        .await
        .map_err(|e| delete_read_error(id, e))?;
    // Same lock as deploy: wait out an in-flight build before stopping
    // anything. The row is deleted while the claim is still held (R-01): a
    // waiter that acquires after us must find no row and bail instead of
    // building into the just-purged prefix. Ordering here is AppLock → slug
    // lock (see [`ryuz_git::GitSync`]); `purge_slug` requires its callers to
    // hold the slug's lock. The guard releases on every return below — and on
    // cancel or panic — so a dropped delete can never wedge later deletes
    // behind a stale "deploy in flight".
    let Some(claim) =
        deploy::claim_wait_owned(&state.deploying, &app.id, Duration::from_secs(120)).await
    else {
        return Err(ApiError::conflict(
            "delete failed: a deploy is still in flight; retry the delete shortly",
        ));
    };
    // Serialize the rest with every transfer import/abandon and fence
    // operation on this app: a transfer that already owns the lock finishes
    // first, and its settled phase is what the recheck below sees. The order
    // is deploy claim -> lifecycle lock (transfer paths take the lifecycle
    // lock only; quiesce takes the deploy claim only), so there is no cycle.
    // The guard lives until the row is deleted, so no transfer can claim into
    // these prefixes between the proof and the purge.
    let _lifecycle = super::project_lock::acquire(&app.id).await;
    // The fence check in `delete` ran before this claim. A quiesce can have
    // certified while the claim was queued behind a deploy; re-check now that
    // no other owner exists, or the purge would destroy the source the fence
    // just proved stopped.
    crate::service::fence::require_deletable(&state.pool, &app.id).await?;
    // Re-read the row: the persona above may have waited out a deploy, and a
    // rename (which wins the AppLock too) can have moved the app to another
    // slug in that window. Everything below — the fleet stop, the wipe, the
    // row delete — must act on the slug the row has *now*, or it would free
    // the wrong slug and leave this app's data orphaned as another tenant's
    // inheritance.
    let app = match db::get_app(&state.pool, id).await {
        Ok(Some(app)) => app,
        Ok(None) => {
            return Err(ApiError::not_found(
                "delete failed: the app is already gone",
            ))
        }
        Err(e) => {
            let step = step_failure("could not read the app", &e.to_string());
            return Err(ApiError::internal(format!("delete {id}: {step}")));
        }
    };
    // The telemetry marks are keyed by fleet key (`<slug>`, `<slug>.<label>`)
    // and outlive the rows in this process, exactly as an environment
    // teardown's do: a slug or label reused after this delete must start from
    // the floor instead of inheriting the dead fleet's watermark and "already
    // compacted" hours. The labels are read before the row goes (the cascade
    // takes the environment rows). The environment ids ride along for the
    // sealed-env cleanup below, which is also keyed by owner id.
    let mut env_ids: Vec<String> = Vec::new();
    let env_keys: Vec<String> = match db::list_environments(&state.pool, &app.id).await {
        Ok(envs) => {
            env_ids.extend(envs.iter().map(|env| env.id.clone()));
            envs.iter()
                .map(|env| supervisor::env_fleet_key(&app.slug, &env.label))
                .collect()
        }
        Err(e) => {
            // Only in-memory marks read this: never fail a delete for it.
            tracing::warn!(app_id = %app.id, error = %e, "could not read the environments for the telemetry marks");
            Vec::new()
        }
    };
    // The delete claim (taken by `delete` before this task starts) is what
    // closes import admission: a retry that passed its own check cannot
    // register a new attempt now, and anything registered is swept below.
    let _direct_claim = DELETIONS.begin(id).then(|| DeletionGuard(id.to_string()));
    // A background import is part of this delete: stop it and wait for it to
    // end before the wipe. A clone that finishes late would publish
    // `refs/heads/main` under the slug this delete is about to free, and the
    // next app to take that slug would inherit the imported tree.
    if import::cancel_and_wait(&app.id).await {
        tracing::info!(app_id = %app.id, "import stopped for delete");
    }
    // R-02: a concurrent push writes under the slug lock across git + S3 +
    // manifest; the wipe must not run inside one of those writes.
    let push = state.wal.lock(&app.slug).await;
    // Mark it stopped before the fleet goes down: an app still marked running
    // is respawned in that window by the reconcile loop or by a wake. A failed
    // delete leaves the app stopped, which a retried delete finishes.
    if let Err(e) = db::patch_app_desired(&state.pool, &app.id, DesiredState::Stopped).await {
        let step = step_failure("could not stop the app", &e.to_string());
        return Err(ApiError::internal(format!("delete {}: {step}", app.slug)));
    }
    // The generation check every spawn path honors (same contract as the
    // environment teardown's mark, under the same proc-map lock the claim
    // takes): from here no deploy, wake, reconcile tick or restart may
    // (re)start this app's fleets, so the row delete below hands the allocator
    // port pairs no live process holds. After the stopped mark above, so a
    // failed stop leaves no live app marked.
    supervisor::mark_app_teardown(&state.procs, &app.id).await;
    // Remember whether anything was running before the stops remove the map
    // entries: the background wipe must still settle when it killed a node,
    // and `any_fleet` inside it would see the map already empty.
    let had_fleet = supervisor::any_fleet(&state.procs, &app.slug).await;
    // Stop what serves the slug now. This is the cheap part of the teardown;
    // the expensive part (local dirs + three S3 prefixes) runs as a background
    // chore below, after the slug is free.
    supervisor::stop_fleet(&state.procs, &app.slug, supervisor::StopGrace::FOR_DELETE).await;
    supervisor::stop_environment_fleets(&state.procs, &app.slug, supervisor::StopGrace::FOR_DELETE)
        .await;
    // A spawn that claimed before the mark can have its child outside the map
    // when the stops above ran. Wait for every such claim to finish — adopted
    // then stopped above, or refused at adoption and killed and reaped —
    // before the row delete below frees the ports. Event-driven on the claim
    // completion, not a settle sleep.
    supervisor::wait_for_inflight_spawns(&app.slug).await;
    for key in &env_keys {
        supervisor::wait_for_inflight_spawns(key).await;
    }
    logs::clear(&state.logs, &app.slug).await;
    crate::telemetry::metrics::forget_fleet(&app.slug);
    for key in &env_keys {
        crate::telemetry::metrics::forget_fleet(key);
    }
    // The project's source repo goes before the row: identity is the project
    // id (never the slug), so no guard or ordering with the prefix wipe is
    // needed, and a failure fails the delete (a retry converges: the delete
    // is idempotent and the repo delete is too).
    if let Err(e) = crate::source::platform::delete_repo(&state.pool, &state.config, &app.id).await
    {
        let step = step_failure(
            "could not delete the project's source repository",
            &format!("{e:#}"),
        );
        return Err(ApiError::internal(format!("delete {}: {step}", app.slug)));
    }
    // Row first. Every edge path resolves a host from the row (`app_for_host`,
    // `app_for_slug`), so from this moment the slug answers "no app" — the
    // reported "paused page for a deleted app" was the row lingering, stopped,
    // for the whole wipe. The slug is free here too, so a re-create does not
    // wait for the wipe. `delete_app` writes the purge tombstone and marks the
    // app's scoped keys `revoking` in the same transaction, so nothing below
    // can be lost (and no old key outlives the freed slug) if this task dies.
    // A pending rename marker is deliberately *not* dropped here. It records
    // that an unfinished attempt may already have moved this app's objects
    // under the target slug; with the row gone, those objects belong to
    // nobody. Keeping the marker reserves the target until the rename resume
    // pass wipes it (under the target's guard) and only then removes the
    // marker: a failed delete preserves it, a successful one leaves its
    // target for that pass, and a boot-time pass covers a crash.
    // The row delete is fenced against credential minting: a mint that is
    // already in flight either commits first (this transaction marks its row
    // `revoking`, swept below) or sees the app gone and revokes its key.
    let delete_result = db::delete_app(&state.pool, id).await;
    delete_result.map_err(|e| {
        let step = step_failure("could not remove the app row", &e.to_string());
        ApiError::internal(format!("delete {}: {step}", app.slug))
    })?;
    // The app's metrics rows go with its row: the environment cascade takes
    // the environment rows but nothing touches the telemetry tables, so a
    // deleted app's counters, log ring, error rows and metric versions would
    // otherwise linger until the retention prune (which never touches some of
    // them). Keyed by the never-reused app id, so a re-created slug is
    // unaffected. Best-effort: the purge resume pass retries whatever a crash
    // leaves behind.
    crate::telemetry::logs::tombstone_app(&app.id).await;
    // The dead ids never sleep or wake again; evict their transition locks
    // so the map does not grow with every delete.
    sleep::evict_lock(&app.id);
    for env_id in &env_ids {
        sleep::evict_lock(env_id);
    }
    if let Err(e) = db::delete_app_telemetry(&state.pool, &app.id).await {
        tracing::warn!(app_id = %app.id, error = %e, "app deleted but its metrics rows remain; the purge resume pass retries");
    }
    // The durable fleet marks go too: the watermark and compaction rows are
    // keyed by fleet key (`<slug>`, `<slug>.<label>`), and a reused slug or
    // label must start from the floor instead of inheriting the dead fleet's
    // position. The in-memory copies went above; the labels were read before
    // the row (and its cascade) went.
    for key in std::iter::once(&app.slug).chain(env_keys.iter()) {
        if let Err(e) = db::delete_metric_watermarks_for(&state.pool, key).await {
            tracing::warn!(app_id = %app.id, error = %e, "app deleted but its ingest watermark remains; the purge resume pass retries");
        }
        if let Err(e) = db::delete_compactions_for(&state.pool, key).await {
            tracing::warn!(app_id = %app.id, error = %e, "app deleted but its compaction marks remain; the purge resume pass retries");
        }
    }
    // Sealed env values go with the app (stack spec §4.8): project rows and
    // every preview environment's overrides. The rows are keyed by owner id
    // with no FK cascade; ids are never reused, but a re-set name under a
    // re-created owner must never resurrect a dead secret. Best-effort with
    // a loud warn, like the telemetry rows above.
    if let Err(e) = db::delete_sealed_for_owner(&state.pool, db::SecretOwner::App, &app.id).await {
        tracing::warn!(app_id = %app.id, error = %e, "app deleted but its sealed env rows remain");
    }
    for env_id in &env_ids {
        if let Err(e) =
            db::delete_sealed_for_owner(&state.pool, db::SecretOwner::Environment, env_id).await
        {
            tracing::warn!(app_id = %app.id, env_id = %env_id, error = %e, "app deleted but an environment's sealed env rows remain");
        }
    }
    // Cloudflare custom hostnames go with the app (stack spec §4.5): the
    // CF objects delete best-effort at Cloudflare first, then the tracking
    // rows drop. A refused CF delete only warns; the claim rows are already
    // gone with the app row's cascade.
    match db::list_cf_for_app(&state.pool, &app.id).await {
        Ok(tracked) => {
            let tracked: Vec<db::DomainCf> = tracked;
            for row in &tracked {
                super::domains::delete_cf_best_effort(
                    state,
                    &row.cf_id,
                    &row.hostname,
                    "app-delete",
                )
                .await;
            }
            if let Err(e) = db::delete_cf_for_app(&state.pool, &app.id).await {
                tracing::warn!(app_id = %app.id, error = %e, "app deleted but its Cloudflare hostname tracking rows remain");
            }
        }
        Err(e) => {
            tracing::warn!(app_id = %app.id, error = %e, "app deleted but its Cloudflare hostname tracking rows were not listed");
        }
    }
    // A reconcile tick (or a wake) that listed the app before the stop above
    // can still have started the fleet again; with the row gone nothing else
    // would stop it. Stop it while the push guard is still ours: releasing
    // the slug first would let a new app with the same slug spawn, and this
    // late stop would kill *its* fleet. A fleet killed here counts for the
    // wipe's settle wait too.
    let had_fleet = had_fleet || supervisor::any_fleet(&state.procs, &app.slug).await;
    supervisor::stop_fleet(&state.procs, &app.slug, supervisor::StopGrace::FOR_DELETE).await;
    // Register the background wipe *before* the slug is released, so a create
    // that wins the guard next can ask it to stop (`purge::stop`) instead of
    // racing it. See the row re-check in the task: a create that already held
    // the guard when we registered would otherwise be wiped.
    let registered = purge::begin(&app.slug);
    // Revoke the app's scoped keys at the store *before* the slug is free: the
    // row delete only marked them `revoking`, and a holder of the old key could
    // otherwise read or write a re-created app's objects in this window. The
    // store call is bounded so a hanging provider cannot keep the slug
    // unusable; whatever the bound leaves marked is retried by the cleanup
    // below and by the periodic sweep.
    match tokio::time::timeout(
        REVOKE_BEFORE_RELEASE_WITHIN,
        crate::credentials::revoke_app(&state.pool, &state.config, id),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(e)) => tracing::warn!(
            app_id = %id,
            error = %format!("{e:#}"),
            "app deleted but the store revocation failed; the sweep retries it"
        ),
        Err(_) => tracing::warn!(
            app_id = %id,
            "store revocation timed out before the slug was released; the cleanup retries it"
        ),
    }
    // The row is gone and no fleet can start under this slug any more:
    // release the slug's push guard and the app's deploy claim *now*, before
    // the edge push, the wipe and the best-effort cleanup below. Create and
    // rename onto this slug wait on the guard (and the control plane aborts
    // their runner call after 5 s); a hung store or Caddy call must never keep
    // the slug unusable — that was the "deleted app, slug still taken" bug.
    drop(push);
    drop(claim);
    // The CI cache volume goes with the slug's data, but its removal never
    // gates the answer or the tombstone: it runs detached (no slug guard
    // held), and `purge::reconcile_ci_caches` retries whatever fails here.
    {
        let (cfg, app_id) = (state.config.clone(), app.id.clone());
        tokio::spawn(async move {
            if let Err(e) = purge::remove_ci_cache_volume(&cfg, &app_id).await {
                tracing::warn!(app_id = %app_id, error = %format!("{e:#}"), "could not remove the app's CI cache volume; the reconcile sweep retries");
            }
        });
    }
    // Void upload CAS blobs live outside the slug prefixes (`void-uploads/
    // cas/…` keyed by never-reused app id): wipe both project prefixes after
    // the row is gone. A blob an in-flight upload PUT writes back afterwards
    // is unreferenced and the CAS GC reclaims it.
    {
        let (cfg, app_id) = (state.config.clone(), app.id.clone());
        tokio::spawn(async move {
            for prefix in [
                format!("void-uploads/cas/w/{app_id}/"),
                format!("void-uploads/cas/a/{app_id}/"),
            ] {
                if let Err(e) = crate::host::s3::s3_rm_prefix(&cfg, &cfg.s3_bucket, &prefix).await {
                    tracing::warn!(
                        app_id = %app_id,
                        prefix = %prefix,
                        error = %format!("{e:#}"),
                        "could not wipe the deleted app's Void CAS prefix; the CAS GC retries"
                    );
                }
            }
        });
    }
    // The row is gone and the slug is free: only best-effort work is left,
    // which is the state a caller's 202 keeps the app in.
    DELETIONS.advance(id, DeletePhase::Cleanup);
    // The edge stops routing the slug on this push, not on the next reconcile
    // tick. Best-effort: the row is already gone, so an unanswered push only
    // leaves a stale route (Caddy's upstream probe) until the tick retries.
    if let Err(e) = crate::edge::edge_table::push_routes(&state.pool, &state.config).await {
        tracing::warn!(app_id = %id, error = %format!("{e:#}"), "edge push after app delete");
    }
    // The wipe itself: local dirs and `git/`, `fleets/`, `envs/` prefixes. It
    // holds the slug's guard while it runs (the create that wants the slug
    // back is what asks it to stop), and it re-checks the row first: if the
    // slug was already re-created, that create's own wipe was the
    // authoritative one and this one must not touch the new app's objects.
    {
        let state = state.clone();
        let slug = app.slug.clone();
        super::detached::spawn(format!("purge:{slug}"), async move {
            let guard = state.wal.lock(&slug).await;
            // Clear the durable tombstone(s) for the slug once the prefixes
            // are empty (this wipe's `Done`, or the taker's authoritative wipe
            // when a row exists again). A stopped or failed wipe keeps them,
            // so `purge::resume_pending` retries at boot and on the loop.
            let (satisfied, row_owned) = match db::get_app_by_slug(&state.pool, &slug).await {
                Ok(Some(_)) => {
                    tracing::debug!(slug, "purge skipped: the slug was re-created");
                    (true, true)
                }
                Ok(None) => {
                    let out = purge::purge_slug(
                        &state.config,
                        &state.procs,
                        &state.logs,
                        state.wal.sync(),
                        &slug,
                        supervisor::StopGrace::FOR_DELETE,
                        Some(registered.stop()),
                        had_fleet,
                    )
                    .await;
                    match out {
                        Ok(purge::Purged::Done) => (true, false),
                        Ok(purge::Purged::Stopped) => {
                            tracing::info!(slug, "purge stopped: the slug is being re-created");
                            (false, false)
                        }
                        Err(e) => {
                            // The tombstone is where a retry comes from: this is
                            // an operator-visible warning, not the end of the
                            // story.
                            tracing::warn!(slug, error = %format!("{e:#}"), "background purge failed; the slug's data is left for the resume pass");
                            (false, false)
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(slug, error = %e, "purge skipped: could not check whether the slug was re-created");
                    (false, false)
                }
            };
            if satisfied {
                // The tombstone goes only once everything it owes is gone,
                // or the warn below promises a retry that never comes: the
                // row deletes re-run here, and the slug's marks when no row
                // owns it (a re-created slug carries its new owner's marks).
                // The store zips go first: the tombstone clear below consumes
                // the app ids this purge keys on, so afterwards it would find
                // nothing to do. Any error keeps the tombstone for the resume
                // pass (whose deletes are idempotent re-runs).
                let cleared = purge::purge_tombstoned_archives(&state.config, &state.pool, &slug)
                    .await
                    .map_err(|e| format!("{e:#}"));
                let cleared = match cleared {
                    Ok(()) => {
                        if row_owned {
                            match purge::delete_tombstoned_telemetry(&state.pool, &slug).await {
                                Ok(()) => purge::clear_purges_if_no_rename(
                                    &state.config,
                                    &state.pool,
                                    &slug,
                                )
                                .await
                                .map_err(|e| format!("{e:#}")),
                                Err(e) => Err(format!("{e:#}")),
                            }
                        } else {
                            purge::clear_app_telemetry_and_purges(&state.config, &state.pool, &slug)
                                .await
                                .map_err(|e| format!("{e:#}"))
                        }
                    }
                    Err(e) => Err(e),
                };
                if let Err(e) = cleared {
                    tracing::warn!(slug, error = %e, "could not clear the slug's telemetry and purge tombstones; the resume pass retries");
                }
            }
            drop(guard);
            drop(registered);
        });
    }
    let cleanup = async {
        // Revoke the app's keys and its environments' (SPEC, Scoped
        // credentials). R-10: a revoke failure must not vanish — warn loudly
        // so the orphaned credential row is visible instead of silently kept.
        if let Err(e) = crate::credentials::revoke_app(&state.pool, &state.config, id).await {
            tracing::warn!(app_id = %id, error = %format!("{e:#}"), "app deleted but credential revoke failed");
        }
        // The fleets' operator tokens go with the app (rows and process
        // cache), so a recreated slug mints fresh ones instead of inheriting
        // the dead fleets' tokens.
        if let Err(e) = crate::credentials::delete_app_operator_tokens(&state.pool, id).await {
            tracing::warn!(app_id = %id, error = %e, "app deleted but operator token rows remain");
        }
    };
    if tokio::time::timeout(DELETE_CLEANUP_WITHIN, cleanup)
        .await
        .is_err()
    {
        tracing::warn!(
            app_id = %id,
            "post-delete cleanup still pending; the slug is free and the next sweep/reconcile retries the rest"
        );
    }
    Ok(())
}

/// Park an app now, skipping the idle check. `false` = it does not qualify.
pub async fn sleep(state: &AppState, id: &str) -> Result<bool, ApiError> {
    sleep::sleep_app(
        &state.pool,
        &state.config,
        &state.procs,
        &state.logs,
        id,
        true,
    )
    .await
    .map_err(|e| ApiError::internal(e.to_string()))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    /// In-process S3 stand-in: LIST answers an empty `ListObjectsV2` page, and
    /// object GET/HEAD answer 404 `NoSuchKey`, so purge and cold-mirror
    /// hydration see "nothing there" instead of dialing RustFS (the stub the
    /// API parity tests use). Bodies and deletes never reach it: an empty
    /// listing plus missing keys short-circuit both.
    async fn spawn_s3_stub() -> String {
        fn is_object_op(request: &[u8]) -> Option<bool> {
            let line = request
                .split(|byte| *byte == b'\n')
                .next()
                .and_then(|line| std::str::from_utf8(line).ok())?;
            let target = line.split_whitespace().nth(1)?;
            let mut halves = target.splitn(2, '?');
            let path = halves.next().unwrap_or("");
            let query = halves.next().unwrap_or("");
            // Bucket actions (LIST, batch delete) sign with or without a
            // trailing slash; only a `list-type` query makes one a listing.
            if query.contains("list-type") {
                return Some(false);
            }
            Some(path.trim_start_matches('/').contains('/'))
        }
        fn is_read(request: &[u8]) -> bool {
            request.starts_with(b"GET ") || request.starts_with(b"HEAD ")
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind s3 stub");
        let addr = listener.local_addr().expect("stub addr");
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = vec![0u8; 8192];
                    let _ = sock.read(&mut buf).await;
                    let object = is_object_op(&buf).unwrap_or(false);
                    let (status, body) = if object && is_read(&buf) {
                        (
                            "404 Not Found",
                            concat!(
                                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
                                "<Error><Code>NoSuchKey</Code>",
                                "<Message>missing</Message></Error>",
                            ),
                        )
                    } else if object {
                        ("200 OK", "")
                    } else {
                        (
                            "200 OK",
                            concat!(
                                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
                                "<ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">",
                                "<Name>noite</Name><MaxKeys>1000</MaxKeys><IsTruncated>false</IsTruncated>",
                                "</ListBucketResult>"
                            ),
                        )
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}")
    }

    /// One runner state with a per-account app limit of `max_apps`.
    async fn test_state(
        max_apps: u32,
    ) -> (
        AppState,
        crate::testutil::TempDir,
        crate::transfer::fakenode::FakeNode,
    ) {
        let s3 = spawn_s3_stub().await;
        test_state_with_s3(max_apps, s3).await
    }

    /// Same, against a caller-supplied S3 endpoint: a test that must park
    /// the purge mid-flight gates the stub instead of answering at once.
    async fn test_state_with_s3(
        max_apps: u32,
        s3: String,
    ) -> (
        AppState,
        crate::testutil::TempDir,
        crate::transfer::fakenode::FakeNode,
    ) {
        test_state_with_s3_and(max_apps, s3, None).await
    }

    /// Same, with the edge admin URL overridden: the delete-frees-the-slug
    /// test parks the post-delete route push behind a server that never
    /// answers, so cleanup stays in flight while the test probes the guard.
    async fn test_state_with_s3_and(
        max_apps: u32,
        s3: String,
        caddy_admin_url: Option<String>,
    ) -> (
        AppState,
        crate::testutil::TempDir,
        crate::transfer::fakenode::FakeNode,
    ) {
        let guard = crate::testutil::TempDir::new("noite-create-tests");
        let node = crate::transfer::fakenode::FakeNode::spawn().await;
        let mut cfg = crate::config::config_for_tests();
        cfg.source_listen_port = node.port();
        cfg.source_internal_port = node.port();
        cfg.database_url = format!(
            "sqlite:{}?mode=rwc",
            guard.path().join("noite.sqlite").display()
        );
        cfg.s3_endpoint = s3.clone();
        cfg.s3_public_endpoint = s3;
        cfg.work_dir = guard.path().join("work").to_string_lossy().into_owned();
        cfg.max_apps_per_user = max_apps;
        if let Some(url) = caddy_admin_url {
            cfg.caddy_admin_url = url;
        }
        let config = Arc::new(cfg);
        let pool = crate::db::connect(&config.database_url)
            .await
            .expect("connect db");
        let (tip_tx, _tip_rx) = crate::git::tips::channel();
        let (log_notify, _log_rx) = tokio::sync::watch::channel(0u64);
        let state = AppState {
            pool,
            config: config.clone(),
            procs: crate::fleet::supervisor::new_procs(),
            logs: crate::telemetry::logs::new_state(),
            deploying: crate::deploy::new_deploying(),
            log_notify,
            wal: crate::git::git_store::build_wal(&config),
            tip_tx,
            ready: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            isolation: Arc::new(tokio::sync::RwLock::new(
                crate::host::isolation::IsolationStatus::default(),
            )),
            state_sync: crate::host::state::StateSync::new(),
            dns: std::sync::Arc::new(crate::dns::FakeResolver::default()),
            bucket_ok: Arc::new(tokio::sync::RwLock::new((
                true,
                String::new(),
                std::time::Instant::now(),
            ))),
            started_at: chrono::Utc::now(),
            source_maps: Default::default(),
        };
        (state, guard, node)
    }

    /// The delete's only fence check after the pre-claim gate is the one that
    /// runs once it owns the claim. A fence inserted while it waits must
    /// refuse the purge even though the claim was granted.
    #[tokio::test]
    async fn delete_inside_a_live_fence_refuses_after_the_claim() {
        let (state, dir, _node) = test_state(1).await;
        let app = create(&state, "Fenced", "fenced-delete", Some("u1"), None)
            .await
            .expect("create");
        let held = deploy::claim_owned(&state.deploying, &app.id)
            .await
            .expect("hold the claim");
        let _fence = crate::db::fence::begin(&state.pool, &app.id, "f-del", "k-del", "p")
            .await
            .expect("fence");
        let st = state.clone();
        let id = app.id.clone();
        let task = tokio::spawn(async move { delete_inner(&st, &id).await });
        tokio::task::yield_now().await;
        drop(held);
        let err = tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("delete finishes")
            .expect("task")
            .expect_err("a certified source must not be purged");
        assert!(format!("{err:?}").contains("quiesced"), "{err:?}");
        assert!(
            crate::db::get_app(&state.pool, &app.id)
                .await
                .expect("get")
                .is_some(),
            "the row must survive a refused delete"
        );
        assert!(
            crate::db::fence::active(&state.pool, &app.id)
                .await
                .expect("fence")
                .is_some(),
            "the fence must still be live"
        );
        drop(dir);
    }

    /// A rename queued behind the claim is refused after the claim with the
    /// same 409 `project_quiesced` as the pre-claim gate, and moves nothing.
    #[tokio::test]
    async fn rename_queued_behind_the_claim_refuses_as_project_quiesced() {
        let (state, dir, _node) = test_state(1).await;
        let app = create(&state, "Fenced", "fenced-rename", Some("u1"), None)
            .await
            .expect("create");
        let held = deploy::claim_owned(&state.deploying, &app.id)
            .await
            .expect("hold the claim");
        let st = state.clone();
        let id = app.id.clone();
        let task = tokio::spawn(async move {
            rename(&st, &id, Some("Moved"), Some("fenced-rename-moved")).await
        });
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        let _fence = crate::db::fence::begin(&state.pool, &app.id, "f-ren", "k-ren", "p")
            .await
            .expect("fence");
        drop(held);
        let err = tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("rename finishes")
            .expect("task")
            .expect_err("a fenced rename must not move prefixes");
        assert!(format!("{err:?}").contains("project_quiesced"), "{err:?}");
        let row = crate::db::get_app(&state.pool, &app.id)
            .await
            .expect("get")
            .expect("row");
        assert_eq!(row.slug, "fenced-rename");
        assert!(crate::db::fence::active(&state.pool, &app.id)
            .await
            .expect("fence")
            .is_some());
        drop(dir);
    }

    /// NOITE-APPS-001: the count→insert window and the destructive purge run
    /// under one lock, so concurrent creates for one account cannot slip past
    /// the quota — and the loser of a same-slug race never purges the winner's
    /// fresh mirrors.
    #[tokio::test]
    async fn concurrent_creates_respect_the_quota_and_the_slug() {
        let (state, dir, _node) = test_state(1).await;
        // Two different slugs, one account, a hard limit of 1.
        let (first, second) = tokio::join!(
            create(&state, "Alpha", "race-alpha", Some("u1"), None),
            create(&state, "Beta", "race-beta", Some("u1"), None),
        );
        assert_eq!(
            [&first, &second].iter().filter(|r| r.is_ok()).count(),
            1,
            "the quota must hold under concurrent creates: {first:?} {second:?}"
        );
        let loser = [&first, &second]
            .into_iter()
            .find(|r| r.is_err())
            .expect("one create has to lose");
        assert!(matches!(loser, Err(ApiError::Conflict(_))), "{loser:?}");

        // The same slug from two accounts: one row, and the loser's purge must
        // not have removed the winner's mirrors.
        let (third, fourth) = tokio::join!(
            create(&state, "Gamma", "race-one", Some("u2"), None),
            create(&state, "Delta", "race-one", Some("u3"), None),
        );
        assert_eq!(
            [&third, &fourth].iter().filter(|r| r.is_ok()).count(),
            1,
            "{third:?} {fourth:?}"
        );
        let app = crate::db::get_app_by_slug(&state.pool, "race-one")
            .await
            .expect("slug lookup")
            .expect("the winner's row");
        assert!(
            git_http::http_bare(&state.config, &app.slug)
                .join("HEAD")
                .exists(),
            "the winner's push mirror survived the loser's create"
        );
        assert!(
            crate::deploy::source::bare_repo(&state.config, &app.slug)
                .join("HEAD")
                .exists(),
            "the winner's source mirror survived the loser's create"
        );
        drop(dir);
    }

    /// R-01: delete waits out an in-flight deploy claim, and the row is gone
    /// before the claim releases — so a waiter that acquires after the delete
    /// finds no row and bails instead of building into the purged prefix.
    #[tokio::test]
    async fn delete_waits_then_leaves_no_row_for_waiters() {
        let (state, dir, _node) = test_state(10).await;
        let app = create(&state, "Doomed", "doomed", Some("u1"), None)
            .await
            .expect("create");
        // A fake in-flight deploy holding the AppLock.
        let fake_deploy = deploy::claim_owned(&state.deploying, &app.id)
            .await
            .expect("fake deploy takes the claim");
        let owned = state.clone();
        let id = app.id.clone();
        let mut deleting = tokio::spawn(async move { delete_inner(&owned, &id).await });
        // The delete must still be waiting on the deploy claim: a timeout
        // race proves it stayed pending (a delete that skips the wait
        // finishes early and fails here).
        assert!(
            tokio::time::timeout(Duration::from_millis(400), &mut deleting)
                .await
                .is_err(),
            "delete must wait out the deploy claim"
        );
        // The delete holds the claim through purge + row delete: wait until
        // it owns the claim, then queue a waiter behind it (an explicit
        // deploy's `claim_wait`). The purge's settle sleep keeps this window
        // wide open. The wait yields between scans; only the deadline below
        // can fail it.
        drop(fake_deploy);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        while !deploy::snapshot_claimed(&state.deploying)
            .await
            .contains(&app.id)
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "delete never took the claim"
            );
            tokio::task::yield_now().await;
        }
        let owned = state.clone();
        let id = app.id.clone();
        let waiter = tokio::spawn(async move {
            let _waiter = deploy::claim_wait_owned(&owned.deploying, &id, Duration::from_secs(30))
                .await
                .expect("waiter acquires once delete releases");
            db::get_app(&owned.pool, &id).await.expect("lookup")
        });
        tokio::time::timeout(Duration::from_secs(30), deleting)
            .await
            .expect("delete finishes")
            .expect("delete task")
            .expect("delete ok");
        let row = tokio::time::timeout(Duration::from_secs(30), waiter)
            .await
            .expect("waiter finishes")
            .expect("waiter task");
        assert!(
            row.is_none(),
            "a deploy that waits behind delete finds no row"
        );
        drop(dir);
    }

    /// A delete that cannot finish within the answer bound (here a deploy
    /// holds the claim) answers "in progress" instead of timing the caller
    /// out: the app is gone from every listing at once, a second delete
    /// reports the running one, and the purge still finishes once the claim
    /// frees.
    #[tokio::test]
    async fn a_slow_delete_answers_in_progress_and_still_finishes() {
        let (state, dir, _node) = test_state(10).await;
        let app = create(&state, "Slow", "slow-delete", Some("u1"), None)
            .await
            .expect("create");
        let fake_deploy = deploy::claim_owned(&state.deploying, &app.id)
            .await
            .expect("fake deploy takes the claim");
        let done = crate::service::detached::finished(&format!("app:{}", app.id));

        assert_eq!(
            delete(&state, &app.id).await.expect("delete answers"),
            Deletion::InProgress
        );
        assert!(
            list(&state)
                .await
                .expect("list")
                .iter()
                .all(|a| a.id != app.id),
            "a deleting app is not listed"
        );
        assert!(matches!(
            get(&state, &app.id).await,
            Err(ApiError::NotFound(_))
        ));
        assert!(get_by_slug(&state, "slow-delete").await.is_err());
        assert_eq!(
            delete(&state, &app.id)
                .await
                .expect("second delete answers"),
            Deletion::InProgress,
            "a second delete reports the running one"
        );

        drop(fake_deploy);
        tokio::time::timeout(Duration::from_secs(30), done.notified())
            .await
            .expect("the background delete finishes");
        assert!(db::get_app(&state.pool, &app.id)
            .await
            .expect("lookup")
            .is_none());
        assert!(!deleting(&app.id), "a finished delete leaves no marker");
        drop(dir);
    }

    /// Every mutation refuses an app whose delete is running: the row is about
    /// to be purged, and a late write (an import retry, a desired-state patch,
    /// a rename) would land on a slug the delete is freeing.
    #[tokio::test]
    async fn mutations_refuse_an_app_that_is_being_deleted() {
        let (state, dir, _node) = test_state(10).await;
        let app = create(&state, "Doomed", "doomed-app", Some("u1"), None)
            .await
            .expect("create");
        assert!(DELETIONS.begin(&app.id));
        let guard = DeletionGuard(app.id.clone());

        assert!(matches!(
            retry_import(&state, &app.id).await,
            Err(ApiError::Conflict(_))
        ));
        assert!(matches!(
            patch(&state, &app.id, Some(DesiredState::Stopped.as_str())).await,
            Err(ApiError::Conflict(_))
        ));
        assert!(matches!(
            rename(&state, &app.id, Some("Other"), None).await,
            Err(ApiError::Conflict(_))
        ));
        // The stop was refused too: the app still wants to run.
        let row = db::get_app(&state.pool, &app.id)
            .await
            .expect("lookup")
            .expect("row");
        assert_eq!(row.desired(), DesiredState::Running);

        drop(guard);
        assert!(
            patch(&state, &app.id, Some(DesiredState::Stopped.as_str()))
                .await
                .is_ok(),
            "the same mutation works once the delete is over"
        );
        drop(dir);
    }

    /// The delete registry owns "is this app being deleted": one claim per
    /// app, one-way phase, and a release on every exit path (the drop guard
    /// is what a panic or a dropped caller relies on).
    #[test]
    fn the_delete_claim_is_one_per_app_and_released_on_drop() {
        let id = "sm-delete-claim-test";
        assert!(DELETIONS.begin(id), "the first delete claims the app");
        assert!(!DELETIONS.begin(id), "a second delete reports the first");
        assert_eq!(DELETIONS.phase(id), Some(DeletePhase::Stopping));
        DELETIONS.advance(id, DeletePhase::Cleanup);
        assert_eq!(DELETIONS.phase(id), Some(DeletePhase::Cleanup));
        assert!(deleting(id));
        drop(DeletionGuard(id.to_string()));
        assert!(!deleting(id), "the guard releases the claim");
        assert!(
            DELETIONS.begin(id),
            "a failed or finished delete may start again"
        );
        DELETIONS.finish(id);
    }

    /// R-03: two apps renaming onto one slug serialize under the target
    /// slug's push guard (AppLock → slug guard) — exactly one wins and the
    /// loser is a 409, with no prefix moves leaking onto the target before the
    /// conflict.
    #[tokio::test]
    async fn concurrent_renames_onto_one_slug_leave_one_winner() {
        let (state, dir, _node) = test_state(10).await;
        let a = create(&state, "Alpha", "r3-alpha", Some("u1"), None)
            .await
            .expect("create a");
        let b = create(&state, "Beta", "r3-beta", Some("u1"), None)
            .await
            .expect("create b");
        let (first, second) = tokio::join!(
            rename(&state, &a.id, None, Some("r3-target")),
            rename(&state, &b.id, None, Some("r3-target")),
        );
        assert_eq!(
            [&first, &second].iter().filter(|r| r.is_ok()).count(),
            1,
            "one rename must win: {first:?} {second:?}"
        );
        let loser = [&first, &second]
            .into_iter()
            .find(|r| r.is_err())
            .expect("one rename has to lose");
        assert!(matches!(loser, Err(ApiError::Conflict(_))), "{loser:?}");
        let winner = crate::db::get_app_by_slug(&state.pool, "r3-target")
            .await
            .expect("slug lookup")
            .expect("the winner's row");
        assert!(
            winner.id == a.id || winner.id == b.id,
            "the target belongs to one of the racers"
        );
        drop(dir);
    }

    /// R-12: create holds the slug's push guard across purge → init →
    /// insert, so a create queued behind a push (or vice versa) serializes
    /// instead of wiping a half-written prefix.
    #[tokio::test]
    async fn create_waits_for_an_in_flight_push_guard() {
        let (state, dir, _node) = test_state(10).await;
        let _push = state.wal.sync().lock("guarded").await;
        let owned = state.clone();
        let mut creating =
            tokio::spawn(
                async move { create(&owned, "Guarded", "guarded", Some("u1"), None).await },
            );
        // The create must still be waiting on the push guard: a timeout
        // race proves it stayed pending (a create that skips the wait
        // finishes early and fails here).
        assert!(
            tokio::time::timeout(Duration::from_millis(400), &mut creating)
                .await
                .is_err(),
            "create must wait for the slug push guard"
        );
        drop(_push);
        let app = tokio::time::timeout(Duration::from_secs(30), creating)
            .await
            .expect("create finishes")
            .expect("create task")
            .expect("create ok");
        assert_eq!(app.slug, "guarded");
        drop(dir);
    }

    /// The control plane aborting a create only drops the waiter: the row
    /// still lands and the import is spawned, so a retry sees the app
    /// instead of re-purging a half-deleted prefix forever. Fails without
    /// the detached task (the create is canceled on the guard wait).
    #[tokio::test]
    async fn dropped_create_caller_does_not_cancel_the_create() {
        let (state, dir, _node) = test_state(10).await;
        let guard = state.wal.sync().lock("slow-create").await;
        let done = crate::service::detached::finished("create:slow-create");
        let owned = state.clone();
        let mut caller =
            tokio::spawn(
                async move { create(&owned, "Slow", "slow-create", Some("u1"), None).await },
            );
        assert!(
            tokio::time::timeout(Duration::from_millis(300), &mut caller)
                .await
                .is_err(),
            "the create should be waiting on the slug guard"
        );
        // The caller must have spawned the detached task before it may be
        // aborted: aborting earlier drops the waiter before the owned work
        // exists, and `done` would never fire (a 300 ms sleep is not proof
        // the spawn happened under load).
        tokio::time::timeout(
            Duration::from_secs(30),
            crate::service::detached::started("create:slow-create").notified(),
        )
        .await
        .expect("the detached create task never spawned");
        caller.abort();
        drop(guard);
        tokio::time::timeout(Duration::from_secs(30), done.notified())
            .await
            .expect("create canceled with its caller: the row never landed");
        assert!(
            db::get_app_by_slug(&state.pool, "slow-create")
                .await
                .expect("slug lookup")
                .is_some(),
            "the created app is missing"
        );
        drop(dir);
    }

    /// A store that models objects, so a test can seed a leftover under a freed
    /// slug and watch a wipe delete it: LIST answers what the map holds under
    /// the requested prefix, a batch delete removes exactly the keys its body
    /// names.
    struct ObjectStore {
        endpoint: String,
        objects: std::sync::Arc<std::sync::Mutex<std::collections::BTreeSet<String>>>,
    }

    impl ObjectStore {
        fn insert(&self, key: &str) {
            self.objects
                .lock()
                .expect("object store lock")
                .insert(key.to_string());
        }

        fn has(&self, key: &str) -> bool {
            self.objects
                .lock()
                .expect("object store lock")
                .contains(key)
        }
    }

    async fn spawn_object_store() -> ObjectStore {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind object store");
        let endpoint = format!("http://{}", listener.local_addr().expect("store addr"));
        let objects: std::sync::Arc<std::sync::Mutex<std::collections::BTreeSet<String>>> =
            std::sync::Arc::default();
        let seen = objects.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let objects = seen.clone();
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    // Read a whole request: headers, then the `Content-Length`
                    // body (a batch delete's key list).
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let mut body_start = None;
                    let mut want = 0usize;
                    loop {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if body_start.is_none() {
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                body_start = Some(pos + 4);
                                let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                                want = head
                                    .lines()
                                    .find_map(|line| {
                                        let (name, value) = line.split_once(':')?;
                                        if name.eq_ignore_ascii_case("content-length") {
                                            value.trim().parse::<usize>().ok()
                                        } else {
                                            None
                                        }
                                    })
                                    .unwrap_or(0);
                            }
                        }
                        if let Some(start) = body_start {
                            if buf.len() >= start + want {
                                break;
                            }
                        }
                        if buf.len() > 262_144 {
                            break;
                        }
                    }
                    let request_line = String::from_utf8_lossy(&buf)
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .to_string();
                    let mut parts = request_line.split_whitespace();
                    let method = parts.next().unwrap_or_default().to_string();
                    let target = parts.next().unwrap_or_default().to_string();
                    let (_, query) = target.split_once('?').unwrap_or((&target, ""));
                    let body = String::from_utf8_lossy(&buf[body_start.unwrap_or(buf.len())..])
                        .to_string();
                    let status = "200 OK";
                    let payload = if query.contains("list-type") {
                        let prefix = query
                            .split('&')
                            .find_map(|pair| pair.strip_prefix("prefix="))
                            .unwrap_or("")
                            .replace("%2F", "/")
                            .replace("%2f", "/");
                        let mut page = String::from(
                            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                             <ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
                             <Name>noite</Name><MaxKeys>1000</MaxKeys><IsTruncated>false</IsTruncated>",
                        );
                        for key in objects
                            .lock()
                            .expect("object store lock")
                            .iter()
                            .filter(|key| key.starts_with(&prefix))
                        {
                            page.push_str(&format!(
                                "<Contents><Key>{key}</Key>\
                                 <LastModified>2026-01-01T00:00:00.000Z</LastModified>\
                                 <ETag>&quot;x&quot;</ETag><Size>1</Size></Contents>"
                            ));
                        }
                        page.push_str("</ListBucketResult>");
                        page
                    } else if method == "POST" {
                        let mut removed = String::new();
                        let mut guard = objects.lock().expect("object store lock");
                        for key in body
                            .split("<Key>")
                            .skip(1)
                            .filter_map(|rest| rest.split_once("</Key>").map(|(key, _)| key))
                        {
                            guard.remove(key);
                            removed.push_str(&format!("<Deleted><Key>{key}</Key></Deleted>"));
                        }
                        format!(
                            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                             <DeleteResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
                             {removed}</DeleteResult>"
                        )
                    } else {
                        String::new()
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                        payload.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        ObjectStore { endpoint, objects }
    }

    /// A rename onto a slug freed by a delete wipes the leftover prefixes
    /// before moving its own objects in. The row is dropped before the wipe
    /// now, so "slug free" no longer implies "prefix empty" — without the
    /// target wipe the renamed app would inherit the deleted tenant's git
    /// history and Cello durability (review finding, 2026-11-12).
    #[tokio::test]
    async fn rename_onto_a_freed_slug_wipes_its_leftover_prefixes() {
        let store = spawn_object_store().await;
        let (state, dir, _node) = test_state_with_s3(10, store.endpoint.clone()).await;
        // Rows directly: this test is about the wipe/rename order, and a
        // full `create` would need the stub to model git manifests too.
        let keeper = db::create_app(
            &state.pool,
            &state.config,
            db::NewApp {
                name: "Keeper",
                slug: "ps-old",
                user_id: "u1",
                subdomain: "ps-old.localhost",
                listen: 30600,
                internal: 30601,
            },
        )
        .await
        .expect("keeper row");
        let gone = db::create_app(
            &state.pool,
            &state.config,
            db::NewApp {
                name: "Gone",
                slug: "ps-target",
                user_id: "u1",
                subdomain: "ps-target.localhost",
                listen: 30610,
                internal: 30611,
            },
        )
        .await
        .expect("gone row");
        // The delete's own row transaction (its background chore is not what
        // this test is about): the row is gone and the tombstone is written.
        db::delete_app(&state.pool, &gone.id)
            .await
            .expect("delete row");
        store.insert("git/ps-target/leftover.bundle");
        store.insert("fleets/ps-target/durable.sqlite");

        let renamed = rename(&state, &keeper.id, None, Some("ps-target"))
            .await
            .expect("rename onto a freed slug");

        assert_eq!(renamed.slug, "ps-target");
        assert!(
            !store.has("git/ps-target/leftover.bundle"),
            "the freed slug's git prefix must be wiped before the move"
        );
        assert!(
            !store.has("fleets/ps-target/durable.sqlite"),
            "the freed slug's fleet durability must be wiped before the move"
        );
        assert!(
            db::pending_purges(&state.pool)
                .await
                .expect("tombstones")
                .is_empty(),
            "the target wipe satisfies the pending-purge tombstone"
        );
        drop(dir);
    }

    /// A rename that moved some objects and then died before the row update
    /// leaves the moved data under the target while the row still names the
    /// source. The retry must resume, not wipe the target as another tenant's
    /// leftover: the durable marker records that the attempt belongs to this
    /// app.
    #[tokio::test]
    async fn a_retried_rename_keeps_data_an_earlier_attempt_moved() {
        let store = spawn_object_store().await;
        let (state, dir, _node) = test_state_with_s3(10, store.endpoint.clone()).await;
        let app = db::create_app(
            &state.pool,
            &state.config,
            db::NewApp {
                name: "Retried",
                slug: "rr-old",
                user_id: "u1",
                subdomain: "rr-old.localhost",
                listen: 30620,
                internal: 30621,
            },
        )
        .await
        .expect("app row");
        // The first attempt moved this object, then failed before the row
        // update (which still names `rr-old`).
        store.insert("git/rr-new/already-moved.bundle");
        store.insert("git/rr-old/still-there.bundle");
        crate::transfer::rename::write_rename_marker_for_test(
            &state.config,
            &app.id,
            "rr-old",
            "rr-new",
        )
        .await
        .expect("crashed attempt leaves its marker");

        let renamed = rename(&state, &app.id, None, Some("rr-new"))
            .await
            .expect("retried rename");

        assert_eq!(renamed.slug, "rr-new");
        assert!(
            store.has("git/rr-new/already-moved.bundle"),
            "the retry must keep the data the earlier attempt already moved"
        );
        // (The stub does not model the copy/delete round-trip; the surviving
        // target object above is the observable the retry must preserve.)
        drop(dir);
    }

    /// An unfinished rename reserves its target: the prefix may already hold
    /// the only copy of the app's moved objects, so another create must be
    /// refused instead of wiping them, and the app's own retry resolves it.
    #[tokio::test]
    async fn a_pending_rename_reserves_its_target_against_another_owner() {
        let (state, dir, _node) = test_state(10).await;
        let a = db::create_app(
            &state.pool,
            &state.config,
            db::NewApp {
                name: "A",
                slug: "ab-old",
                user_id: "u1",
                subdomain: "ab-old.localhost",
                listen: 30630,
                internal: 30631,
            },
        )
        .await
        .expect("app A");
        // A's first attempt at ab-old → ab-target failed and left its marker.
        crate::transfer::rename::write_rename_marker_for_test(
            &state.config,
            &a.id,
            "ab-old",
            "ab-target",
        )
        .await
        .expect("failed attempt marker");

        let refused = create(&state, "B", "ab-target", Some("u2"), None)
            .await
            .expect_err("a reserved target is not available");
        assert!(
            matches!(&refused, ApiError::Conflict(message) if message.contains("reserved by an unfinished rename of another app")),
            "the create is a distinct conflict, got {refused:?}"
        );
        // The owner's own create names the app and the way out.
        let own = create(&state, "B", "ab-target", Some("u1"), None)
            .await
            .expect_err("the owner's create still cannot take the reserved slug");
        assert!(
            matches!(&own, ApiError::Conflict(message) if message.contains("has an unfinished rename to ab-target") && message.contains("rename back to ab-old to cancel")),
            "the owner gets the actionable conflict, got {own:?}"
        );

        // The rename's own retry is allowed and resolves the reservation.
        let renamed = rename(&state, &a.id, None, Some("ab-target"))
            .await
            .expect("retry A's rename");
        assert_eq!(renamed.slug, "ab-target");
        assert!(
            create(&state, "B", "ab-target", Some("u1"), None)
                .await
                .is_err(),
            "once A owns the target, B is refused as taken"
        );
        drop(dir);
    }

    /// The reconcile loop resumes an unfinished rename from its marker, so a
    /// crash mid-move neither blocks the reservation forever nor loses the
    /// partially moved data (the marker makes the retry skip the target wipe).
    #[tokio::test]
    async fn an_unfinished_rename_is_resumed_and_its_reservation_released() {
        let (state, dir, _node) = test_state(10).await;
        let app = db::create_app(
            &state.pool,
            &state.config,
            db::NewApp {
                name: "Resumed",
                slug: "rs-old",
                user_id: "u1",
                subdomain: "rs-old.localhost",
                listen: 30670,
                internal: 30671,
            },
        )
        .await
        .expect("app row");
        crate::transfer::rename::write_rename_marker_for_test(
            &state.config,
            &app.id,
            "rs-old",
            "rs-new",
        )
        .await
        .expect("failed attempt marker");
        assert!(
            crate::transfer::rename::target_reserved(&state.config, "rs-new").await,
            "the target is reserved until the rename resolves"
        );

        let resumed = crate::transfer::rename::resume_pending_renames(
            &state.config,
            &state.pool,
            &state.procs,
            &state.logs,
            &state.deploying,
            state.wal.sync(),
        )
        .await;

        assert_eq!(resumed, 1);
        let now = db::get_app(&state.pool, &app.id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(now.slug, "rs-new");
        assert!(
            !crate::transfer::rename::target_reserved(&state.config, "rs-new").await,
            "the reservation is released once the row commits"
        );
        drop(dir);
    }

    /// The automatic resume is bounded: the twelfth failed pass records the
    /// class and a stuck app event, and later passes leave the marker (and the
    /// reservation it carries) alone until the owner retries or cancels.
    #[tokio::test]
    async fn a_stuck_rename_stops_auto_resuming_and_records_an_event() {
        let (state, dir, _node) = test_state(10).await;
        let app = db::create_app(
            &state.pool,
            &state.config,
            db::NewApp {
                name: "Stuck",
                slug: "st-old",
                user_id: "u1",
                subdomain: "st-old.localhost",
                listen: 30640,
                internal: 30641,
            },
        )
        .await
        .expect("app row");
        // Someone took the target after the failed attempt: every resume pass
        // fails the same way without moving anything.
        db::create_app(
            &state.pool,
            &state.config,
            db::NewApp {
                name: "Taker",
                slug: "st-new",
                user_id: "u2",
                subdomain: "st-new.localhost",
                listen: 30642,
                internal: 30643,
            },
        )
        .await
        .expect("competing row");
        crate::transfer::rename::write_rename_marker_with_attempts_for_test(
            &state.config,
            &app.id,
            "st-old",
            "st-new",
            11,
            "slug already taken",
        )
        .await
        .expect("stuck marker");

        let resumed = crate::transfer::rename::resume_pending_renames(
            &state.config,
            &state.pool,
            &state.procs,
            &state.logs,
            &state.deploying,
            state.wal.sync(),
        )
        .await;
        assert_eq!(resumed, 0, "the pass failed, so nothing was resumed");

        let marker = crate::transfer::rename::pending_renames(&state.config)
            .await
            .into_iter()
            .find(|marker| marker.to == "st-new")
            .expect("the marker survives its failed pass");
        assert_eq!(marker.attempts, 12, "the twelfth failure is recorded");
        assert_eq!(marker.last_failure.as_deref(), Some("slug already taken"));
        assert!(marker.last_attempt_at.is_some());

        let events = db::list_app_events(&state.pool, &app.id, Some("rename"), 10)
            .await
            .expect("events");
        assert_eq!(events.len(), 1, "one stuck event, at the bound");
        assert_eq!(events[0].event, "rename stuck");
        assert_eq!(
            events[0].description,
            "rename to st-new is stuck: slug already taken; retry the rename or rename back to st-old to cancel"
        );

        // At the bound the pass is skipped entirely: no new attempt, no event.
        crate::transfer::rename::resume_pending_renames(
            &state.config,
            &state.pool,
            &state.procs,
            &state.logs,
            &state.deploying,
            state.wal.sync(),
        )
        .await;
        let marker = crate::transfer::rename::pending_renames(&state.config)
            .await
            .into_iter()
            .find(|marker| marker.to == "st-new")
            .expect("the stuck marker is still there");
        assert_eq!(marker.attempts, 12, "a stuck marker is not retried");
        assert!(crate::transfer::rename::target_reserved(&state.config, "st-new").await);
        assert_eq!(
            db::list_app_events(&state.pool, &app.id, Some("rename"), 10)
                .await
                .expect("events")
                .len(),
            1
        );
        drop(dir);
    }

    /// A manual retry of the pending target is the owner's fresh decision: it
    /// resets the failed-pass count (and so the automatic bound) even when the
    /// retry itself cannot finish.
    #[tokio::test]
    async fn a_manual_retry_resets_the_failed_pass_count() {
        // A store that refuses the move, so the manual retry fails after the
        // reset instead of committing the rename. The endpoint keeps its port
        // bound while answering nothing: a released one could be handed to a
        // parallel test's stub, which would then serve the move.
        let dead = crate::testutil::spawn_unresponsive_endpoint().await;
        let (state, dir, _node) = test_state_with_s3(10, dead).await;
        let app = db::create_app(
            &state.pool,
            &state.config,
            db::NewApp {
                name: "Retry",
                slug: "mr-old",
                user_id: "u1",
                subdomain: "mr-old.localhost",
                listen: 30644,
                internal: 30645,
            },
        )
        .await
        .expect("app row");
        crate::transfer::rename::write_rename_marker_with_attempts_for_test(
            &state.config,
            &app.id,
            "mr-old",
            "mr-new",
            12,
            "storage move failed",
        )
        .await
        .expect("stuck marker");

        let failed = rename(&state, &app.id, None, Some("mr-new"))
            .await
            .expect_err("the dead store fails the move");
        assert!(
            matches!(&failed, ApiError::Internal(message) if message.contains("could not move the app")),
            "the retry did attempt the move, got {failed:?}"
        );
        let marker = crate::transfer::rename::pending_renames(&state.config)
            .await
            .into_iter()
            .find(|marker| marker.to == "mr-new")
            .expect("marker");
        assert_eq!(marker.attempts, 0, "a manual retry resets the bound");
        assert!(marker.last_failure.is_none());
        let row = db::get_app(&state.pool, &app.id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(row.slug, "mr-old", "the failed retry moved no row");
        drop(dir);
    }

    /// Renaming back to the marker's source cancels the unfinished move: the
    /// data the attempt moved to the target comes home, the marker goes, and
    /// the target is free for another app. The app keeps its slug.
    #[tokio::test]
    async fn a_rename_back_to_the_source_cancels_the_pending_move() {
        let (state, dir, _node) = test_state(10).await;
        let app = db::create_app(
            &state.pool,
            &state.config,
            db::NewApp {
                name: "Cancelled",
                slug: "cx-old",
                user_id: "u1",
                subdomain: "cx-old.localhost",
                listen: 30648,
                internal: 30649,
            },
        )
        .await
        .expect("app row");
        crate::transfer::rename::write_rename_marker_with_attempts_for_test(
            &state.config,
            &app.id,
            "cx-old",
            "cx-new",
            12,
            "storage move failed",
        )
        .await
        .expect("stuck marker");
        // The failed attempt got as far as moving the app's fleet state.
        let root = crate::host::exec::work_root(&state.config);
        let moved = root.join("fleets").join("cx-new");
        std::fs::create_dir_all(&moved).expect("moved target dir");
        std::fs::write(moved.join("object.bin"), "moved").expect("moved object");

        let cancelled = rename(&state, &app.id, None, Some("cx-old"))
            .await
            .expect("a rename back to the source cancels");
        assert_eq!(cancelled.slug, "cx-old", "the app keeps its slug");
        assert!(
            !crate::transfer::rename::target_reserved(&state.config, "cx-new").await,
            "the marker is dropped"
        );
        assert!(
            root.join("fleets")
                .join("cx-old")
                .join("object.bin")
                .exists(),
            "the moved data is back under the app's slug"
        );
        assert!(!moved.exists(), "the target no longer holds the moved data");

        create(&state, "Sz", "cx-new", Some("u2"), None)
            .await
            .expect("the cancelled target is free for another app");
        drop(dir);
    }

    /// A cancel interrupted mid-flight leaves a `cancelling` marker; the resume
    /// pass must finish that cancel (move the data back, free the target) and
    /// never complete the forward rename.
    #[tokio::test]
    async fn an_interrupted_cancel_resumes_as_a_cancel() {
        let (state, dir, _node) = test_state(10).await;
        let app = db::create_app(
            &state.pool,
            &state.config,
            db::NewApp {
                name: "Interrupted",
                slug: "ic-old",
                user_id: "u1",
                subdomain: "ic-old.localhost",
                listen: 30654,
                internal: 30655,
            },
        )
        .await
        .expect("app row");
        crate::transfer::rename::write_cancelling_marker_for_test(
            &state.config,
            &app.id,
            "ic-old",
            "ic-new",
        )
        .await
        .expect("cancelling marker");
        let root = crate::host::exec::work_root(&state.config);
        let moved = root.join("fleets").join("ic-new");
        std::fs::create_dir_all(&moved).expect("moved target dir");
        std::fs::write(moved.join("object.bin"), "moved").expect("moved object");

        let resumed = crate::transfer::rename::resume_pending_renames(
            &state.config,
            &state.pool,
            &state.procs,
            &state.logs,
            &state.deploying,
            state.wal.sync(),
        )
        .await;

        assert_eq!(resumed, 1, "the cancel was finished, not skipped");
        let row = db::get_app(&state.pool, &app.id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(row.slug, "ic-old", "a cancel never moves forward");
        assert!(
            root.join("fleets")
                .join("ic-old")
                .join("object.bin")
                .exists(),
            "the moved data is back under the app's slug"
        );
        assert!(!moved.exists());
        assert!(
            !crate::transfer::rename::target_reserved(&state.config, "ic-new").await,
            "the cancelled target is free"
        );
        drop(dir);
    }

    /// A rename off a slug takes the app's `move_dir` salvage trees along: the
    /// next create of the old slug wipes only that slug's names, never the
    /// app's parked data under the new one.
    #[tokio::test]
    async fn a_rename_carries_the_salvage_dirs_to_the_new_slug() {
        let (state, dir, _node) = test_state(10).await;
        let app = create(&state, "Salvage", "sv-old", Some("u1"), None)
            .await
            .expect("create");
        let root = crate::host::exec::work_root(&state.config);
        let parked = root.join("fleets").join(".sv-old.recreated-100");
        std::fs::create_dir_all(&parked).expect("salvage dir");
        std::fs::write(parked.join("keep.json"), "{}").expect("salvage file");

        rename(&state, &app.id, None, Some("sv-new"))
            .await
            .expect("rename");
        assert!(!parked.exists(), "the old slug's salvage name is gone");
        let moved = root.join("fleets").join(".sv-new.recreated-100");
        assert!(
            moved.join("keep.json").exists(),
            "the salvage travelled with the app"
        );

        // A third app re-creates the old slug; its wipe must not reach the
        // renamed app's salvage under the new slug.
        create(&state, "Next", "sv-old", Some("u2"), None)
            .await
            .expect("re-create the old slug");
        assert!(
            moved.join("keep.json").exists(),
            "the new tenant's purge leaves the renamed app's salvage alone"
        );
        drop(dir);
    }

    /// The marker is not an ownership proof: a cancel must refuse a target a
    /// row owns again (a re-create or a stale marker) instead of stopping that
    /// tenant's fleet and moving its data into the cancelling app.
    #[tokio::test]
    async fn a_cancel_never_moves_a_target_that_a_row_owns_again() {
        let (state, dir, _node) = test_state(10).await;
        let app = db::create_app(
            &state.pool,
            &state.config,
            db::NewApp {
                name: "Canceller",
                slug: "co-old",
                user_id: "u1",
                subdomain: "co-old.localhost",
                listen: 30650,
                internal: 30651,
            },
        )
        .await
        .expect("app row");
        crate::transfer::rename::write_rename_marker_with_attempts_for_test(
            &state.config,
            &app.id,
            "co-old",
            "co-new",
            3,
            "storage move failed",
        )
        .await
        .expect("pending marker");
        // Another app now owns the target (a row inserted before the marker
        // could be resolved, as an upgrade or a direct insert can leave it).
        db::create_app(
            &state.pool,
            &state.config,
            db::NewApp {
                name: "Owner",
                slug: "co-new",
                user_id: "u2",
                subdomain: "co-new.localhost",
                listen: 30652,
                internal: 30653,
            },
        )
        .await
        .expect("owner row");
        let root = crate::host::exec::work_root(&state.config);
        let theirs = root.join("fleets").join("co-new");
        std::fs::create_dir_all(&theirs).expect("owner dir");
        std::fs::write(theirs.join("their.bin"), "theirs").expect("owner file");

        let refused = rename(&state, &app.id, None, Some("co-old"))
            .await
            .expect_err("the target has an owner now");
        assert!(
            matches!(&refused, ApiError::Conflict(message) if message.contains("slug already taken")),
            "the cancel refuses a re-owned target, got {refused:?}"
        );
        assert!(
            theirs.join("their.bin").exists(),
            "the owner's data is untouched"
        );
        assert!(
            crate::transfer::rename::target_reserved(&state.config, "co-new").await,
            "the marker is left for the resume pass to resolve"
        );
        drop(dir);
    }

    /// A pending rename to one target blocks a rename to another: the earlier
    /// attempt may already have moved objects there, and committing a
    /// different target would clear its marker and leave them owned by
    /// nobody. The retry is a conflict until the pending move finishes.
    #[tokio::test]
    async fn a_rename_to_a_third_slug_waits_for_the_pending_target() {
        let (state, dir, _node) = test_state(10).await;
        let app = db::create_app(
            &state.pool,
            &state.config,
            db::NewApp {
                name: "Pending",
                slug: "rn-old",
                user_id: "u1",
                subdomain: "rn-old.localhost",
                listen: 30680,
                internal: 30681,
            },
        )
        .await
        .expect("app row");
        // A's attempt at rn-old → rn-new failed before the row update.
        crate::transfer::rename::write_rename_marker_for_test(
            &state.config,
            &app.id,
            "rn-old",
            "rn-new",
        )
        .await
        .expect("failed attempt marker");

        let refused = rename(&state, &app.id, None, Some("rn-other"))
            .await
            .expect_err("a different target is blocked by the pending move");
        assert!(
            matches!(&refused, ApiError::Conflict(message) if message.contains("unfinished rename to rn-new")),
            "the refusal names the pending move, got {refused:?}"
        );
        let row = db::get_app(&state.pool, &app.id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(row.slug, "rn-old", "nothing moved");

        // The pending move still resolves, and then the other target works.
        let renamed = rename(&state, &app.id, None, Some("rn-new"))
            .await
            .expect("the pending target resumes");
        assert_eq!(renamed.slug, "rn-new");
        let again = rename(&state, &app.id, None, Some("rn-other"))
            .await
            .expect("a different target once nothing is pending");
        assert_eq!(again.slug, "rn-other");
        drop(dir);
    }

    /// A delete keeps a pending rename's marker: the target may already hold
    /// the app's moved objects, which now belong to nobody. The slug stays
    /// reserved until a resume pass wipes the target, and only then is the
    /// marker dropped.
    #[tokio::test]
    async fn a_delete_keeps_the_marker_until_its_target_is_wiped() {
        let (state, dir, _node) = test_state(10).await;
        let app = db::create_app(
            &state.pool,
            &state.config,
            db::NewApp {
                name: "Orphan",
                slug: "ob-old",
                user_id: "u1",
                subdomain: "ob-old.localhost",
                listen: 30682,
                internal: 30683,
            },
        )
        .await
        .expect("app row");
        crate::transfer::rename::write_rename_marker_for_test(
            &state.config,
            &app.id,
            "ob-old",
            "ob-new",
        )
        .await
        .expect("failed attempt marker");
        // The failed attempt got as far as moving an object to the target.
        let moved = crate::host::exec::work_root(&state.config)
            .join("fleets")
            .join("ob-new");
        std::fs::create_dir_all(&moved).expect("moved target dir");
        std::fs::write(moved.join("object.bin"), "moved").expect("moved object");

        let done = crate::service::detached::finished(&format!("app:{}", app.id));
        let _ = delete(&state, &app.id).await.expect("delete answers");
        tokio::time::timeout(Duration::from_secs(30), done.notified())
            .await
            .expect("the delete's detached work finished");

        assert!(
            crate::transfer::rename::target_reserved(&state.config, "ob-new").await,
            "the delete leaves the pending marker in place"
        );
        assert!(
            moved.join("object.bin").exists(),
            "the delete does not touch the target it does not own"
        );
        let refused = create(&state, "B", "ob-new", Some("u1"), None)
            .await
            .expect_err("the target stays reserved until it is wiped");
        assert!(
            matches!(&refused, ApiError::Conflict(message) if message.contains("reserved by an unfinished rename of another app")),
            "the create names the reservation, got {refused:?}"
        );

        let resumed = crate::transfer::rename::resume_pending_renames(
            &state.config,
            &state.pool,
            &state.procs,
            &state.logs,
            &state.deploying,
            state.wal.sync(),
        )
        .await;
        assert_eq!(resumed, 0, "there is no app left to rename");
        assert!(!moved.exists(), "the orphaned target's data is wiped");
        assert!(
            !crate::transfer::rename::target_reserved(&state.config, "ob-new").await,
            "the marker is dropped only after the wipe"
        );
        create(&state, "B", "ob-new", Some("u1"), None)
            .await
            .expect("the slug is usable once the target is clean");
        drop(dir);
    }

    /// A pending rename keeps the deleted app's build uid reserved: its
    /// target may hold `builds/`/`cache/` trees that uid owns, so the source
    /// wipe must not clear the tombstone that records it. The rename resume
    /// wipes the target and drops the marker but leaves the tombstone (the
    /// only retry record for the source); the next purge resume re-wipes the
    /// source and only then frees the uid.
    #[tokio::test]
    async fn a_deleted_apps_uid_stays_reserved_until_the_pending_target_is_wiped() {
        let (state, dir, _node) = test_state(10).await;
        let app = db::create_app(
            &state.pool,
            &state.config,
            db::NewApp {
                name: "Uid",
                slug: "uid-old",
                user_id: "u1",
                subdomain: "uid-old.localhost",
                listen: 30684,
                internal: 30685,
            },
        )
        .await
        .expect("app row");
        let uid = crate::db::alloc::ensure_app_build_uid(&state.pool, Some(51000), 4, &app.id)
            .await
            .expect("uid")
            .expect("a uid is allocated");
        assert_eq!(uid, 51000);
        crate::transfer::rename::write_rename_marker_for_test(
            &state.config,
            &app.id,
            "uid-old",
            "uid-new",
        )
        .await
        .expect("failed attempt marker");

        let app_done = crate::service::detached::finished(&format!("app:{}", app.id));
        let wipe_done = crate::service::detached::finished("purge:uid-old");
        let _ = delete(&state, &app.id).await.expect("delete answers");
        tokio::time::timeout(Duration::from_secs(30), app_done.notified())
            .await
            .expect("the delete finished");
        tokio::time::timeout(Duration::from_secs(30), wipe_done.notified())
            .await
            .expect("the source wipe finished");
        assert!(
            db::pending_purges(&state.pool)
                .await
                .expect("tombstones")
                .contains(&"uid-old".to_string()),
            "the source wipe keeps the tombstone while the rename marker exists"
        );

        let next = db::create_app(
            &state.pool,
            &state.config,
            db::NewApp {
                name: "Next",
                slug: "uid-next",
                user_id: "u1",
                subdomain: "uid-next.localhost",
                listen: 30686,
                internal: 30687,
            },
        )
        .await
        .expect("next app");
        assert_eq!(
            crate::db::alloc::ensure_app_build_uid(&state.pool, Some(51000), 4, &next.id)
                .await
                .expect("uid"),
            Some(51001),
            "the dead app's uid is not allocatable while its target is unwiped"
        );

        crate::transfer::rename::resume_pending_renames(
            &state.config,
            &state.pool,
            &state.procs,
            &state.logs,
            &state.deploying,
            state.wal.sync(),
        )
        .await;
        assert!(
            db::pending_purges(&state.pool)
                .await
                .expect("tombstones")
                .contains(&"uid-old".to_string()),
            "the rename resume never clears the source's tombstone"
        );
        crate::transfer::purge::resume_pending(
            &state.pool,
            &state.config,
            &state.procs,
            &state.logs,
            state.wal.sync(),
        )
        .await;
        assert!(
            db::pending_purges(&state.pool)
                .await
                .expect("tombstones")
                .is_empty(),
            "the purge resume clears the tombstone once no marker holds it"
        );
        let later = db::create_app(
            &state.pool,
            &state.config,
            db::NewApp {
                name: "Later",
                slug: "uid-later",
                user_id: "u1",
                subdomain: "uid-later.localhost",
                listen: 30688,
                internal: 30689,
            },
        )
        .await
        .expect("later app");
        assert_eq!(
            crate::db::alloc::ensure_app_build_uid(&state.pool, Some(51000), 4, &later.id)
                .await
                .expect("uid"),
            Some(51000),
            "the uid is free once the target is wiped"
        );
        drop(dir);
    }

    /// A marker names its app: a third app re-created on a freed source slug
    /// must not be able to forget the dead app's marker (which would leave
    /// that app's moved target unprotected and never wiped).
    #[tokio::test]
    async fn a_reused_source_slug_does_not_forget_another_apps_marker() {
        let (state, dir, _node) = test_state(10).await;
        let old = db::create_app(
            &state.pool,
            &state.config,
            db::NewApp {
                name: "Old",
                slug: "fm-old",
                user_id: "u1",
                subdomain: "fm-old.localhost",
                listen: 30690,
                internal: 30691,
            },
        )
        .await
        .expect("app row");
        crate::transfer::rename::write_rename_marker_for_test(
            &state.config,
            &old.id,
            "fm-old",
            "fm-target",
        )
        .await
        .expect("failed attempt marker");
        let done = crate::service::detached::finished(&format!("app:{}", old.id));
        let _ = delete(&state, &old.id).await.expect("delete answers");
        tokio::time::timeout(Duration::from_secs(30), done.notified())
            .await
            .expect("the delete finished");

        // A third app takes the freed source slug and renames it away.
        let new = create(&state, "New", "fm-old", Some("u1"), None)
            .await
            .expect("the source slug is free");
        rename(&state, &new.id, None, Some("fm-new"))
            .await
            .expect("the third app's rename");
        assert!(
            crate::transfer::rename::target_reserved(&state.config, "fm-target").await,
            "the dead app's marker and its target survive the source slug's reuse"
        );

        crate::transfer::rename::resume_pending_renames(
            &state.config,
            &state.pool,
            &state.procs,
            &state.logs,
            &state.deploying,
            state.wal.sync(),
        )
        .await;
        assert!(
            !crate::transfer::rename::target_reserved(&state.config, "fm-target").await,
            "the dead app's target is wiped and its marker resolved"
        );
        drop(dir);
    }

    /// R-02: a slug rename holds both slugs' push guards across the whole
    /// move, so a rename queued behind a push serializes instead of moving
    /// prefixes under a live git+S3+manifest write.
    #[tokio::test]
    async fn rename_waits_for_an_in_flight_push_guard() {
        let (state, dir, _node) = test_state(10).await;
        let app = create(&state, "Mover", "ps-old", Some("u1"), None)
            .await
            .expect("create");
        let _push = state.wal.sync().lock("ps-old").await;
        let owned = state.clone();
        let id = app.id.clone();
        let mut renaming =
            tokio::spawn(async move { rename(&owned, &id, None, Some("ps-new")).await });
        // The rename must still be waiting on the push guard: a timeout
        // race proves it stayed pending (a rename that skips the wait
        // finishes early and fails here).
        assert!(
            tokio::time::timeout(Duration::from_millis(400), &mut renaming)
                .await
                .is_err(),
            "rename must wait for the old-slug push guard"
        );
        drop(_push);
        let renamed = tokio::time::timeout(Duration::from_secs(30), renaming)
            .await
            .expect("rename finishes")
            .expect("rename task")
            .expect("rename ok");
        assert_eq!(renamed.slug, "ps-new");
        drop(dir);
    }
    /// A slug that still belongs to another app is a conflict, answered
    /// without moving anything: no local dirs, no S3, no row write.
    #[tokio::test]
    async fn rename_onto_a_taken_slug_is_a_conflict() {
        let (state, dir, _node) = test_state(10).await;
        let a = create(&state, "Alpha", "ps-a", Some("u1"), None)
            .await
            .expect("create a");
        create(&state, "Beta", "ps-b", Some("u1"), None)
            .await
            .expect("create b");
        let err = rename(&state, &a.id, None, Some("ps-b"))
            .await
            .expect_err("the slug belongs to another app");
        assert!(matches!(err, ApiError::Conflict(_)), "{err:?}");
        let row = db::get_app(&state.pool, &a.id)
            .await
            .expect("lookup")
            .expect("row");
        assert_eq!(row.slug, "ps-a");
        drop(dir);
    }

    /// The reported case: rename onto a slug whose app was deleted. The
    /// delete's purge finished before its row went away, so the target has
    /// no leftover dirs or prefixes and the rename must succeed; the delete
    /// guard no longer blocks it (alpha.22 bug).
    #[tokio::test]
    async fn rename_onto_a_deleted_slug_succeeds() {
        let (state, dir, _node) = test_state(10).await;
        let keeper = create(&state, "Keeper", "ps-old", Some("u1"), None)
            .await
            .expect("create keeper");
        let gone = create(&state, "Gone", "ps-target", Some("u1"), None)
            .await
            .expect("create gone");
        let done = crate::service::detached::finished(&format!("app:{}", gone.id));
        let _ = delete(&state, &gone.id).await.expect("delete answers");
        tokio::time::timeout(Duration::from_secs(30), done.notified())
            .await
            .expect("the delete's detached work never finished");
        assert!(
            db::get_app_by_slug(&state.pool, "ps-target")
                .await
                .expect("slug lookup")
                .is_none(),
            "the deleted slug still has a row"
        );
        let renamed = rename(&state, &keeper.id, None, Some("ps-target"))
            .await
            .expect("rename onto a deleted slug");
        assert_eq!(renamed.slug, "ps-target");
        drop(dir);
    }

    /// The rename runs as its own task: the control plane aborting the call
    /// only drops the waiter, and the move completes instead of leaving the
    /// row on the old slug with dirs or prefixes half moved.
    #[tokio::test]
    async fn dropped_rename_caller_does_not_cancel_the_move() {
        let (state, dir, _node) = test_state(10).await;
        let app = create(&state, "Mover", "ps-old", Some("u1"), None)
            .await
            .expect("create");
        let guard = state.wal.sync().lock("ps-old").await;
        let done = crate::service::detached::finished(&format!("rename:{}", app.id));
        let owned = state.clone();
        let id = app.id.clone();
        let mut caller =
            tokio::spawn(async move { rename(&owned, &id, None, Some("ps-new")).await });
        assert!(
            tokio::time::timeout(Duration::from_millis(300), &mut caller)
                .await
                .is_err(),
            "the rename should be waiting on the old-slug guard"
        );
        // Same rendezvous as the dropped-create test: aborting before the
        // caller spawns the detached task drops the only waiter before the
        // owned work exists, and `done` would never fire.
        tokio::time::timeout(
            Duration::from_secs(30),
            crate::service::detached::started(&format!("rename:{}", app.id)).notified(),
        )
        .await
        .expect("the detached rename task never spawned");
        caller.abort();
        drop(guard);
        tokio::time::timeout(Duration::from_secs(30), done.notified())
            .await
            .expect("rename canceled with its caller: the move never finished");
        let row = db::get_app(&state.pool, &app.id)
            .await
            .expect("lookup")
            .expect("row");
        assert_eq!(row.slug, "ps-new");
        drop(dir);
    }

    /// The alpha.22 delete bug: the app row was gone but the slug's push
    /// guard stayed held through the post-delete cleanup (edge push, provider
    /// revoke), so create/rename onto the slug waited past the control plane's
    /// 5 s and answered "operation aborted due to timeout". The row delete
    /// must release the guard before cleanup starts.
    #[tokio::test]
    async fn delete_frees_the_slug_before_cleanup_finishes() {
        // Accepts the edge push and never answers: the cleanup parks on it
        // until reqwest's request timeout. The first accept is the signal
        // that the row is gone and cleanup is in flight; the sockets stay
        // open, since dropping one would reset the request and end the hang.
        let admin = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stalled admin");
        let admin_url = format!("http://{}", admin.local_addr().expect("admin addr"));
        let reached = Arc::new(tokio::sync::Notify::new());
        let reached_tx = reached.clone();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = admin.accept().await {
                reached_tx.notify_waiters();
                held.push(sock);
            }
        });
        let s3 = spawn_s3_stub().await;
        let (state, dir, _node) = test_state_with_s3_and(10, s3, Some(admin_url)).await;
        let app = create(&state, "Doomed", "doomed", Some("u1"), None)
            .await
            .expect("create");
        let owned = state.clone();
        let id = app.id.clone();
        let deleting = tokio::spawn(async move { delete(&owned, &id).await });
        // The edge push starts only after the row delete; from then on the
        // slug must be usable even while that push is still parked.
        tokio::time::timeout(Duration::from_secs(5), reached.notified())
            .await
            .expect("the post-delete cleanup never reached the edge push");
        let push =
            tokio::time::timeout(Duration::from_millis(500), state.wal.sync().lock("doomed")).await;
        assert!(
            push.is_ok(),
            "the deleted slug's push guard is still held while cleanup runs"
        );
        drop(push);
        tokio::time::timeout(Duration::from_secs(30), deleting)
            .await
            .expect("delete finishes")
            .expect("delete task")
            .expect("delete ok");
        drop(dir);
    }

    /// A create must never wait on another slug's guard. Before 2026-11-12
    /// a process-wide create lock was taken *before* the slug guard, so one
    /// create parked behind a delete's wipe (or a push) stalled every other
    /// create — the owner's "creating an app under a different name failed
    /// for five minutes" right after a delete. `create_inner` is driven
    /// inline (no detached task) so the ordering below is the test's, not the
    /// scheduler's.
    #[tokio::test]
    async fn create_of_one_slug_never_waits_on_another_slugs_guard() {
        let (state, dir, _node) = test_state(10).await;
        // Stand in for the wipe of a just-deleted app (or a push in flight):
        // `busy-slug`'s guard is held for as long as this test wants.
        let busy = state.wal.lock("busy-slug").await;
        let mut blocked = Box::pin(create_inner(
            &state,
            "Busy",
            "busy-slug",
            Some("u1"),
            None,
            None,
            None,
            None,
            None,
        ));
        let mut other = Box::pin(create_inner(
            &state,
            "Other",
            "other-slug",
            Some("u2"),
            None,
            None,
            None,
            None,
            None,
        ));
        // Biased: the blocked create is polled first, so it is parked on the
        // guard before the unrelated one is polled at all.
        let created = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::select! {
                biased;
                _ = &mut blocked => panic!("the parked create finished instead of waiting"),
                out = &mut other => out,
            }
        })
        .await
        .expect("a create for another slug waited on busy-slug's guard")
        .expect("the unrelated create lands");
        assert_eq!(created.slug, "other-slug");
        assert!(
            db::get_app_by_slug(&state.pool, "other-slug")
                .await
                .expect("lookup")
                .is_some(),
            "the unrelated app's row is stored"
        );
        // The blocked one is still waiting, not failed.
        drop(busy);
        let parked = tokio::time::timeout(Duration::from_secs(10), blocked)
            .await
            .expect("the create that waited on the guard never landed")
            .expect("the parked create lands once the guard frees");
        assert_eq!(parked.slug, "busy-slug");
        drop(dir);
    }

    /// The row is the edge's only source of truth, so a delete drops it before
    /// the wipe: the slug is free and answers "no app" while the wipe is still
    /// parked in the object store. Before 2026-11-12 the row (stopped) and the
    /// slug both outlived the whole wipe — a deleted app answered the "paused"
    /// page for minutes, and re-creating it was a 409 for the same window.
    #[tokio::test]
    async fn delete_frees_the_slug_before_the_wipe_finishes() {
        let gated = spawn_gated_s3_stub().await;
        let (state, dir, _node) = test_state_with_s3(10, gated.endpoint.clone()).await;
        let app = create(&state, "SlowWipe", "slow-wipe", Some("u1"), None)
            .await
            .expect("create");
        gated.armed.store(true, std::sync::atomic::Ordering::SeqCst);
        let purged = crate::service::detached::finished(&format!("purge:{}", app.slug));
        let freed = crate::service::detached::finished(&format!("app:{}", app.id));

        // A loaded runner may answer before the detached delete work is done
        // (`DELETE_ANSWER_WITHIN`): `Done` and `InProgress` are both correct.
        // The work's own end — not the answer or a wall clock — is the signal
        // that the row is gone and the slug released.
        let answered = delete(&state, &app.id).await.expect("delete answers");
        assert!(matches!(answered, Deletion::Done | Deletion::InProgress));
        tokio::time::timeout(Duration::from_secs(120), freed.notified())
            .await
            .expect("the delete never finished freeing the slug");
        // The background wipe is parked at the gate's first S3 request. The
        // registration proves it has not finished: nothing but the release
        // below can wake it.
        tokio::time::timeout(Duration::from_secs(30), gated.entered.notified())
            .await
            .expect("the delete never started a background wipe");
        assert!(
            purge::is_running("slow-wipe"),
            "the wipe finished before the gate released it"
        );
        assert!(
            db::get_app(&state.pool, &app.id)
                .await
                .expect("lookup")
                .is_none(),
            "the row outlived the delete answer"
        );
        assert!(
            db::get_app_by_slug(&state.pool, "slow-wipe")
                .await
                .expect("lookup")
                .is_none(),
            "the slug is still taken while the wipe runs"
        );
        assert!(matches!(
            get_by_slug(&state, "slow-wipe").await,
            Err(ApiError::NotFound(_))
        ));
        // And the edge's own authoritative lookup (what `edge_fallback` uses)
        // finds nothing, which is what makes the deleted app answer "not
        // found" instead of the paused page.
        assert!(crate::db::get_app_by_slug(&state.pool, "slow-wipe")
            .await
            .expect("lookup")
            .is_none());

        gated.release.notify_one();
        tokio::time::timeout(Duration::from_secs(30), purged.notified())
            .await
            .expect("the background wipe never finished");
        assert!(
            !purge::stop("slow-wipe"),
            "a finished wipe left a live stop handle behind"
        );
        drop(dir);
    }

    /// S3 stub that parks the purge mid-flight: once armed, the first
    /// slug-purge request is read, `entered` fires, and the response waits
    /// for `release`. The delete's concurrent Void CAS wipe (`void-uploads/`,
    /// keyed by app id) is never parked, so it cannot take the gate first.
    /// Everything before arming — and every request after the release —
    /// answers an empty listing at once.
    struct GatedS3 {
        endpoint: String,
        entered: std::sync::Arc<tokio::sync::Notify>,
        release: std::sync::Arc<tokio::sync::Notify>,
        armed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    async fn spawn_gated_s3_stub() -> GatedS3 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind gated s3 stub");
        let endpoint = format!("http://{}", listener.local_addr().expect("stub addr"));
        let entered = std::sync::Arc::new(tokio::sync::Notify::new());
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let armed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let parked = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let outer_entered = entered.clone();
        let outer_release = release.clone();
        let outer_armed = armed.clone();
        tokio::spawn(async move {
            fn is_object_op(request: &[u8]) -> Option<bool> {
                let line = request
                    .split(|byte| *byte == b'\n')
                    .next()
                    .and_then(|line| std::str::from_utf8(line).ok())?;
                let target = line.split_whitespace().nth(1)?;
                let mut halves = target.splitn(2, '?');
                let path = halves.next().unwrap_or("");
                let query = halves.next().unwrap_or("");
                if query.contains("list-type") {
                    return Some(false);
                }
                Some(path.trim_start_matches('/').contains('/'))
            }
            fn is_read(request: &[u8]) -> bool {
                request.starts_with(b"GET ") || request.starts_with(b"HEAD ")
            }
            let list_body = concat!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
                "<ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">",
                "<Name>noite</Name><MaxKeys>1000</MaxKeys><IsTruncated>false</IsTruncated>",
                "</ListBucketResult>"
            );
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let entered = outer_entered.clone();
                let release = outer_release.clone();
                let armed = outer_armed.clone();
                let parked = parked.clone();
                let list_body = list_body.to_string();
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = vec![0u8; 8192];
                    let _ = sock.read(&mut buf).await;
                    let cas_wipe = buf
                        .split(|byte| *byte == b'\n')
                        .next()
                        .and_then(|line| std::str::from_utf8(line).ok())
                        .is_some_and(|line| line.contains("void-uploads"));
                    if !cas_wipe
                        && armed.load(std::sync::atomic::Ordering::SeqCst)
                        && !parked.swap(true, std::sync::atomic::Ordering::SeqCst)
                    {
                        entered.notify_one();
                        release.notified().await;
                    }
                    let request_line = buf
                        .split(|byte| *byte == b'\n')
                        .next()
                        .and_then(|line| std::str::from_utf8(line).ok())
                        .unwrap_or("");
                    // A `?versions` page is an empty `ListVersionsResult`
                    // (the shared stub convention in `testutil`): answering
                    // the key listing here would fail the verified wipe's
                    // parse and strand the delete behind a store that never
                    // had versions at all.
                    let versions = crate::testutil::stub_query_has_versions(request_line);
                    let object = is_object_op(&buf).unwrap_or(false);
                    let (status, body) = if versions {
                        (
                            "200 OK",
                            concat!(
                                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
                                "<ListVersionsResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">",
                                "<Name>noite</Name><MaxKeys>1000</MaxKeys><IsTruncated>false</IsTruncated>",
                                "</ListVersionsResult>"
                            ),
                        )
                    } else if object && is_read(&buf) {
                        (
                            "404 Not Found",
                            concat!(
                                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
                                "<Error><Code>NoSuchKey</Code>",
                                "<Message>missing</Message></Error>",
                            ),
                        )
                    } else if object {
                        ("200 OK", "")
                    } else {
                        ("200 OK", list_body.as_str())
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        GatedS3 {
            endpoint,
            entered,
            release,
            armed,
        }
    }

    /// F4: a failing step names itself and a failure class, never the store's
    /// internals (bucket, prefixes, work-dir paths, stderr), and carries the
    /// same short ref the runner log line does.
    #[test]
    fn step_failures_name_the_step_and_hide_internals() {
        let cases = [
            (
                "s3 list git/shop/ transport: operation timed out",
                "timed out",
            ),
            (
                "s3 delete-keys failed: AccessDenied access denied",
                "denied",
            ),
            (
                "clear S3 prefix s3://noite/fleets/shop/: connection refused",
                "unavailable",
            ),
            (
                "remove /data/work/projects/shop: Directory not empty",
                "not empty",
            ),
            ("NoSuchBucket: s3://noite/x", "could not find"),
            ("database is locked", "internal error"),
        ];
        for (detail, class) in cases {
            let message = step_failure("could not clear the deleted app's data", detail);
            assert!(message.contains(class), "{message} must name {class}");
            assert!(
                !message.contains("s3://"),
                "{message} must not name the bucket"
            );
            assert!(
                !message.contains("git/shop/"),
                "{message} must not name a prefix"
            );
            assert!(
                !message.contains("/data/work"),
                "{message} must not name a path"
            );
            assert!(
                message.contains("(ref "),
                "{message} must carry the log ref"
            );
        }
    }

    /// A dropped caller must not cancel a delete halfway: the control plane
    /// times the call out after 5 s, so a delete that outlasts it runs to
    /// completion anyway — the purge finishes, the row is gone and the app's
    /// keys stop being handed out. (Before: the purge cancelled with the
    /// caller and the row survived.)
    #[tokio::test]
    async fn delete_completes_when_caller_goes_away() {
        let gated = spawn_gated_s3_stub().await;
        let (state, dir, _node) = test_state_with_s3(10, gated.endpoint).await;
        let app = create(&state, "Doomed", "doomed", Some("u1"), None)
            .await
            .expect("create");
        // A live scoped key: the delete's revoke must mark it even when the
        // caller is gone (the test store never deletes, so it stays
        // `revoking` instead of vanishing — the mark is what revoke owns).
        crate::db::insert_scoped_credential(
            &state.pool,
            &crate::db::NewScopedCredential {
                scope: &format!("app:{}", app.id),
                app_id: &app.id,
                handle: "test-handle",
                prefix: "fleets/doomed/",
                store: "test-store",
                nonce: b"nonce-12-bytes",
                ciphertext: b"ciphertext",
            },
        )
        .await
        .expect("insert scoped key");
        gated.armed.store(true, std::sync::atomic::Ordering::SeqCst);
        let id = app.id.clone();
        let done = crate::service::detached::finished(&format!("app:{id}"));
        let purged = crate::service::detached::finished(&format!("purge:{}", app.slug));

        // Drive the delete until its background wipe is parked inside S3, then
        // drop the caller — the control plane timing out is just the handler
        // future going away. (The delete answers as soon as the row is gone;
        // the gate catches it before or after, both are the same contract.)
        let mut slot = Some(Box::pin(delete(&state, &id)));
        let _ = tokio::select! {
            result = async { slot.as_mut().expect("delete future").await } => Some(result),
            () = gated.entered.notified() => None,
        };
        let _ = slot.take();
        gated.release.notify_one();

        // The background wipe still runs to its end, and the detached cleanup
        // still revokes the key — which lands after the row is gone. Waiting on
        // the row alone raced that revoke (CI 39751293992). A wipe or cleanup
        // cancelled with its caller never signals, and the bound turns that
        // into a failure instead of a hang.
        tokio::time::timeout(Duration::from_secs(30), purged.notified())
            .await
            .expect("the data wipe stopped when its caller went away");
        tokio::time::timeout(Duration::from_secs(30), done.notified())
            .await
            .expect("delete cancelled with its caller: the detached work never finished");
        assert!(
            crate::db::get_app(&state.pool, &id)
                .await
                .expect("lookup")
                .is_none(),
            "the app row survived a dropped delete"
        );
        assert!(
            crate::db::live_scoped_credential(&state.pool, &format!("app:{id}"))
                .await
                .expect("key lookup")
                .is_none(),
            "the app's scoped key is still handed out after a dropped delete"
        );
        drop(dir);
    }

    /// Same guarantee for preview environments: a dropped caller must not
    /// cancel a teardown halfway and leave the fleet, the prefix or the row
    /// behind. (Before: the teardown cancelled with the caller and the row
    /// survived.)
    #[tokio::test]
    async fn environment_delete_completes_when_caller_goes_away() {
        let gated = spawn_gated_s3_stub().await;
        let (state, dir, _node) = test_state_with_s3(10, gated.endpoint).await;
        let app = create(&state, "EnvApp", "envapp", Some("u1"), None)
            .await
            .expect("create");
        let env = crate::db::create_environment(
            &state.pool,
            &state.config,
            crate::db::NewEnvironment {
                app_id: &app.id,
                slug: &app.slug,
                label: "feature",
                kind: crate::models::EnvironmentKind::Branch,
                git_ref: "refs/heads/feature",
                created_by: "user_1",
                listen: 30310,
                internal: 30311,
            },
        )
        .await
        .expect("environment");
        gated.armed.store(true, std::sync::atomic::Ordering::SeqCst);
        let done = crate::service::detached::finished(&format!("env:{}", env.id));

        // Drive the teardown until it reaches S3, then drop the caller.
        let mut slot = Some(Box::pin(crate::service::environments::delete(
            &state,
            &app.id,
            &env.id,
            Some("admin"),
        )));
        let finished = tokio::select! {
            result = async { slot.as_mut().expect("teardown future").await } => Some(result),
            () = gated.entered.notified() => None,
        };
        if let Some(result) = finished {
            panic!("teardown finished before reaching the gate: {result:?}");
        }
        let _ = slot.take();
        gated.release.notify_one();

        // The detached work still runs to its end; a teardown cancelled with
        // its caller never signals, and the bound turns that into a failure.
        tokio::time::timeout(Duration::from_secs(30), done.notified())
            .await
            .expect("teardown cancelled with its caller: the detached work never finished");
        assert!(
            crate::db::get_environment(&state.pool, &env.id)
                .await
                .expect("lookup")
                .is_none(),
            "the environment row survived a dropped delete"
        );
        drop(dir);
    }

    /// Deleting an app drops every metrics row keyed to it — production and
    /// environment rows in every telemetry table, plus the slug's fleet
    /// marks — while a sibling app's rows survive untouched. Fails before the
    /// app-telemetry wipe: the rows stay until retention prunes them.
    #[tokio::test]
    async fn delete_drops_the_apps_metrics_rows_and_keeps_the_survivors() {
        let (state, dir, _node) = test_state(10).await;
        let doomed = create(&state, "Doomed", "doomed-metrics", Some("u1"), None)
            .await
            .expect("create doomed");
        let keeper = create(&state, "Keeper", "keeper-metrics", Some("u1"), None)
            .await
            .expect("create keeper");
        let env = crate::db::create_environment(
            &state.pool,
            &state.config,
            crate::db::NewEnvironment {
                app_id: &doomed.id,
                slug: &doomed.slug,
                label: "staging",
                kind: crate::models::EnvironmentKind::Branch,
                git_ref: "refs/heads/staging",
                created_by: "user_1",
                listen: 30410,
                internal: 30411,
            },
        )
        .await
        .expect("environment");
        crate::db::seed_app_telemetry_rows(
            &state.pool,
            &doomed.id,
            &doomed.slug,
            &env.id,
            &env.label,
        )
        .await;
        crate::db::seed_app_telemetry_rows(
            &state.pool,
            &keeper.id,
            &keeper.slug,
            "env1",
            "staging",
        )
        .await;

        delete_inner(&state, &doomed.id).await.expect("delete");

        assert_eq!(
            crate::db::count_app_telemetry_rows(&state.pool, &doomed.id).await,
            0,
            "the deleted app's metrics rows are gone"
        );
        assert_eq!(
            crate::db::count_slug_mark_rows(&state.pool, &doomed.slug).await,
            0,
            "the deleted app's fleet marks are gone"
        );
        assert_eq!(
            crate::db::count_app_telemetry_rows(&state.pool, &keeper.id).await,
            20,
            "the surviving app keeps every seeded row"
        );
        assert_eq!(
            crate::db::count_slug_mark_rows(&state.pool, &keeper.slug).await,
            4,
            "the surviving app keeps its fleet marks"
        );
        drop(dir);
    }

    /// A create re-taking a slug with stale marks starts from the floor: the
    /// take-over wipe drops the dead fleet's watermark and compaction rows
    /// before the row lands, so the new app never skips the old ranges.
    #[tokio::test]
    async fn create_on_a_slug_with_stale_marks_starts_from_the_floor() {
        let (state, dir, _node) = test_state(10).await;
        db::seed_app_telemetry_rows(&state.pool, "dead-app-id", "retake", "env1", "staging").await;
        assert_eq!(
            db::count_slug_mark_rows(&state.pool, "retake").await,
            4,
            "stale marks exist before the create"
        );

        let app = create(&state, "Retake", "retake", Some("u1"), None)
            .await
            .expect("create");

        assert_eq!(
            db::count_slug_mark_rows(&state.pool, &app.slug).await,
            0,
            "the take-over wipe drops the dead fleet's marks before the row lands"
        );
        drop(dir);
    }

    /// Same for a rename onto a slug with stale marks: the target wipe drops
    /// them before anything moves, so the renamed app starts from the floor.
    #[tokio::test]
    async fn rename_onto_a_slug_with_stale_marks_starts_from_the_floor() {
        let store = spawn_object_store().await;
        let (state, dir, _node) = test_state_with_s3(10, store.endpoint.clone()).await;
        let keeper = db::create_app(
            &state.pool,
            &state.config,
            db::NewApp {
                name: "Keeper",
                slug: "mk-old",
                user_id: "u1",
                subdomain: "mk-old.localhost",
                listen: 30630,
                internal: 30631,
            },
        )
        .await
        .expect("keeper row");
        db::seed_app_telemetry_rows(&state.pool, "dead-app-id", "mk-target", "env1", "staging")
            .await;

        let renamed = rename(&state, &keeper.id, None, Some("mk-target"))
            .await
            .expect("rename onto a slug with stale marks");

        assert_eq!(renamed.slug, "mk-target");
        assert_eq!(
            db::count_slug_mark_rows(&state.pool, "mk-target").await,
            0,
            "the target wipe drops the dead fleet's marks before anything moves"
        );
        drop(dir);
    }

    /// The delete's background wipe clears the tombstone only once the
    /// telemetry it owes is gone: with a poisoned telemetry table the wipe
    /// succeeds but the tombstone stays, and a later resume — once healed —
    /// drops the rows and clears it. Fails before the cleanup-then-clear
    /// helper: the tombstone went with the wipe.
    #[tokio::test]
    async fn a_poisoned_telemetry_table_keeps_the_tombstone_until_resume_heals() {
        let (state, dir, _node) = test_state(10).await;
        let app = create(&state, "Poison", "poison-metrics", Some("u1"), None)
            .await
            .expect("create");
        db::seed_app_telemetry_rows(&state.pool, &app.id, &app.slug, "env1", "staging").await;
        // Poison the per-id wipe on every connection: a trigger lives in the
        // metrics file itself (a dropped table would be re-created by the
        // pool's per-connection schema apply), so the delete's own telemetry
        // delete and the chore's re-run both error until it is dropped.
        sqlx::query(
            "CREATE TRIGGER metrics.poison_app_hour_delete BEFORE DELETE ON app_hour \
             BEGIN SELECT RAISE(ABORT, 'poisoned'); END",
        )
        .execute(&state.pool)
        .await
        .expect("poison app_hour");
        let wiped = crate::service::detached::finished(&format!("purge:{}", app.slug));

        delete_inner(&state, &app.id).await.expect("delete");
        tokio::time::timeout(Duration::from_secs(30), wiped.notified())
            .await
            .expect("the background wipe finishes");

        assert_eq!(
            db::pending_purges(&state.pool).await.expect("tombstones"),
            vec![app.slug.clone()],
            "the wipe cannot clear the tombstone while telemetry remains"
        );
        // Heal and let the resume pass converge: the rows the poisoned delete
        // left go, and the tombstone with them.
        sqlx::query("DROP TRIGGER metrics.poison_app_hour_delete")
            .execute(&state.pool)
            .await
            .expect("heal app_hour");
        let report = crate::transfer::purge::resume_pending(
            &state.pool,
            &state.config,
            &state.procs,
            &state.logs,
            state.wal.sync(),
        )
        .await;
        assert_eq!(report.failed, 0, "the healed resume converges");
        assert_eq!(
            db::count_app_telemetry_rows(&state.pool, &app.id).await,
            0,
            "the resume drops the rows the poisoned delete left"
        );
        assert!(
            db::pending_purges(&state.pool)
                .await
                .expect("tombstones")
                .is_empty(),
            "the tombstone clears once the rows are gone"
        );
        drop(dir);
    }
}

/// Default page size for `GET /api/v1/projects`.
const DEFAULT_LIMIT: u16 = 50;
/// Hard cap: one page never carries more than this many projects.
const MAX_LIMIT: u16 = 100;

/// The DTO columns of one project row: identity, lifecycle, serving SHA,
/// timestamps. No buckets, prefixes, ports, keys, configs, or secrets.
const PROJECT_COLS: &str = "id, slug, name, status, desired_state, \
     last_deploy_sha AS serving_sha, created_at, updated_at";

/// One app row projected to exactly the columns the API DTOs serve.
#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct ProjectRow {
    pub(crate) id: String,
    pub(crate) slug: String,
    pub(crate) name: String,
    pub(crate) status: String,
    pub(crate) desired_state: String,
    pub(crate) serving_sha: Option<String>,
    pub(crate) created_at: String,
    pub(crate) updated_at: String,
}

/// A project as the API serves it: identity plus the actual persisted
/// lifecycle. `serving_sha` is the SHA the production target serves; it is
/// `None` before the first successful deploy and whenever the app is
/// stopped (desired or observed) — a stopped app's last SHA is history, not
/// what serves.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Project {
    /// Stable project id (`app.id`).
    pub id: String,
    /// DNS-safe handle (`app.slug`); the keyset pagination cursor.
    pub slug: String,
    /// Display name.
    pub name: String,
    /// Observed lifecycle (`AppStatus`: `pending`, `provisioned`,
    /// `importing`, `error`, `building`, `deploying`, `running`,
    /// `sleeping`, `stopped`, `failed`).
    pub status: String,
    /// Operator intent (`DesiredState`: `running` or `stopped`).
    pub desired_state: String,
    /// SHA the production target currently serves; `None` before the first
    /// successful deploy and while the app is stopped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub serving_sha: Option<String>,
    /// Primary production URL: the first verified custom domain, else
    /// `https://<slug>.<base>`.
    pub url: String,
    /// Verified custom-domain hostnames.
    pub domains: Vec<String>,
    /// Public clone remote for the project's Git smart-HTTP repository
    /// (`git.<base>/<slug>`). Absent on the wire when Git HTTP is not
    /// publicly reachable: a tailscale-only tunnel or a disabled/blank Git
    /// public base.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_url: Option<String>,
    /// Where the project's source comes from: `git` (imported from GitHub or
    /// deployed from Git), `void` (created or deployed through the Void upload
    /// contract), or `unlinked` (neither yet).
    pub source_mode: String,
    /// Newest deployment attempt for the project, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_deployment: Option<LastDeployment>,
    /// Row creation time (ISO-8601 UTC).
    pub created_at: String,
    /// Last row update (ISO-8601 UTC).
    pub updated_at: String,
    /// Last minute the edge counted a request for this project (adapter
    /// gap G-activity; minute resolution, ISO-8601 UTC). Sourced from the
    /// edge's exact per-minute buckets (`edge_minute`), so the value lags
    /// the counts pull by at most one tick. `None` (absent on the wire)
    /// when the edge never counted a request for this project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_request_at: Option<String>,
    /// External-owner labels (`outer.owner`, …). Noite stores and filters
    /// them but never interprets them. Absent on the wire for projects
    /// that carry none.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
}

/// The newest deployment attempt attached to a project.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct LastDeployment {
    pub id: String,
    pub status: String,
    pub sha: String,
    pub created_at: String,
    pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit_message: Option<String>,
}

/// Keyset page of [`Project`]: `next_cursor` carries the next page's
/// `cursor`, and is `None` when this page is the last one.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProjectPage {
    /// Projects in slug order, at most the requested limit.
    pub projects: Vec<Project>,
    /// Cursor for the next page, if more visible projects remain.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// Query shape of `GET /api/v1/projects`.
#[derive(Debug, Clone, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(rename_all = "camelCase")]
pub struct PageRequest {
    /// Last slug of the previous page; absent/empty starts from the first
    /// visible project.
    #[serde(default)]
    #[param(required = false)]
    pub cursor: Option<String>,
    /// Max projects to return; defaults to 50, clamps to 1–100.
    #[serde(default)]
    #[param(required = false, minimum = 1, maximum = 100)]
    pub limit: Option<u16>,
    /// Label filter `key=value`: only projects carrying the entry. Both
    /// sides must be non-empty; the key must be a valid label key.
    #[serde(default)]
    #[param(required = false)]
    pub label: Option<String>,
}

impl PageRequest {
    pub(crate) fn effective_limit(&self) -> usize {
        self.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT) as usize
    }

    pub(crate) fn effective_cursor(&self) -> Option<&str> {
        self.cursor.as_deref().filter(|cursor| !cursor.is_empty())
    }

    /// Split `?label=k=v` into its entry, or complain about the shape.
    /// Scope failures stay 403s from the caller; a malformed filter is a
    /// 400 — it names no project either way.
    fn label_filter(&self) -> Result<Option<(String, String)>, ApiError> {
        let Some(raw) = self.label.as_deref().filter(|label| !label.is_empty()) else {
            return Ok(None);
        };
        let Some((key, value)) = raw.split_once('=') else {
            return Err(ApiError::bad("label filter must be key=value"));
        };
        if key.is_empty() || value.is_empty() || value.len() > 256 {
            return Err(ApiError::bad("label filter must be key=value"));
        }
        project_labels::validate_label_key(key)
            .map_err(|detail| ApiError::bad(format!("invalid label filter: {detail}")))?;
        Ok(Some((key.to_string(), value.to_string())))
    }
}

/// MCP/HTTP shared read: the projects this grant may see, keyset-paginated.
/// An instance grant pages the whole table; a project grant narrows to its
/// single row; a target grant sees an empty list. With `?label=k=v`, an
/// instance grant narrows to the projects carrying the entry, and a project
/// grant keeps its row only when it carries the entry.
///
/// Reads need `project:read` — or the service plane's `instance:projects`,
/// which sees every project the way an instance `project:read` does.
pub async fn list_projects(
    state: &AppState,
    access: &Access,
    page: PageRequest,
) -> Result<ProjectPage, ApiError> {
    let limit = page.effective_limit();
    let filter = page.label_filter()?;
    let mut page = match &access.resource {
        Resource::Instance => {
            require_instance_read(access)?;
            match filter {
                // `keyset_page` attaches labels itself, so the DTO query
                // stays column-exact.
                None => keyset_page(&state.pool, page.effective_cursor(), limit).await?,
                Some((key, value)) => {
                    filtered_page(&state.pool, &key, &value, page.effective_cursor(), limit).await?
                }
            }
        }
        Resource::Project { project_id } => {
            require_project_read(access, project_id)?;
            match project_lookup(&state.pool, project_id).await {
                Ok(row) => {
                    let labels = project_labels::list_labels(&state.pool, &row.id)
                        .await
                        .map_err(internal)?;
                    let visible = match &filter {
                        None => true,
                        Some((key, value)) => {
                            labels.get(key).map(String::as_str) == Some(value.as_str())
                        }
                    };
                    if !visible {
                        ProjectPage {
                            projects: Vec::new(),
                            next_cursor: None,
                        }
                    } else {
                        let mut project = project_from_row(&row, labels);
                        project.last_request_at =
                            crate::db::last_edge_minute(&state.pool, &project.id)
                                .await
                                .map_err(internal)?;
                        paginate(vec![project], page.effective_cursor(), limit)
                    }
                }
                Err(ApiError::NotFound(_)) => ProjectPage {
                    projects: Vec::new(),
                    next_cursor: None,
                },
                Err(e) => return Err(e),
            }
        }
        Resource::Target { .. } => ProjectPage {
            projects: Vec::new(),
            next_cursor: None,
        },
    };
    attach_project_extras(state, &mut page.projects).await?;
    Ok(page)
}

/// MCP/HTTP shared read: one project by id. Scope first (403), then
/// existence (404).
pub async fn get_project(state: &AppState, access: &Access, id: &str) -> Result<Project, ApiError> {
    let app = resolve_scoped_project(&state.pool, access, id, require_project_read).await?;
    let row = project_lookup(&state.pool, &app.id).await?;
    let labels = project_labels::list_labels(&state.pool, &row.id)
        .await
        .map_err(internal)?;
    let mut project = project_from_row(&row, labels);
    project.last_request_at = crate::db::last_edge_minute(&state.pool, &project.id)
        .await
        .map_err(internal)?;
    let mut projects = [project];
    attach_project_extras(state, &mut projects).await?;
    Ok(projects.into_iter().next().expect("single project"))
}

/// Service-plane project lifecycle (stack spec §§4.3, 4.9): create, label,
/// and delete projects through `instance:projects`. Scope is verified
/// before any existence lookup, so a grant that cannot manage projects gets
/// 403 whether or not the row exists. Mutations audit under
/// `project.create` / `project.labels` / `project.delete` (label values
/// never reach the audit trail — only the action and outcome do).
/// `POST /api/v1/projects` body: slug, display name, labels, and the key that
/// makes a retry safe.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CreateProjectBody {
    /// DNS-safe handle; globally unique like every slug.
    pub slug: String,
    /// Display name.
    pub name: String,
    /// External-owner entries (`outer.owner`, …), validated like every
    /// label write.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Initial per-app limits, the same body `PUT .../limits` accepts.
    /// Omitted keeps the platform defaults; an explicit object needs
    /// `instance:limits` exactly as the separate mutation does.
    #[serde(default)]
    pub limits: Option<PutLimitsBody>,
    /// Initial edge state (`active | sleeping | held | suspended |
    /// expired`). Omitted means `active`; an explicit value needs
    /// `instance:state` exactly as the separate mutation does.
    #[serde(default)]
    pub state: Option<String>,
    /// Optional write embargo for a project created as a transfer
    /// destination. The state is forced to `held` and a durable embargo row
    /// commits with the app row.
    #[serde(default)]
    pub write_embargo: Option<WriteEmbargoBody>,
    /// Idempotency key (required): retrying with the same key returns the
    /// project the first request created instead of a second project.
    pub idempotency_key: String,
}

/// `POST /api/v1/projects` write-embargo descriptor. Only the generic
/// transfer-destination kind exists while the inbound import/abort path is
/// still local; an unknown kind is refused before any row.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WriteEmbargoBody {
    pub kind: String,
    pub operation_key: String,
}

/// `PATCH /api/v1/projects/{id}/labels` body: `set` upserts entries, `unset`
/// deletes them. The 16-entry cap applies to the merged result.
#[derive(Debug, Clone, Default, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PatchLabelsBody {
    /// Entries to add or overwrite.
    #[serde(default)]
    pub set: BTreeMap<String, String>,
    /// Keys to remove. Unknown keys are ignored.
    #[serde(default)]
    pub unset: Vec<String>,
}

/// `PATCH …/labels` answer: the project's full label map after the patch.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProjectLabels {
    /// The project's labels after the patch.
    pub labels: BTreeMap<String, String>,
}

/// Max idempotency-key length, in bytes.
const MAX_IDEMPOTENCY_KEY_LEN: usize = 128;

/// Audit one service-plane step. Best-effort like every audit write: a
/// failed append warns, never fails the call.
async fn audit_service_step(
    pool: &sqlx::SqlitePool,
    access: &Access,
    action: &str,
    project_id: Option<&str>,
    outcome: &str,
) {
    if let Err(e) = crate::authority::write_audit(
        pool,
        &crate::authority::AuditEntry {
            actor_id: access.principal_id.clone(),
            grant_id: access.grant_id.clone(),
            action: action.to_string(),
            project_id: project_id.map(str::to_string),
            target_id: None,
            sha: None,
            scopes: access.scopes.clone(),
            outcome: outcome.to_string(),
        },
    )
    .await
    {
        tracing::warn!(action, error = %format!("{e:#}"), "audit append failed");
    }
}

/// Scope gate for the service-plane mutations: `instance:projects` on an
/// instance-scoped grant. Both halves are required: the resource check pins
/// the service plane to instance grants (a project-scoped grant never
/// manages projects, not even its own — the service plane is a separate
/// privilege from project membership), and the scope check names the exact
/// operation. Returns the trimmed project id the mutation acts on.
fn require_service_manage(access: &Access, project: &str) -> Result<String, ApiError> {
    let project = project.trim();
    if !matches!(access.resource, Resource::Instance) {
        return Err(ApiError::forbidden(
            "managing projects requires the instance:projects scope",
        ));
    }
    if access.allows(Scope::InstanceProjects, Some(project), None) {
        Ok(project.to_string())
    } else {
        Err(ApiError::forbidden(
            "managing projects requires the instance:projects scope",
        ))
    }
}

/// The initial policy a create body asks for, normalized to what it will
/// enforce: an omitted state is `active`, an omitted limit field is the
/// platform default, and an omitted indexing policy is `index`. The receipt
/// hash binds the key to this policy, so an explicit default and an omitted
/// field are the same request, while any real variation is a 409.
pub(crate) struct InitialPolicy {
    state: String,
    client_rpm: Option<i64>,
    app_rpm: Option<i64>,
    memory_mb: Option<i64>,
    cpu_max_percent: Option<i64>,
    pids_max: Option<i64>,
    sleep_after_s: Option<i64>,
    monthly_cap: Option<i64>,
    index_policy: String,
    log_retention_days: Option<i64>,
    backups_keep: Option<i64>,
}

impl InitialPolicy {
    fn is_default(&self) -> bool {
        self.state == "active"
            && self.client_rpm.is_none()
            && self.app_rpm.is_none()
            && self.memory_mb.is_none()
            && self.cpu_max_percent.is_none()
            && self.pids_max.is_none()
            && self.sleep_after_s.is_none()
            && self.monthly_cap.is_none()
            && self.index_policy == "index"
            && self.log_retention_days.is_none()
            && self.backups_keep.is_none()
    }
}

pub(crate) fn normalize_initial_policy(
    state: Option<&str>,
    limits: Option<&PutLimitsBody>,
) -> InitialPolicy {
    let limits = limits.cloned().unwrap_or_default();
    InitialPolicy {
        state: state.unwrap_or("active").to_string(),
        client_rpm: limits.client_rpm,
        app_rpm: limits.app_rpm,
        memory_mb: limits.memory_mb,
        cpu_max_percent: limits.cpu_max_percent,
        pids_max: limits.pids_max,
        sleep_after_s: limits.sleep_after_s,
        monthly_cap: limits.monthly_cap,
        index_policy: limits.index_policy.unwrap_or_else(|| "index".to_string()),
        log_retention_days: limits.log_retention_days,
        backups_keep: limits.backups_keep,
    }
}

/// Canonical hash of a create body: normalized slug and name plus the
/// labels in key order (`BTreeMap` iterates sorted), field-separated so
/// `("ab", "c")` and `("a", "bc")` never collide, then the normalized
/// initial policy. Two requests hash equal exactly when they would create
/// the same project with the same policy.
pub(crate) fn create_body_hash(
    slug: &str,
    name: &str,
    labels: &BTreeMap<String, String>,
    policy: &InitialPolicy,
) -> String {
    create_body_hash_for(slug, name, labels, policy, None)
}

pub(crate) fn create_body_hash_for(
    slug: &str,
    name: &str,
    labels: &BTreeMap<String, String>,
    policy: &InitialPolicy,
    embargo: Option<&WriteEmbargoBody>,
) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(slug.as_bytes());
    hasher.update([0]);
    hasher.update(name.as_bytes());
    hasher.update([0]);
    for (key, value) in labels {
        hasher.update(key.as_bytes());
        hasher.update([0]);
        hasher.update(value.as_bytes());
        hasher.update([0]);
    }
    // A default policy adds no bytes, so receipts written before initial
    // policy existed keep replaying. `0xff` cannot occur in the UTF-8 label
    // stream, so a policy can never be confused with a label entry.
    if !policy.is_default() {
        hasher.update([0xff]);
        hasher.update(policy.state.as_bytes());
        hasher.update([0]);
        for value in [
            policy.client_rpm,
            policy.app_rpm,
            policy.memory_mb,
            policy.cpu_max_percent,
            policy.pids_max,
            policy.sleep_after_s,
            policy.monthly_cap,
            policy.log_retention_days,
            policy.backups_keep,
        ] {
            match value {
                Some(v) => {
                    hasher.update([1]);
                    hasher.update(v.to_le_bytes());
                }
                None => hasher.update([0]),
            }
        }
        hasher.update([0]);
        hasher.update(policy.index_policy.as_bytes());
    }
    // A write embargo is part of the request identity: the same key with a
    // different operation key (or a plain create) is a 409, never an adoption
    // of an existing held project.
    if let Some(embargo) = embargo {
        hasher.update([0xfe]);
        hasher.update(embargo.kind.as_bytes());
        hasher.update([0]);
        hasher.update(embargo.operation_key.trim().as_bytes());
        hasher.update([0]);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// What one stored receipt means for this call.
enum ReceiptOutcome {
    /// No receipt, or a stale one naming a deleted project (removed, so
    /// the key becomes usable again): the caller proceeds as a fresh
    /// create.
    Absent,
    /// Same key, same principal, same body: return the first call's
    /// project, uncreated. Boxed: the DTO dwarfs the sibling variants.
    Replay(Box<Project>),
    /// Same key, different principal or different body: the caller must
    /// pick a fresh key. Carries the first call's project id for the
    /// audit trail.
    Mismatch(String),
}

/// Refuse to resume a pending project whose durable embargo does not match
/// the request. A plain held app (or a different operation) is never adopted;
/// the guard row is the proof, not the pending identity or held state.
async fn ensure_pending_embargo_matches(
    state: &AppState,
    app_id: &str,
    expected: Option<&crate::service::projects::CreateEmbargo>,
) -> Result<(), ApiError> {
    let guard = crate::db::embargo::get(&state.pool, app_id)
        .await
        .map_err(internal)?;
    match (expected, guard) {
        (None, None) => Ok(()),
        (Some(expected), Some(row))
            if row.kind == expected.kind && row.operation_key == expected.operation_key =>
        {
            Ok(())
        }
        (Some(_), _) => Err(ApiError::conflict_code(
            "project_create_embargo_mismatch",
            "the in-flight project was not created with this write embargo; use a fresh project key",
        )),
        (None, Some(_)) => Err(ApiError::conflict_code(
            "project_create_embargo_mismatch",
            "the in-flight project is a transfer destination; a plain create cannot adopt it",
        )),
    }
}

/// Load the receipt one idempotency key names and classify it for this
/// call: stale receipts are removed (`None` → `Absent`), live ones replay
/// only for the same principal asking for the same body.
async fn resolve_receipt(
    state: &AppState,
    access: &Access,
    idem_key: &str,
    body_hash: &str,
) -> Result<ReceiptOutcome, ApiError> {
    let pool = &state.pool;
    let row: Option<(String, String, String)> = sqlx::query_as(
        "SELECT project_id, principal_id, body_hash FROM project_create_idempotency \
         WHERE idem_key = ?",
    )
    .bind(idem_key)
    .fetch_optional(pool)
    .await
    .map_err(internal)?;
    let Some((project_id, principal_id, stored_hash)) = row else {
        return Ok(ReceiptOutcome::Absent);
    };
    match project_lookup(pool, &project_id).await {
        Err(ApiError::NotFound(_)) => {
            sqlx::query("DELETE FROM project_create_idempotency WHERE idem_key = ?")
                .bind(idem_key)
                .execute(pool)
                .await
                .map_err(internal)?;
            Ok(ReceiptOutcome::Absent)
        }
        Err(e) => Err(e),
        Ok(row) => {
            if principal_id != access.principal_id || stored_hash != body_hash {
                return Ok(ReceiptOutcome::Mismatch(row.id.clone()));
            }
            let labels = project_labels::list_labels(pool, &row.id)
                .await
                .map_err(internal)?;
            let mut projects = [project_from_row(&row, labels)];
            attach_project_extras(state, &mut projects).await?;
            Ok(ReceiptOutcome::Replay(Box::new(
                projects.into_iter().next().expect("single project"),
            )))
        }
    }
}

/// The stable refusal when one idempotency key carries two different
/// requests: `code` is what clients match on (it survives the transport
/// edge's error mapping as JSON; the message is human context).
fn idempotency_mismatch() -> ApiError {
    ApiError::conflict_code(
        "idempotency_key_mismatch",
        "idempotency key was already used for a different request",
    )
}

/// MCP/HTTP shared mutation: create a project with slug, name, labels, and
/// an optional initial limits/state/embargo policy. Every value is validated
/// before the app row lands, and the requested edge state, consistent desire,
/// initial limits, and transfer embargo commit in the same transaction as the
/// app row. That is what lets a held transfer destination carry an initial
/// limits policy at all: the ordinary `PUT .../limits` writer correctly
/// refuses an embargoed project, so a post-create write could never succeed.
/// Neither narrows nor widens the create scope: an explicit limits/state
/// needs its own instance scope.
/// Returns the project and whether this call created it (a repeated
/// idempotency key returns the first call's project, uncreated).
pub async fn create_project(
    state: &AppState,
    access: &Access,
    body: CreateProjectBody,
) -> Result<(Project, bool), ApiError> {
    if !matches!(access.resource, Resource::Instance)
        || !access.allows(Scope::InstanceProjects, None, None)
    {
        audit_service_step(&state.pool, access, "project.create", None, "denied").await;
        return Err(ApiError::forbidden(
            "managing projects requires the instance:projects scope",
        ));
    }
    // An initial policy is exactly its separate mutation smuggled into
    // create: no scope is implied by `instance:projects`.
    if body.limits.is_some() && !access.allows(Scope::InstanceLimits, None, None) {
        audit_service_step(&state.pool, access, "project.create", None, "denied").await;
        return Err(ApiError::forbidden(
            "initial project limits require the instance:limits scope",
        ));
    }
    if (body.state.is_some() || body.write_embargo.is_some())
        && !access.allows(Scope::InstanceState, None, None)
    {
        audit_service_step(&state.pool, access, "project.create", None, "denied").await;
        return Err(ApiError::forbidden(
            "an initial project state requires the instance:state scope",
        ));
    }
    let initial_state = body.state.as_deref().map(str::trim);
    if let Some(next) = initial_state {
        if let Err(e) = crate::service::edge_state::validate_state(next) {
            audit_service_step(&state.pool, access, "project.create", None, "denied").await;
            return Err(e);
        }
    }
    let embargo = match body.write_embargo.as_ref() {
        None => None,
        Some(embargo) => {
            if embargo.kind != "transfer_destination" {
                audit_service_step(&state.pool, access, "project.create", None, "denied").await;
                return Err(ApiError::bad(format!(
                    "unknown write embargo kind {:?}",
                    embargo.kind
                )));
            }
            let operation_key = embargo.operation_key.trim();
            if operation_key.is_empty() || operation_key.len() > MAX_IDEMPOTENCY_KEY_LEN {
                audit_service_step(&state.pool, access, "project.create", None, "denied").await;
                return Err(ApiError::bad(
                    "writeEmbargo.operationKey is required (at most 128 bytes)",
                ));
            }
            if initial_state.is_some_and(|state| state != "held") {
                audit_service_step(&state.pool, access, "project.create", None, "denied").await;
                return Err(ApiError::bad("a transfer destination must be created held"));
            }
            Some(crate::service::projects::CreateEmbargo {
                kind: embargo.kind.clone(),
                operation_key: operation_key.to_string(),
                generation: crate::models::new_id(),
            })
        }
    };
    let initial_state = if embargo.is_some() {
        Some("held")
    } else {
        initial_state
    };
    if let Some(limits) = &body.limits {
        if let Err(e) = crate::service::limits::validate_set(
            state,
            limits.client_rpm,
            limits.app_rpm,
            limits.memory_mb,
            limits.cpu_max_percent,
            limits.pids_max,
            limits.sleep_after_s,
            limits.monthly_cap,
            limits.index_policy.as_deref(),
            limits.log_retention_days,
            limits.backups_keep,
        ) {
            audit_service_step(&state.pool, access, "project.create", None, "denied").await;
            return Err(e);
        }
    }
    let slug = body.slug.trim().to_lowercase();
    let name = body.name.trim().to_string();
    let idem_key = body.idempotency_key.trim().to_string();
    if slug.is_empty() || name.is_empty() {
        audit_service_step(&state.pool, access, "project.create", None, "denied").await;
        return Err(ApiError::bad("slug and name are required"));
    }
    if idem_key.is_empty() || idem_key.len() > MAX_IDEMPOTENCY_KEY_LEN {
        audit_service_step(&state.pool, access, "project.create", None, "denied").await;
        return Err(ApiError::bad(
            "idempotencyKey is required (at most 128 bytes)",
        ));
    }
    if let Err(detail) = project_labels::validate_labels(&body.labels) {
        audit_service_step(&state.pool, access, "project.create", None, "denied").await;
        return Err(ApiError::bad(format!("invalid labels: {detail}")));
    }
    // The body hash binds the key to one request: the same key + principal +
    // body replays, any variation (including the initial policy) is a 409.
    let policy = normalize_initial_policy(initial_state, body.limits.as_ref());
    let body_hash = if body.write_embargo.is_some() {
        create_body_hash_for(
            &slug,
            &name,
            &body.labels,
            &policy,
            body.write_embargo.as_ref(),
        )
    } else {
        create_body_hash(&slug, &name, &body.labels, &policy)
    };
    // Own the whole side-effecting mutation, from the receipt check through
    // creation and finalization: a control plane that times out or
    // disconnects drops only the waiter, so the project this key creates
    // still gets its labels, policy, and receipt instead of being stranded
    // with no way for a retry to identify it.
    let state = state.clone();
    let access = access.clone();
    let labels = body.labels.clone();
    let initial_limits = body.limits.as_ref().map(|limits| crate::db::NewLimits {
        client_rpm: limits.client_rpm,
        app_rpm: limits.app_rpm,
        memory_mb: limits.memory_mb,
        cpu_max_percent: limits.cpu_max_percent,
        pids_max: limits.pids_max,
        sleep_after_s: limits.sleep_after_s,
        monthly_cap: limits.monthly_cap,
        index_policy: limits
            .index_policy
            .as_deref()
            .unwrap_or("index")
            .to_string(),
        log_retention_days: limits.log_retention_days,
        backups_keep: limits.backups_keep,
    });
    let initial_state = initial_state.map(str::to_string);
    // The ordinary limits writer used to push the edge table after its own
    // commit; an initial policy now commits inside create, so do the same
    // best-effort push once the create is finished. A non-active create has
    // already pushed from `crate::service::projects`; a duplicate is harmless.
    let push_edge = initial_limits.is_some();
    crate::service::detached::run(format!("create-request:{slug}"), async move {
        let out = create_project_inner(
            &state,
            &access,
            &slug,
            &name,
            &idem_key,
            &body_hash,
            &labels,
            initial_limits,
            initial_state.as_deref(),
            embargo,
        )
        .await;
        if out.is_ok() && push_edge {
            if let Err(e) = crate::edge::edge_table::push_routes(&state.pool, &state.config).await {
                tracing::warn!(
                    slug = %slug,
                    error = %format!("{e:#}"),
                    "edge push after create with initial limits"
                );
            }
        }
        out
    })
    .await
}

/// Bounded in-process serialization for one idempotency key's create.
///
/// The runner owns the SQLite volume and the projects' store prefixes for
/// this deployment, so it is the only process that creates a project: an
/// in-process lock covers every create, and stripe collisions only serialize
/// two unrelated keys briefly. The database's unique keys remain the backstop
/// if a future layout ever allows a second writer. This is deliberately not
/// the WAL slug lock: that one is held inside `crate::service::projects::create` and by
/// purge/delete, so reusing it here would deadlock nested create/delete.
const CREATE_KEY_SHARDS: usize = 64;

fn create_key_locks() -> &'static [tokio::sync::Mutex<()>] {
    static LOCKS: std::sync::LazyLock<[tokio::sync::Mutex<()>; CREATE_KEY_SHARDS]> =
        std::sync::LazyLock::new(|| std::array::from_fn(|_| tokio::sync::Mutex::new(())));
    &*LOCKS
}

/// Hold one key's stripe across the entire owned create: receipt and pending
/// reads, app creation, finalization, and compensation. A same-key retry waits
/// here instead of racing the first attempt's writes, and the receipt then
/// decides replay versus 409.
async fn lock_create_key(idem_key: &str) -> tokio::sync::MutexGuard<'static, ()> {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    idem_key.hash(&mut hasher);
    let locks = create_key_locks();
    let shard = (hasher.finish() as usize) % locks.len();
    locks[shard].lock().await
}

/// Test rendezvous for the create pipeline: every hook is keyed by the
/// idempotency key so unrelated creates in other tests never see it.
#[cfg(test)]
pub(crate) mod test_hooks {
    use std::collections::HashMap;
    use std::sync::{Arc, LazyLock, Mutex, PoisonError};
    use tokio::sync::Notify;

    fn slots() -> &'static Mutex<HashMap<String, Arc<Notify>>> {
        static SLOTS: LazyLock<Mutex<HashMap<String, Arc<Notify>>>> =
            LazyLock::new(|| Mutex::new(HashMap::new()));
        &SLOTS
    }

    /// Fired once when an owned create attempt for `key` starts, before it
    /// takes the key lock, so a test can tell a blocked retry exists.
    pub(crate) fn attempt_started(key: &str) -> Arc<Notify> {
        slots()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(format!("start:{key}"))
            .or_default()
            .clone()
    }

    #[derive(Default)]
    pub(crate) struct FinalizeGate {
        pub(crate) reached: Notify,
        pub(crate) release: Notify,
    }

    fn gates() -> &'static Mutex<HashMap<String, Arc<FinalizeGate>>> {
        static GATES: LazyLock<Mutex<HashMap<String, Arc<FinalizeGate>>>> =
            LazyLock::new(|| Mutex::new(HashMap::new()));
        &GATES
    }

    /// Install the one-shot rendezvous `finalize_create` takes for `key`
    /// before applying labels: the first finalizer signals `reached` and
    /// waits for `release`.
    pub(crate) fn install_finalize_gate(key: &str) -> Arc<FinalizeGate> {
        let gate = Arc::new(FinalizeGate::default());
        gates()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.to_string(), gate.clone());
        gate
    }

    /// Take (and thereby consume) the gate one key installed, if any.
    pub(crate) fn take_finalize_gate(key: &str) -> Option<Arc<FinalizeGate>> {
        gates()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key)
    }

    fn start_gates() -> &'static Mutex<HashMap<String, Arc<FinalizeGate>>> {
        static GATES: LazyLock<Mutex<HashMap<String, Arc<FinalizeGate>>>> =
            LazyLock::new(|| Mutex::new(HashMap::new()));
        &GATES
    }

    /// Like [`install_finalize_gate`], but taken right after the key lock is
    /// held and before any receipt/pending read: tests can prove a competing
    /// request waits on the serialized create instead of racing its writes.
    pub(crate) fn install_start_gate(key: &str) -> Arc<FinalizeGate> {
        let gate = Arc::new(FinalizeGate::default());
        start_gates()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.to_string(), gate.clone());
        gate
    }

    pub(crate) fn take_start_gate(key: &str) -> Option<Arc<FinalizeGate>> {
        start_gates()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key)
    }
}

/// What one in-flight create identity means for this call.
enum PendingOutcome {
    /// No live identity under this key: proceed with a fresh create.
    Absent,
    /// The same principal and body are already creating this project: finish
    /// that exact project. A different project's slug is never adopted.
    Resume(String),
    /// The key already names another request: the caller needs a fresh key.
    Mismatch(String),
}

/// Load the in-flight create identity one idempotency key names and classify
/// it for this call, exactly like [`resolve_receipt`]: a row whose project
/// disappeared is stale and removed, and identity is principal plus body.
async fn resolve_pending(
    pool: &sqlx::SqlitePool,
    access: &Access,
    idem_key: &str,
    body_hash: &str,
) -> Result<PendingOutcome, ApiError> {
    let Some((project_id, principal_id, stored_hash)) =
        crate::db::get_create_pending(pool, idem_key)
            .await
            .map_err(internal)?
    else {
        return Ok(PendingOutcome::Absent);
    };
    match project_lookup(pool, &project_id).await {
        Err(ApiError::NotFound(_)) => {
            // Only this (key, project) identity is stale; a newer create may
            // already own the key, so never delete by key alone.
            crate::db::delete_create_pending(pool, idem_key, &project_id)
                .await
                .map_err(internal)?;
            Ok(PendingOutcome::Absent)
        }
        Err(e) => Err(e),
        Ok(row) => {
            if principal_id != access.principal_id || stored_hash != body_hash {
                return Ok(PendingOutcome::Mismatch(row.id));
            }
            Ok(PendingOutcome::Resume(row.id))
        }
    }
}

/// Refuse one key carrying two requests, auditing the refusal against the
/// project the first request owns.
async fn refuse_mismatch(state: &AppState, access: &Access, first_id: &str) -> ApiError {
    audit_service_step(
        &state.pool,
        access,
        "project.create",
        Some(first_id),
        "denied",
    )
    .await;
    idempotency_mismatch()
}

/// The owned create mutation. Runs detached from the HTTP caller; every
/// step after this point (receipt/pending resolution, app creation, labels,
/// policy, receipt, compensation) survives a dropped caller.
#[allow(clippy::too_many_arguments)]
async fn create_project_inner(
    state: &AppState,
    access: &Access,
    slug: &str,
    name: &str,
    idem_key: &str,
    body_hash: &str,
    labels: &BTreeMap<String, String>,
    initial_limits: Option<crate::db::NewLimits>,
    initial_state: Option<&str>,
    embargo: Option<crate::service::projects::CreateEmbargo>,
) -> Result<(Project, bool), ApiError> {
    #[cfg(test)]
    test_hooks::attempt_started(idem_key).notify_one();
    // One key's whole create runs alone: a same-key retry waits here rather
    // than racing this attempt's receipt/pending/finalization, so it always
    // observes either the finished receipt or this attempt's pending row.
    let _key_guard = lock_create_key(idem_key).await;
    #[cfg(test)]
    if let Some(gate) = test_hooks::take_start_gate(idem_key) {
        gate.reached.notify_one();
        gate.release.notified().await;
    }
    // A retry returns the first call's project before touching anything; a
    // pending identity surviving beside a receipt is stale cleanup.
    match resolve_receipt(state, access, idem_key, body_hash).await? {
        ReceiptOutcome::Replay(project) => {
            let id = project.id.clone();
            let _ = crate::db::delete_create_pending(&state.pool, idem_key, &id).await;
            audit_service_step(&state.pool, access, "project.create", Some(&id), "ok").await;
            return Ok((*project, false));
        }
        ReceiptOutcome::Mismatch(first_id) => {
            return Err(refuse_mismatch(state, access, &first_id).await);
        }
        ReceiptOutcome::Absent => {}
    }
    // An in-flight identity with this key names the project a crashed or
    // dropped earlier attempt created: finish that project, never adopt a
    // different one that happens to hold the slug.
    match resolve_pending(&state.pool, access, idem_key, body_hash).await? {
        PendingOutcome::Resume(project_id) => {
            ensure_pending_embargo_matches(state, &project_id, embargo.as_ref()).await?;
            return finalize_create(
                state,
                access,
                &project_id,
                labels,
                idem_key,
                body_hash,
                false,
            )
            .await;
        }
        PendingOutcome::Mismatch(first_id) => {
            return Err(refuse_mismatch(state, access, &first_id).await);
        }
        PendingOutcome::Absent => {}
    }
    let identity = crate::service::projects::CreateIdentity {
        idem_key: idem_key.to_string(),
        principal_id: access.principal_id.clone(),
        body_hash: body_hash.to_string(),
    };
    let app = match crate::service::projects::create_with_identity(
        state,
        name,
        slug,
        None,
        None,
        Some(identity),
        initial_state,
        embargo.clone(),
        initial_limits.as_ref(),
    )
    .await
    {
        Ok(app) => app,
        Err(ApiError::Conflict(_)) => {
            // A concurrent create won the slug while this call created
            // nothing: converge to this key's receipt or in-flight
            // identity instead of a bare conflict — unless the key
            // belongs to another request.
            match resolve_receipt(state, access, idem_key, body_hash).await? {
                ReceiptOutcome::Replay(project) => {
                    let id = project.id.clone();
                    let _ = crate::db::delete_create_pending(&state.pool, idem_key, &id).await;
                    audit_service_step(&state.pool, access, "project.create", Some(&id), "ok")
                        .await;
                    return Ok((*project, false));
                }
                ReceiptOutcome::Mismatch(first_id) => {
                    return Err(refuse_mismatch(state, access, &first_id).await);
                }
                ReceiptOutcome::Absent => {}
            }
            match resolve_pending(&state.pool, access, idem_key, body_hash).await? {
                PendingOutcome::Resume(project_id) => {
                    ensure_pending_embargo_matches(state, &project_id, embargo.as_ref()).await?;
                    return finalize_create(
                        state,
                        access,
                        &project_id,
                        labels,
                        idem_key,
                        body_hash,
                        false,
                    )
                    .await;
                }
                PendingOutcome::Mismatch(first_id) => {
                    return Err(refuse_mismatch(state, access, &first_id).await);
                }
                PendingOutcome::Absent => {}
            }
            audit_service_step(&state.pool, access, "project.create", None, "failed").await;
            return Err(ApiError::conflict("slug already taken"));
        }
        Err(e) => {
            audit_service_step(&state.pool, access, "project.create", None, "failed").await;
            return Err(e);
        }
    };
    finalize_create(state, access, &app.id, labels, idem_key, body_hash, true).await
}

/// Apply the labels to the project this key owns, then record the
/// receipt and drop the in-flight identity. Shared by a fresh create and by a
/// retry resuming a project a crash left half-initialized. The requested
/// initial edge state, its desire, and any initial limits were committed with
/// the app row, so this path never re-writes lifecycle or policy and cannot
/// reopen a concurrently held or quiesced project.
#[allow(clippy::too_many_arguments)]
async fn finalize_create(
    state: &AppState,
    access: &Access,
    app_id: &str,
    labels: &BTreeMap<String, String>,
    idem_key: &str,
    body_hash: &str,
    created: bool,
) -> Result<(Project, bool), ApiError> {
    #[cfg(test)]
    if let Some(gate) = test_hooks::take_finalize_gate(idem_key) {
        gate.reached.notify_one();
        gate.release.notified().await;
    }
    if let Err(e) = project_labels::replace_labels(&state.pool, app_id, labels).await {
        return compensate_failed_finalize(
            state,
            access,
            app_id,
            idem_key,
            body_hash,
            "labels",
            &e.to_string(),
        )
        .await;
    }
    // The initial limit policy is already committed with the app row, in the
    // create transaction that also wrote the state/desire and any embargo.
    // There is no post-create policy write here: the ordinary limits writer
    // sits behind the fence and must keep refusing an embargoed destination,
    // and a resumed create finds the rows its own transaction committed.
    let mut created = created;
    // Record the receipt last, but never overwrite an existing one: a
    // concurrent finalize of the same project leaves this key's receipt
    // naming it, and a different project's receipt is the winner to answer.
    let inserted = sqlx::query(
        "INSERT INTO project_create_idempotency (idem_key, project_id, principal_id, body_hash, \
         created_at) VALUES (?, ?, ?, ?, ?) ON CONFLICT(idem_key) DO NOTHING",
    )
    .bind(idem_key)
    .bind(app_id)
    .bind(&access.principal_id)
    .bind(body_hash)
    .bind(crate::models::now_iso())
    .execute(&state.pool)
    .await
    .map_err(internal)?;
    if inserted.rows_affected() == 0 {
        match resolve_receipt(state, access, idem_key, body_hash).await? {
            // A concurrent finalize of this same project already recorded
            // it: this call still answers the project, just not as creator.
            ReceiptOutcome::Replay(project) if project.id == app_id => {
                created = false;
            }
            ReceiptOutcome::Replay(project) => {
                // The key belongs to another project: drop the duplicate
                // this attempt created and answer the winner.
                let _ = crate::db::delete_create_pending(&state.pool, idem_key, app_id).await;
                let _ = crate::service::projects::delete(state, app_id).await;
                let id = project.id.clone();
                audit_service_step(&state.pool, access, "project.create", Some(&id), "ok").await;
                return Ok((*project, false));
            }
            ReceiptOutcome::Mismatch(first_id) => {
                // The key belongs to another request: this attempt's app is
                // the duplicate, so drop it and its identity before 409.
                let _ = crate::db::delete_create_pending(&state.pool, idem_key, app_id).await;
                let _ = crate::service::projects::delete(state, app_id).await;
                return Err(refuse_mismatch(state, access, &first_id).await);
            }
            ReceiptOutcome::Absent => {
                // The conflicting receipt vanished (its project was deleted)
                // between the insert and this read. Keep the in-flight
                // identity so a retry can finish instead of claiming the
                // project with no receipt.
                return Err(ApiError::internal(
                    "project created but its idempotency receipt was lost; retry the create",
                ));
            }
        }
    }
    crate::db::delete_create_pending(&state.pool, idem_key, app_id)
        .await
        .map_err(internal)?;
    let row = project_lookup(&state.pool, app_id).await?;
    let labels = project_labels::list_labels(&state.pool, app_id)
        .await
        .map_err(internal)?;
    let mut projects = [project_from_row(&row, labels)];
    attach_project_extras(state, &mut projects).await?;
    let project = projects.into_iter().next().expect("single project");
    audit_service_step(
        &state.pool,
        access,
        "project.create",
        Some(&project.id),
        "ok",
    )
    .await;
    Ok((project, created))
}

/// Compensate a finalize step that failed after the app row landed. A
/// receipt that already names this app means another finalizer completed it:
/// answer that project and delete nothing. A receipt naming another project
/// makes this app the duplicate, so it goes. Only a key with no receipt gets
/// its failed app and pending identity removed.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn compensate_failed_finalize(
    state: &AppState,
    access: &Access,
    app_id: &str,
    idem_key: &str,
    body_hash: &str,
    what: &str,
    detail: &str,
) -> Result<(Project, bool), ApiError> {
    tracing::warn!(
        app_id = %app_id,
        step = %what,
        error = %detail,
        "create step failed; reconciling the just-created project"
    );
    match resolve_receipt(state, access, idem_key, body_hash).await? {
        ReceiptOutcome::Replay(project) if project.id == app_id => {
            // A live receipt names this project: it is finished, not failed.
            let _ = crate::db::delete_create_pending(&state.pool, idem_key, app_id).await;
            audit_service_step(&state.pool, access, "project.create", Some(app_id), "ok").await;
            Ok((*project, false))
        }
        ReceiptOutcome::Replay(project) => {
            // The key belongs to another project: this app is the duplicate.
            let _ = crate::db::delete_create_pending(&state.pool, idem_key, app_id).await;
            let _ = crate::service::projects::delete(state, app_id).await;
            let id = project.id.clone();
            audit_service_step(&state.pool, access, "project.create", Some(&id), "ok").await;
            Ok((*project, false))
        }
        ReceiptOutcome::Mismatch(first_id) => {
            let _ = crate::db::delete_create_pending(&state.pool, idem_key, app_id).await;
            let _ = crate::service::projects::delete(state, app_id).await;
            Err(refuse_mismatch(state, access, &first_id).await)
        }
        ReceiptOutcome::Absent => {
            let _ = crate::db::delete_create_pending(&state.pool, idem_key, app_id).await;
            let _ = crate::service::projects::delete(state, app_id).await;
            audit_service_step(
                &state.pool,
                access,
                "project.create",
                Some(app_id),
                "failed",
            )
            .await;
            Err(ApiError::internal(format!(
                "project created but its {what} failed; retry the create"
            )))
        }
    }
}

/// MCP/HTTP shared mutation: merge a label patch onto a project.
pub async fn patch_project_labels(
    state: &AppState,
    access: &Access,
    project: &str,
    body: PatchLabelsBody,
) -> Result<ProjectLabels, ApiError> {
    // Scope first: a grant that cannot manage projects learns nothing
    // about whether the row exists.
    let project = require_service_manage(access, project)?;
    let app = resolve_project(&state.pool, &project).await?;
    let row = project_lookup(&state.pool, &app.id).await?;
    for (key, value) in &body.set {
        if let Err(detail) = project_labels::validate_label_key(key)
            .and_then(|()| project_labels::validate_label_value(value))
        {
            audit_service_step(
                &state.pool,
                access,
                "project.labels",
                Some(&row.id),
                "denied",
            )
            .await;
            return Err(ApiError::bad(format!("invalid labels: {detail}")));
        }
    }
    for key in &body.unset {
        if let Err(detail) = project_labels::validate_label_key(key) {
            audit_service_step(
                &state.pool,
                access,
                "project.labels",
                Some(&row.id),
                "denied",
            )
            .await;
            return Err(ApiError::bad(format!("invalid labels: {detail}")));
        }
    }
    // One transaction for compare and write: a patch that changes nothing
    // writes nothing — no label UPDATE, no audit row, no `data_version`
    // bump — while answering exactly as a write would.
    // Immediate: it reads before it writes.
    let mut tx = crate::authority::begin_immediate(&state.pool)
        .await
        .map_err(internal)?;
    let outcome = project_labels::merge_labels_in(&mut tx, &row.id, &body.set, &body.unset)
        .await
        .map_err(internal)?;
    if let Err(detail) = project_labels::validate_labels(&outcome.labels) {
        tx.rollback().await.ok();
        audit_service_step(
            &state.pool,
            access,
            "project.labels",
            Some(&row.id),
            "denied",
        )
        .await;
        return Err(ApiError::bad(format!("invalid labels: {detail}")));
    }
    if outcome.changed {
        // Best-effort, like every audit write: a failed append warns and
        // the labels still commit — the audit trail must not fail the call.
        if let Err(e) = crate::authority::write_audit(
            &mut *tx,
            &crate::authority::AuditEntry {
                actor_id: access.principal_id.clone(),
                grant_id: access.grant_id.clone(),
                action: "project.labels".to_string(),
                project_id: Some(row.id.clone()),
                target_id: None,
                sha: None,
                scopes: access.scopes.clone(),
                outcome: "ok".to_string(),
            },
        )
        .await
        {
            tracing::warn!(action = "project.labels", error = %format!("{e:#}"), "audit append failed");
        }
        tx.commit().await.map_err(internal)?;
    } else {
        tx.rollback().await.ok();
    }
    Ok(ProjectLabels {
        labels: outcome.labels,
    })
}

/// MCP/HTTP shared mutation: delete a project through the same path as the
/// app delete — fleets stop, the row goes with its purge tombstone and
/// revoking scoped keys, and the background wipe clears local dirs plus the
/// `git/`, `fleets/`, and `envs/` S3 prefixes, telemetry, and edge routes
/// (see `crate::service::projects::delete` and `crate::transfer::purge::purge_slug`).
pub async fn delete_project(
    state: &AppState,
    access: &Access,
    project: &str,
) -> Result<crate::service::projects::Deletion, ApiError> {
    let project = require_service_manage(access, project)?;
    let project = resolve_project(&state.pool, &project).await?.id;
    match crate::service::projects::delete(state, &project).await {
        Ok(deletion) => {
            audit_service_step(
                &state.pool,
                access,
                "project.delete",
                Some(&project),
                match deletion {
                    crate::service::projects::Deletion::Done => "ok",
                    crate::service::projects::Deletion::InProgress => "accepted",
                },
            )
            .await;
            Ok(deletion)
        }
        Err(e @ ApiError::Conflict(_)) | Err(e @ ApiError::NotFound(_)) => Err(e),
        Err(e) => {
            audit_service_step(
                &state.pool,
                access,
                "project.delete",
                Some(&project),
                "failed",
            )
            .await;
            Err(e)
        }
    }
}

/// One keyset page over the whole project table, DTO columns only:
/// `WHERE slug > cursor ORDER BY slug LIMIT limit+1`. Slugs are unique, so
/// the cursor is a stable resume point; a cursor naming a vanished project
/// still positions lexicographically.
async fn keyset_page(
    pool: &sqlx::SqlitePool,
    cursor: Option<&str>,
    limit: usize,
) -> Result<ProjectPage, ApiError> {
    let sql = format!("SELECT {PROJECT_COLS} FROM app WHERE slug > ? ORDER BY slug LIMIT ?");
    let rows: Vec<ProjectRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(cursor.unwrap_or(""))
        .bind((limit + 1) as i64)
        .fetch_all(pool)
        .await
        .map_err(internal)?;
    let has_more = rows.len() > limit;
    let ids: Vec<String> = rows.iter().take(limit).map(|row| row.id.clone()).collect();
    let labels = project_labels::list_labels_for(pool, &ids)
        .await
        .map_err(internal)?;
    let mut page: Vec<Project> = rows
        .iter()
        .take(limit)
        .map(|row| project_from_row(row, labels.get(&row.id).cloned().unwrap_or_default()))
        .collect();
    attach_last_requested(pool, &mut page).await?;
    let next_cursor = has_more
        .then(|| page.last().map(|project| project.slug.clone()))
        .flatten();
    Ok(ProjectPage {
        projects: page,
        next_cursor,
    })
}

/// One page of the projects carrying `key = value`, in slug order. Label
/// cardinality is small (at most 16 entries per project), so the match set
/// loads whole and pages in memory; the cursor keeps its keyset meaning.
async fn filtered_page(
    pool: &sqlx::SqlitePool,
    key: &str,
    value: &str,
    cursor: Option<&str>,
    limit: usize,
) -> Result<ProjectPage, ApiError> {
    let mut ids = project_labels::projects_with_label(pool, key, value)
        .await
        .map_err(internal)?;
    ids.sort();
    ids.dedup();
    let mut projects = Vec::with_capacity(ids.len());
    for id in ids {
        // A label row whose app row is gone (a cascade still in flight)
        // reads as absent, never as a row from another project.
        let sql = format!("SELECT {PROJECT_COLS} FROM app WHERE id = ? LIMIT 1");
        let row: Option<ProjectRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(&id)
            .fetch_optional(pool)
            .await
            .map_err(internal)?;
        if let Some(row) = row {
            let labels = project_labels::list_labels(pool, &row.id)
                .await
                .map_err(internal)?;
            projects.push(project_from_row(&row, labels));
        }
    }
    // Label match sets are small (≤16 labels per project), so one batched
    // activity lookup covers the whole set before keyset pagination slices
    // it — the cursor still positions over the full match order.
    attach_last_requested(pool, &mut projects).await?;
    Ok(paginate(projects, cursor, limit))
}

/// Central project resolver: address a project by id or slug, with ids
/// winning on collision. Trims the key so padded path/query input resolves
/// like the v1 reads. Datastore failures fail closed with a generic message;
/// the detail goes to the runner log, never the client.
pub(crate) async fn resolve_project(
    pool: &sqlx::SqlitePool,
    key: &str,
) -> Result<crate::models::App, ApiError> {
    let key = key.trim();
    if let Some(app) = crate::db::get_app(pool, key).await.map_err(internal)? {
        return Ok(app);
    }
    if let Some(app) = crate::db::get_app_by_slug(pool, key)
        .await
        .map_err(internal)?
    {
        return Ok(app);
    }
    Err(ApiError::not_found("project not found"))
}

/// Load one project row (DTO columns only) or answer 404, resolving either
/// the project id or its slug through [`resolve_project`].
pub(crate) async fn project_lookup(
    pool: &sqlx::SqlitePool,
    id: &str,
) -> Result<ProjectRow, ApiError> {
    let app = resolve_project(pool, id).await?;
    let sql = format!("SELECT {PROJECT_COLS} FROM app WHERE id = ? LIMIT 1");
    let row: Option<ProjectRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(&app.id)
        .fetch_optional(pool)
        .await
        .map_err(internal)?;
    row.ok_or_else(|| ApiError::not_found("project not found"))
}

/// Resolve a project for a scoped read/mutation: look up the row first so a
/// slug is canonicalized to its project id, then enforce the scope against
/// that canonical id. For project/target grants, an unknown key outside the
/// grant's own project still answers 403, never a 404 oracle.
pub(crate) async fn resolve_scoped_project(
    pool: &sqlx::SqlitePool,
    access: &Access,
    project: &str,
    check: impl FnOnce(&Access, &str) -> Result<(), ApiError>,
) -> Result<crate::models::App, ApiError> {
    let key = project.trim();
    match resolve_project(pool, key).await {
        Ok(app) => {
            check(access, &app.id)?;
            Ok(app)
        }
        // Scope before existence: when the key names no row, the scope gate
        // still decides 403 vs 404, so a grant that cannot read never learns
        // whether the project exists.
        Err(ApiError::NotFound(_)) => match check(access, key) {
            Ok(()) => Err(ApiError::not_found("project not found")),
            Err(e) => Err(e),
        },
        Err(e) => Err(e),
    }
}

/// Fill the derived project fields (`url`, verified `domains`, and the newest
/// deployment) for a page or single project read.
pub(crate) async fn attach_project_extras(
    state: &crate::AppState,
    projects: &mut [Project],
) -> Result<(), ApiError> {
    if projects.is_empty() {
        return Ok(());
    }
    let base = state.config.base_domain.trim().trim_end_matches('.');
    let git_base = public_git_base(&state.config);
    let modes = project_source_modes(&state.pool, projects)
        .await
        .map_err(internal)?;
    for project in projects.iter_mut() {
        project.git_url = git_base
            .as_ref()
            .map(|origin| format!("{origin}/{}", project.slug));
        project.source_mode = modes
            .get(&project.id)
            .copied()
            .map(str::to_string)
            .unwrap_or_else(|| "unlinked".to_string());
        let mut domains: Vec<String> = crate::db::list_domains_for(&state.pool, &project.id)
            .await
            .map_err(internal)?
            .into_iter()
            .filter(|domain| domain.status.is_verified())
            .map(|domain| domain.hostname)
            .collect();
        domains.sort();
        project.url = domains
            .first()
            .map(|hostname| format!("https://{hostname}"))
            .unwrap_or_else(|| format!("https://{}.{}", project.slug, base));
        project.domains = domains;
        let row: Option<(String, String, String, String, String)> = sqlx::query_as(
            "SELECT d.id, d.status, d.sha, d.created_at, d.updated_at \
             FROM target_deployment d JOIN deployment_target t ON t.id = d.target_id \
             WHERE t.app_id = ? AND t.kind = 'production' \
             ORDER BY d.created_at DESC, d.id DESC LIMIT 1",
        )
        .bind(&project.id)
        .fetch_optional(&state.pool)
        .await
        .map_err(internal)?;
        project.last_deployment = match row {
            Some((id, status, sha, created_at, updated_at)) => {
                let mirror = crate::git::forge::read_mirror(state, &project.slug)
                    .await
                    .ok();
                let commit_message = match mirror.as_deref() {
                    Some(path) => super::deployments::commit_meta_in(path, &sha)
                        .await
                        .map(|(m, _)| m),
                    None => None,
                };
                Some(LastDeployment {
                    id,
                    status,
                    sha,
                    created_at,
                    updated_at,
                    commit_message,
                })
            }
            None => None,
        };
    }
    Ok(())
}

/// The public Git smart-HTTP origin for this install: `git.<base>` on the
/// same scheme/port the runner advertises its public app URLs with (plain
/// http on a localhost base or when `CADDY_AUTO_HTTPS=off`).
pub(crate) fn public_git_origin(config: &crate::config::Config) -> String {
    let base = config
        .tenant_bases()
        .into_iter()
        .next()
        .filter(|host| !host.is_empty())
        .unwrap_or_else(|| config.base_domain.clone());
    let host = format!("git.{base}").to_lowercase();
    if crate::config::is_localhost_domain(&config.base_domain) || !config.auto_https {
        if config.http_port == 80 {
            format!("http://{host}")
        } else {
            format!("http://{host}:{}", config.http_port)
        }
    } else if config.https_port == 443 {
        format!("https://{host}")
    } else {
        format!("https://{host}:{}", config.https_port)
    }
}

/// The public Git smart-HTTP base, or `None` when Git HTTP is not publicly
/// reachable: a tailscale-only tunnel (or external ingress without grants)
/// answers 404 for the `git.` edge route, and a blank `GIT_PUBLIC_BASE`
/// disables the remote.
fn public_git_base(config: &crate::config::Config) -> Option<String> {
    if ((config.external_ingress || config.tunnel_ingress)
        && config.tunnel_public_api == crate::edge::tunnel::PublicApiMode::TailscaleOnly)
        || config.git_public_base.trim().is_empty()
    {
        return None;
    }
    Some(public_git_origin(config))
}

#[derive(Debug, sqlx::FromRow)]
struct ProjectSourceRow {
    app_id: String,
    is_void: i64,
    imported: i64,
    has_upload_deploy: i64,
    has_git_deploy: i64,
}

/// Classify each project's source mode from the existing Void marker, import
/// source and production/preview attempt intents (`upload` = Void, any other
/// intent = Git). A project with none of them is `unlinked`.
async fn project_source_modes(
    pool: &sqlx::SqlitePool,
    projects: &[Project],
) -> Result<std::collections::HashMap<String, &'static str>, sqlx::Error> {
    let mut out = std::collections::HashMap::with_capacity(projects.len());
    if projects.is_empty() {
        return Ok(out);
    }
    let ids: Vec<&str> = projects.iter().map(|project| project.id.as_str()).collect();
    let placeholders = ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let sql = format!(
        "SELECT a.id AS app_id, \
         EXISTS(SELECT 1 FROM void_project v WHERE v.app_id = a.id) AS is_void, \
         (a.import_source IS NOT NULL) AS imported, \
         EXISTS(SELECT 1 FROM target_deployment d JOIN deployment_target t ON t.id = d.target_id \
                WHERE t.app_id = a.id AND d.intent = 'upload') AS has_upload_deploy, \
         EXISTS(SELECT 1 FROM target_deployment d JOIN deployment_target t ON t.id = d.target_id \
                WHERE t.app_id = a.id AND d.intent <> 'upload') AS has_git_deploy \
         FROM app a WHERE a.id IN ({placeholders})"
    );
    let mut query = sqlx::query_as::<_, ProjectSourceRow>(sqlx::AssertSqlSafe(sql));
    for id in ids {
        query = query.bind(id);
    }
    for row in query.fetch_all(pool).await? {
        let mode = if row.is_void != 0 || row.has_upload_deploy != 0 {
            "void"
        } else if row.imported != 0 || row.has_git_deploy != 0 {
            "git"
        } else {
            "unlinked"
        };
        out.insert(row.app_id, mode);
    }
    Ok(out)
}

fn require_instance_read(access: &Access) -> Result<(), ApiError> {
    // The service plane's `instance:projects` sees every project the way an
    // instance `project:read` does (create/delete/labels imply listing what
    // those operations act on).
    if access.allows(Scope::ProjectRead, None, None)
        || access.allows(Scope::InstanceProjects, None, None)
    {
        Ok(())
    } else {
        Err(ApiError::forbidden("project not visible to this grant"))
    }
}

pub(crate) fn require_project_read(access: &Access, project_id: &str) -> Result<(), ApiError> {
    // `instance:projects` on an instance grant passes for any project id
    // (the `Resource::Instance` arm); on a project grant it stays inside
    // its own project, like `project:read`.
    if access.allows(Scope::ProjectRead, Some(project_id), None)
        || access.allows(Scope::InstanceProjects, Some(project_id), None)
    {
        Ok(())
    } else {
        Err(ApiError::forbidden("project not visible to this grant"))
    }
}

/// Slice an access-filtered list into a keyset page. Sorts by `(slug, id)`
/// first, so callers may hand over rows in any order; the cursor positions
/// lexicographically, so a cursor naming a project that has since vanished
/// (or lost visibility) still pages forward correctly.
pub(crate) fn paginate(
    mut projects: Vec<Project>,
    cursor: Option<&str>,
    limit: usize,
) -> ProjectPage {
    projects.sort_by(|a, b| a.slug.cmp(&b.slug).then(a.id.cmp(&b.id)));
    let start = match cursor {
        Some(cursor) => projects
            .iter()
            .position(|project| project.slug.as_str() > cursor)
            .unwrap_or(projects.len()),
        None => 0,
    };
    let window = &projects[start..];
    let end = window.len().min(limit);
    let page: Vec<Project> = window[..end].to_vec();
    let next_cursor = (window.len() > limit)
        .then(|| page.last().map(|project| project.slug.clone()))
        .flatten();
    ProjectPage {
        projects: page,
        next_cursor,
    }
}

pub(crate) fn project_from_row(row: &ProjectRow, labels: BTreeMap<String, String>) -> Project {
    // A stopped app serves nothing: its last SHA is history, not the
    // current route. Gate on both the operator intent and the observed
    // status, so a stop racing a deploy cannot leak a stale SHA as serving.
    let parked = row.desired_state == DesiredState::Stopped.as_str()
        || row.status == AppStatus::Stopped.as_str();
    Project {
        id: row.id.clone(),
        slug: row.slug.clone(),
        name: row.name.clone(),
        status: row.status.clone(),
        desired_state: row.desired_state.clone(),
        serving_sha: if parked {
            None
        } else {
            row.serving_sha.clone()
        },
        url: String::new(),
        domains: Vec::new(),
        git_url: None,
        source_mode: "unlinked".into(),
        last_deployment: None,
        created_at: row.created_at.clone(),
        updated_at: row.updated_at.clone(),
        // Read paths overwrite this from `edge_minute`; constructors only
        // (create, idempotency replay) serve projects the edge never saw.
        last_request_at: None,
        labels,
    }
}

/// Fill `last_request_at` on a page of projects with one batched lookup
/// (adapter gap G-activity). Projects the edge never counted keep `None`,
/// which stays absent on the wire.
async fn attach_last_requested(
    pool: &sqlx::SqlitePool,
    projects: &mut [Project],
) -> Result<(), ApiError> {
    let ids: Vec<String> = projects.iter().map(|p| p.id.clone()).collect();
    let latest = crate::db::last_edge_minutes(pool, &ids)
        .await
        .map_err(internal)?;
    for project in projects {
        project.last_request_at = latest.get(&project.id).cloned();
    }
    Ok(())
}

/// Datastore failure mapped for the client: the chain stays in the runner
/// log (with the query context), the body stays a generic 500.
pub(crate) fn internal(e: sqlx::Error) -> ApiError {
    tracing::warn!(error = %format!("{e:#}"), "projects: datastore read failed");
    ApiError::internal("internal error")
}

/// One custom domain as settings serve it: the claim state, the DNS
/// targets the operator must publish, plus the verification token on
/// `pending` claims for grants that can manage domains (the token proves
/// this app's own claim; rival claims get a different one). Verified rows
/// and readers never carry the token. `challengeName` is the exact TXT
/// name `verify` looks up (`dns::challenge_name`); it is not secret, so
/// every reader who can list the claim sees it. `cnameTarget` is the
/// configured `NOITE_CF_FALLBACK_HOST` and is absent when unset — never
/// derived from another setting.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SettingsDomain {
    pub hostname: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verified_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification_token: Option<String>,
    pub challenge_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cname_target: Option<String>,
}

/// The app's own limit overrides (`None` = platform default).
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SettingsLimits {
    pub client_rpm: Option<i64>,
    pub app_rpm: Option<i64>,
    pub memory_mb: Option<i64>,
    /// Fleet CPU quota as percent of one core (`None` = the install
    /// `RUNNER_FLEET_CPU_MAX`).
    pub cpu_max_percent: Option<i64>,
    /// Fleet `pids.max` (`None` = `FLEET_PIDS_MAX`).
    pub pids_max: Option<i64>,
    pub sleep_after_s: Option<i64>,
    pub monthly_cap: Option<i64>,
    pub index_policy: String,
    /// Log retention in days (`None` = platform default).
    pub log_retention_days: Option<i64>,
    /// D1 snapshots kept per database (`None` = 7).
    pub backups_keep: Option<i64>,
}

/// Project settings as the API serves them: safe identity fields plus the
/// domains and limits the settings panel edits. Buckets, prefixes, ports,
/// keys, configs, and import sources are never projected.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProjectSettings {
    pub project: Project,
    pub domains: Vec<SettingsDomain>,
    pub limits: SettingsLimits,
    /// Browser-telemetry beacon intake switch: ON unless the project
    /// explicitly opted out (its own durable table, absent = ON).
    pub browser_telemetry: bool,
}

/// `PATCH .../settings` body: every field optional, only present fields
/// are applied. `desiredState` is `running`|`stopped`; limit fields use an
/// explicit JSON `null` to reset to the platform default and a missing
/// field to leave the override alone, mirroring the v1 limits contract.
#[derive(Debug, Clone, Default, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PatchSettingsBody {
    #[serde(default)]
    pub desired_state: Option<String>,
    #[serde(default, deserialize_with = "opt_opt")]
    pub client_rpm: Option<Option<i64>>,
    #[serde(default, deserialize_with = "opt_opt")]
    pub app_rpm: Option<Option<i64>>,
    #[serde(default, deserialize_with = "opt_opt")]
    pub memory_mb: Option<Option<i64>>,
    #[serde(default, deserialize_with = "opt_opt")]
    pub cpu_max_percent: Option<Option<i64>>,
    #[serde(default, deserialize_with = "opt_opt")]
    pub pids_max: Option<Option<i64>>,
    #[serde(default, deserialize_with = "opt_opt")]
    pub sleep_after_s: Option<Option<i64>>,
    #[serde(default, deserialize_with = "opt_opt")]
    pub monthly_cap: Option<Option<i64>>,
    #[serde(default, deserialize_with = "opt_opt")]
    pub log_retention_days: Option<Option<i64>>,
    #[serde(default, deserialize_with = "opt_opt")]
    pub backups_keep: Option<Option<i64>>,
    #[serde(default, deserialize_with = "opt_opt_string")]
    pub index_policy: Option<Option<String>>,
    /// Browser-telemetry switch: present sets it, absent leaves it. No
    /// null-reset — the default (absent row) is ON, so `false` is the
    /// opt-out and `true` re-enables.
    #[serde(default)]
    pub browser_telemetry: Option<bool>,
}

/// `Option<Option<String>>` for PATCH string fields: JSON `null` resets,
/// absent leaves.
fn opt_opt_string<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<Option<String>>::deserialize(deserializer).map(|opt| Some(opt.flatten()))
}

/// `Option<Option<i64>>` that tells JSON `null` (reset) apart from absent
/// (leave): serde's derived `Option` maps both to `None`, so without this
/// PATCH could never reset a limit to its default.
fn opt_opt<'de, D>(deserializer: D) -> Result<Option<Option<i64>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<Option<i64>>::deserialize(deserializer).map(|opt| Some(opt.flatten()))
}

/// `PUT .../limits` body: per-app overrides, `None` = platform default.
#[derive(Debug, Clone, Default, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PutLimitsBody {
    #[serde(default)]
    pub client_rpm: Option<i64>,
    #[serde(default)]
    pub app_rpm: Option<i64>,
    #[serde(default)]
    pub memory_mb: Option<i64>,
    /// Fleet CPU quota as percent of one core (`None` = the install
    /// `RUNNER_FLEET_CPU_MAX`; 100 = one core).
    #[serde(default)]
    pub cpu_max_percent: Option<i64>,
    /// Fleet `pids.max` (`None` = `FLEET_PIDS_MAX`).
    #[serde(default)]
    pub pids_max: Option<i64>,
    #[serde(default)]
    pub sleep_after_s: Option<i64>,
    #[serde(default)]
    pub monthly_cap: Option<i64>,
    #[serde(default)]
    pub index_policy: Option<String>,
    /// Log retention in days (`None` = platform default).
    #[serde(default)]
    pub log_retention_days: Option<i64>,
    /// D1 snapshots kept per database (`None` = 7).
    #[serde(default)]
    pub backups_keep: Option<i64>,
}

pub(crate) fn resource_owns_project(access: &Access, project: &str) -> bool {
    match &access.resource {
        crate::authority::Resource::Instance => true,
        crate::authority::Resource::Project { project_id } => project_id == project,
        crate::authority::Resource::Target { project_id, .. } => project_id == project,
    }
}

/// Scope gate for mutations that audits the denial: a refused attempt
/// leaves a `denied` row under the same action word as the grant of it,
/// so refused quota/ingress attempts are visible like granted ones.
/// Resolves the project by id or slug and returns its canonical id.
pub(crate) async fn require_mutation(
    pool: &sqlx::SqlitePool,
    access: &Access,
    action: &str,
    scope: Scope,
    project: &str,
) -> Result<String, ApiError> {
    let mut denied_project: Option<String> = None;
    let result = resolve_scoped_project(pool, access, project, |access, canonical| {
        if access.allows(scope, Some(canonical), None) {
            Ok(())
        } else {
            denied_project = Some(canonical.to_string());
            Err(ApiError::forbidden("grant does not allow this operation"))
        }
    })
    .await;
    match result {
        Ok(app) => Ok(app.id),
        Err(ApiError::Forbidden(message)) => {
            if let Some(project_id) = denied_project {
                // Denials audit only for the grant's own project with a
                // well-formed id — the data-route rule (`crate::api::auditable_id`
                // plus the resource check) — so a refused attempt cannot mint rows
                // against arbitrary project strings.
                if resource_owns_project(access, &project_id)
                    && super::environments::auditable_id(&project_id)
                {
                    audit_mutation(pool, access, action, &project_id, None, None, "denied").await;
                }
            }
            Err(ApiError::forbidden(message))
        }
        Err(error) => Err(error),
    }
}

/// Audit one mutation step's outcome, then hand back its result scrubbed:
/// failures leave a `failed` row (so partial application is visible) and
/// never carry runner internals.
pub(crate) async fn audit_result<T>(
    pool: &sqlx::SqlitePool,
    access: &Access,
    action: &str,
    project: &str,
    result: Result<T, ApiError>,
) -> Result<T, ApiError> {
    match result {
        Ok(value) => {
            audit_mutation(pool, access, action, project, None, None, "ok").await;
            Ok(value)
        }
        Err(error) => {
            audit_mutation(pool, access, action, project, None, None, "failed").await;
            Err(scrub(error))
        }
    }
}

/// Scrub runner internals at the ops boundary: a service `Internal` chain
/// (store paths, subprocess argv, bucket names, stderr) goes to the runner
/// log, and the client gets one generic word. Client-safe errors
/// (`BadRequest`, `NotFound`, `Conflict`) pass through with their message
/// so DNS and validation hints stay informative.
pub(crate) fn scrub(error: ApiError) -> ApiError {
    match error {
        ApiError::Internal(chain) => {
            tracing::warn!("ops service failure: {chain}");
            ApiError::internal("runner could not complete the request")
        }
        other => other,
    }
}

/// Best-effort mutation audit: a failure to append never fails the mutation
/// itself, it only logs. Carries no values — the entry type has no value
/// field, so a secret can never reach the audit trail through these paths.
pub(crate) async fn audit_mutation(
    pool: &sqlx::SqlitePool,
    access: &Access,
    action: &str,
    project_id: &str,
    target_id: Option<&str>,
    sha: Option<&str>,
    outcome: &str,
) {
    if let Err(e) = authority::write_audit(
        pool,
        &authority::AuditEntry {
            actor_id: access.principal_id.clone(),
            grant_id: access.grant_id.clone(),
            action: action.to_string(),
            project_id: Some(project_id.to_string()),
            target_id: target_id.map(str::to_string),
            sha: sha.map(str::to_string),
            scopes: access.scopes.clone(),
            outcome: outcome.to_string(),
        },
    )
    .await
    {
        tracing::warn!(action, error = %format!("{e:#}"), "audit append failed");
    }
}

/// Project one domain row, revealing the verification token only on
/// `pending` claims to callers that can manage domains. The challenge
/// name is the exact name `verify` looks up; the CNAME target rides only
/// when the instance configured `NOITE_CF_FALLBACK_HOST`.
pub(crate) fn settings_domain(
    row: &crate::models::AppDomain,
    can_manage: bool,
    cname_target: Option<&str>,
) -> SettingsDomain {
    SettingsDomain {
        hostname: row.hostname.clone(),
        status: if row.is_verified() {
            "verified".to_string()
        } else {
            "pending".to_string()
        },
        verified_at: row.verified_at.clone(),
        verification_token: if !row.is_verified() && can_manage {
            Some(row.token.clone())
        } else {
            None
        },
        challenge_name: crate::dns::challenge_name(&row.hostname),
        cname_target: cname_target.map(str::to_string),
    }
}

pub(crate) fn settings_limits(view: &crate::service::limits::LimitsView) -> SettingsLimits {
    SettingsLimits {
        client_rpm: view.client_rpm,
        app_rpm: view.app_rpm,
        memory_mb: view.memory_mb,
        cpu_max_percent: view.cpu_max_percent,
        pids_max: view.pids_max,
        sleep_after_s: view.sleep_after_s,
        monthly_cap: view.monthly_cap,
        index_policy: view.index_policy.clone(),
        log_retention_days: view.log_retention_days,
        backups_keep: view.backups_keep,
    }
}

/// MCP/HTTP shared read: safe project fields plus domains and limits.
/// Reads `project:read`; every other credential stays out of the
/// projection (pending-claim tokens only reach grants that can manage
/// domains).
pub async fn get_settings(
    state: &AppState,
    access: &Access,
    project: &str,
) -> Result<ProjectSettings, ApiError> {
    let app = resolve_scoped_project(&state.pool, access, project, require_project_read).await?;
    get_settings_inner(state, access, &app.id)
        .await
        .map_err(scrub)
}

/// Whether the caller may see pending-claim verification tokens: only
/// grants that can manage domains (add/verify/remove).
pub(crate) fn can_manage_domains(access: &Access, project: &str) -> bool {
    access.allows(Scope::InstanceDomains, Some(project), None)
}

/// MCP/HTTP shared mutation: apply the present settings fields, gated
/// per field class — the desired-state flip needs `project:deploy`;
/// limit overrides (quotas, §4.2), the index policy and the
/// browser-telemetry switch need `instance:limits`. A patch spanning
/// both classes needs both scopes, and every scope check runs before
/// any write, so a denied second check applies nothing. An empty patch
/// keeps the `project:deploy` gate. Each applied step audits under its
/// own action word, so a limits failure after a desired-state flip
/// still leaves both rows. An explicit JSON `null` resets a limit to
/// the platform default; an absent field leaves it alone.
pub async fn patch_settings(
    state: &AppState,
    access: &Access,
    project: &str,
    body: PatchSettingsBody,
) -> Result<ProjectSettings, ApiError> {
    let limits_touched = body.client_rpm.is_some()
        || body.app_rpm.is_some()
        || body.memory_mb.is_some()
        || body.cpu_max_percent.is_some()
        || body.pids_max.is_some()
        || body.sleep_after_s.is_some()
        || body.monthly_cap.is_some()
        || body.index_policy.is_some()
        || body.log_retention_days.is_some()
        || body.backups_keep.is_some();
    // The browser-telemetry switch rides the same instance-limits scope
    // bucket as the quotas (an instance policy knob, like `indexPolicy`).
    let telemetry_touched = body.browser_telemetry.is_some();
    let instance_touched = limits_touched || telemetry_touched;
    // Field-scoped baseline: `desired_state` alone (and, unchanged, an
    // empty patch) needs only `project:deploy`; limits/telemetry alone
    // need only `instance:limits`, so a service bearer holding
    // `instance:limits` but not `project:deploy` can reach them. A patch
    // spanning both classes requires both scopes. All checks run before
    // any write, under the one `settings.update` denial word.
    let mut project = if body.desired_state.is_some() || !instance_touched {
        require_mutation(
            &state.pool,
            access,
            "settings.update",
            Scope::ProjectDeploy,
            project,
        )
        .await?
    } else {
        project.trim().to_string()
    };
    if instance_touched {
        project = require_mutation(
            &state.pool,
            access,
            "settings.update",
            Scope::InstanceLimits,
            &project,
        )
        .await?;
    }
    if let Some(desired) = body.desired_state.as_deref() {
        audit_result(
            &state.pool,
            access,
            "settings.desired_state",
            &project,
            crate::service::projects::patch(state, &project, Some(desired))
                .await
                .map_err(scrub),
        )
        .await?;
    }
    if limits_touched {
        let outcome = apply_limits_patch(state, &project, &body).await;
        audit_result(&state.pool, access, "settings.limits", &project, outcome).await?;
    }
    if let Some(enabled) = body.browser_telemetry {
        let outcome = crate::service::telemetry::browser_set(state, &project, enabled, "admin")
            .await
            .map_err(scrub);
        audit_result(
            &state.pool,
            access,
            "settings.browser_telemetry",
            &project,
            outcome,
        )
        .await?;
    }
    get_settings_inner(state, access, &project)
        .await
        .map_err(scrub)
}

/// Apply the present limit overrides, keeping untouched fields. `None`
/// clears back to the platform default. Returns the raw service outcome;
/// the caller audits it, so a partial patch stays visible.
async fn apply_limits_patch(
    state: &AppState,
    project: &str,
    body: &PatchSettingsBody,
) -> Result<(), ApiError> {
    let current = settings_limits(&crate::service::limits::get(state, project).await?);
    crate::service::limits::set(
        state,
        project,
        body.client_rpm.unwrap_or(current.client_rpm),
        body.app_rpm.unwrap_or(current.app_rpm),
        body.memory_mb.unwrap_or(current.memory_mb),
        body.cpu_max_percent.unwrap_or(current.cpu_max_percent),
        body.pids_max.unwrap_or(current.pids_max),
        body.sleep_after_s.unwrap_or(current.sleep_after_s),
        body.monthly_cap.unwrap_or(current.monthly_cap),
        body.index_policy
            .clone()
            .unwrap_or(Some(current.index_policy.clone())),
        body.log_retention_days
            .unwrap_or(current.log_retention_days),
        body.backups_keep.unwrap_or(current.backups_keep),
        Some("admin"),
    )
    .await?;
    Ok(())
}

/// Settings read after the scope check already passed (shared by the GET
/// handler and the PATCH read-back). Tokens ride only to domain managers.
async fn get_settings_inner(
    state: &AppState,
    access: &Access,
    project: &str,
) -> Result<ProjectSettings, ApiError> {
    let resolved = resolve_project(&state.pool, project).await.map_err(scrub)?;
    let project = resolved.id.as_str();
    let can_manage = can_manage_domains(access, project);
    let app = crate::service::projects::get(state, project)
        .await
        .map_err(scrub)?;
    let labels = crate::db::labels::list_labels(&state.pool, &app.id)
        .await
        .map_err(|e| scrub(ApiError::internal(format!("labels read failed: {e}"))))?;
    let domains = crate::service::domains::list(state, project, Some("view"))
        .await
        .map_err(scrub)?;
    let limits = crate::service::limits::get(state, project)
        .await
        .map_err(scrub)?;
    let last_request_at = crate::db::last_edge_minute(&state.pool, &app.id)
        .await
        .map_err(|e| scrub(ApiError::internal(format!("activity read failed: {e}"))))?;
    let browser_telemetry = crate::service::telemetry::browser_get(state, &app.id)
        .await
        .map_err(scrub)?;
    let mut projects = [Project {
        id: app.id,
        slug: app.slug,
        name: app.name,
        status: app.status.as_str().to_string(),
        desired_state: app.desired_state.as_str().to_string(),
        serving_sha: app.last_deploy_sha,
        url: String::new(),
        domains: Vec::new(),
        git_url: None,
        source_mode: "unlinked".into(),
        last_deployment: None,
        created_at: app.created_at,
        updated_at: app.updated_at,
        last_request_at,
        labels,
    }];
    attach_project_extras(state, &mut projects).await?;
    Ok(ProjectSettings {
        project: projects.into_iter().next().expect("single project"),
        domains: domains
            .iter()
            .map(|row| settings_domain(row, can_manage, state.config.cf_fallback_host.as_deref()))
            .collect(),
        limits: settings_limits(&limits),
        browser_telemetry,
    })
}

/// One `AppStateFrame`, serialized, with every derived field filled: the
/// fleet hold and the automatic-deploy budget (the same annotations the app
/// routes serve, so a frame never reports `eligible` while a deploy is
/// paused).
/// `None` when the app row is gone or the snapshot failed; the page that
/// holds the stream navigates away or keeps the previous frame.
pub async fn project_state_frame(state: &AppState, app_id: &str) -> Option<String> {
    let pool = &state.pool;
    let procs = &state.procs;
    let mut app = match db::get_app(pool, app_id).await {
        Ok(Some(app)) => app,
        Ok(None) => return None,
        Err(e) => {
            tracing::warn!(error = %e, "state stream: skipping failed snapshot");
            return None;
        }
    };
    // The frame carries the hold too, so a badge that flips to
    // "crashed, retrying" no longer waits for a refetch.
    crate::fleet::supervisor::annotate_holds(procs, std::slice::from_mut(&mut app)).await;
    let mut environments = match db::list_environments(pool, app_id).await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(error = %e, "state stream: skipping failed snapshot");
            return None;
        }
    };
    crate::deploy::auto_deploy::annotate_frame(pool, &mut app, &mut environments).await;
    match serde_json::to_string(&AppStateFrame { app, environments }) {
        Ok(json) => Some(json),
        Err(e) => {
            tracing::warn!(error = %e, "state stream: dropping unserializable snapshot");
            None
        }
    }
}
