//! One-time look tokens (stack spec §4.5): a `project:read` grant mints a
//! single-use bearer that admits one request past a non-active state page.
//!
//! The mint lives at most 60 seconds and is spent on first presentation:
//! the edge marks the admission in memory and reports it through
//! `/edge/counts`, and the runner's counts pull marks the row used so the
//! next table push drops the hash. The raw token travels exactly once (the
//! mint response); the database holds only its SHA-256 hex, so a row leak
//! never admits anyone.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::api_error::ApiError;
use crate::db;
use crate::AppState;

use super::projects::app_or_404;

/// Hard cap on a look-token TTL: mints are for one visitor, one page load,
/// not standing access.
pub const MAX_LOOK_TTL_SECS: i64 = 60;

/// Default TTL when the mint names none.
pub const DEFAULT_LOOK_TTL_SECS: i64 = 60;

/// A look-token mint. `token` is the raw bearer: it appears here once and
/// is never stored. `expires_at` bounds the row either way.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LookTokenMint {
    pub project_id: String,
    pub token: String,
    pub expires_at: String,
}

/// Mint a one-time look token for a project. The caller already passed the
/// `project:read` gate; the lookup pins the mint to the project's own row,
/// so a grant scoped to another project can never mint here (its scope
/// check fails before this runs).
pub async fn mint(
    state: &AppState,
    id: &str,
    ttl_secs: Option<i64>,
) -> Result<LookTokenMint, ApiError> {
    let ttl = ttl_secs.unwrap_or(DEFAULT_LOOK_TTL_SECS);
    if ttl <= 0 || ttl > MAX_LOOK_TTL_SECS {
        return Err(ApiError::bad(format!(
            "ttl_secs must be 1..={MAX_LOOK_TTL_SECS}"
        )));
    }
    let app = app_or_404(state, id.trim()).await?;
    // A look token admits one request past a *state* page. While a migration
    // fence holds the project, no visitor (and no pre-minted token) may reach
    // the fleet, so refuse the mint and let the edge table drop the tokens.
    crate::service::fence::require_writable(&state.pool, &app.id).await?;
    let raw: [u8; 24] = rand::random();
    let token = URL_SAFE_NO_PAD.encode(raw);
    let hash = hex_hash(&token);
    let expires_at = (chrono::Utc::now() + chrono::Duration::seconds(ttl))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    db::insert_look_token(&state.pool, &hash, &app.id, &expires_at)
        .await
        .map_err(|_| ApiError::internal("look-token mint failed"))?;
    // Rebuild the table now so the token admits from this push, and never
    // report success on a refused push.
    crate::host::edge_table::push_routes(&state.pool, &state.config)
        .await
        .map_err(|_| ApiError::internal("edge push failed"))?;
    Ok(LookTokenMint {
        project_id: app.id,
        token,
        expires_at,
    })
}

/// The table-facing hash of a raw token, mirroring `edge.hashLookToken`:
/// lowercase hex of the SHA-256 over the raw bearer.
pub fn hex_hash(raw: &str) -> String {
    Sha256::digest(raw.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
