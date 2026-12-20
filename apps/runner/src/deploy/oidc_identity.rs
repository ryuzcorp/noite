//! Workload identity recording for Cello OIDC bindings.
//!
//! When a deployment carries `oidc_tokens` / `federated_credentials`, the
//! fleet's Cello node publishes an account issuer under the fleet's public
//! origin and mints worker JWTs with `sub = "worker:<id>"`. A successful
//! deploy records that identity so the dashboard trust snippets and the
//! authority's workload-token exchange can read it back.
//!
//! What is recorded, and where it comes from:
//!
//! - The account id is runner-assigned, not derived. Every tenant fleet
//!   spawns with an explicit `CELLO_OIDC_ACCOUNT_ID`
//!   ([`account_id_for_app`]/[`account_id_for_env`], set in
//!   [`crate::deploy::fleet_env`]), so the runner knows the account by
//!   construction. Cello's default derivation (hashing the bucket identity)
//!   never runs here, which also keeps the identity stable across bucket
//!   moves — and means a Cello change to that derivation cannot silently
//!   shift what the runner records.
//! - The issuers are read back from Cello, not constructed. After the
//!   deploy succeeds, [`fetch_served_issuers`] GETs the account and
//!   federated discovery documents from the fleet's loopback listener and
//!   records the `issuer` fields Cello actually serves. `cello deploy`
//!   prints the same values for humans (`report_oidc_identity`), but its
//!   `--json` row carries no identity and the runner drives fleets over
//!   `/reload` (whose response carries none either), so the served
//!   discovery documents are the machine-readable source of truth. A fetch
//!   failure records nothing — the exchange fails closed until the next
//!   successful deploy.
//! - The worker subject follows Cello's documented construction
//!   (`worker:<id>`, `id` per [`CELLO_WORKER_SUB_DOMAIN`]). Cello 0.7
//!   exposes the subject nowhere machine-readable (not in `--json`, not
//!   in `/reload`, not in discovery/JWKS/leases/bucket state — only the
//!   CLI's human-readable notes, which the runner never invokes), so this
//!   one construction is pinned, cited, and covered by a known-answer
//!   test. If Cello ever changes it, recorded subjects stop matching
//!   minted tokens and the exchange refuses (loud audits, fail closed) —
//!   it cannot silently accept a wrong token. Re-verify against Cello's
//!   `oidc::worker_id_for` on every Cello version bump.
//!
//! Needs independent security review (new token-trust surface).

use sha2::{Digest, Sha256};

/// Cello's worker-id hash domain (`cello/crates/cello/src/oidc/mod.rs`,
/// `worker_id_for`, Cello 0.7): `SHA-256(domain + account + NUL + script)`,
/// first 16 bytes hex. The only Cello-internal construction retained here —
/// pinned and known-answer tested (see module docs for why it cannot be
/// read back instead).
pub const CELLO_WORKER_SUB_DOMAIN: &str = "cello-oidc-worker-v1:";

/// Longest discovery/JWKS body accepted from the fleet loopback.
const MAX_DISCOVERY_BYTES: usize = 64 * 1024;

/// Cello's `validate_account_id` charset, mirrored to refuse a bad account
/// before it reaches a spawn or a loopback URL: 1–64 ASCII letters,
/// digits, dots, underscores, or hyphens.
pub fn is_valid_account_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

/// The fleet's Cello OIDC account id for a production deploy: runner-owned
/// and stable per project (the app id never changes, so neither does the
/// account — renames keep the issuer, trust snippets keep working).
pub fn account_id_for_app(app_id: &str) -> String {
    format!("noite-p-{app_id}")
}

/// The fleet's Cello OIDC account id for a preview deploy: runner-owned
/// and stable per environment, disjoint from every app account.
pub fn account_id_for_env(env_id: &str) -> String {
    format!("noite-e-{env_id}")
}

/// The Cello worker id for an explicit account id and script (config
/// `name` = slug). See [`CELLO_WORKER_SUB_DOMAIN`].
pub fn worker_id_for(account_id: &str, script_name: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(CELLO_WORKER_SUB_DOMAIN.as_bytes());
    hasher.update(account_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(script_name.as_bytes());
    hasher.finalize()[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The worker subject Cello mints for the account and script.
pub fn worker_subject_for(account_id: &str, script_name: &str) -> String {
    format!("worker:{}", worker_id_for(account_id, script_name))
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

/// The loopback discovery URLs Cello serves for an account: the account
/// document and the federated one. The host is always the fleet's loopback
/// listener — never the public origin, never caller input — so this fetch
/// cannot be steered at another server; the account segment passed
/// [`is_valid_account_id` before reaching here.
fn discovery_urls(listen_port: i64, account_id: &str) -> (String, String) {
    let base = format!("http://127.0.0.1:{listen_port}/_cello/oidc/accounts/{account_id}");
    (
        format!("{base}/.well-known/openid-configuration"),
        format!("{base}/federated/.well-known/openid-configuration"),
    )
}

/// The `issuer` a discovery document reports. `None` for an unparsable
/// body, a missing/non-string issuer, or an issuer with whitespace or
/// control characters (a hostile or corrupt fleet must not plant a
/// recorded value that later confuses exact-match checks or logs).
pub fn parse_discovery_issuer(body: &str) -> Option<String> {
    let value = serde_json::from_str::<serde_json::Value>(body).ok()?;
    let issuer = value.get("issuer")?.as_str()?;
    if issuer.is_empty()
        || issuer.len() > 512
        || issuer.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    Some(issuer.to_string())
}

async fn get_body(client: &reqwest::Client, url: &str) -> anyhow::Result<String> {
    let response = client.get(url).send().await?;
    let status = response.status();
    anyhow::ensure!(
        status.is_success(),
        "fleet discovery answered {status} for {url}"
    );
    let bytes = response.bytes().await?;
    anyhow::ensure!(
        bytes.len() <= MAX_DISCOVERY_BYTES,
        "fleet discovery body exceeds {MAX_DISCOVERY_BYTES} bytes"
    );
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The `(issuer, federated_issuer)` Cello actually serves for the fleet's
/// account, read from the fleet's loopback listener. Both documents must
/// answer 200 with a usable `issuer`; anything else is an error and the
/// caller records nothing (fail closed).
pub async fn fetch_served_issuers(
    listen_port: i64,
    account_id: &str,
) -> anyhow::Result<(String, String)> {
    anyhow::ensure!(
        is_valid_account_id(account_id),
        "refusing to fetch OIDC discovery for invalid account id"
    );
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()?;
    let (account_url, federated_url) = discovery_urls(listen_port, account_id);
    let issuer = parse_discovery_issuer(&get_body(&client, &account_url).await?)
        .ok_or_else(|| anyhow::anyhow!("fleet discovery has no usable issuer"))?;
    let federated_issuer = parse_discovery_issuer(&get_body(&client, &federated_url).await?)
        .ok_or_else(|| anyhow::anyhow!("fleet federated discovery has no usable issuer"))?;
    Ok((issuer, federated_issuer))
}

/// A deployment's recorded workload identity: the account issuer, the
/// federated issuer, and the worker subject Cello mints tokens for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkloadIdentity {
    pub issuer: String,
    pub federated_issuer: String,
    pub subject: String,
}

/// Record the workload identity for a successful deploy: when the
/// activated config carries OIDC bindings, read back what the fleet
/// serves and stamp the deploy row (the dashboard trust snippets and the
/// authority's exchange read it back). A deploy whose config carries no
/// OIDC bindings, whose fleet has no loopback port, or whose fleet does
/// not serve discovery records nothing — all are `Ok(false)`. A database
/// failure propagates: the caller decides whether recording is
/// deploy-fatal (the success tail treats it like sourcemaps: a log line,
/// never a failed deploy).
pub async fn record_if_oidc(
    pool: &sqlx::SqlitePool,
    deploy_id: &str,
    account_id: &str,
    listen_port: Option<i64>,
    script_name: &str,
    config_json: Option<&str>,
) -> anyhow::Result<bool> {
    if !config_json.is_some_and(config_has_oidc_bindings) {
        return Ok(false);
    }
    if !is_valid_account_id(account_id) {
        tracing::warn!(deploy_id = %deploy_id, "workload identity not recorded: invalid account id");
        return Ok(false);
    }
    let Some(listen_port) = listen_port else {
        tracing::warn!(deploy_id = %deploy_id, "workload identity not recorded: fleet has no loopback port");
        return Ok(false);
    };
    let (issuer, federated_issuer) = match fetch_served_issuers(listen_port, account_id).await {
        Ok(issuers) => issuers,
        Err(e) => {
            tracing::warn!(deploy_id = %deploy_id, error = format!("{e:#}"), "workload identity not recorded: fleet discovery unreachable");
            return Ok(false);
        }
    };
    let identity = WorkloadIdentity {
        issuer,
        federated_issuer,
        subject: worker_subject_for(account_id, script_name),
    };
    if !crate::db::record_workload_identity(pool, deploy_id, &identity).await? {
        tracing::warn!(deploy_id = %deploy_id, "workload identity not recorded: deploy row is no longer success");
        return Ok(false);
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_ids_are_stable_and_disjoint() {
        let account = account_id_for_app("12345678-1234-1234-1234-123456789abc");
        assert_eq!(account, "noite-p-12345678-1234-1234-1234-123456789abc");
        assert!(is_valid_account_id(&account));
        let env_account = account_id_for_env("22345678-1234-1234-1234-123456789abc");
        assert_eq!(env_account, "noite-e-22345678-1234-1234-1234-123456789abc");
        assert!(is_valid_account_id(&env_account));
        assert_ne!(account, env_account);
    }

    #[test]
    fn account_id_validation_mirrors_cello() {
        assert!(is_valid_account_id("noite-p-abc"));
        assert!(is_valid_account_id("a.B_c-d"));
        assert!(!is_valid_account_id(""));
        assert!(!is_valid_account_id("../escape"));
        assert!(!is_valid_account_id("has space"));
        assert!(!is_valid_account_id("schem://x"));
        assert!(!is_valid_account_id(&"a".repeat(65)));
        assert!(is_valid_account_id(&"a".repeat(64)));
    }

    #[test]
    fn worker_subject_is_pinned() {
        // Known-answer vectors for the pinned domain (`printf … | sha256sum`,
        // first 16 bytes hex): if Cello ever changes its worker-id
        // preimage, this test — re-checked against Cello's
        // `oidc::worker_id_for` on every Cello bump — is the tripwire.
        let account = "noite-p-12345678-1234-1234-1234-123456789abc";
        assert_eq!(
            worker_id_for(account, "shop"),
            "b10efd0222af17669f573a4e0caae4b2"
        );
        assert_eq!(
            worker_id_for(account, "other"),
            "607cd376d660e62ee31ac37fad40e634"
        );
        assert_eq!(
            worker_subject_for(account, "shop"),
            "worker:b10efd0222af17669f573a4e0caae4b2"
        );
    }

    #[test]
    fn discovery_urls_stay_on_the_fleet_loopback() {
        let (account_url, federated_url) = discovery_urls(21001, "noite-p-abc");
        assert_eq!(
            account_url,
            "http://127.0.0.1:21001/_cello/oidc/accounts/noite-p-abc/.well-known/openid-configuration"
        );
        assert_eq!(
            federated_url,
            "http://127.0.0.1:21001/_cello/oidc/accounts/noite-p-abc/federated/.well-known/openid-configuration"
        );
        // The public origin never influences the fetch URL.
        assert!(!account_url.contains("example"));
    }

    #[test]
    fn discovery_issuer_parsing_is_strict() {
        assert_eq!(
            parse_discovery_issuer(r#"{"issuer":"https://shop.example/_cello/oidc/accounts/abc"}"#),
            Some("https://shop.example/_cello/oidc/accounts/abc".to_string())
        );
        assert_eq!(
            parse_discovery_issuer(
                r#"{"issuer":"https://shop.example/_cello/oidc/accounts/abc","jwks_uri":"https://shop.example/x"}"#
            ),
            Some("https://shop.example/_cello/oidc/accounts/abc".to_string())
        );
        assert_eq!(parse_discovery_issuer("not json"), None);
        assert_eq!(parse_discovery_issuer("{}"), None);
        assert_eq!(parse_discovery_issuer(r#"{"issuer":42}"#), None);
        assert_eq!(parse_discovery_issuer(r#"{"issuer":""}"#), None);
        assert_eq!(
            parse_discovery_issuer("{\"issuer\":\"https://x.example/a\nb\"}"),
            None
        );
    }

    #[test]
    fn config_gate_keeps_non_oidc_deploys_unstamped() {
        assert!(config_has_oidc_bindings(
            r#"{"oidc_tokens":[{"binding":"B","audience":"https://api.example"}]}"#
        ));
        assert!(config_has_oidc_bindings(
            r#"{"federated_credentials":[{"binding":"F","provider":"aws"}]}"#
        ));
        assert!(!config_has_oidc_bindings(r#"{"vars":{}}"#));
        assert!(!config_has_oidc_bindings(r#"{"oidc_tokens":[]}"#));
        assert!(!config_has_oidc_bindings("not json"));
        assert!(!config_has_oidc_bindings("{}"));
    }
}
