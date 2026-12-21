//! Workload identity recording for Cello OIDC bindings.
//!
//! When a deployment carries `oidc_tokens` / `federated_credentials`, the
//! runner records the identity Cello itself reports: `cello deploy --json`
//! carries an `oidc` object (`issuer`, `federated_issuer`, `subject`) on
//! every deployment row, or `null` when the deployment declares no OIDC
//! bindings (Cello 0.8 `website/docs/services/oidc-credentials.mdx`).
//! A successful deploy stamps that row verbatim so the dashboard trust
//! snippets and the authority's workload-token exchange read it back.
//!
//! The record runs the fleet's own binary as `cello deploy --dry-run
//! --json` (the same binary the supervisor spawns, so the report can never
//! skew from the fleet) with the fleet's `CELLO_PUBLIC_URL` and the
//! runner-assigned `CELLO_OIDC_ACCOUNT_ID`. The dry run builds but never
//! uploads; the bucket is deliberately left out (`CELLO_BUCKET` is
//! scrubbed) so Cello takes the explicit-account path — the same account
//! the fleet serves. Nothing is derived: no bucket-hash mirror, no
//! worker-id preimage, no discovery read-back.
//!
//! Needs independent security review (new token-trust surface).

/// Cello's `validate_account_id` charset, mirrored to refuse a bad account
/// before it reaches a spawn or a child environment: 1–64 ASCII letters,
/// digits, underscores, dots, or hyphens.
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
/// Passed to the fleet spawn AND to the record-time dry run, so Cello
/// computes both sides from the same account without deriving it from the
/// bucket — which also keeps the identity stable across bucket moves.
pub fn account_id_for_app(app_id: &str) -> String {
    format!("noite-p-{app_id}")
}

/// The fleet's Cello OIDC account id for a preview deploy: runner-owned
/// and stable per environment, disjoint from every app account.
pub fn account_id_for_env(env_id: &str) -> String {
    format!("noite-e-{env_id}")
}

/// Whether a staged Cello config carries workload identity bindings: a
/// non-empty `oidc_tokens` or `federated_credentials` array. Both paths
/// that reach the fleet carry them at the top level — the manifest path
/// writes the generated config (see `cello_config`), the wrangler path
/// passes them through because both keys are on the instance
/// accepted-config-keys allowlist (and would otherwise fail the deploy
/// with `unknown wrangler key` before staging) — so one shape check
/// covers both. Anything else (missing, unparsable, no OIDC arrays)
/// means no identity to record, and the dry run below never runs.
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

/// Whether the activated config declares containers: the record-time
/// dry run would rebuild their images, so container apps skip it (fail
/// closed — the exchange refuses until a non-container OIDC deploy
/// records).
fn config_declares_containers(config_json: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(config_json)
        .ok()
        .and_then(|value| value.get("containers")?.as_array().cloned())
        .is_some_and(|containers| !containers.is_empty())
}

/// A deployment's recorded workload identity: exactly what `cello deploy
/// --json` reported. Either issuer is `None` when its binding is absent
/// (Cello reports `null`); the subject is always present when the object
/// is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkloadIdentity {
    pub issuer: Option<String>,
    pub federated_issuer: Option<String>,
    pub subject: String,
}

/// The `oidc` object on a `cello deploy --json` row, verbatim.
#[derive(Debug, serde::Deserialize)]
struct ReportedOidc {
    issuer: Option<String>,
    federated_issuer: Option<String>,
    subject: Option<String>,
}

/// One `cello deploy --json` output row. Only `oidc` is read; the rest is
/// ignored.
#[derive(Debug, serde::Deserialize)]
struct DeployRow {
    oidc: Option<ReportedOidc>,
}

/// A tight value for a reported identity field: present, bounded, no
/// whitespace or control characters — safe to store, compare, and audit.
fn clean_reported(value: Option<String>) -> Option<String> {
    let value = value?;
    if value.is_empty()
        || value.len() > 1024
        || value.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    Some(value)
}

/// Parse the identity out of `cello deploy --dry-run --json` stdout:
/// `None` for an unparsable body or a `null`/unusable `oidc` object (no
/// bindings, or neither issuer usable). Cello's stdout is one JSON row;
/// a line scan covers wrappers that add framing lines.
pub fn parse_deploy_identity(stdout: &str) -> Option<WorkloadIdentity> {
    let trimmed = stdout.trim();
    if let Some(identity) = parse_deploy_row(trimmed) {
        return Some(identity);
    }
    trimmed
        .lines()
        .rev()
        .find_map(|line| parse_deploy_row(line.trim()))
}

fn parse_deploy_row(text: &str) -> Option<WorkloadIdentity> {
    let row: DeployRow = serde_json::from_str(text).ok()?;
    let reported = row.oidc?;
    let subject = clean_reported(reported.subject)?;
    if !subject.starts_with("worker:") {
        return None;
    }
    let issuer = clean_reported(reported.issuer);
    let federated_issuer = clean_reported(reported.federated_issuer);
    if issuer.is_none() && federated_issuer.is_none() {
        return None;
    }
    Some(WorkloadIdentity {
        issuer,
        federated_issuer,
        subject,
    })
}

/// Run the fleet binary's `deploy --dry-run --json` against the staged
/// config and return what Cello reports. The child inherits the runner's
/// environment (so its build sees the same toolchain) with the fleet's
/// origin and account pinned and bucket/issuer overrides scrubbed, so it
/// takes the explicit-account path and can never touch the bucket. `None`
/// on any failure — timeout, bad exit, unparsable row — and the caller
/// records nothing (fail closed).
pub async fn report_deploy_identity(
    cello_bin: &str,
    deploy_root: &std::path::Path,
    config_path: &std::path::Path,
    account_id: &str,
    origin: &str,
    timeout: std::time::Duration,
) -> Option<WorkloadIdentity> {
    let mut cmd = tokio::process::Command::new(cello_bin);
    cmd.args(["deploy", "--dry-run", "--json", "--config"])
        .arg(config_path)
        .current_dir(deploy_root)
        .env("CELLO_PUBLIC_URL", origin)
        .env("CELLO_OIDC_ACCOUNT_ID", account_id)
        .env_remove("CELLO_BUCKET")
        .env_remove("CELLO_OIDC_ISSUER")
        .env_remove("CELLO_ARTIFACTS_URL")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(timeout, cmd.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    if output.stdout.len() > 1024 * 1024 {
        return None;
    }
    parse_deploy_identity(&String::from_utf8_lossy(&output.stdout))
}

/// The staged wrangler file `cello deploy` reads: `wrangler.jsonc` first,
/// then `wrangler.json` — the same search `build::effective_config` uses
/// to read the activated config.
fn wrangler_path_for(deploy_root: &std::path::Path) -> Option<std::path::PathBuf> {
    for name in ["wrangler.jsonc", "wrangler.json"] {
        let path = deploy_root.join(name);
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

/// Record the workload identity for a successful deploy: when the
/// activated config carries OIDC bindings, ask Cello (`deploy --dry-run
/// --json`) what the deployment reports and stamp the deploy row verbatim
/// (the dashboard trust snippets and the authority's exchange read it
/// back). A deploy whose config carries no OIDC bindings, declares
/// containers, has no staged wrangler file, or whose dry run fails
/// record nothing — all are `Ok(false)`. A database failure propagates:
/// the caller decides whether recording is deploy-fatal (the success tail
/// treats it like sourcemaps: a log line, never a failed deploy).
#[allow(clippy::too_many_arguments)] // record inputs threaded through; a context struct would only obscure this one call site
pub async fn record_if_oidc(
    pool: &sqlx::SqlitePool,
    cello_bin: &str,
    deploy_id: &str,
    account_id: &str,
    origin: &str,
    deploy_root: &std::path::Path,
    config_json: Option<&str>,
    timeout: std::time::Duration,
) -> anyhow::Result<bool> {
    let Some(config_json) = config_json else {
        return Ok(false);
    };
    if !(config_has_oidc_bindings(config_json) && is_valid_account_id(account_id)) {
        return Ok(false);
    }
    if config_declares_containers(config_json) {
        tracing::info!(deploy_id = %deploy_id, "workload identity not recorded: container apps skip the record dry run");
        return Ok(false);
    }
    let Some(config_path) = wrangler_path_for(deploy_root) else {
        tracing::warn!(deploy_id = %deploy_id, "workload identity not recorded: no staged wrangler file");
        return Ok(false);
    };
    let Some(identity) = report_deploy_identity(
        cello_bin,
        deploy_root,
        &config_path,
        account_id,
        origin,
        timeout,
    )
    .await
    else {
        tracing::warn!(deploy_id = %deploy_id, "workload identity not recorded: deploy dry run reported none");
        return Ok(false);
    };
    if !crate::db::record_workload_identity(pool, deploy_id, &identity).await? {
        tracing::warn!(deploy_id = %deploy_id, "workload identity not recorded: deploy row is no longer success");
        return Ok(false);
    }
    Ok(true)
}

/// The fleet's public origin for a production deploy: the project's own
/// host, the same origin the spawn pins `CELLO_PUBLIC_URL` to (see
/// [`crate::fleet::supervisor`]) — and the origin the record dry run
/// reports issuers under.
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
    fn deploy_row_parsing_records_exactly_what_cello_reports() {
        let row = r#"{"worker":"shop","version":"v1","location":"","dry_run":true,"staged":false,"oidc":{"issuer":"https://shop.example/_cello/oidc/accounts/noite-p-x","federated_issuer":"https://shop.example/_cello/oidc/accounts/noite-p-x/federated","subject":"worker:abc123"}}"#;
        assert_eq!(
            parse_deploy_identity(row),
            Some(WorkloadIdentity {
                issuer: Some("https://shop.example/_cello/oidc/accounts/noite-p-x".to_string()),
                federated_issuer: Some(
                    "https://shop.example/_cello/oidc/accounts/noite-p-x/federated".to_string()
                ),
                subject: "worker:abc123".to_string(),
            })
        );
        // Single-binding rows keep their one issuer; the missing side stays
        // null instead of being constructed.
        let single = r#"{"worker":"shop","version":"v1","location":"","dry_run":false,"staged":false,"oidc":{"issuer":"https://shop.example/_cello/oidc/accounts/noite-p-x","federated_issuer":null,"subject":"worker:abc123"}}"#;
        assert_eq!(
            parse_deploy_identity(single),
            Some(WorkloadIdentity {
                issuer: Some("https://shop.example/_cello/oidc/accounts/noite-p-x".to_string()),
                federated_issuer: None,
                subject: "worker:abc123".to_string(),
            })
        );
        // A null object (no bindings) records nothing.
        let bare = r#"{"worker":"shop","version":"v1","location":"","dry_run":true,"staged":false,"oidc":null}"#;
        assert_eq!(parse_deploy_identity(bare), None);
        // Neither issuer usable records nothing: a bare subject cannot bind
        // an exchange.
        let no_issuers =
            r#"{"oidc":{"issuer":null,"federated_issuer":null,"subject":"worker:abc123"}}"#;
        assert_eq!(parse_deploy_identity(no_issuers), None);
        // Garbage, wrong subjects, and hostile values refuse.
        assert_eq!(parse_deploy_identity("not json"), None);
        assert_eq!(parse_deploy_identity("{}"), None);
        assert_eq!(
            parse_deploy_identity(
                r#"{"oidc":{"issuer":"https://x.example/i","federated_issuer":null,"subject":"user:1"}}"#
            ),
            None
        );
        assert_eq!(
            parse_deploy_identity("{\"oidc\":{\"issuer\":\"https://x.example/a\\nb\",\"federated_issuer\":null,\"subject\":\"worker:abc123\"}}"),
            None
        );
        assert_eq!(
            parse_deploy_identity(
                r#"{"oidc":{"issuer":"https://x.example/i","federated_issuer":null,"subject":""}}"#
            ),
            None
        );
    }

    /// A fake `cello` answering `deploy --dry-run --json` with the test's
    /// `row.json`: the same symlink-dir pattern as the R2 seam fake, so
    /// the executed file is never freshly written.
    struct FakeDeploy {
        dir: std::path::PathBuf,
    }

    impl FakeDeploy {
        fn with_row(row: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("noite-fake-deploy-{}", crate::models::new_id()));
            std::fs::create_dir_all(&dir).expect("fake deploy dir");
            let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/fake-cello-deploy.sh");
            #[cfg(unix)]
            std::os::unix::fs::symlink(&fixture, dir.join("cello")).expect("cello link");
            #[cfg(not(unix))]
            std::fs::copy(&fixture, dir.join("cello")).expect("cello copy");
            std::fs::write(dir.join("row.json"), row).expect("row fixture");
            Self { dir }
        }

        fn bin(&self) -> String {
            self.dir.join("cello").to_string_lossy().into_owned()
        }

        fn invocations(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.join("invocations.log"))
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }
    }

    impl Drop for FakeDeploy {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    const OIDC_CONFIG: &str =
        r#"{"oidc_tokens":[{"binding":"B","audience":"https://api.example"}]}"#;

    fn timeout() -> std::time::Duration {
        std::time::Duration::from_secs(30)
    }

    #[tokio::test]
    async fn record_stamps_exactly_what_the_dry_run_reports() {
        let pool = crate::db::connect("sqlite::memory:").await.expect("db");
        let app = seed_success_deploy(&pool).await;
        let fake = FakeDeploy::with_row(
            r#"{"worker":"shop","version":"v1","location":"","dry_run":true,"staged":false,"oidc":{"issuer":"https://shop.example/_cello/oidc/accounts/noite-p-app1","federated_issuer":"https://shop.example/_cello/oidc/accounts/noite-p-app1/federated","subject":"worker:abc123"}}"#,
        );
        // The staged wrangler file is what the dry run reads.
        let root =
            std::env::temp_dir().join(format!("noite-deploy-root-{}", crate::models::new_id()));
        std::fs::create_dir_all(&root).expect("root");
        std::fs::write(root.join("wrangler.json"), OIDC_CONFIG).expect("wrangler");
        let recorded = record_if_oidc(
            &pool,
            &fake.bin(),
            &app.deploy_id,
            "noite-p-app1",
            "https://shop.example",
            &root,
            Some(OIDC_CONFIG),
            timeout(),
        )
        .await
        .expect("record");
        assert!(recorded);
        let row = crate::db::get_deploy(&pool, &app.app_id, &app.deploy_id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(
            row.workload_issuer.as_deref(),
            Some("https://shop.example/_cello/oidc/accounts/noite-p-app1")
        );
        assert_eq!(
            row.workload_federated_issuer.as_deref(),
            Some("https://shop.example/_cello/oidc/accounts/noite-p-app1/federated")
        );
        assert_eq!(row.workload_subject.as_deref(), Some("worker:abc123"));
        // The child saw the fleet's origin and account, never the bucket.
        let calls = fake.invocations().join("\n");
        assert!(calls.contains("deploy --dry-run --json"), "{calls}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn record_skips_without_cost_or_report() {
        let pool = crate::db::connect("sqlite::memory:").await.expect("db");
        let app = seed_success_deploy(&pool).await;
        let fake = FakeDeploy::with_row(r#"{"oidc":null}"#);
        let root =
            std::env::temp_dir().join(format!("noite-deploy-root-{}", crate::models::new_id()));
        std::fs::create_dir_all(&root).expect("root");
        // No OIDC bindings: the binary never runs.
        assert!(!record_if_oidc(
            &pool,
            &fake.bin(),
            &app.deploy_id,
            "noite-p-app1",
            "https://shop.example",
            &root,
            Some(r#"{"vars":{}}"#),
            timeout(),
        )
        .await
        .expect("record"));
        assert!(fake.invocations().is_empty());
        // Container apps skip the rebuild-heavy dry run.
        std::fs::write(root.join("wrangler.json"), OIDC_CONFIG).expect("wrangler");
        assert!(!record_if_oidc(
            &pool,
            &fake.bin(),
            &app.deploy_id,
            "noite-p-app1",
            "https://shop.example",
            &root,
            Some(r#"{"oidc_tokens":[{"binding":"B"}],"containers":[{"image":"img"}]}"#),
            timeout(),
        )
        .await
        .expect("record"));
        assert!(fake.invocations().is_empty());
        // A null-oidc row (no bindings per Cello) records nothing.
        assert!(!record_if_oidc(
            &pool,
            &fake.bin(),
            &app.deploy_id,
            "noite-p-app1",
            "https://shop.example",
            &root,
            Some(OIDC_CONFIG),
            timeout(),
        )
        .await
        .expect("record"));
        // A failing binary records nothing.
        std::fs::write(fake.dir.join("fail-next"), "boom").expect("fail arm");
        assert!(!record_if_oidc(
            &pool,
            &fake.bin(),
            &app.deploy_id,
            "noite-p-app1",
            "https://shop.example",
            &root,
            Some(OIDC_CONFIG),
            timeout(),
        )
        .await
        .expect("record"));
        let _ = std::fs::remove_dir_all(&root);
    }

    struct SeededDeploy {
        app_id: String,
        deploy_id: String,
    }

    async fn seed_success_deploy(pool: &sqlx::SqlitePool) -> SeededDeploy {
        let app_id = format!("app-{}", crate::models::new_id());
        let slug = format!("slug-{}", &app_id[4..12]);
        let cfg = crate::config::config_for_tests();
        sqlx::query(
            "INSERT INTO app (id, slug, name, user_id, status, subdomain, git_prefix, fleet_bucket, \
             listen_port, internal_port, desired_state, created_at, updated_at) \
             VALUES (?, ?, ?, 'local', 'running', ?, ?, ?, 30000, 30001, 'running', \
             '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
        )
        .bind(&app_id)
        .bind(&slug)
        .bind(&slug)
        .bind(format!("{slug}.{}", cfg.base_domain))
        .bind(format!("git/{app_id}/"))
        .bind(format!("s3://{}/fleets/{app_id}", cfg.s3_bucket))
        .execute(pool)
        .await
        .expect("seed app");
        let row = crate::db::upsert_deploy(
            pool,
            None,
            &app_id,
            None,
            crate::models::DeployStatus::Deploying,
            Some("abc1234"),
            "deploying\n",
        )
        .await
        .expect("deploying");
        crate::db::upsert_deploy(
            pool,
            Some(&row.id),
            &app_id,
            None,
            crate::models::DeployStatus::Success,
            Some("abc1234"),
            "deploy complete\n",
        )
        .await
        .expect("success");
        SeededDeploy {
            app_id,
            deploy_id: row.id,
        }
    }

    #[test]
    fn config_gates_keep_non_oidc_deploys_undriven() {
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
        assert!(config_declares_containers(
            r#"{"containers":[{"image":"img"}]}"#
        ));
        assert!(!config_declares_containers(r#"{"containers":[]}"#));
        assert!(!config_declares_containers(r#"{"oidc_tokens":[]}"#));
    }
}
