//! Workload identity derivation for Cello OIDC bindings.
//!
//! When a deployment carries `oidc_tokens` / `federated_credentials`, the
//! fleet's Cello node publishes an account issuer under the fleet's public
//! origin (`CELLO_PUBLIC_URL`, set per fleet in
//! [`crate::deploy::fleet_env`]) and mints worker JWTs with
//! `sub = "worker:<id>"`. This module recomputes exactly the values Cello
//! reports (`cello deploy` prints them; the runner drives fleets over
//! `/reload`, so it derives rather than parses) so a successful deploy can
//! record them for the dashboard trust snippets and the authority's
//! workload-token exchange.
//!
//! The derivation mirrors Cello's `oidc` module (ryuzcorp/cello 0.7,
//! `cello-oidc-account-v1` / `cello-oidc-worker-v1` domain separation,
//! first 16 SHA-256 bytes hex-encoded):
//!
//! - account id = `SHA256("cello-oidc-account-v1:" + bucket_identity)`,
//!   where `bucket_identity` is `<scheme>://<name>/<prefix>` with the
//!   scheme from the fleet bucket spec (`s3`/`gs`/`az`, bare specs stay
//!   S3-compatible) and the prefix normalized exactly like Cello's
//!   `split_spec` (empty segments dropped, every segment slash-terminated).
//! - worker id = `SHA256("cello-oidc-worker-v1:" + account + NUL +
//!   script_name)`, where `script_name` is the Cello config `name` (the
//!   project slug — [`crate::api::void_platform::manifest`] always sets
//!   `name` to the slug).
//!
//! Assumptions, all pinned by construction: the runner never sets
//! `CELLO_OIDC_ACCOUNT_ID` (fleet env is explicit in
//! [`crate::deploy::fleet_env`], and `CELLO_*` never comes from tenant env),
//! and every fleet spawn passes `--bucket` (bucketless local runs, the only
//! path that yields Cello's `dev` scheme, never happen here). If the bucket
//! spec ever stops parsing, derivation yields `None` and the deploy simply
//! records no identity — the deploy itself still succeeds, and the exchange
//! side fails closed on the missing row.

use sha2::{Digest, Sha256};

/// Split a fleet bucket spec (`[s3://|gs://|az://]NAME[/PREFIX]`) into the
/// backend scheme Cello hashes into the account id. Mirrors Cello's
/// `split_spec`: scheme names are ASCII case-insensitive, a missing scheme
/// stays S3-compatible, and anything else is not a bucket spec the runner
/// ever provisions.
fn backend_scheme(spec: &str) -> Option<(&'static str, &str)> {
    let strip = |scheme: &str| {
        spec.get(..scheme.len())
            .filter(|candidate| candidate.eq_ignore_ascii_case(scheme))
            .map(|_| &spec[scheme.len()..])
    };
    if let Some(rest) = strip("gs://") {
        Some(("gs", rest))
    } else if let Some(rest) = strip("az://") {
        Some(("az", rest))
    } else if let Some(rest) = strip("s3://") {
        Some(("s3", rest))
    } else if spec.contains("://") {
        None
    } else {
        Some(("s3", spec))
    }
}

/// The bucket identity Cello hashes: `<scheme>://<name>/<prefix>` with
/// the prefix normalized to slash-terminated segments (empty segments
/// dropped), exactly like Cello's `split_spec`.
fn bucket_identity(spec: &str) -> Option<String> {
    let (scheme, rest) = backend_scheme(spec.trim())?;
    let (name, prefix) = rest.split_once('/').unwrap_or((rest, ""));
    if name.is_empty() {
        return None;
    }
    let mut identity = format!("{scheme}://{name}/");
    for part in prefix.split('/').filter(|part| !part.is_empty()) {
        identity.push_str(part);
        identity.push('/');
    }
    Some(identity)
}

/// Lowercase hex of a digest. The pinned `generic-array` does not implement
/// `LowerHex`, so digests here encode by hand (same as
/// `api::void_platform::hex`).
fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn hash_first16_hex(domain: &str, parts: &[&[u8]]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(domain.as_bytes());
    for part in parts {
        hasher.update(part);
    }
    hex(&hasher.finalize()[..16])
}

/// The Cello account id for a fleet bucket spec, or `None` when the spec
/// does not parse (the deploy records no identity; exchange fails closed).
pub fn account_id_for_bucket(fleet_bucket: &str) -> Option<String> {
    let identity = bucket_identity(fleet_bucket)?;
    Some(hash_first16_hex(
        "cello-oidc-account-v1:",
        &[identity.as_bytes()],
    ))
}

/// The Cello worker id for an account id and script (config `name` = slug).
pub fn worker_id_for(account_id: &str, script_name: &str) -> String {
    hash_first16_hex(
        "cello-oidc-worker-v1:",
        &[account_id.as_bytes(), b"\0", script_name.as_bytes()],
    )
}

/// Whether a staged Cello config carries workload identity bindings: a
/// non-empty `oidc_tokens` or `federated_credentials` array. Both paths
/// that reach the fleet carry them at the top level — the manifest path
/// writes the generated config (see `cello_config`), the wrangler path
/// passes allowlisted keys through to Cello — so one shape check covers
/// both. Anything else (missing, unparsable, no OIDC arrays) means no
/// identity to record.
pub fn config_has_oidc_bindings(config_json: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(config_json) else {
        return false;
    };
    ["oidc_tokens", "federated_credentials"].iter().any(|key| {
        value
            .get(*key)
            .and_then(serde_json::Value::as_array)
            .is_some_and(|entries| !entries.is_empty())
    })
}

/// Record the workload identity for a successful deploy: when the
/// activated config carries OIDC bindings, derive what the fleet serves
/// and stamp the deploy row (the dashboard trust snippets and the
/// authority's exchange read it back). A deploy whose config carries no
/// OIDC bindings, or whose bucket spec does not parse, records nothing —
/// both are `Ok`. A database failure propagates: the caller decides
/// whether recording is deploy-fatal (the success tail treats it like
/// sourcemaps: a log line, never a failed deploy).
pub async fn record_if_oidc(
    pool: &sqlx::SqlitePool,
    deploy_id: &str,
    origin: &str,
    fleet_bucket: &str,
    script_name: &str,
    config_json: Option<&str>,
) -> anyhow::Result<bool> {
    if !config_json.is_some_and(config_has_oidc_bindings) {
        return Ok(false);
    }
    let Some(identity) = workload_identity(origin, fleet_bucket, script_name) else {
        return Ok(false);
    };
    crate::db::record_workload_identity(pool, deploy_id, &identity).await?;
    Ok(true)
}

/// The fleet's public origin for a production deploy: the project's own
/// host, the same origin the spawn pins `CELLO_PUBLIC_URL` to (see
/// [`crate::fleet::supervisor`]).
pub fn origin_for_app(cfg: &crate::config::Config, app: &crate::models::App) -> String {
    cfg.public_app_url(&app.subdomain)
}

/// The fleet's public origin for a preview deploy: the environment's
/// stable two-level host (`{label}.{slug}.{base}`), not the flat
/// preview hostname (which hashes the tracked ref and changes when the
/// environment retargets — the property a recorded identity needs).
/// The same origin the spawn pins `CELLO_PUBLIC_URL` to.
pub fn origin_for_env(cfg: &crate::config::Config, env: &crate::models::Environment) -> String {
    let base = cfg
        .tenant_bases()
        .into_iter()
        .next()
        .unwrap_or_else(|| cfg.base_domain.clone());
    cfg.public_app_url(&format!("{}.{}.{}", env.label, env.app_slug, base).to_lowercase())
}

/// A deployment's recorded workload identity: the account issuer, the
/// federated issuer, and the worker subject Cello mints tokens for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkloadIdentity {
    pub issuer: String,
    pub federated_issuer: String,
    pub subject: String,
}

/// Derive the identity Cello serves for a fleet: `origin` is the fleet's
/// public origin (the `CELLO_PUBLIC_URL` the spawn sets),
/// `fleet_bucket` the fleet's bucket spec, `script_name` the Cello config
/// `name`. `None` when the bucket spec does not parse.
pub fn workload_identity(
    origin: &str,
    fleet_bucket: &str,
    script_name: &str,
) -> Option<WorkloadIdentity> {
    let account_id = account_id_for_bucket(fleet_bucket)?;
    let issuer = format!(
        "{}/_cello/oidc/accounts/{account_id}",
        origin.trim().trim_end_matches('/')
    );
    Some(WorkloadIdentity {
        federated_issuer: format!("{issuer}/federated"),
        issuer,
        subject: format!("worker:{}", worker_id_for(&account_id, script_name)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_identity_normalizes_like_cello_split_spec() {
        assert_eq!(
            bucket_identity("s3://noite/fleets/shop"),
            Some("s3://noite/fleets/shop/".to_string())
        );
        // Empty segments drop; scheme case is insignificant; bare stays S3.
        assert_eq!(
            bucket_identity("s3://noite//fleets//shop/"),
            Some("s3://noite/fleets/shop/".to_string())
        );
        assert_eq!(
            bucket_identity("S3://noite/fleets/shop"),
            Some("s3://noite/fleets/shop/".to_string())
        );
        assert_eq!(
            bucket_identity("noite/fleets/shop"),
            Some("s3://noite/fleets/shop/".to_string())
        );
        assert_eq!(
            bucket_identity("gs://bucket/prefix"),
            Some("gs://bucket/prefix/".to_string())
        );
        assert_eq!(bucket_identity("s3://"), None);
        assert_eq!(bucket_identity("ftp://noite/x"), None);
        assert_eq!(bucket_identity(""), None);
    }

    #[test]
    fn derivation_is_stable_and_scoped() {
        // Independent vectors (`printf … | sha256sum`, first 16 bytes hex):
        // account preimage `cello-oidc-account-v1:s3://noite/fleets/shop/`,
        // worker preimage `cello-oidc-worker-v1:<account-hex>\0shop`.
        let account = account_id_for_bucket("s3://noite/fleets/shop").expect("parses");
        assert_eq!(account, "6a19a46b7a97f419517e24662a8b1c9c");
        assert_eq!(
            worker_id_for(&account, "shop"),
            "db475d06ab16936161b2406291c32319"
        );
        assert_eq!(
            worker_id_for(&account, "other"),
            "18109129fa0221f19bf39f433f3ed4dd"
        );
        let other = account_id_for_bucket("s3://noite/fleets/other").expect("parses");
        assert_ne!(account, other, "bucket scopes the account");
        let worker = worker_id_for(&account, "shop");
        assert_eq!(worker.len(), 32);
        assert_ne!(
            worker,
            worker_id_for(&account, "other"),
            "script name scopes the worker"
        );
        assert_ne!(
            worker,
            worker_id_for(&other, "shop"),
            "account scopes the worker"
        );
    }

    #[test]
    fn identity_shapes_the_served_urls() {
        let identity = workload_identity("https://shop.example", "s3://noite/fleets/shop", "shop")
            .expect("parses");
        assert!(
            identity
                .issuer
                .starts_with("https://shop.example/_cello/oidc/accounts/"),
            "{}",
            identity.issuer
        );
        assert_eq!(
            identity.federated_issuer,
            format!("{}/federated", identity.issuer)
        );
        assert!(
            identity.subject.starts_with("worker:"),
            "{}",
            identity.subject
        );
        assert_eq!(identity.subject.len(), "worker:".len() + 32);
        // A trailing slash on the origin never doubles the path slash.
        let slashed = workload_identity("https://shop.example/", "s3://noite/fleets/shop", "shop")
            .expect("parses");
        assert_eq!(slashed.issuer, identity.issuer);
        // A bare name stays S3-compatible (like Cello's split_spec); only a
        // foreign scheme refuses.
        assert!(workload_identity("https://shop.example", "bogus", "shop").is_some());
        assert!(workload_identity("https://shop.example", "bogus://noite/x", "shop").is_none());
    }
}
