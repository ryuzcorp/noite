//! Tenant env vars (`.dev.vars` model): list/set/delete. Values are injected
//! into build, release-command, and fleet env (reserved platform names
//! filtered at inject time, see db::tenant_env) and merged into the deployed
//! config's Worker `vars` (see crate::deploy::worker_vars); a change takes effect on
//! the next deploy.

use crate::api_error::ApiError;
use crate::db;
use crate::models::AppEnv;
use crate::AppState;

use super::projects::app_or_404;

pub fn name_valid(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .enumerate()
            .all(|(i, c)| c == '_' || c.is_ascii_alphabetic() || (i > 0 && c.is_ascii_digit()))
}

pub async fn list(state: &AppState, id: &str) -> Result<Vec<AppEnv>, ApiError> {
    let app = app_or_404(state, id).await?;
    // Values included: single-operator premise, same posture as the rest of the runner API.
    let mut rows = db::list_env(&state.pool, &app.id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    // Sealed-only names are visible but masked (stack spec §4.8's
    // "write-only on read"): empty value with the secret flag, like v2.
    // A name is either secret or plaintext, never both — the writers keep
    // it that way — so only names without a plaintext row are appended.
    let sealed = db::list_sealed_env(&state.pool, db::SecretOwner::App, &app.id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    for row in sealed {
        if rows.iter().any(|r| r.name == row.name) {
            continue;
        }
        rows.push(AppEnv {
            app_id: app.id.clone(),
            name: row.name.clone(),
            value: String::new(),
            updated_at: row.updated_at.clone(),
            source: crate::models::EnvSource::User,
            secret: true,
        });
    }
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(rows)
}

/// Set one variable; returns its canonical (trimmed) name.
pub async fn set(state: &AppState, id: &str, name: &str, value: &str) -> Result<String, ApiError> {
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
    // The db writer takes the fence barrier itself; a live fence is the
    // typed 409, never a write admitted behind a check.
    db::set_env(&state.pool, &app.id, &name, value)
        .await
        .map_err(super::fence::write_refusal)?;
    // The same transaction cleared any sealed row under the name (a name is
    // either secret or plaintext, never both).
    Ok(name)
}

/// Seal context binding sealed env values to their purpose.
const SEAL_CTX: &str = "env-var";

/// Audit-safe identity of a sealed value: kind/owner/name, never the value.
fn seal_aad(owner: db::SecretOwner, owner_id: &str, name: &str) -> String {
    let kind = match owner {
        db::SecretOwner::App => "app",
        db::SecretOwner::Environment => "environment",
    };
    format!("env/{kind}/{owner_id}/{name}")
}

/// Set one variable as a secret (stack spec §4.8): the value is sealed
/// under the instance master key and stored in `env_secret` — never in
/// `app_env`/`environment_env`, never in audit or logs. Reads mask it
/// (`secret: true`, empty value); only the deploy inject path unseals.
/// Returns the canonical (trimmed) name.
pub async fn set_secret(
    state: &AppState,
    owner: db::SecretOwner,
    owner_id: &str,
    name: &str,
    value: &str,
) -> Result<String, ApiError> {
    let name = name.trim().to_string();
    if !name_valid(&name) {
        return Err(ApiError::bad(
            "name must match [A-Za-z_][A-Za-z0-9_]* (≤64)",
        ));
    }
    if value.len() > 32 * 1024 {
        return Err(ApiError::bad("value exceeds 32 KiB"));
    }
    let master = state
        .config
        .require_master_key()
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let aad = seal_aad(owner, owner_id, &name);
    let sealed = crate::credentials::master_key::seal(master, SEAL_CTX, &aad, value.as_bytes())
        .map_err(|e| ApiError::internal(e.to_string()))?;
    db::set_sealed_env(
        &state.pool,
        owner,
        owner_id,
        &name,
        &sealed.nonce,
        &sealed.ciphertext,
    )
    .await
    .map_err(super::fence::write_refusal)?;
    Ok(name)
}

/// Unseal one sealed row for the deploy inject path. Failures are errors
/// (the deploy fails): shipping a missing or wrong secret would misconfigure
/// the app silently.
fn open_sealed(
    master: &crate::credentials::master_key::MasterKey,
    owner: db::SecretOwner,
    owner_id: &str,
    row: &db::SealedEnv,
) -> anyhow::Result<(String, String)> {
    // A transfer import installs the name only (values never travel). There is
    // no ciphertext to open, so fail the deploy instead of shipping an empty
    // or missing secret: the owner must re-set it before the app can run.
    if row.is_name_only() {
        anyhow::bail!(
            "secret {} was imported without a value; set it before deploying",
            row.name
        );
    }
    let aad = seal_aad(owner, owner_id, &row.name);
    let sealed = crate::credentials::master_key::Sealed {
        nonce: row
            .nonce
            .as_slice()
            .try_into()
            .map_err(|_| anyhow::anyhow!("sealed env {} is not 96-bit", row.name))?,
        ciphertext: row.ciphertext.clone(),
    };
    let plaintext = crate::credentials::master_key::open(master, SEAL_CTX, &aad, &sealed)
        .map_err(|e| anyhow::anyhow!("cannot unseal env {}: {e}", row.name))?;
    let value = String::from_utf8(plaintext)
        .map_err(|_| anyhow::anyhow!("sealed env {} is not UTF-8", row.name))?;
    Ok((row.name.clone(), value))
}

/// Overlay sealed values onto plaintext pairs: sealed wins (a name is
/// either secret or plaintext, never both — the writers keep it that way,
/// the overlay does not trust it). Reserved names drop like their
/// plaintext twins (a sealed `VOID_PROXY_TOKEN` never reaches process
/// env). Unseal failures fail the deploy, never ship empty.
fn overlay_sealed(
    master: Option<&crate::credentials::master_key::MasterKey>,
    owner: db::SecretOwner,
    owner_id: &str,
    pairs: Vec<(String, String)>,
    sealed: Vec<db::SealedEnv>,
) -> anyhow::Result<Vec<(String, String)>> {
    if sealed.is_empty() {
        return Ok(pairs);
    }
    let Some(master) = master else {
        anyhow::bail!("sealed env exists but the instance master key is not loaded");
    };
    let mut merged: std::collections::BTreeMap<String, String> = pairs.into_iter().collect();
    for row in &sealed {
        if db::env_reserved(&row.name) {
            tracing::warn!(name = %row.name, "sealed tenant env reserved; skipping");
            continue;
        }
        let (name, value) = open_sealed(master, owner, owner_id, row)?;
        merged.insert(name, value);
    }
    Ok(merged.into_iter().collect())
}

/// Project-level process env with sealed values unsealed (the deploy
/// inject path). Replaces `db::tenant_env` where secrets may exist.
/// Fail-closed: any unseal or list failure is an error, never an empty
/// deploy.
pub async fn tenant_env_resolved_parts(
    pool: &sqlx::SqlitePool,
    master: Option<&crate::credentials::master_key::MasterKey>,
    app_id: &str,
) -> anyhow::Result<Vec<(String, String)>> {
    let pairs = db::tenant_env(pool, app_id).await;
    let sealed = db::list_sealed_env(pool, db::SecretOwner::App, app_id)
        .await
        .map_err(|e| anyhow::anyhow!("sealed env list failed: {e}"))?;
    overlay_sealed(master, db::SecretOwner::App, app_id, pairs, sealed)
}

/// Project-level Worker `vars` with sealed values unsealed. Replaces
/// `db::worker_settings` where secrets may exist.
pub async fn worker_settings_resolved_parts(
    pool: &sqlx::SqlitePool,
    master: Option<&crate::credentials::master_key::MasterKey>,
    app_id: &str,
) -> anyhow::Result<Vec<(String, String)>> {
    let pairs = db::worker_settings(pool, app_id)
        .await
        .map_err(|e| anyhow::anyhow!("worker settings list failed: {e}"))?;
    let sealed = db::list_sealed_env(pool, db::SecretOwner::App, app_id)
        .await
        .map_err(|e| anyhow::anyhow!("sealed env list failed: {e}"))?;
    overlay_sealed(master, db::SecretOwner::App, app_id, pairs, sealed)
}

/// One preview environment's own overrides as process env, with its sealed
/// values unsealed (stack spec §4.2: previews never inherit production, so
/// the app's rows never enter — only the environment's own overrides).
pub async fn environment_tenant_env_resolved(
    pool: &sqlx::SqlitePool,
    master: Option<&crate::credentials::master_key::MasterKey>,
    environment_id: &str,
) -> anyhow::Result<Vec<(String, String)>> {
    let mut merged: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    for row in db::list_env_override(pool, environment_id)
        .await
        .map_err(|e| anyhow::anyhow!("environment override list failed: {e}"))?
    {
        if row.source.is_provisioned() {
            continue;
        }
        if db::env_reserved(&row.name) {
            tracing::warn!(
                environment_id,
                name = %row.name,
                "tenant env reserved; skipping environment override"
            );
            continue;
        }
        merged.insert(row.name, row.value);
    }
    let sealed = db::list_sealed_env(pool, db::SecretOwner::Environment, environment_id)
        .await
        .map_err(|e| anyhow::anyhow!("sealed env list failed: {e}"))?;
    overlay_sealed(
        master,
        db::SecretOwner::Environment,
        environment_id,
        merged.into_iter().collect(),
        sealed,
    )
}

/// One preview environment's own overrides as Worker `vars`, with its
/// sealed values unsealed. The app's rows never enter (stack spec §4.2).
pub async fn environment_worker_settings_resolved(
    pool: &sqlx::SqlitePool,
    master: Option<&crate::credentials::master_key::MasterKey>,
    environment_id: &str,
) -> anyhow::Result<Vec<(String, String)>> {
    let mut merged: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    for row in db::list_env_override(pool, environment_id)
        .await
        .map_err(|e| anyhow::anyhow!("environment override list failed: {e}"))?
    {
        if row.source.is_runner_owned() {
            continue;
        }
        merged.insert(row.name, row.value);
    }
    let sealed = db::list_sealed_env(pool, db::SecretOwner::Environment, environment_id)
        .await
        .map_err(|e| anyhow::anyhow!("sealed env list failed: {e}"))?;
    overlay_sealed(
        master,
        db::SecretOwner::Environment,
        environment_id,
        merged.into_iter().collect(),
        sealed,
    )
}

pub async fn delete(state: &AppState, id: &str, name: &str) -> Result<(), ApiError> {
    if !name_valid(name) {
        return Err(ApiError::bad("invalid name"));
    }
    let app = app_or_404(state, id).await?;
    // One guarded transaction clears the plaintext row and the sealed twin:
    // a stale sealed value can never resurface under a re-set name.
    db::delete_env(&state.pool, &app.id, name)
        .await
        .map_err(super::fence::write_refusal)
}
