//! Upload driver: stage, commit, bundle, advance, observe.
//!
//! The deploy POST validates and returns the receipt fast; this module does
//! the slow work — materializing the uploaded modules + assets as a Void
//! build tree, committing it to the app's mirror, laying the tip bundle the
//! stock driver consumes, and advancing the production target with the
//! `upload` intent. A spawned observer translates attempt states into Void
//! deploy events until the row closes.

use std::{collections::HashMap, path::Path};

use axum::body::Bytes;
use serde_json::{json, Value};

use crate::{
    db,
    deployment_target::{
        advance_desired_unless_in_flight_assigned, ensure_production_target, get_deployment,
        in_flight_deployment, open_deployment, AdvanceOutcome, TargetDeployStatus, TargetIntent,
    },
    host::{exec, s3},
    models::now_iso,
    AppState,
};

use super::{
    deploy::{
        asset_ext, asset_key, cas_has, cas_read, is_hex32, wrangler_asset_hash,
        StagedOriginalSources,
    },
    events::append,
    manifest::Validated,
};
use axum::response::IntoResponse;

/// The stock CLI's concurrent-deploy refusal: 409 naming the winning
/// attempt id, pointing the operator at `project status`. The pre-stage
/// gate and the atomic advance share this shape so a race between them is
/// invisible to the caller.
fn conflict_in_progress(deployment_id: &str) -> axum::response::Response {
    (
        axum::http::StatusCode::CONFLICT,
        axum::Json(
            serde_json::json!({ "error": "deploy in progress", "deployment": deployment_id }),
        ),
    )
        .into_response()
}

/// Extension marker on a deploy error response when the deployment's CAS
/// blob-reference rows could not be recorded: the handler keeps its finalize
/// pins rather than clearing them over missing references.
#[derive(Clone)]
pub(super) struct CasRefsUnrecorded;

fn cas_refs_failure(error: sqlx::Error) -> axum::response::Response {
    use super::err;
    use axum::http::StatusCode;
    tracing::error!(error = %error, "void deployment blob reference record failed");
    let mut response = err(
        StatusCode::SERVICE_UNAVAILABLE,
        "temporarily_unavailable",
        "authority unavailable".into(),
    );
    response.extensions_mut().insert(CasRefsUnrecorded);
    response
}

/// S3 key of one upload artifact's tip bundle. Content-addressed, under the
/// app's slug prefix (so app purge and slug rename move it with everything
/// else) with the app id as one more segment: after a delete or rename, a
/// new app reusing the slug never matches the old app's `{app_id}` segment,
/// and outside every watched ref prefix, so the tip sweep never sees it.
pub(crate) fn upload_bundle_key(app_slug: &str, app_id: &str, sha: &str) -> String {
    format!("git/{app_slug}/noite-uploads/{app_id}/{sha}.bundle")
}

/// S3 prefix listing one app's upload tip bundles. The driver's gate lists
/// this prefix and matches [`upload_bundle_key`]: both derive from the same
/// helper inputs in this one place so the writer and the gate cannot drift
/// apart (a slug here would miss every bundle the upload laid).
pub(crate) fn upload_bundle_prefix(app_slug: &str, app_id: &str) -> String {
    format!("git/{app_slug}/noite-uploads/{app_id}/")
}

/// Mirror ref one upload artifact fetches into. Never a real branch: the
/// target's serving SHA/artifact digest come from the upload, and no git
/// history is rewritten.
pub(crate) fn upload_ref(sha: &str) -> String {
    format!("{UPLOAD_REF_PREFIX}{sha}")
}

/// Prefix of an upload-staged fetch ref ([`upload_ref`]): the deploy tree
/// for such a ref was staged from a deploy-boundary-validated upload
/// manifest by [`drive_upload`](self::drive_upload), never from a git
/// checkout.
pub(crate) const UPLOAD_REF_PREFIX: &str = "refs/noite/uploads/";

/// Whether this fetch ref names an upload-staged tree (see [`upload_ref`]
/// and [`UPLOAD_REF_PREFIX`]).
pub(crate) fn is_upload_ref(fetch_ref: &str) -> bool {
    fetch_ref.starts_with(UPLOAD_REF_PREFIX)
}

/// Whether this app was created through the Void contract (upload-sourced).
pub(crate) async fn is_void_project(
    pool: &sqlx::SqlitePool,
    app_id: &str,
) -> Result<bool, sqlx::Error> {
    let row: Option<(String,)> = sqlx::query_as("SELECT app_id FROM void_project WHERE app_id = ?")
        .bind(app_id)
        .fetch_optional(pool)
        .await?;
    Ok(row.is_some())
}

#[allow(clippy::result_large_err)] // Response is the natural error type for these handlers.
/// Stages the upload into a Void build tree, commits it to the app's
/// mirror, lays the tip bundle, and advances the production target with
/// the `upload` intent. Returns the attempt id (the CLI's receipt).
#[allow(clippy::too_many_arguments)]
pub(super) async fn drive_upload(
    state: AppState,
    app: crate::models::App,
    validated: Validated,
    asset_manifest: HashMap<String, Value>,
    mut modules: Vec<(String, Vec<u8>)>,
    cas_keys: Vec<String>,
    original_sources: Option<StagedOriginalSources>,
    entry: String,
    idempotency_key: Option<String>,
    client_sha: Option<String>,
) -> Result<String, axum::response::Response> {
    use super::err;
    use axum::http::StatusCode;
    let fail = |detail: String| err(StatusCode::BAD_REQUEST, "invalid_manifest", detail);
    let mut assets: Vec<(String, Vec<u8>)> = Vec::new();
    for (raw_path, meta) in &asset_manifest {
        // The CLI keys its asset manifest with a leading `/`; the staged
        // tree wants repo-relative paths.
        let path = raw_path.strip_prefix('/').unwrap_or(raw_path);
        if path.is_empty()
            || path
                .split('/')
                .any(|s| s.is_empty() || s == "." || s == ".." || s == ".git")
        {
            return Err(fail(format!(
                "asset {raw_path:?} is not a safe relative path"
            )));
        }
        let blake3 = meta
            .get("blake3")
            .and_then(Value::as_str)
            .or_else(|| meta.get("hash").and_then(Value::as_str))
            .unwrap_or("")
            .to_lowercase();
        if !is_hex32(&blake3) {
            return Err(fail(format!("asset {path:?} needs a blake3")));
        }
        if !cas_has(&state.config, &asset_key(&app.id, &blake3)).await {
            return Err(fail(format!(
                "asset {path:?} was never uploaded or is no longer stored; re-run the upload step"
            )));
        }
        match cas_read(&state.config, &asset_key(&app.id, &blake3)).await {
            Ok(bytes) => {
                // The PUT only checks size + MD5 (raw-content digests); the
                // `blake3` label is BLAKE3 over `base64(content) + ext`,
                // checked here where the asset path is known. A mismatch
                // means the label does not name these bytes.
                if wrangler_asset_hash(&bytes, asset_ext(path)) != blake3 {
                    return Err(fail(format!(
                        "asset {path:?} bytes do not match its blake3"
                    )));
                }
                assets.push((path.to_string(), bytes))
            }
            Err(e) => {
                tracing::error!(error = %e, "void CAS read failed");
                return Err(err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "temporarily_unavailable",
                    "store unavailable".into(),
                ));
            }
        }
    }
    // Eligibility is checked in `deploy_handler` before payload shape, so a
    // deploy to a non-Void (git-sourced) project fails there no matter how
    // complete the upload is. This stays the single enforcement point.
    debug_assert!(is_void_project(&state.pool, &app.id).await.unwrap_or(false));
    let target = ensure_production_target(&state.pool, &app.id)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "void target ensure failed");
            err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "authority unavailable".into(),
            )
        })?;
    // One in-flight deploy at a time per project: a second POST while the
    // target drives is a 409 naming the winning attempt — exactly the
    // shape the stock CLI parses (`deployment`), pointing the operator at
    // `project status` instead of forking a second attempt. The idempotent
    // retry above already replayed, so anything in flight here is a
    // genuinely concurrent deploy. Rows the orphan sweep would close (no
    // live run, no progress for the stall budget — a restart left them
    // behind) do not block: the sweep closes them, and the atomic advance
    // below re-checks inside its own transaction.
    if let Some(active) = in_flight_deployment(&state.pool, &target.id)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "void conflict check failed");
            err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "authority unavailable".into(),
            )
        })?
        .filter(|active| {
            !crate::deployment_target::orphan_eligible(
                active,
                chrono::Utc::now().timestamp_millis(),
                crate::deploy::lifecycle::DEPLOY_STUCK_MS,
                Some(crate::deployment_target::queued_orphan_budget_ms(
                    crate::deploy::lifecycle::DEPLOY_STUCK_MS,
                    state.config.missing_bundle_grace_s,
                )),
            ) || crate::deploy::cancel::CANCELS.contains(&active.id)
        })
    {
        return Err(conflict_in_progress(&active.id));
    }
    let manifest = validated.manifest.clone();
    let artifact_digest = validated.artifact_digest.clone();
    // The deployment id is created before staging so a manifest's
    // `bindings.versionMetadata` can carry the exact id this attempt serves
    // and its creation time as the binding timestamp.
    let attempt_id = crate::models::new_id();
    let created_at = now_iso();
    let version_metadata = super::manifest::VersionMetadata {
        id: &attempt_id,
        tag: "",
        timestamp: &created_at,
    };
    // Workerless targets (`type: static/spa`) carry no Worker: rules that
    // need one are refused in validation, so no wrapper is ever staged for
    // them — the assets block alone serves the site.
    let needs_edge_wrapper = !matches!(super::manifest::manifest_type(&manifest), "static" | "spa")
        && super::edge_wrap::needs_wrapper(&manifest);
    if needs_edge_wrapper {
        tracing::info!(edge = ?validated.deferred_edge, "void deploy wraps the worker with the generated edge dispatcher (redirects before fetch, headers on every response); run_worker_first forced /**; assetConfig translated into the Cello assets block");
    } else if !validated.deferred_edge.is_empty() {
        tracing::info!(edge = ?validated.deferred_edge, "void deploy carries edge fields the target serves without a dispatcher; no edge wrapper staged");
    }
    // The edge wrapper (see `edge_wrap`): staged as Cello `main` when the
    // manifest carries rules the worker bundle does not enforce. An upload
    // colliding with the wrapper name (or the entry itself naming it) fails
    // the deploy instead of silently replacing the generated dispatch.
    let main = if needs_edge_wrapper {
        if entry == super::edge_wrap::WRAPPER_FILE {
            return Err(fail(format!(
                "workerMain {:?} is reserved for the generated edge dispatcher",
                super::edge_wrap::WRAPPER_FILE
            )));
        }
        if modules
            .iter()
            .any(|(name, _)| name == super::edge_wrap::WRAPPER_FILE)
        {
            return Err(fail(format!(
                "worker module {:?} collides with the generated edge dispatcher; rename it (its rules already ride in the manifest)",
                super::edge_wrap::WRAPPER_FILE
            )));
        }
        modules.push((
            super::edge_wrap::WRAPPER_FILE.to_string(),
            super::edge_wrap::wrapper_source(&entry, &manifest).into_bytes(),
        ));
        super::edge_wrap::WRAPPER_FILE.to_string()
    } else {
        entry.clone()
    };
    let config = super::manifest::cello_config_with_version(
        &app.slug,
        &validated,
        &main,
        Some(&version_metadata),
    );
    // The default sandbox recipe, staged beside the generated config when
    // the validated manifest asks for the runner default (stack spec §14
    // slice 2): the CLI-stripped `containers[]` entry never reaches the
    // runner, so the default image builds from this vendored recipe, never
    // the CLI package's Dockerfile path.
    let sandbox_default_recipe = validated
        .sandbox
        .as_ref()
        .filter(|sb| matches!(sb.image, super::manifest::SandboxImage::RunnerDefault))
        .map(|_| super::manifest::SANDBOX_DEFAULT_DOCKERFILE);
    // A fresh random work directory per deploy: the staging id is client
    // input for uploaded modules, so it must never name the temp tree.
    let work = std::env::temp_dir().join(format!("void-stage-{}", crate::models::new_id()));
    let tree = work.join("tree");
    if let Err(e) = stage_tree(
        &tree,
        &app.slug,
        &config,
        &modules,
        &assets,
        sandbox_default_recipe,
    )
    .await
    {
        let _ = tokio::fs::remove_dir_all(&work).await;
        tracing::error!(error = %e, "void stage failed");
        return Err(err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "runner_error",
            "could not stage the upload".into(),
        ));
    }
    let sha = match commit_bundle(&state, &app, &work, &tree).await {
        Ok(sha) => sha,
        Err(e) => {
            let _ = tokio::fs::remove_dir_all(&work).await;
            tracing::error!(error = %e, "void bundle failed");
            return Err(err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "runner_error",
                "could not lay the deploy bundle".into(),
            ));
        }
    };
    let _ = tokio::fs::remove_dir_all(&work).await;
    // The strict advance re-checks the conflict inside the bump transaction:
    // two POSTs that both passed the pre-stage gate above cannot fork two
    // attempts — the loser 409s naming the winner, in the same shape. The
    // transaction shares the pre-check's orphan rule, so a dead attempt the
    // sweep has not reached yet closes here instead of 409ing.
    let orphan = crate::deployment_target::OrphanRule {
        older_than_ms: crate::deploy::lifecycle::DEPLOY_STUCK_MS,
        queued_older_than_ms: Some(crate::deployment_target::queued_orphan_budget_ms(
            crate::deploy::lifecycle::DEPLOY_STUCK_MS,
            state.config.missing_bundle_grace_s,
        )),
        has_token: &|id| crate::deploy::cancel::CANCELS.contains(id),
    };
    let outcome = advance_desired_unless_in_flight_assigned(
        &state.pool,
        &target.id,
        &sha,
        &attempt_id,
        &created_at,
        TargetIntent::Upload,
        &orphan,
    )
    .await
    .map_err(|e| {
        tracing::error!(error = %e, "void advance failed");
        err(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "authority unavailable".into(),
        )
    })?;
    let deployment_id = match outcome {
        AdvanceOutcome::Advanced { deployment_id, .. } => deployment_id,
        AdvanceOutcome::CoalescedSameSha { generation } => {
            match open_deployment(&state.pool, &target.id, generation).await {
                Ok(Some(row)) => row.id,
                _ => {
                    return Err(err(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "temporarily_unavailable",
                        "deploy coalesced but vanished".into(),
                    ));
                }
            }
        }
        AdvanceOutcome::RefusedPinned { pinned_sha } => {
            return Err((
                StatusCode::CONFLICT,
                axum::Json(serde_json::json!({ "error": "target_pinned",
                    "message": format!("target is pinned by an operator stop/rollback{}; resume it or push a newer sha",
                        pinned_sha.map(|s| format!(" (pinned: {s})")).unwrap_or_default()) })),
            ).into_response());
        }
        AdvanceOutcome::RefusedInFlight { deployment_id } => {
            return Err(conflict_in_progress(&deployment_id));
        }
    };
    let now = created_at;
    let _ = sqlx::query(
        "INSERT OR REPLACE INTO void_deployment_meta (deployment_id, client_sha, synthetic_sha, manifest_json, artifact_digest, asset_manifest_json, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&deployment_id)
    .bind(&client_sha)
    .bind(&sha)
    .bind(manifest.to_string())
    .bind(&artifact_digest)
    .bind(serde_json::to_string(&asset_manifest).unwrap_or_else(|_| "{}".to_string()))
    .bind(&now)
    .execute(&state.pool)
    .await;
    // Record every CAS blob this deployment references, so the CAS GC
    // keeps them while the attempt is live (including as a rollback
    // candidate) and releases them only after it leaves target_deployment.
    // The empty-key sentinel marks any post-308 deployment (including a
    // workerless one) as having recorded references.
    let mut referenced: std::collections::BTreeSet<String> = cas_keys.into_iter().collect();
    referenced.insert(String::new());
    for meta in asset_manifest.values() {
        let digest = meta
            .get("blake3")
            .and_then(Value::as_str)
            .or_else(|| meta.get("hash").and_then(Value::as_str));
        if let Some(digest) = digest
            .map(str::to_lowercase)
            .filter(|digest| super::deploy::is_hex32(digest))
        {
            referenced.insert(super::deploy::asset_key(&app.id, &digest));
        }
    }
    let mut tx = state.pool.begin().await.map_err(cas_refs_failure)?;
    for object_key in referenced {
        sqlx::query(
            "INSERT OR IGNORE INTO void_deployment_blob \
             (deployment_id, project_id, object_key, created_at) VALUES (?, ?, ?, ?)",
        )
        .bind(&deployment_id)
        .bind(&app.id)
        .bind(&object_key)
        .bind(&now)
        .execute(&mut *tx)
        .await
        .map_err(cas_refs_failure)?;
    }
    if let Some(original) = original_sources {
        sqlx::query(
            "INSERT OR REPLACE INTO void_original_sources (deployment_id, sha256, size, created_at) \
             VALUES (?, ?, ?, ?)",
        )
        .bind(&deployment_id)
        .bind(&original.sha256)
        .bind(original.size)
        .bind(&now)
        .execute(&mut *tx)
        .await
        .map_err(cas_refs_failure)?;
    }
    tx.commit().await.map_err(cas_refs_failure)?;
    if let Some(key) = idempotency_key {
        record_idempotency(&state.pool, &app.id, &key, &deployment_id).await;
    }
    // The target row moved: sync it out like every other authority write,
    // and prune the upload tables so anonymous deploy traffic cannot grow
    // them without bound.
    state.state_sync.mark_dirty();
    prune_void_tables(&state.pool).await;
    append(
        &state.pool,
        &deployment_id,
        &json!({ "event": "start", "deploymentId": deployment_id }),
    )
    .await
    .ok();
    let poll_state = state.clone();
    let poll_id = deployment_id.clone();
    let poll_app = app.clone();
    tokio::spawn(async move {
        observe_attempt(poll_state, poll_app, poll_id).await;
    });
    Ok(deployment_id)
}

/// Upload-table garbage collection: expired single-use upload rows, event
/// rows for deployments the target table no longer knows (deleted apps),
/// metadata for the same, and stale per-project usage rows. Runs after
/// every successful drive so anonymous deploy traffic cannot grow these
/// tables without bound even when the CAS GC sweep is disabled; CAS blobs
/// stay referenced for live deployments/rollbacks and are reclaimed by
/// `cas_gc::sweep` past retention.
async fn prune_void_tables(pool: &sqlx::SqlitePool) {
    if let Err(e) = crate::api::void_platform::cas_gc::prune_orphans(pool).await {
        tracing::warn!(error = %format!("{e:#}"), "void orphan row prune failed");
    }
}

/// The deploy POST's idempotency receipt: one row per `(project_id, key)`
/// naming the attempt the first request queued, so a retried POST replays
/// the receipt instead of starting a second deployment. All four
/// placeholders bound: `created_at` is `NOT NULL`, so a short bind silently
/// skips the row and every retry redeploys.
pub(super) async fn record_idempotency(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    key: &str,
    deployment_id: &str,
) {
    let _ = sqlx::query(
        "INSERT OR IGNORE INTO deployment_idempotency (project_id, idem_key, deployment_id, created_at) \
         VALUES (?, ?, ?, ?)",
    )
    .bind(project_id)
    .bind(key)
    .bind(deployment_id)
    .bind(now_iso())
    .execute(pool)
    .await;
}

async fn stage_tree(
    tree: &Path,
    slug: &str,
    config: &Value,
    modules: &[(String, Vec<u8>)],
    assets: &[(String, Vec<u8>)],
    sandbox_default_recipe: Option<&str>,
) -> anyhow::Result<()> {
    // Collision guard: the two `wrangler.json` configs land first, so a
    // module or asset naming the same staged path would silently replace
    // one and bypass the manifest refusals. Names are validated upstream;
    // this is the defense in depth that fails the deploy instead.
    {
        use std::collections::HashSet;
        let mut staged: HashSet<String> = HashSet::from([
            "wrangler.json".to_string(),
            "dist/ssr/wrangler.json".to_string(),
        ]);
        if sandbox_default_recipe.is_some() {
            staged.insert(format!(
                "dist/ssr/{}",
                super::manifest::SANDBOX_DEFAULT_DOCKERFILE_NAME
            ));
        }
        for (name, _) in modules {
            if !staged.insert(format!("dist/ssr/{name}")) {
                anyhow::bail!("worker module {name:?} collides with a staged path");
            }
        }
        for (path, _) in assets {
            if !staged.insert(format!("dist/client/{path}")) {
                anyhow::bail!("asset {path:?} collides with a staged path");
            }
        }
    }
    // Root wrangler: only the no-op build that marks the tree prebuilt
    // (`built=true` selects the dist/ssr config without running installs).
    // It still carries the project `name`: Cello requires one in every
    // wrangler.json it reads, and the D1 plane materializes this checkout.
    tokio::fs::create_dir_all(tree).await?;
    let root_stub = serde_json::to_vec_pretty(&serde_json::json!({
        "build": {"command": "true"},
        "name": slug,
    }))?;
    tokio::fs::write(tree.join("wrangler.json"), root_stub).await?;
    let ssr = tree.join("dist").join("ssr");
    let client = tree.join("dist").join("client");
    tokio::fs::create_dir_all(&ssr).await?;
    tokio::fs::create_dir_all(&client).await?;
    tokio::fs::write(
        ssr.join("wrangler.json"),
        serde_json::to_vec_pretty(config)?,
    )
    .await?;
    if let Some(recipe) = sandbox_default_recipe {
        tokio::fs::write(
            ssr.join(super::manifest::SANDBOX_DEFAULT_DOCKERFILE_NAME),
            recipe,
        )
        .await?;
    }
    for (name, bytes) in modules {
        let dest = ssr.join(name);
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::write(&dest, bytes).await?;
    }
    for (path, bytes) in assets {
        let dest = client.join(path);
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::write(&dest, bytes).await?;
    }
    Ok(())
}

/// Commits the staged tree to the app's bare mirror under the upload ref
/// (`refs/noite/uploads/<sha>`: never a real branch, no history rewritten)
/// and lays the tip bundle at the driver's canonical key.
async fn commit_bundle(
    state: &AppState,
    app: &crate::models::App,
    work: &Path,
    tree: &Path,
) -> anyhow::Result<String> {
    use std::time::Duration;
    let bare = exec::work_root(&state.config)
        .join("repos")
        .join(format!("{}.git", app.slug));
    if !tokio::fs::try_exists(bare.join("HEAD"))
        .await
        .unwrap_or(false)
    {
        let bare_str = bare.to_string_lossy().to_string();
        exec::run_cmd(
            "git",
            &["init", "--bare", &bare_str],
            Some(work),
            &[],
            Duration::from_secs(30),
        )
        .await?;
    }
    exec::run_cmd(
        "git",
        &["init", "-b", "main"],
        Some(tree),
        &[],
        Duration::from_secs(30),
    )
    .await
    .unwrap_or_default();
    exec::run_cmd(
        "git",
        &["add", "-A"],
        Some(tree),
        &[],
        Duration::from_secs(60),
    )
    .await?;
    exec::run_cmd(
        "git",
        &[
            "-c",
            "user.name=noite void-platform",
            "-c",
            "user.email=void@localhost",
            "commit",
            "-m",
            "void-upload: prebuilt deploy",
        ],
        Some(tree),
        &[],
        Duration::from_secs(60),
    )
    .await?;
    let sha = exec::run_cmd(
        "git",
        &["rev-parse", "HEAD"],
        Some(tree),
        &[],
        Duration::from_secs(30),
    )
    .await?;
    let sha = sha.trim().to_string();
    let bundle_path = work.join(format!("{sha}.bundle"));
    let bundle_str = bundle_path.to_string_lossy().to_string();
    exec::run_cmd(
        "git",
        &["bundle", "create", &bundle_str, "HEAD"],
        Some(tree),
        &[],
        Duration::from_secs(120),
    )
    .await?;
    let bare_str = bare.to_string_lossy().to_string();
    let refspec = format!("+{sha}:{}", upload_ref(&sha));
    exec::run_cmd(
        "git",
        &["--git-dir", &bare_str, "fetch", &bundle_str, &refspec],
        Some(work),
        &[],
        Duration::from_secs(120),
    )
    .await?;
    let key = upload_bundle_key(&app.slug, &app.id, &sha);
    s3::s3_cp_upload(&state.config, &bundle_path, &key).await?;
    Ok(sha)
}

/// Translates attempt states into Void events until the row closes.
async fn observe_attempt(state: AppState, app: crate::models::App, deployment_id: String) {
    use std::time::Duration;
    let url = state.config.public_app_url(&app.subdomain);
    let mut preflight_seen = false;
    let mut migrating_seen = false;
    let mut activating_seen = false;
    let (asset_count, binding_names, queue_names, pending_migrations): (i64, Vec<String>, Vec<String>, i64) =
        match sqlx::query_as::<_, (String, String)>(
            "SELECT manifest_json, asset_manifest_json FROM void_deployment_meta WHERE deployment_id = ?",
        )
        .bind(&deployment_id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None)
        {
            Some((manifest_raw, assets_raw)) => {
                let manifest: Value = serde_json::from_str(&manifest_raw).unwrap_or(Value::Null);
                let assets = serde_json::from_str::<Value>(&assets_raw)
                    .ok()
                    .and_then(|v| v.as_object().map(|o| o.len() as i64))
                    .unwrap_or(0);
                let bindings = manifest.get("bindings");
                let mut names = Vec::new();
                for key in ["d1", "kv", "r2"] {
                    for name in bindings.and_then(|b| b.get(key)).and_then(|v| v.as_array()).cloned().unwrap_or_default() {
                        if let Some(name) = name.as_str() {
                            names.push(name.to_string());
                        }
                    }
                }
                let queues: Vec<String> = manifest
                    .get("queues")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|q| q.get("name").and_then(Value::as_str).map(str::to_string))
                    .collect();
                let pending = manifest.get("migrations").and_then(|m| m.get("pending")).and_then(Value::as_i64).unwrap_or(0);
                (assets, names, queues, pending)
            }
            None => (0, Vec::new(), Vec::new(), 0),
        };
    let module_count: i64 = sqlx::query_as::<_, (i64,)>(
        "SELECT COUNT(*) FROM void_upload WHERE kind = 'worker' AND received = 1 AND project_id = ?",
    )
    .bind(&app.id)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None)
    .map(|(n,)| n)
    .unwrap_or(0);
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let row = get_deployment(&state.pool, &deployment_id)
            .await
            .ok()
            .flatten();
        let Some(row) = row else { break };
        let status = row.status;
        if !preflight_seen && status != TargetDeployStatus::Queued {
            preflight_seen = true;
            append(&state.pool, &deployment_id, &json!({ "event": "asset_upload", "total": asset_count, "new": asset_count, "cached": 0 })).await.ok();
            append(
                &state.pool,
                &deployment_id,
                &json!({ "event": "asset_upload_done" }),
            )
            .await
            .ok();
            append(
                &state.pool,
                &deployment_id,
                &json!({ "event": "provisioning", "bindings": binding_names }),
            )
            .await
            .ok();
            append(
                &state.pool,
                &deployment_id,
                &json!({ "event": "provisioning_done" }),
            )
            .await
            .ok();
            append(
                &state.pool,
                &deployment_id,
                &json!({ "event": "worker_readiness" }),
            )
            .await
            .ok();
        }
        if !migrating_seen
            && matches!(
                status,
                TargetDeployStatus::Migrating
                    | TargetDeployStatus::Activating
                    | TargetDeployStatus::Serving
            )
        {
            migrating_seen = true;
            if pending_migrations > 0 {
                append(
                    &state.pool,
                    &deployment_id,
                    &json!({ "event": "migration_start", "pending": pending_migrations }),
                )
                .await
                .ok();
            }
        }
        if !activating_seen
            && matches!(
                status,
                TargetDeployStatus::Activating | TargetDeployStatus::Serving
            )
        {
            activating_seen = true;
            append(
                &state.pool,
                &deployment_id,
                &json!({ "event": "worker_upload", "modules": module_count }),
            )
            .await
            .ok();
            append(
                &state.pool,
                &deployment_id,
                &json!({ "event": "worker_upload_done" }),
            )
            .await
            .ok();
            if !queue_names.is_empty() {
                append(
                    &state.pool,
                    &deployment_id,
                    &json!({ "event": "queue_setup", "queues": queue_names }),
                )
                .await
                .ok();
            }
        }
        if matches!(
            status,
            TargetDeployStatus::Serving
                | TargetDeployStatus::Failed
                | TargetDeployStatus::Cancelled
                | TargetDeployStatus::Stopped
                | TargetDeployStatus::Superseded
        ) {
            match status {
                TargetDeployStatus::Serving => {
                    let applied = applied_migration_names(&state, &app, &row.sha).await;
                    for name in &applied {
                        append(
                            &state.pool,
                            &deployment_id,
                            &json!({ "event": "migration", "name": name, "durationMs": 0 }),
                        )
                        .await
                        .ok();
                    }
                    append(
                        &state.pool,
                        &deployment_id,
                        &json!({
                            "event": "done", "deployment": deployment_id,
                            "url": url, "urls": [url],
                            "assets": asset_count, "workers": module_count,
                            "migrations": applied.len() as i64, "published": true,
                        }),
                    )
                    .await
                    .ok();
                }
                _ => {
                    let detail = row
                        .error
                        .clone()
                        .unwrap_or_else(|| format!("deployment {}", status.as_str()));
                    append(
                        &state.pool,
                        &deployment_id,
                        &json!({ "event": "error", "message": detail, "step": "deploy" }),
                    )
                    .await
                    .ok();
                }
            }
            break;
        }
    }
}

/// Boot recovery for a Void deployment whose observer task died with the
/// runner: its event stream has a start (and maybe progress) but no terminal
/// event, so the CLI would wait forever. Append the terminal error event the
/// orphan sweep's detail names, unless one already landed.
pub(crate) async fn append_orphaned_error_event(
    pool: &sqlx::SqlitePool,
    deployment_id: &str,
    detail: &str,
) {
    let rows: Vec<(String,)> = match sqlx::query_as(
        "SELECT event_json FROM void_deploy_event WHERE deployment_id = ? ORDER BY seq ASC",
    )
    .bind(deployment_id)
    .fetch_all(pool)
    .await
    {
        Ok(rows) => rows,
        Err(_) => return,
    };
    if rows.is_empty() {
        return;
    }
    let terminal = rows.iter().any(|(raw,)| {
        serde_json::from_str::<Value>(raw)
            .ok()
            .and_then(|value| {
                value
                    .get("event")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .is_some_and(|event| event == "done" || event == "error")
    });
    if terminal {
        return;
    }
    let _ = append(
        pool,
        deployment_id,
        &json!({ "event": "error", "message": detail, "step": "deploy" }),
    )
    .await;
}

/// Migration names the pipeline applied, parsed from the v1 deploy log's
/// outcome line (`migrate: applied N, skipped M (applied: "a.sql", …)`).
async fn applied_migration_names(
    state: &AppState,
    app: &crate::models::App,
    sha: &str,
) -> Vec<String> {
    let rows = db::list_deploys(&state.pool, &app.id, None)
        .await
        .unwrap_or_default();
    let log = rows
        .iter()
        .find(|row| row.sha.as_deref() == Some(sha))
        .map(|row| row.log.clone())
        .unwrap_or_default();
    let mut names = Vec::new();
    for line in log.lines().rev() {
        if line.contains("migrate: applied") {
            if let Some(start) = line.find("(applied:") {
                for part in line[start..].split('"').skip(1).step_by(2) {
                    if !part.is_empty() && !part.starts_with("...and") {
                        names.push(part.to_string());
                    }
                }
            }
            break;
        }
    }
    names
}

/// Whether a stored deploy event ends the CLI stream: the `event` field
/// reads exactly `done` or `error` — never a substring, so names like
/// `asset_upload_done` or a migration named "done" stream on.
fn is_terminal_event(event_json: &str) -> bool {
    serde_json::from_str::<Value>(event_json)
        .ok()
        .and_then(|v| v.get("event").and_then(Value::as_str).map(str::to_string))
        .is_some_and(|event| event == "done" || event == "error")
}
/// Live POST stream: stored rows first, then new rows every 500 ms with a
/// 10 s heartbeat (the CLI's read timeout is 30 s). Ends on terminal.
pub fn replay_then_live(
    state: AppState,
    deployment_id: String,
    from_seq: i64,
) -> tokio::sync::mpsc::Receiver<Result<Bytes, axum::Error>> {
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, axum::Error>>(64);
    tokio::spawn(async move {
        let mut cursor = from_seq;
        let mut last_heartbeat = std::time::Instant::now();
        loop {
            let rows: Vec<(i64, String)> = sqlx::query_as(
                "SELECT seq, event_json FROM void_deploy_event WHERE deployment_id = ? AND seq > ? ORDER BY seq ASC LIMIT 200",
            )
            .bind(&deployment_id)
            .bind(cursor)
            .fetch_all(&state.pool)
            .await
            .unwrap_or_default();
            for (seq, event_json) in rows {
                cursor = seq;
                let terminal = is_terminal_event(&event_json);
                let mut line = event_json;
                line.push('\n');
                if tx.send(Ok(Bytes::from(line.clone()))).await.is_err() {
                    return;
                }
                last_heartbeat = std::time::Instant::now();
                if terminal {
                    return;
                }
            }
            if last_heartbeat.elapsed() > std::time::Duration::from_secs(10) {
                let beat = format!(
                    "{{\"event\":\"heartbeat\",\"deploymentId\":{deployment_id:?},\"step\":\"deploy\",\"status\":\"running\"}}\n"
                );
                if tx.send(Ok(Bytes::from(beat))).await.is_err() {
                    return;
                }
                last_heartbeat = std::time::Instant::now();
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_events_are_exact_not_substrings() {
        assert!(is_terminal_event(r#"{"event":"done","deployment":"d"}"#));
        assert!(is_terminal_event(r#"{"event":"error","message":"x"}"#));
        // Progress markers and migration names containing "done" stream on.
        assert!(!is_terminal_event(r#"{"event":"asset_upload_done"}"#));
        assert!(!is_terminal_event(r#"{"event":"provisioning_done"}"#));
        assert!(!is_terminal_event(r#"{"event":"migration","name":"done"}"#));
        assert!(!is_terminal_event(r#"{"event":"start"}"#));
        assert!(!is_terminal_event("not json"));
    }

    #[test]
    fn bundle_keys_live_under_the_slug_with_the_app_id() {
        let key = upload_bundle_key("blog", "app_123", "abc");
        assert_eq!(key, "git/blog/noite-uploads/app_123/abc.bundle", "{key}");
        // The app-id segment still separates tenants sharing nothing else.
        assert_ne!(
            upload_bundle_key("blog", "app-one", "abc"),
            upload_bundle_key("blog", "app-two", "abc")
        );
        // Purge and rename move `git/{slug}/` wholesale, so the bundles
        // travel with the app automatically — no per-key handling.
        let prefix = upload_bundle_prefix("blog", "app_123");
        assert_eq!(prefix, "git/blog/noite-uploads/app_123/", "{prefix}");
        assert!(key.starts_with(&prefix), "{key} vs {prefix}");
        // A slug collision cannot reach another app's bundles: the app-id
        // segment pins every key to the app that laid it.
        assert!(!upload_bundle_key("blog", "vc", "abc")
            .starts_with(&upload_bundle_prefix("blog", "vc-id")));
    }

    #[tokio::test]
    async fn stage_tree_refuses_config_collisions() {
        let dir = std::env::temp_dir().join(format!("void-stage-test-{}", crate::models::new_id()));
        let tree = dir.join("tree");
        // A module naming the staged config path would replace it and
        // bypass the manifest refusals.
        let err = stage_tree(
            &tree,
            "collide",
            &serde_json::json!({}),
            &[("wrangler.json".to_string(), b"{}".to_vec())],
            &[],
            None,
        )
        .await
        .expect_err("config collision must fail the deploy");
        assert!(err.to_string().contains("collides"), "{err}");
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn stage_tree_stamps_the_slug_in_the_root_stub() {
        // The root stub is only a prebuilt marker, but Cello requires a
        // `name` in every wrangler.json it reads — including the checkout
        // the D1 plane materializes.
        let dir = std::env::temp_dir().join(format!("void-stage-test-{}", crate::models::new_id()));
        let tree = dir.join("tree");
        stage_tree(&tree, "vcb", &serde_json::json!({}), &[], &[], None)
            .await
            .expect("stage");
        let root: serde_json::Value = serde_json::from_slice(
            &tokio::fs::read(tree.join("wrangler.json"))
                .await
                .expect("root stub"),
        )
        .expect("parse");
        assert_eq!(root["name"], "vcb", "{root}");
        assert_eq!(root["build"]["command"], "true", "{root}");
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
