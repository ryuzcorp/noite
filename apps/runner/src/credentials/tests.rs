//! Lifecycle tests with an injectable provider (no store, no network).
//!
//! A `FakeProvider` records mints and revokes in memory, so every lifecycle
//! rule is observable: create mints once, rename/delete/environment revoke at
//! the provider, and fleet env carries the scoped key — never root.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;

use super::{
    cached_operator_token, decrypt, delete_app_operator_tokens, delete_environment,
    delete_operator_token, encrypt, ensure, ensure_operator_token_row, fleet_credentials,
    mint_operator_token, operator_token, orphan_sweep, orphan_sweep_due, prefix_policy,
    release_transfer_scratch, revoke_app, sweep, tenant_process_credentials,
    transfer_scratch_credentials, AppCredentials, CredentialProvider, Credentials, MintedKey,
    ProviderSetting, Scope, StoreAccess,
};
use crate::config::{config_for_tests, Config, Tenancy, TransferScratch};
use crate::credentials::master_key::MasterKey;
use crate::db;

#[derive(Debug, Default)]
struct FakeState {
    minted: Vec<(String, String)>,
    revoked: Vec<String>,
    fail_mint: bool,
    fail_revoke: bool,
    fail_list: bool,
    extra_listed: Vec<String>,
    foreign_listed: Vec<String>,
    mint_entered: Option<Arc<tokio::sync::Notify>>,
    mint_release: Option<Arc<tokio::sync::Notify>>,
    list_entered: Option<Arc<tokio::sync::Notify>>,
    list_release: Option<Arc<tokio::sync::Notify>>,
    next: u64,
}

#[derive(Clone, Debug)]
struct FakeProvider {
    state: Arc<Mutex<FakeState>>,
}

impl FakeProvider {
    fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(FakeState::default())),
        }
    }

    fn mint_count(&self) -> usize {
        self.state.lock().expect("fake lock").minted.len()
    }

    fn minted(&self) -> Vec<(String, String)> {
        self.state.lock().expect("fake lock").minted.clone()
    }

    fn revoked(&self) -> Vec<String> {
        self.state.lock().expect("fake lock").revoked.clone()
    }
}

impl CredentialProvider for FakeProvider {
    fn name(&self) -> &'static str {
        "fake"
    }

    fn install_tag(&self) -> &str {
        "fake-tag"
    }

    fn mint<'a>(
        &'a self,
        bucket: &'a str,
        prefix: &'a str,
    ) -> BoxFuture<'a, anyhow::Result<MintedKey>> {
        Box::pin(async move {
            let gates = {
                let mut state = self.state.lock().expect("fake lock");
                if state.fail_mint {
                    return Err(anyhow::anyhow!("mint refused"));
                }
                state.next += 1;
                let n = state.next;
                state.minted.push((bucket.to_string(), prefix.to_string()));
                let key = MintedKey {
                    handle: format!("user-{n}"),
                    access_key: format!("AK-{n}-{prefix}"),
                    secret_key: format!("SK-{n}"),
                    session_token: None,
                };
                (state.mint_entered.clone(), state.mint_release.clone(), key)
            };
            if let Some(entered) = gates.0 {
                entered.notify_one();
            }
            if let Some(release) = gates.1 {
                release.notified().await;
            }
            Ok(gates.2)
        })
    }

    fn manages(&self, handle: &str) -> bool {
        handle.starts_with("user-")
    }

    fn list_managed<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<Vec<String>>> {
        Box::pin(async move {
            let (entered, gate) = {
                let state = self.state.lock().expect("fake lock");
                (state.list_entered.clone(), state.list_release.clone())
            };
            if let Some(entered) = entered {
                entered.notify_one();
            }
            if let Some(release) = gate {
                release.notified().await;
            }
            let state = self.state.lock().expect("fake lock");
            if state.fail_list {
                return Err(anyhow::anyhow!("list refused"));
            }
            let mut out: Vec<String> = (1..=state.next).map(|n| format!("user-{n}")).collect();
            out.extend(state.extra_listed.iter().cloned());
            out.extend(state.foreign_listed.iter().cloned());
            Ok(out)
        })
    }

    fn revoke<'a>(&'a self, handle: &'a str) -> BoxFuture<'a, anyhow::Result<()>> {
        let handle = handle.to_string();
        Box::pin(async move {
            let mut state = self.state.lock().expect("fake lock");
            if state.fail_revoke {
                return Err(anyhow::anyhow!("revoke refused"));
            }
            state.revoked.push(handle);
            Ok(())
        })
    }
}

fn test_config(provider: FakeProvider) -> (Config, FakeProvider) {
    let mut cfg = config_for_tests();
    cfg.credentials = Credentials::Scoped(Arc::new(provider.clone()));
    cfg.transfer_scratch = Some(TransferScratch {
        endpoint: cfg.s3_endpoint.clone(),
        bucket: "scratch".into(),
        prefix: "d1".into(),
        region: "us-east-1".into(),
    });
    (cfg, provider)
}

/// The test KEK root: `config_for_tests` carries a deterministic master key,
/// and every seal/open path takes it explicitly — never a bearer token.
fn test_master(cfg: &Config) -> &MasterKey {
    cfg.require_master_key().expect("test master key")
}
fn app_scope() -> Scope {
    Scope::App {
        app_id: "app-1".into(),
        slug: "shop".into(),
    }
}

fn env_scope() -> Scope {
    Scope::Environment {
        env_id: "env-1".into(),
        app_id: "app-1".into(),
        slug: "shop".into(),
        label: "preview".into(),
    }
}

async fn memory_db() -> sqlx::SqlitePool {
    let pool = crate::db::connect("sqlite::memory:")
        .await
        .expect("memory db");
    sqlx::query(include_str!("../../schema.sql"))
        .execute(&pool)
        .await
        .expect("test schema");
    // `ensure` refuses to mint for an app with no row, and now also for a
    // scope whose prefix is not the app's current one: the seeded rows name
    // exactly what the scope helpers (`app-1` / `env-1`) ask for.
    sqlx::query(
        "INSERT INTO app (id, slug, name, subdomain, git_prefix, fleet_bucket, created_at, updated_at) \
         VALUES ('app-1', 'shop', 'seed', 'shop.localhost', 'git/shop/', 's3://noite/fleets/shop', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
    )
    .execute(&pool)
    .await
    .expect("seed app row");
    sqlx::query(
        "INSERT INTO environment (id, app_id, label, kind, git_ref, fleet_bucket, created_at, updated_at) \
         VALUES ('env-1', 'app-1', 'preview', 'branch', 'refs/heads/preview', 's3://noite/envs/shop/preview', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
    )
    .execute(&pool)
    .await
    .expect("seed environment row");
    pool
}

/// Create mints once; the second call reuses the stored row without
/// touching the provider.
#[tokio::test]
async fn create_mints_once_then_reuses() {
    let pool = memory_db().await;
    let (cfg, provider) = test_config(FakeProvider::new());
    let first = ensure(&pool, &cfg, &provider, &app_scope())
        .await
        .expect("mint");
    assert_eq!(provider.mint_count(), 1);
    assert!(first.access_key.contains("fleets/shop/"));
    let second = ensure(&pool, &cfg, &provider, &app_scope())
        .await
        .expect("reuse");
    assert_eq!(provider.mint_count(), 1);
    assert_eq!(first, second);
    pool.close().await;
}

/// Fleet env carries the scoped key; the environment prefix never reaches
/// production's and the two scopes hold different keys.
#[tokio::test]
async fn fleet_and_environment_keys_are_scoped_apart() {
    let pool = memory_db().await;
    let (cfg, _) = test_config(FakeProvider::new());
    let app = fleet_credentials(&pool, &cfg, &app_scope())
        .await
        .expect("app key");
    let env = fleet_credentials(&pool, &cfg, &env_scope())
        .await
        .expect("env key");
    assert!(app.access_key.contains("fleets/shop/"));
    assert!(env.access_key.contains("envs/shop/preview/"));
    assert_ne!(app.access_key, env.access_key);
    pool.close().await;
}

/// Data-route CLI env for a preview carries the environment-scoped key,
/// never the runner root keys: even a crafted bucket argv cannot name the
/// production prefix with these credentials. Production calls carry the
/// app-scoped key instead.
#[tokio::test]
async fn data_cli_env_is_scoped_to_the_addressed_prefix() {
    let pool = memory_db().await;
    let (cfg, _) = test_config(FakeProvider::new());
    let app = db::get_app(&pool, "app-1")
        .await
        .expect("read app")
        .expect("app row");
    let env = db::get_environment(&pool, "env-1")
        .await
        .expect("read env")
        .expect("env row");
    let prod_env = crate::host::s3::cello_cli_env_scoped(
        &pool,
        &cfg,
        crate::data::storage::TargetStore {
            app: &app,
            env: None,
        },
    )
    .await
    .expect("production cli env");
    let preview_env = crate::host::s3::cello_cli_env_scoped(
        &pool,
        &cfg,
        crate::data::storage::TargetStore {
            app: &app,
            env: Some(&env),
        },
    )
    .await
    .expect("preview cli env");
    let value = |env: &[(&str, String)], name: &str| {
        env.iter()
            .find(|(key, _)| *key == name)
            .map(|(_, v)| v.clone())
            .expect("key present")
    };
    let prod_key = value(&prod_env, "AWS_ACCESS_KEY_ID");
    let preview_key = value(&preview_env, "AWS_ACCESS_KEY_ID");
    // Neither call carries the runner root keys.
    assert_ne!(prod_key, cfg.aws_access_key_id);
    assert_ne!(preview_key, cfg.aws_access_key_id);
    // The two sides hold different keys, each naming only its own prefix.
    assert_ne!(prod_key, preview_key);
    assert!(prod_key.contains("fleets/shop/"));
    assert!(preview_key.contains("envs/shop/preview/"));
    assert!(!preview_key.contains("fleets/shop/"));
    pool.close().await;
}

/// Rename (prefix moved) supersedes the row: the next call mints a fresh
/// key and the old one is revoked at the provider.
#[tokio::test]
async fn rename_mints_fresh_and_revokes_old() {
    let pool = memory_db().await;
    let (cfg, provider) = test_config(FakeProvider::new());
    let before = ensure(&pool, &cfg, &provider, &app_scope())
        .await
        .expect("mint");
    // The slug moved: the row now names the new prefix, so the stored key's
    // prefix no longer matches and the app no longer owns it.
    db::rename_app(
        &pool,
        "app-1",
        "shop",
        "store",
        "store.localhost",
        "git/store/",
        "s3://noite/fleets/store/",
    )
    .await
    .expect("row moved");
    revoke_app(&pool, &cfg, "app-1").await.expect("revoke");
    assert_eq!(provider.revoked(), vec!["user-1".to_string()]);
    let renamed = Scope::App {
        app_id: "app-1".into(),
        slug: "store".into(),
    };
    let after = ensure(&pool, &cfg, &provider, &renamed)
        .await
        .expect("re-mint");
    assert_ne!(before.access_key, after.access_key);
    assert!(after.access_key.contains("fleets/store/"));
    assert_eq!(provider.mint_count(), 2);
    pool.close().await;
}

/// Delete revokes the app's key and every environment key; the sweep
/// retries a refused store delete and succeeds on the next pass.
#[tokio::test]
async fn delete_revokes_app_and_environments_with_retry() {
    let pool = memory_db().await;
    let (cfg, provider) = test_config(FakeProvider::new());
    ensure(&pool, &cfg, &provider, &app_scope())
        .await
        .expect("app mint");
    ensure(&pool, &cfg, &provider, &env_scope())
        .await
        .expect("env mint");
    provider.state.lock().expect("fake lock").fail_revoke = true;
    revoke_app(&pool, &cfg, "app-1").await.expect("revoke");
    assert!(provider.revoked().is_empty());
    assert_eq!(sweep(&pool, &cfg).await, 2);
    provider.state.lock().expect("fake lock").fail_revoke = false;
    assert_eq!(sweep(&pool, &cfg).await, 0);
    assert_eq!(provider.revoked().len(), 2);
    pool.close().await;
}

/// Environment teardown revokes only the environment key; the app key
/// stays live.
#[tokio::test]
async fn environment_teardown_revokes_only_its_key() {
    let pool = memory_db().await;
    let (cfg, provider) = test_config(FakeProvider::new());
    ensure(&pool, &cfg, &provider, &app_scope())
        .await
        .expect("app mint");
    ensure(&pool, &cfg, &provider, &env_scope())
        .await
        .expect("env mint");
    delete_environment(&pool, &cfg, "env-1")
        .await
        .expect("revoke");
    assert_eq!(provider.revoked(), vec!["user-2".to_string()]);
    let app = fleet_credentials(&pool, &cfg, &app_scope())
        .await
        .expect("app key");
    assert!(app.access_key.contains("fleets/shop/"));
    assert_eq!(provider.mint_count(), 2);
    pool.close().await;
}

/// A recreated slug never shares a prefix with an unrevoked key: minting
/// blocks until the pending revoke lands.
#[tokio::test]
async fn recreated_slug_blocks_until_old_key_revoked() {
    let pool = memory_db().await;
    let (cfg, provider) = test_config(FakeProvider::new());
    ensure(&pool, &cfg, &provider, &app_scope())
        .await
        .expect("mint");
    db::mark_scoped_credential_revoking(&pool, "user-1")
        .await
        .expect("mark");
    provider.state.lock().expect("fake lock").fail_revoke = true;
    let blocked = ensure(&pool, &cfg, &provider, &app_scope()).await;
    assert!(
        blocked.is_err(),
        "must not mint over an unrevoked prefix key"
    );
    provider.state.lock().expect("fake lock").fail_revoke = false;
    let fresh = ensure(&pool, &cfg, &provider, &app_scope())
        .await
        .expect("mint after revoke");
    assert!(fresh.access_key.contains("fleets/shop/"));
    pool.close().await;
}

/// A row sealed under another master key is never silently re-sealed: the
/// next call fails with `NeedsReissue`, the explicit reissue path marks it
/// `revoking`, and only then does a fresh mint land (the old key is revoked
/// at the store by its plaintext handle).
#[tokio::test]
async fn rotated_master_key_needs_explicit_reissue() {
    let pool = memory_db().await;
    let (cfg, provider) = test_config(FakeProvider::new());
    ensure(&pool, &cfg, &provider, &app_scope())
        .await
        .expect("mint");
    let mut rotated = cfg.clone();
    rotated.master_key = Some(MasterKey::generate());
    let err = ensure(&pool, &rotated, &provider, &app_scope())
        .await
        .expect_err("undecryptable row must not mint");
    assert!(
        err.downcast_ref::<super::CredentialError>().is_some(),
        "typed NeedsReissue, got {err:#}"
    );
    assert_eq!(provider.mint_count(), 1, "no silent re-mint");
    let report = super::reissue_undecryptable(&pool, &rotated)
        .await
        .expect("reissue");
    assert_eq!(report.scoped_marked_revoking, 1);
    assert_eq!(report.operator_tokens_dropped, 0);
    let fresh = ensure(&pool, &rotated, &provider, &app_scope())
        .await
        .expect("re-mint after explicit reissue");
    assert!(fresh.access_key.contains("fleets/shop/"));
    assert_eq!(provider.mint_count(), 2);
    assert_eq!(provider.revoked(), vec!["user-1".to_string()]);
    pool.close().await;
}

/// The explicit reissue path leaves rows that still open untouched and
/// reports zero work.
#[tokio::test]
async fn reissue_leaves_openable_rows_alone() {
    let pool = memory_db().await;
    let (cfg, provider) = test_config(FakeProvider::new());
    ensure(&pool, &cfg, &provider, &app_scope())
        .await
        .expect("mint");
    let report = super::reissue_undecryptable(&pool, &cfg)
        .await
        .expect("reissue");
    assert_eq!(
        report,
        super::ReissueReport {
            scoped_marked_revoking: 0,
            operator_tokens_dropped: 0,
        }
    );
    pool.close().await;
}

/// A provider that hands back the root access key is refused: the write
/// path never stores root keys.
#[tokio::test]
async fn root_key_from_provider_is_refused() {
    struct RootCrook;
    impl CredentialProvider for RootCrook {
        fn name(&self) -> &'static str {
            "crook"
        }
        fn install_tag(&self) -> &str {
            "crook-tag"
        }
        fn mint<'a>(
            &'a self,
            _bucket: &'a str,
            _prefix: &'a str,
        ) -> BoxFuture<'a, anyhow::Result<MintedKey>> {
            Box::pin(async move {
                Ok(MintedKey {
                    handle: "root".into(),
                    access_key: "key".into(),
                    secret_key: "secret".into(),
                    session_token: None,
                })
            })
        }
        fn revoke<'a>(&'a self, _handle: &'a str) -> BoxFuture<'a, anyhow::Result<()>> {
            Box::pin(async move { Ok(()) })
        }
        fn manages(&self, _handle: &str) -> bool {
            false
        }
        fn list_managed<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<Vec<String>>> {
            Box::pin(async move { Ok(Vec::new()) })
        }
    }
    let pool = memory_db().await;
    let mut cfg = config_for_tests();
    cfg.aws_access_key_id = "key".into();
    let err = ensure(&pool, &cfg, &RootCrook, &app_scope())
        .await
        .expect_err("crook mint");
    assert!(format!("{err:#}").contains("root access key"));
    pool.close().await;
}

/// Root mode: fleets keep the root keys exactly as before; release commands
/// run only in `single` tenancy.
#[tokio::test]
async fn root_mode_keeps_root_keys_for_fleets_only_in_single() {
    let pool = memory_db().await;
    let mut single = config_for_tests();
    single.credentials = Credentials::Root {
        reason: "test".into(),
    };
    single.tenancy = Tenancy::Single;
    let fleet = fleet_credentials(&pool, &single, &app_scope())
        .await
        .expect("fleet");
    assert_eq!(fleet.access_key, "key");
    let release = tenant_process_credentials(&pool, &single, &app_scope())
        .await
        .expect("release")
        .expect("single allows root");
    assert_eq!(release.access_key, "key");
    let mut multi = single.clone();
    multi.tenancy = Tenancy::Multi;
    let fleet = fleet_credentials(&pool, &multi, &app_scope())
        .await
        .expect("fleet");
    assert_eq!(fleet.access_key, "key");
    assert!(
        tenant_process_credentials(&pool, &multi, &app_scope())
            .await
            .expect("release")
            .is_none(),
        "multi release runs only with scoped keys"
    );
    // Cloud refuses the root keys where it matters: boot rejects the
    // provider, and a fleet spawn on an install that got past boot still
    // gets no root key.
    let mut cloud = single.clone();
    cloud.tenancy = Tenancy::Cloud;
    let error = fleet_credentials(&pool, &cloud, &app_scope())
        .await
        .expect_err("cloud never hands a fleet the root keys");
    assert!(
        format!("{error:#}").contains("NOITE_TENANCY=cloud"),
        "the refusal names cloud: {error:#}"
    );
    assert!(
        tenant_process_credentials(&pool, &cloud, &app_scope())
            .await
            .expect("release")
            .is_none(),
        "cloud release runs only with scoped keys"
    );
    pool.close().await;
}

/// The platform scope is fenced in both directions: it mints keys over
/// `platform/` only, no tenant scope can name that prefix, and cloud hands
/// the platform node a scoped key through the same refusing path as fleets
/// (root keys never reach it either).
#[tokio::test]
async fn platform_scope_is_fenced_from_tenant_prefixes() {
    // Prefixes: platform owns `platform/`, tenants live under `fleets/` and
    // `envs/`. The trailing `/` keeps `fleets/a/` off `fleets/ab/`, and no
    // tenant prefix can name `platform/` (it is not under their roots).
    assert_eq!(Scope::Platform.prefix(), "platform/");
    assert_eq!(app_scope().prefix(), "fleets/shop/");
    assert_eq!(env_scope().prefix(), "envs/shop/preview/");
    for tenant in [app_scope().prefix(), env_scope().prefix()] {
        assert!(
            !Scope::Platform.prefix().starts_with(&tenant),
            "platform/ must not sit under a tenant prefix"
        );
        assert!(
            !tenant.starts_with(Scope::Platform.prefix().as_str()),
            "a tenant prefix must not sit under platform/"
        );
    }
    // The minted IAM policies are disjoint: the platform policy's object
    // ARN and listing condition name `platform/` only, the tenant policy's
    // name the tenant prefix only.
    let platform = prefix_policy("noite", &Scope::Platform.prefix());
    let tenant = prefix_policy("noite", &app_scope().prefix());
    assert!(platform.contains("noite/platform/*"), "{platform}");
    assert!(!platform.contains("fleets/"), "{platform}");
    assert!(tenant.contains("noite/fleets/shop/*"), "{tenant}");
    assert!(!tenant.contains("platform/"), "{tenant}");
    // The platform node goes through the same path as a fleet: root keys
    // in cloud are refused for it too.
    let pool = memory_db().await;
    let mut cfg = config_for_tests();
    cfg.credentials = Credentials::Root {
        reason: "test".into(),
    };
    cfg.tenancy = Tenancy::Cloud;
    let error = fleet_credentials(&pool, &cfg, &Scope::Platform)
        .await
        .expect_err("cloud never hands the platform node the root keys");
    assert!(
        format!("{error:#}").contains("NOITE_TENANCY=cloud"),
        "the refusal names cloud: {error:#}"
    );
    pool.close().await;
}

/// An orphan — at the store but in no `scoped_credential` row — is revoked.
#[tokio::test]
async fn orphan_without_a_row_is_revoked() {
    let pool = memory_db().await;
    let (cfg, provider) = test_config(FakeProvider::new());
    provider
        .state
        .lock()
        .expect("fake lock")
        .extra_listed
        .push("user-9".into());
    let report = orphan_sweep(&pool, &cfg).await;
    assert!(
        report.error.is_none(),
        "unexpected sweep error: {:?}",
        report.error
    );
    assert_eq!(report.listed, 1);
    assert_eq!(report.revoked, 1);
    assert_eq!(provider.revoked(), vec!["user-9".to_string()]);
    pool.close().await;
}

/// Keys with a row — live or still awaiting their store delete — are kept.
#[tokio::test]
async fn keys_with_rows_are_kept() {
    let pool = memory_db().await;
    let (cfg, provider) = test_config(FakeProvider::new());
    ensure(&pool, &cfg, &provider, &app_scope())
        .await
        .expect("mint");
    let report = orphan_sweep(&pool, &cfg).await;
    assert!(
        report.error.is_none(),
        "unexpected sweep error: {:?}",
        report.error
    );
    assert_eq!(report.revoked, 0);
    assert!(provider.revoked().is_empty());
    db::mark_scoped_credential_revoking(&pool, "user-1")
        .await
        .expect("mark");
    let report = orphan_sweep(&pool, &cfg).await;
    assert_eq!(report.revoked, 0);
    assert!(provider.revoked().is_empty());
    pool.close().await;
}

/// A foreign principal — no row and outside the runner's naming scheme —
/// is never touched, even though the listing returned it.
#[tokio::test]
async fn foreign_principals_are_never_touched() {
    let pool = memory_db().await;
    let (cfg, provider) = test_config(FakeProvider::new());
    provider
        .state
        .lock()
        .expect("fake lock")
        .foreign_listed
        .push("operator-root-key".into());
    let report = orphan_sweep(&pool, &cfg).await;
    assert!(
        report.error.is_none(),
        "unexpected sweep error: {:?}",
        report.error
    );
    assert_eq!(report.revoked, 0);
    assert!(provider.revoked().is_empty());
    pool.close().await;
}

/// A store listing failure revokes nothing: the sweep is fail-safe.
#[tokio::test]
async fn listing_failure_revokes_nothing() {
    let pool = memory_db().await;
    let (cfg, provider) = test_config(FakeProvider::new());
    {
        let mut state = provider.state.lock().expect("fake lock");
        state.fail_list = true;
        state.extra_listed.push("user-9".into());
    }
    let report = orphan_sweep(&pool, &cfg).await;
    assert!(report.error.is_some(), "the list failure must surface");
    assert_eq!(report.revoked, 0);
    assert!(provider.revoked().is_empty());
    pool.close().await;
}

#[tokio::test]
async fn transfer_scratch_key_is_exact_reused_and_released() {
    let (cfg, provider) = test_config(FakeProvider::new());
    let pool = memory_db().await;
    let scope = "transfer:app-1:d1-abc";
    let prefix = "d1/d1-verify/d1-abc/";

    let key = transfer_scratch_credentials(&pool, &cfg, "app-1", scope, "scratch", prefix)
        .await
        .expect("mint transfer key");
    assert_eq!(key.access_key, "AK-1-d1/d1-verify/d1-abc/");
    assert_eq!(
        provider.minted(),
        vec![("scratch".to_string(), prefix.to_string())],
        "the child key is minted for the dedicated bucket and exact operation prefix"
    );
    let row = db::live_scoped_credential(&pool, scope)
        .await
        .unwrap()
        .expect("recorded before use");
    assert_eq!(row.app_id, "app-1");
    assert_eq!(row.prefix, prefix);

    // A retry reuses the recorded key instead of minting another.
    let again = transfer_scratch_credentials(&pool, &cfg, "app-1", scope, "scratch", prefix)
        .await
        .expect("reuse transfer key");
    assert_eq!(again.access_key, key.access_key);
    assert_eq!(provider.mint_count(), 1);

    // A live operation key is not revoked by a sweep.
    assert_eq!(sweep(&pool, &cfg).await, 0);
    assert!(provider.revoked().is_empty());

    release_transfer_scratch(&pool, &cfg, scope)
        .await
        .expect("release transfer key");
    assert_eq!(provider.revoked(), vec!["user-1".to_string()]);
    assert!(
        db::live_scoped_credential(&pool, scope)
            .await
            .unwrap()
            .is_none(),
        "the row is gone after the store delete"
    );
    pool.close().await;
}

#[tokio::test]
async fn expired_transfer_cleanup_markers_are_reclaimed_not_permanent() {
    let pool = memory_db().await;
    let scope = "transfer:app-1:d1-abc";

    assert!(
        db::claim_transfer_cleanup(&pool, scope).await.unwrap(),
        "the first cleanup owns the marker"
    );
    assert!(
        !db::claim_transfer_cleanup(&pool, scope).await.unwrap(),
        "a fresh marker is not stolen"
    );
    assert!(db::transfer_cleanup_claimed(&pool, scope).await.unwrap());

    // A crash leaves the marker behind. Age it past the cleanup lease: it no
    // longer owns reuse and the next sweep/attempt takes it over.
    sqlx::query(
        "UPDATE transfer_scratch_cleanup SET claimed_at = datetime('now', '-2 hours') \
         WHERE scope = ?",
    )
    .bind(scope)
    .execute(&pool)
    .await
    .unwrap();
    assert!(
        !db::transfer_cleanup_claimed(&pool, scope).await.unwrap(),
        "an expired marker no longer blocks a retry"
    );
    assert!(
        db::claim_transfer_cleanup(&pool, scope).await.unwrap(),
        "an expired marker is taken over"
    );
    assert!(db::transfer_cleanup_claimed(&pool, scope).await.unwrap());
    db::release_transfer_cleanup(&pool, scope).await.unwrap();

    // The sweep also drops expired residue whose credential row is already
    // gone, so markers cannot accumulate.
    sqlx::query(
        "INSERT INTO transfer_scratch_cleanup (scope, claimed_at) \
         VALUES ('transfer:app-1:d1-dead', datetime('now', '-2 hours'))",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(db::reap_stale_transfer_cleanups(&pool).await.unwrap(), 1);
    assert!(
        !db::transfer_cleanup_claimed(&pool, "transfer:app-1:d1-dead")
            .await
            .unwrap()
    );
    pool.close().await;
}

#[tokio::test]
async fn stale_transfer_scratch_rows_refresh_on_reuse() {
    let (cfg, provider) = test_config(FakeProvider::new());
    let pool = memory_db().await;
    let old_scope = "transfer:app-1:d1-old";
    let live_scope = "transfer:app-1:d1-live";
    let old_prefix = "d1/d1-verify/d1-old/";
    let live_prefix = "d1/d1-verify/d1-live/";
    transfer_scratch_credentials(&pool, &cfg, "app-1", old_scope, "scratch", old_prefix)
        .await
        .expect("old key");
    transfer_scratch_credentials(&pool, &cfg, "app-1", live_scope, "scratch", live_prefix)
        .await
        .expect("live key");
    sqlx::query(
        "UPDATE scoped_credential SET updated_at = datetime('now', '-2 hours') WHERE scope = ?",
    )
    .bind(old_scope)
    .execute(&pool)
    .await
    .unwrap();

    let stale = db::stale_live_transfer_credentials(&pool, 3600)
        .await
        .unwrap();
    assert_eq!(stale.len(), 1, "only the aged transfer row is stale");
    assert_eq!(stale[0].scope, old_scope);

    // A retry adopts the old row at the durable owner check and refreshes its
    // lease before any sweep can revoke it.
    transfer_scratch_credentials(&pool, &cfg, "app-1", old_scope, "scratch", old_prefix)
        .await
        .expect("reused old key");
    assert_eq!(provider.mint_count(), 2);
    assert!(
        db::stale_live_transfer_credentials(&pool, 3600)
            .await
            .unwrap()
            .is_empty(),
        "the reused lease is no longer stale"
    );
    assert!(
        !db::mark_transfer_revoking_if_stale(&pool, old_scope, 3600)
            .await
            .unwrap(),
        "a sweep arriving after reuse cannot mark it revoking"
    );
    assert!(provider.revoked().is_empty());
    assert!(
        db::live_scoped_credential(&pool, live_scope)
            .await
            .unwrap()
            .is_some(),
        "a younger live operation keeps its key"
    );
    pool.close().await;
}

#[tokio::test]
async fn transfer_revocation_routes_by_scratch_store_and_keeps_a_mismatch() {
    let (mut cfg, provider) = test_config(FakeProvider::new());
    let pool = memory_db().await;
    let scope = "transfer:app-1:d1-revoke";
    let prefix = "d1/d1-verify/d1-revoke/";
    transfer_scratch_credentials(&pool, &cfg, "app-1", scope, "scratch", prefix)
        .await
        .expect("mint");
    db::mark_scoped_credential_revoking(&pool, "user-1")
        .await
        .expect("mark revoking");

    // A configured scratch store that no longer matches the durable row is
    // preserved (and retried), never dropped as a foreign tenant key.
    cfg.transfer_scratch.as_mut().unwrap().bucket = "other".into();
    assert_eq!(sweep(&pool, &cfg).await, 1);
    assert!(provider.revoked().is_empty());
    assert_eq!(
        db::revoking_scoped_credentials(&pool).await.unwrap().len(),
        1,
        "the cleanup grant row is kept"
    );

    cfg.transfer_scratch.as_mut().unwrap().bucket = "scratch".into();
    assert_eq!(sweep(&pool, &cfg).await, 0);
    assert_eq!(provider.revoked(), vec!["user-1".to_string()]);
    assert!(db::revoking_scoped_credentials(&pool)
        .await
        .unwrap()
        .is_empty());
    pool.close().await;
}

#[tokio::test]
async fn transfer_scratch_refuses_a_changed_prefix_without_revoking_the_live_row() {
    let (mut cfg, provider) = test_config(FakeProvider::new());
    let pool = memory_db().await;
    let scope = "transfer:app-1:d1-shared";
    let old_prefix = "d1/d1-verify/d1-shared/";
    transfer_scratch_credentials(&pool, &cfg, "app-1", scope, "scratch", old_prefix)
        .await
        .expect("first key");

    // A changed scratch prefix must not mark or revoke the row that still
    // names the old bytes; the same-key mint refuses instead.
    cfg.transfer_scratch.as_mut().unwrap().prefix = "other".into();
    let new_prefix = "other/d1-verify/d1-shared/";
    let error = transfer_scratch_credentials(&pool, &cfg, "app-1", scope, "scratch", new_prefix)
        .await
        .expect_err("drift is not a replacement");
    assert!(
        format!("{error:#}").contains("operation prefix does not match today's exact derivation"),
        "{error:#}"
    );
    let row = db::scoped_credential(&pool, scope)
        .await
        .unwrap()
        .expect("the old row is kept");
    assert_eq!(row.prefix, old_prefix);
    assert_eq!(row.state, db::ScopedCredentialState::Live);
    assert!(provider.revoked().is_empty());
    assert_eq!(provider.mint_count(), 1);

    let error = release_transfer_scratch(&pool, &cfg, scope)
        .await
        .expect_err("release must wait for the prior config");
    assert!(
        format!("{error:#}").contains("operation prefix does not match today's exact derivation"),
        "{error:#}"
    );
    assert_eq!(
        db::scoped_credential(&pool, scope)
            .await
            .unwrap()
            .unwrap()
            .state,
        db::ScopedCredentialState::Live,
        "a failed identity check never marks the row revoking"
    );
    assert!(provider.revoked().is_empty());

    cfg.transfer_scratch.as_mut().unwrap().prefix = "d1".into();
    release_transfer_scratch(&pool, &cfg, scope)
        .await
        .expect("restored config releases");
    assert_eq!(provider.revoked(), vec!["user-1".to_string()]);
    assert!(db::scoped_credential(&pool, scope).await.unwrap().is_none());
    pool.close().await;
}

#[tokio::test]
async fn transfer_scratch_identity_keeps_endpoint_and_store_drift() {
    let (mut cfg, provider) = test_config(FakeProvider::new());
    let pool = memory_db().await;
    let scope = "transfer:app-1:d1-drift";
    let prefix = "d1/d1-verify/d1-drift/";
    transfer_scratch_credentials(&pool, &cfg, "app-1", scope, "scratch", prefix)
        .await
        .expect("mint");

    // The scratch endpoint must still be the scoped provider's endpoint.
    cfg.transfer_scratch.as_mut().unwrap().endpoint = "https://other.example".into();
    let error = release_transfer_scratch(&pool, &cfg, scope)
        .await
        .expect_err("endpoint drift");
    assert!(
        format!("{error:#}").contains("does not match the scoped provider's endpoint"),
        "{error:#}"
    );
    assert_eq!(
        db::scoped_credential(&pool, scope)
            .await
            .unwrap()
            .unwrap()
            .state,
        db::ScopedCredentialState::Live
    );
    cfg.transfer_scratch.as_mut().unwrap().endpoint = cfg.s3_endpoint.clone();

    // The provider/store identity includes the configured endpoint, so a
    // real endpoint change keeps the row (and its bytes) for the old config.
    cfg.s3_endpoint_as_configured = "http://other.example:9000".into();
    let error = release_transfer_scratch(&pool, &cfg, scope)
        .await
        .expect_err("store drift");
    assert!(
        format!("{error:#}").contains("different provider, endpoint or bucket"),
        "{error:#}"
    );
    assert_eq!(
        db::scoped_credential(&pool, scope)
            .await
            .unwrap()
            .unwrap()
            .state,
        db::ScopedCredentialState::Live
    );
    assert!(provider.revoked().is_empty());

    cfg.s3_endpoint_as_configured = "http://rustfs:9000".into();
    release_transfer_scratch(&pool, &cfg, scope)
        .await
        .expect("restored store releases");
    assert_eq!(provider.revoked(), vec!["user-1".to_string()]);
    pool.close().await;
}

#[tokio::test]
async fn transfer_scratch_release_retries_a_prior_revoking_row_after_restore() {
    let (mut cfg, provider) = test_config(FakeProvider::new());
    let pool = memory_db().await;
    let scope = "transfer:app-1:d1-revoking";
    let prefix = "d1/d1-verify/d1-revoking/";
    transfer_scratch_credentials(&pool, &cfg, "app-1", scope, "scratch", prefix)
        .await
        .expect("mint");
    db::mark_scoped_credential_revoking(&pool, "user-1")
        .await
        .unwrap();

    cfg.transfer_scratch.as_mut().unwrap().prefix = "other".into();
    let error = release_transfer_scratch(&pool, &cfg, scope)
        .await
        .expect_err("a drifting retry keeps the revoking row");
    assert!(
        format!("{error:#}").contains("operation prefix does not match today's exact derivation"),
        "{error:#}"
    );
    assert_eq!(
        db::scoped_credential(&pool, scope)
            .await
            .unwrap()
            .unwrap()
            .state,
        db::ScopedCredentialState::Revoking
    );
    assert!(provider.revoked().is_empty());

    cfg.transfer_scratch.as_mut().unwrap().prefix = "d1".into();
    release_transfer_scratch(&pool, &cfg, scope)
        .await
        .expect("restored config retries the revoke");
    assert_eq!(provider.revoked(), vec!["user-1".to_string()]);
    assert!(db::scoped_credential(&pool, scope).await.unwrap().is_none());
    pool.close().await;
}

#[tokio::test]
async fn transfer_scratch_mint_waits_for_a_prior_revoking_row() {
    let (cfg, provider) = test_config(FakeProvider::new());
    let pool = memory_db().await;
    let scope = "transfer:app-1:d1-pending";
    let prefix = "d1/d1-verify/d1-pending/";
    transfer_scratch_credentials(&pool, &cfg, "app-1", scope, "scratch", prefix)
        .await
        .expect("mint");
    db::mark_scoped_credential_revoking(&pool, "user-1")
        .await
        .unwrap();
    let error = transfer_scratch_credentials(&pool, &cfg, "app-1", scope, "scratch", prefix)
        .await
        .expect_err("a prior revoke cannot be replaced by a second key");
    assert!(format!("{error:#}").contains("still revoking"), "{error:#}");
    assert_eq!(provider.mint_count(), 1, "no second key was minted");
    assert!(provider.revoked().is_empty());
    release_transfer_scratch(&pool, &cfg, scope)
        .await
        .expect("the release retries the revoke");
    assert_eq!(provider.revoked(), vec!["user-1".to_string()]);
    pool.close().await;
}

#[tokio::test]
async fn stale_sweep_keeps_a_changed_prefix_key() {
    let (mut cfg, provider) = test_config(FakeProvider::new());
    let pool = memory_db().await;
    let scope = "transfer:app-1:d1-stale";
    let prefix = "d1/d1-verify/d1-stale/";
    transfer_scratch_credentials(&pool, &cfg, "app-1", scope, "scratch", prefix)
        .await
        .expect("mint");
    sqlx::query(
        "UPDATE scoped_credential SET updated_at = datetime('now', '-2 hours') WHERE scope = ?",
    )
    .bind(scope)
    .execute(&pool)
    .await
    .unwrap();

    cfg.transfer_scratch.as_mut().unwrap().prefix = "other".into();
    assert_eq!(sweep(&pool, &cfg).await, 0);
    assert!(provider.revoked().is_empty(), "the old key is kept");
    assert!(db::scoped_credential(&pool, scope).await.unwrap().is_some());

    cfg.transfer_scratch.as_mut().unwrap().prefix = "d1".into();
    release_transfer_scratch(&pool, &cfg, scope)
        .await
        .expect("restored config releases");
    assert_eq!(provider.revoked(), vec!["user-1".to_string()]);
    assert!(db::scoped_credential(&pool, scope).await.unwrap().is_none());
    pool.close().await;
}

/// A mint racing the sweep is not revoked: the sweep lists without the
/// mutation lock, then fences each candidate (lock, row re-check, revoke).
/// The per-key fence keeps the race guarantee — an uncommitted mint either
/// finishes first (its row is present at the re-check) or the sweep ran
/// first (the handle was never listed). The gates force the losing
/// interleaving: the sweep lists while the mint still holds the lock with
/// no row committed.
#[tokio::test]
async fn mint_racing_the_sweep_is_not_revoked() {
    let pool = memory_db().await;
    let (cfg, provider) = test_config(FakeProvider::new());
    let entered = Arc::new(tokio::sync::Notify::new());
    let mint_release = Arc::new(tokio::sync::Notify::new());
    let list_release = Arc::new(tokio::sync::Notify::new());
    {
        let mut state = provider.state.lock().expect("fake lock");
        state.mint_entered = Some(entered.clone());
        state.mint_release = Some(mint_release.clone());
        state.list_release = Some(list_release.clone());
    }
    let (mint_pool, sweep_pool) = (pool.clone(), pool.clone());
    let (mint_cfg, sweep_cfg) = (cfg.clone(), cfg.clone());

    let minting = tokio::spawn(async move {
        fleet_credentials(&mint_pool, &mint_cfg, &app_scope())
            .await
            .expect("mint")
    });
    entered.notified().await;
    let sweeping = tokio::spawn(async move { orphan_sweep(&sweep_pool, &sweep_cfg).await });
    list_release.notify_one();
    mint_release.notify_one();
    let (minted, report) = tokio::join!(minting, sweeping);
    let minted = minted.expect("mint task");
    let report = report.expect("sweep task");
    assert!(minted.access_key.contains("fleets/shop/"));
    assert!(
        report.error.is_none(),
        "unexpected sweep error: {:?}",
        report.error
    );
    assert!(
        provider.revoked().is_empty(),
        "the racing mint was revoked: {:?}",
        provider.revoked()
    );
    assert!(db::live_scoped_credential(&pool, "app:app-1")
        .await
        .expect("read")
        .is_some());
    pool.close().await;
}

/// The sweep never holds the mutation lock across network I/O: with the
/// listing gated open, a mint attempted mid-list still completes. Before the
/// per-key fence the sweep held `MUTATE` for the whole pass, so the mint
/// blocked behind the listing and this timed out.
#[tokio::test]
async fn sweep_lists_without_holding_the_mint_lock() {
    let pool = memory_db().await;
    let (cfg, provider) = test_config(FakeProvider::new());
    let list_entered = Arc::new(tokio::sync::Notify::new());
    let list_release = Arc::new(tokio::sync::Notify::new());
    {
        let mut state = provider.state.lock().expect("fake lock");
        state.list_entered = Some(list_entered.clone());
        state.list_release = Some(list_release.clone());
    }
    let (sweep_pool, mint_pool) = (pool.clone(), pool.clone());
    let (sweep_cfg, mint_cfg) = (cfg.clone(), cfg.clone());
    let sweeping = tokio::spawn(async move { orphan_sweep(&sweep_pool, &sweep_cfg).await });
    // The sweep is inside the gated listing before the mint is attempted.
    list_entered.notified().await;
    let minted = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        fleet_credentials(&mint_pool, &mint_cfg, &app_scope()),
    )
    .await
    .expect("a mint attempted mid-list completes instead of stalling behind the sweep")
    .expect("mint");
    assert!(minted.access_key.contains("fleets/shop/"));
    list_release.notify_one();
    let report = sweeping.await.expect("sweep task");
    assert!(
        report.error.is_none(),
        "unexpected sweep error: {:?}",
        report.error
    );
    assert!(
        provider.revoked().is_empty(),
        "the mint committed before the re-check, so nothing revokes: {:?}",
        provider.revoked()
    );
    pool.close().await;
}

/// The install tag is a short, stable, non-secret hash of the configured
/// store: deterministic, 8 hex chars, and different across endpoints,
/// buckets and regions.
#[test]
fn install_tag_is_stable_short_and_store_bound() {
    let tag = super::install_tag("https://s3.us-east-1.amazonaws.com/", "noite", "us-east-1");
    assert_eq!(
        tag,
        super::install_tag("https://s3.us-east-1.amazonaws.com", "noite", "us-east-1")
    );
    assert_eq!(tag.len(), 8, "{tag}");
    assert!(
        tag.bytes().all(|b| b.is_ascii_hexdigit()),
        "hex for IAM paths, user names and policy names: {tag}"
    );
    assert_ne!(
        tag,
        super::install_tag("https://s3.us-east-1.amazonaws.com", "other", "us-east-1")
    );
    assert_ne!(
        tag,
        super::install_tag("http://rustfs:9000", "noite", "us-east-1")
    );
    assert_ne!(
        tag,
        super::install_tag("https://s3.us-east-1.amazonaws.com", "noite", "eu-west-1")
    );
}

/// One store spelled differently in config is one install: surrounding
/// whitespace, case, a trailing slash and the scheme's default port never
/// re-tag it (a re-tag would leak every rowless key as foreign). A real
/// port, scheme or host change still does.
#[test]
fn install_tag_ignores_spelling_but_not_the_store() {
    let tag = super::install_tag("https://s3.us-east-1.amazonaws.com", "noite", "us-east-1");
    for (endpoint, bucket, region) in [
        (
            " https://S3.us-east-1.amazonaws.com/ ",
            " noite ",
            " US-EAST-1 ",
        ),
        (
            "https://s3.us-east-1.amazonaws.com:443",
            "noite",
            "us-east-1",
        ),
        (
            "https://s3.us-east-1.amazonaws.com:443/",
            "noite",
            "us-east-1",
        ),
    ] {
        assert_eq!(
            tag,
            super::install_tag(endpoint, bucket, region),
            "{endpoint:?} {bucket:?} {region:?}"
        );
    }
    let plain = super::install_tag("http://rustfs", "noite", "us-east-1");
    assert_eq!(
        plain,
        super::install_tag("http://rustfs:80", "noite", "us-east-1")
    );
    assert_ne!(
        plain,
        super::install_tag("http://rustfs:9000", "noite", "us-east-1")
    );
    assert_ne!(
        plain,
        super::install_tag("https://rustfs", "noite", "us-east-1")
    );
}

/// `/ready` echoes store status text: the recorded error is bounded so one
/// hostile or verbose reply cannot bloat the status object.
#[test]
fn sweep_error_is_truncated_for_ready() {
    let short = "list-users: HTTP 403 denied";
    assert_eq!(super::truncate_sweep_error(short), short);
    let long = "x".repeat(1000);
    let truncated = super::truncate_sweep_error(&long);
    assert!(truncated.len() <= 304, "bounded: {}", truncated.len());
    assert!(truncated.ends_with('…'), "marks the cut: {truncated:?}");
    assert!(truncated.starts_with(&long[..super::MAX_SWEEP_ERROR_LEN - 4]));
}

/// The orphan pass runs at boot and then every ten minutes by the injected
/// clock — no sleeps, just instants.
#[test]
fn orphan_sweep_runs_at_boot_then_every_ten_minutes() {
    use std::time::{Duration, Instant};
    let interval = Duration::from_secs(10 * 60);
    let boot = Instant::now();
    assert!(orphan_sweep_due(None, boot, interval));
    assert!(!orphan_sweep_due(Some(boot), boot, interval));
    assert!(!orphan_sweep_due(
        Some(boot),
        boot + Duration::from_secs(9 * 60 + 59),
        interval
    ));
    assert!(orphan_sweep_due(
        Some(boot),
        boot + Duration::from_secs(10 * 60),
        interval
    ));
}

/// The shared policy reaches exactly one prefix: objects under it, a
/// `prefix`-conditioned list, and the location call — no bucket-wide
/// listing, no bucket HEAD.
#[test]
fn prefix_policy_scopes_to_one_prefix() {
    let policy: serde_json::Value =
        serde_json::from_str(&prefix_policy("noite", "fleets/shop/")).expect("valid json");
    let statements = policy["Statement"].as_array().expect("statements");
    assert_eq!(statements.len(), 3);
    let by_sid: HashMap<&str, &serde_json::Value> = statements
        .iter()
        .map(|s| (s["Sid"].as_str().expect("sid"), s))
        .collect();
    let objects = &by_sid["PrefixObjects"];
    assert_eq!(objects["Effect"], "Allow");
    assert_eq!(
        objects["Resource"],
        serde_json::json!(["arn:aws:s3:::noite/fleets/shop/*"])
    );
    let actions: Vec<&str> = objects["Action"]
        .as_array()
        .expect("actions")
        .iter()
        .map(|a| a.as_str().expect("action"))
        .collect();
    assert!(
        !actions.contains(&"s3:ListBucket"),
        "listing is conditioned, not object-scoped"
    );
    let list = &by_sid["PrefixList"];
    assert_eq!(
        list["Condition"]["StringLike"]["s3:prefix"],
        serde_json::json!(["fleets/shop/*"])
    );
    assert_eq!(list["Resource"], serde_json::json!(["arn:aws:s3:::noite"]));
    assert!(by_sid.contains_key("BucketLocation"));
    // Multipart uploads complete under the prefix: the object-level complete
    // call and the bucket-level in-progress listing (under the same prefix
    // condition, so other apps' uploads stay hidden).
    let list_actions: Vec<&str> = list["Action"]
        .as_array()
        .expect("actions")
        .iter()
        .map(|a| a.as_str().expect("action"))
        .collect();
    assert!(actions.contains(&"s3:CompleteMultipartUpload"));
    assert!(list_actions.contains(&"s3:ListBucketMultipartUploads"));
    // The neighbour's prefix and the environment cross-prefix appear nowhere.
    let text = serde_json::to_string(&policy).expect("json");
    assert!(!text.contains("other"));
    assert!(!text.contains("envs/"));
}

/// Secrets never reach logs: `Debug` redacts them on both credential types.
#[test]
fn debug_redacts_secrets() {
    let creds = AppCredentials {
        access_key: "AK".into(),
        secret_key: "TOPSECRET".into(),
        session_token: Some("SESSIONSECRET".into()),
    };
    let minted = MintedKey {
        handle: "user-1".into(),
        access_key: "AK".into(),
        secret_key: "TOPSECRET".into(),
        session_token: Some("SESSIONSECRET".into()),
    };
    for rendered in [format!("{creds:?}"), format!("{minted:?}")] {
        assert!(!rendered.contains("TOPSECRET"), "{rendered}");
        assert!(!rendered.contains("SESSIONSECRET"), "{rendered}");
        assert!(rendered.contains("[redacted]"), "{rendered}");
    }
    assert!(
        format!("{creds:?}").contains("AK"),
        "access key stays visible"
    );
}

/// Encrypted rows round-trip and bind to their scope and table; a row copied
/// onto another scope, another table context, or another key refuses to open.
#[test]
fn credential_rows_round_trip_and_bind_to_their_scope() {
    let master = MasterKey::generate();
    let other = MasterKey::generate();
    let ctx = super::SCOPED_CTX;
    let (nonce, ct) = encrypt(&master, ctx, "app:a", "secret").expect("encrypt");
    assert_eq!(
        decrypt(&master, ctx, "app:a", &nonce, &ct).expect("decrypt"),
        "secret"
    );
    assert!(decrypt(&master, ctx, "app:b", &nonce, &ct).is_err());
    assert!(decrypt(&master, super::OPERATOR_CTX, "app:a", &nonce, &ct).is_err());
    assert!(decrypt(&other, ctx, "app:a", &nonce, &ct).is_err());
    let (nonce2, _) = encrypt(&master, ctx, "app:a", "secret").expect("encrypt");
    assert_ne!(nonce, nonce2);
}

/// `NOITE_CREDENTIAL_PROVIDER` parsing: unset is auto, unknown is a boot
/// problem that keeps the safe default.
#[test]
fn provider_setting_parses_with_problems() {
    let mut problems = Vec::new();
    assert_eq!(
        ProviderSetting::parse(None, &mut problems),
        ProviderSetting::Auto
    );
    assert_eq!(
        ProviderSetting::parse(Some(""), &mut problems),
        ProviderSetting::Auto
    );
    assert_eq!(
        ProviderSetting::parse(Some("minio"), &mut problems),
        ProviderSetting::Minio
    );
    assert_eq!(
        ProviderSetting::parse(Some("rustfs"), &mut problems),
        ProviderSetting::Rustfs
    );
    assert_eq!(
        ProviderSetting::parse(Some("aws"), &mut problems),
        ProviderSetting::Aws
    );
    assert_eq!(
        ProviderSetting::parse(Some("r2"), &mut problems),
        ProviderSetting::R2
    );
    assert_eq!(
        ProviderSetting::parse(Some("bogus"), &mut problems),
        ProviderSetting::Auto
    );
    assert_eq!(problems.len(), 1);
    assert!(problems[0].contains("NOITE_CREDENTIAL_PROVIDER"));
}

/// Auto-resolution without Cloudflare inputs: the bundled endpoint is
/// scoped, R2 and AWS stay root with the operator action in the reason,
/// anything else waits for the boot probe.
#[test]
fn auto_resolution_matrix() {
    let store = StoreAccess {
        endpoint: "http://rustfs:9000".into(),
        identity_endpoint: "http://rustfs:9000".into(),
        region: "us-east-1".into(),
        access_key: "a".into(),
        secret_key: "b".into(),
    };
    let summary = Credentials::configure(ProviderSetting::Auto, &store, "noite").summary();
    assert_eq!(summary, "scoped (rustfs)");
    let mut r2 = store.clone();
    r2.endpoint = "https://abc.r2.cloudflarestorage.com".into();
    let summary = Credentials::configure(ProviderSetting::Auto, &r2, "noite").summary();
    assert!(
        summary.starts_with("root ("),
        "R2 has no scoped keys: {summary}"
    );
    let mut aws = store.clone();
    aws.endpoint = "https://s3.us-east-1.amazonaws.com".into();
    let summary = Credentials::configure(ProviderSetting::Auto, &aws, "noite").summary();
    assert!(
        summary.contains("NOITE_CREDENTIAL_PROVIDER=aws"),
        "{summary}"
    );
    let mut other = store.clone();
    other.endpoint = "http://minio.internal:9000".into();
    assert_eq!(
        Credentials::configure(ProviderSetting::Auto, &other, "noite").summary(),
        "undetected"
    );
    assert_eq!(
        Credentials::configure(ProviderSetting::Root, &other, "noite").summary(),
        "root (NOITE_CREDENTIAL_PROVIDER=root)"
    );
    assert!(Credentials::configure(ProviderSetting::Minio, &other, "noite").is_scoped());
    assert!(Credentials::configure(ProviderSetting::Aws, &other, "noite").is_scoped());
    assert_eq!(
        Credentials::configure(ProviderSetting::Minio, &store, "noite").summary(),
        "scoped (minio)",
        "explicit minio wins even on the bundled endpoint"
    );
    assert_eq!(
        Credentials::configure(ProviderSetting::Rustfs, &other, "noite").summary(),
        "scoped (rustfs)",
        "explicit rustfs resolves on any endpoint, no probe needed"
    );
}

/// R2 resolution: explicit `r2` — and `auto` on an R2 endpoint — pick the
/// temporary-credentials provider when the Cloudflare inputs are present,
/// and fail safe to root (with the operator action in the reason) when they
/// are not. Port of the Outer hostile-16 wiring half: parent keys never
/// reach a fleet once the provider resolves.
#[test]
fn r2_resolution_prefers_scoped_temp_credentials() {
    use super::{R2TempConfig, R2TempMinter};
    let store = StoreAccess {
        endpoint: "https://abc.r2.cloudflarestorage.com".into(),
        identity_endpoint: "https://abc.r2.cloudflarestorage.com".into(),
        region: "auto".into(),
        access_key: "parent".into(),
        secret_key: "shh".into(),
    };
    let ttl = std::time::Duration::from_secs(604_800);
    let config = || R2TempConfig {
        api_base: super::R2_DEFAULT_API_BASE.to_string(),
        account_id: "acct".to_string(),
        api_token: "tok".to_string(),
        bucket: "noite".to_string(),
        jurisdiction: None,
        parent_access_key_id: "parent".to_string(),
        ttl,
        refresh_after: R2TempMinter::refresh_after(ttl),
    };
    assert_eq!(
        Credentials::configure_with_r2(ProviderSetting::R2, &store, "noite", Some(config()))
            .summary(),
        "scoped (r2)"
    );
    assert_eq!(
        Credentials::configure_with_r2(ProviderSetting::Auto, &store, "noite", Some(config()))
            .summary(),
        "scoped (r2)",
        "auto on an R2 endpoint with Cloudflare inputs mints temp credentials"
    );
    for summary in [
        Credentials::configure_with_r2(ProviderSetting::R2, &store, "noite", None).summary(),
        Credentials::configure_with_r2(ProviderSetting::Auto, &store, "noite", None).summary(),
    ] {
        assert!(
            summary.starts_with("root ("),
            "unconfigured R2 stays root, never silently scoped: {summary}"
        );
    }
    // The legacy no-config path is unchanged.
    let summary = Credentials::configure(ProviderSetting::Auto, &store, "noite").summary();
    assert!(
        summary.starts_with("root ("),
        "R2 without Cloudflare inputs has no scoped keys: {summary}"
    );
}

/// The health body is what identifies a RustFS: the pinned image answers
/// `{"service":"rustfs-endpoint",…}` on `/minio/health/live` (recorded
/// below); MinIO answers the same path with `{}`. Anything else is not a
/// RustFS — identification fails safe into the admin probe.
#[test]
fn rustfs_health_body_identifies_rustfs() {
    // Recorded from the pinned image: `curl $RUSTFS/minio/health/live`.
    let recorded = br#"{"service":"rustfs-endpoint","status":"ok","timestamp":"2026-11-17T06:01:07Z[Etc/Unknown]","version":"1.0.5"}"#;
    assert!(super::is_rustfs_health_body(recorded));
    assert!(super::is_rustfs_health_body(
        br#"{"service":"RustFS-Endpoint","status":"ok"}"#
    ));
    for unmarked in [
        &b"{}"[..],
        b"not json",
        b"",
        br#"{"service":"minio"}"#,
        br#"{"service":42}"#,
    ] {
        assert!(!super::is_rustfs_health_body(unmarked), "{unmarked:?}");
    }
}

/// A stub store answering per path: the health endpoint with `health_body`
/// and every admin path with `admin_status`.
async fn routing_stub(
    health_body: &'static str,
    admin_status: u16,
) -> (tokio::task::JoinHandle<()>, String) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stub");
    let addr = listener.local_addr().expect("stub addr");
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let line = req.lines().next().unwrap_or_default().to_string();
                let (status, body): (u16, Vec<u8>) = if line.contains("/minio/health/live") {
                    (200, health_body.as_bytes().to_vec())
                } else {
                    (admin_status, b"<Error><Code>Denied</Code></Error>".to_vec())
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(&body).await;
            });
        }
    });
    (handle, format!("http://127.0.0.1:{}", addr.port()))
}

fn detect_store(endpoint: &str) -> StoreAccess {
    StoreAccess {
        endpoint: endpoint.into(),
        identity_endpoint: endpoint.into(),
        region: "us-east-1".into(),
        access_key: "a".into(),
        secret_key: "b".into(),
    }
}

/// Fail-before: a RustFS behind any other hostname used to resolve to the
/// MinIO provider, whose fleet-key policy RustFS 1.0.x rejects
/// (`s3:CompleteMultipartUpload`) — every tenant deploy failed. The health
/// endpoint now identifies it before the admin probe runs, so even a store
/// answering the admin API gets the RustFS policy.
#[tokio::test]
async fn detect_prefers_rustfs_policy_when_health_claims_rustfs() {
    let (_handle, endpoint) = routing_stub(
        r#"{"service":"rustfs-endpoint","status":"ok","version":"1.0.5"}"#,
        200,
    )
    .await;
    let creds = super::detect(&detect_store(&endpoint), "noite")
        .await
        .expect("detect");
    assert_eq!(creds.summary(), "scoped (rustfs)");
}

/// Unknown identity keeps the previous behaviour: the MinIO admin probe
/// decides, and a store without it stays on root keys with the reason.
#[tokio::test]
async fn detect_falls_back_when_identity_unknown() {
    let (_handle, endpoint) = routing_stub("{}", 404).await;
    let creds = super::detect(&detect_store(&endpoint), "noite")
        .await
        .expect("detect");
    let summary = creds.summary();
    assert!(summary.starts_with("root ("), "{summary}");
    assert!(summary.contains("no MinIO admin API"), "{summary}");
}

/// A stub answering the health path with a crafted raw response (`head`
/// plus `body` bytes), every admin path with `admin_status`.
async fn raw_health_stub(
    head: String,
    body: Vec<u8>,
    admin_status: u16,
) -> (tokio::task::JoinHandle<()>, String) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stub");
    let addr = listener.local_addr().expect("stub addr");
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let (head, body) = (head.clone(), body.clone());
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let line = req.lines().next().unwrap_or_default().to_string();
                if line.contains("/minio/health/live") {
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                } else {
                    let denied = b"<Error><Code>Denied</Code></Error>";
                    let resp = format!(
                        "HTTP/1.1 {admin_status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        denied.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.write_all(denied).await;
                }
            });
        }
    });
    (handle, format!("http://127.0.0.1:{}", addr.port()))
}

/// A health body past the cap is not evidence, however it is framed: a
/// declared `content-length` over the cap rejects before reading, and a
/// chunked stream stops once the accumulated bytes pass it. Either way
/// detection returns false and the boot probe decides.
#[tokio::test]
async fn detect_rejects_health_body_over_cap() {
    // Declared length over the cap: rejected before a byte is read (the
    // server closes after a short body, which the client never waits for).
    let (_handle, endpoint) = raw_health_stub(
        "HTTP/1.1 200 OK\r\ncontent-length: 100000\r\nconnection: close\r\n\r\n".into(),
        br#"{"service":"rustfs-endpoint"}"#.to_vec(),
        404,
    )
    .await;
    let summary = super::detect(&detect_store(&endpoint), "noite")
        .await
        .expect("detect")
        .summary();
    assert!(summary.starts_with("root ("), "{summary}");
    assert!(summary.contains("no MinIO admin API"), "{summary}");
}

#[tokio::test]
async fn detect_stops_chunked_health_stream_over_cap() {
    // Chunked with no declared length: the read stops past the cap, long
    // before the stream ends.
    let mut stream = Vec::new();
    for _ in 0..20 {
        let chunk = vec![b'x'; 4096];
        stream.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
        stream.extend_from_slice(&chunk);
        stream.extend_from_slice(b"\r\n");
    }
    stream.extend_from_slice(b"0\r\n\r\n");
    let (_handle, endpoint) = raw_health_stub(
        "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n".into(),
        stream,
        404,
    )
    .await;
    let summary = super::detect(&detect_store(&endpoint), "noite")
        .await
        .expect("detect")
        .summary();
    assert!(summary.starts_with("root ("), "{summary}");
    assert!(summary.contains("no MinIO admin API"), "{summary}");
}

/// Signed S3 call with an arbitrary key pair (proves enforcement, not
/// just minting): PUT/GET bodies are small, LIST is one page. Returns the
/// status, body, and the ETag / version-id response headers multipart
/// and versioning assertions need.
async fn s3(
    client: &reqwest::Client,
    endpoint: &str,
    keys: (&str, &str),
    method: &str,
    path_qs: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, String, Option<String>, Option<String>) {
    use sha2::{Digest, Sha256};
    let (path, qs) = path_qs.split_once('?').unwrap_or((path_qs, ""));
    // SigV4 signs `name=` for valueless subresources (`?uploads`,
    // `?versioning`): the raw form signs a different string than the
    // store verifies. Normalize before signing and sending.
    let qs: String = {
        let mut parts: Vec<&str> = qs.split('&').filter(|p| !p.is_empty()).collect();
        parts.sort_unstable();
        parts
            .iter()
            .map(|p| {
                if p.contains('=') {
                    (*p).to_string()
                } else {
                    format!("{p}=")
                }
            })
            .collect::<Vec<_>>()
            .join("&")
    };
    let path_qs = if qs.is_empty() {
        path.to_string()
    } else {
        format!("{path}?{qs}")
    };
    let payload_hash = super::hex_encode(Sha256::digest(body).as_slice());
    let (amz_date, date_stamp) = super::sigv4_now();
    let url = reqwest::Url::parse(endpoint).expect("endpoint");
    let host = match url.port() {
        Some(port) => format!("{}:{port}", url.host_str().expect("host")),
        None => url.host_str().expect("host").to_string(),
    };
    let auth = super::SigV4 {
        method,
        uri: path,
        query: qs.as_str(),
        host: &host,
        region: "us-east-1",
        service: "s3",
        access_key: keys.0,
        secret_key: keys.1,
        payload_hash: &payload_hash,
        amz_date: &amz_date,
        date_stamp: &date_stamp,
    }
    .authorization();
    let mut req = client
        .request(
            method.parse().expect("method"),
            format!("{endpoint}{path_qs}"),
        )
        .header("x-amz-date", amz_date)
        .header("x-amz-content-sha256", payload_hash)
        .header("authorization", auth);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let resp = req.body(body.to_vec()).send().await.expect("s3 call");
    let status = resp.status().as_u16();
    let etag = resp
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let version = resp
        .headers()
        .get("x-amz-version-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let text = resp.text().await.unwrap_or_default();
    (status, text, etag, version)
}

fn tag(text: &str, name: &str) -> Option<String> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&close)?;
    Some(text[start..start + end].to_string())
}

/// `auto` identifies a real RustFS behind a non-`rustfs` hostname, and the
/// detected provider mints a key the store enforces: the BYO-S3 path end
/// to end (detect → mint → scoped write/read → revoke). Gated like the
/// other real-rustfs tests; skips when the endpoint is the bundled one,
/// which never reaches `detect`.
#[tokio::test]
async fn detect_scopes_real_rustfs_on_any_endpoint() {
    let Some(endpoint) = std::env::var("NOITE_TEST_RUSTFS_ENDPOINT")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skip: NOITE_TEST_RUSTFS_ENDPOINT unset (CI provides the rustfs service)");
        return;
    };
    if endpoint.trim_end_matches('/') == super::BUNDLED_ENDPOINT {
        eprintln!("skip: the bundled endpoint never reaches detect; run against a BYO hostname");
        return;
    }
    let (root_access, root_secret) = match std::env::var("NOITE_TEST_RUSTFS_KEYS").ok() {
        Some(pair) => {
            let (a, s) = pair
                .split_once(':')
                .expect("NOITE_TEST_RUSTFS_KEYS is access:secret");
            (a.to_string(), s.to_string())
        }
        None => (
            "noiteaccess".to_string(),
            "noitesecretnoitesecretnoite12".to_string(),
        ),
    };
    let store = StoreAccess {
        endpoint: endpoint.clone(),
        identity_endpoint: endpoint.clone(),
        region: "us-east-1".into(),
        access_key: root_access.clone(),
        secret_key: root_secret.clone(),
    };
    // A non-bundled endpoint leaves `auto` to the boot probe …
    assert_eq!(
        Credentials::configure(ProviderSetting::Auto, &store, "noite").summary(),
        "undetected"
    );
    // … which identifies the RustFS by evidence, not hostname.
    let creds = super::detect(&store, "noite").await.expect("detect");
    assert_eq!(creds.summary(), "scoped (rustfs)");
    let Credentials::Scoped(provider) = creds else {
        panic!("detect resolved scoped");
    };
    assert_eq!(provider.name(), "rustfs");
    // The detected provider mints a key that reaches only its own prefix.
    let bucket = format!("noite-detect-test-{}", std::process::id());
    let client = reqwest::Client::new();
    let (status, ..) = s3(
        &client,
        &endpoint,
        (&root_access, &root_secret),
        "PUT",
        &format!("/{bucket}"),
        &[],
        b"",
    )
    .await;
    assert!((200..300).contains(&status), "mkbucket: {status}");
    let minted = provider.mint(&bucket, "fleets/probe/").await.expect("mint");
    let (status, body, ..) = s3(
        &client,
        &endpoint,
        (&minted.access_key, &minted.secret_key),
        "PUT",
        &format!("/{bucket}/fleets/probe/a.txt"),
        &[],
        b"hi",
    )
    .await;
    assert_eq!(status, 200, "detected key writes its own prefix: {body}");
    let (status, body, ..) = s3(
        &client,
        &endpoint,
        (&minted.access_key, &minted.secret_key),
        "GET",
        &format!("/{bucket}/fleets/probe/a.txt"),
        &[],
        b"",
    )
    .await;
    assert_eq!(
        (status, body.as_str()),
        (200, "hi"),
        "detected key reads it back"
    );
    let (status, ..) = s3(
        &client,
        &endpoint,
        (&minted.access_key, &minted.secret_key),
        "PUT",
        &format!("/{bucket}/fleets/other/e.txt"),
        &[],
        b"hi",
    )
    .await;
    assert_eq!(status, 403, "detected key cannot write another prefix");
    provider.revoke(&minted.handle).await.expect("revoke");
    let (status, ..) = s3(
        &client,
        &endpoint,
        (&root_access, &root_secret),
        "DELETE",
        &format!("/{bucket}/fleets/probe/a.txt"),
        &[],
        b"",
    )
    .await;
    assert!(
        (200..300).contains(&status) || status == 404,
        "cleanup object: {status}"
    );
    let (status, ..) = s3(
        &client,
        &endpoint,
        (&root_access, &root_secret),
        "DELETE",
        &format!("/{bucket}"),
        &[],
        b"",
    )
    .await;
    assert!((200..300).contains(&status), "cleanup bucket: {status}");
}

/// The store really enforces the minted key: against the pinned RustFS
/// image a scoped key reads and writes its own prefix and is refused
/// another app's prefix and the environment/production cross-prefixes.
/// Runs only with `NOITE_TEST_RUSTFS_ENDPOINT` (a rustfs whose root keys are
/// `NOITE_TEST_RUSTFS_KEYS=access:secret`, defaulting to the compose dev
/// pair): CI's `rust` job provides it as a service container, so a missing
/// endpoint skips instead of failing a laptop run.
#[tokio::test]
async fn scoped_key_enforced_by_rustfs() {
    let Some(endpoint) = std::env::var("NOITE_TEST_RUSTFS_ENDPOINT")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skip: NOITE_TEST_RUSTFS_ENDPOINT unset (CI provides the rustfs service)");
        return;
    };
    let (root_access, root_secret) = match std::env::var("NOITE_TEST_RUSTFS_KEYS").ok() {
        Some(pair) => {
            let (a, s) = pair
                .split_once(':')
                .expect("NOITE_TEST_RUSTFS_KEYS is access:secret");
            (a.to_string(), s.to_string())
        }
        None => (
            "noiteaccess".to_string(),
            "noitesecretnoitesecretnoite12".to_string(),
        ),
    };
    let store = StoreAccess {
        endpoint: endpoint.clone(),
        identity_endpoint: endpoint.clone(),
        region: "us-east-1".into(),
        access_key: root_access.clone(),
        secret_key: root_secret.clone(),
    };
    let client = reqwest::Client::new();
    let bucket = format!("noite-scope-test-{}", std::process::id());
    let (status, ..) = s3(
        &client,
        &endpoint,
        (&root_access, &root_secret),
        "PUT",
        &format!("/{bucket}"),
        &[],
        b"",
    )
    .await;
    assert!((200..300).contains(&status), "mkbucket: {status}");
    let provider = super::MinioAdmin::rustfs(store, &bucket);
    let minted = provider.mint(&bucket, "fleets/shop/").await.expect("mint");
    let (access, secret) = (minted.access_key.clone(), minted.secret_key.clone());
    // Its own prefix: write, read, list.
    let (status, ..) = s3(
        &client,
        &endpoint,
        (&access, &secret),
        "PUT",
        &format!("/{bucket}/fleets/shop/a.txt"),
        &[],
        b"hi",
    )
    .await;
    assert_eq!(status, 200, "scoped key writes its own prefix");
    let (status, body, ..) = s3(
        &client,
        &endpoint,
        (&access, &secret),
        "GET",
        &format!("/{bucket}/fleets/shop/a.txt"),
        &[],
        b"",
    )
    .await;
    assert_eq!(
        (status, body.as_str()),
        (200, "hi"),
        "scoped key reads its own prefix"
    );
    let (status, ..) = s3(
        &client,
        &endpoint,
        (&access, &secret),
        "GET",
        &format!("/{bucket}/?list-type=2&prefix=fleets%2Fshop%2F"),
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 200, "scoped key lists its own prefix");
    // Another app, the environment prefix and the bucket root: refused.
    let (status, ..) = s3(
        &client,
        &endpoint,
        (&access, &secret),
        "PUT",
        &format!("/{bucket}/fleets/other/e.txt"),
        &[],
        b"hi",
    )
    .await;
    assert_eq!(status, 403, "scoped key cannot write another app");
    let (status, ..) = s3(
        &client,
        &endpoint,
        (&access, &secret),
        "GET",
        &format!("/{bucket}/envs/shop/preview/d.txt"),
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 403, "app key cannot read the environment prefix");
    let (status, ..) = s3(
        &client,
        &endpoint,
        (&access, &secret),
        "GET",
        &format!("/{bucket}/?list-type=2&delimiter=%2F"),
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 403, "scoped key cannot list the bucket root");
    // The trailing slash is the boundary: `fleets/shop` without it, and the
    // neighbour prefix under a delimiter, are both refused.
    let (status, ..) = s3(
        &client,
        &endpoint,
        (&access, &secret),
        "GET",
        &format!("/{bucket}/?list-type=2&prefix=fleets%2Fshop"),
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 403, "prefix without trailing slash is refused");
    let (status, ..) = s3(
        &client,
        &endpoint,
        (&access, &secret),
        "GET",
        &format!("/{bucket}/?delimiter=%2F&list-type=2&prefix=fleets%2Fother%2F"),
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 403, "neighbour prefix under a delimiter is refused");
    // Copying from outside the prefix is refused even though the destination
    // is inside it.
    let (status, ..) = s3(
        &client,
        &endpoint,
        (&access, &secret),
        "PUT",
        &format!("/{bucket}/fleets/shop/copied.txt"),
        &[(
            "x-amz-copy-source",
            &format!("/{bucket}/fleets/other/secret.txt"),
        )],
        b"",
    )
    .await;
    assert_eq!(status, 403, "copy from outside the prefix is refused");
    // Versioned reads and deletes outside the prefix are refused. The runner
    // enables bucket versioning, so version ids exist here.
    let (status, ..) = s3(
        &client,
        &endpoint,
        (&root_access, &root_secret),
        "PUT",
        &format!("/{bucket}?versioning"),
        &[],
        br#"<VersioningConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Status>Enabled</Status></VersioningConfiguration>"#,
    )
    .await;
    assert!((200..300).contains(&status), "enable versioning: {status}");
    let (status, _, _, version) = s3(
        &client,
        &endpoint,
        (&access, &secret),
        "PUT",
        &format!("/{bucket}/fleets/shop/v.txt"),
        &[],
        b"v",
    )
    .await;
    assert_eq!(status, 200, "versioned write under the prefix");
    let version = version.expect("version id");
    for (method, path, what) in [
        (
            "GET",
            format!("/{bucket}/fleets/other/x.txt?versionId={version}"),
            "GetObjectVersion",
        ),
        (
            "GET",
            format!("/{bucket}/?prefix=fleets%2Fother%2F&versions="),
            "ListVersions",
        ),
        (
            "DELETE",
            format!("/{bucket}/fleets/other/x.txt?versionId={version}"),
            "DeleteObjectVersion",
        ),
    ] {
        let (status, ..) = s3(
            &client,
            &endpoint,
            (&access, &secret),
            method,
            &path,
            &[],
            b"",
        )
        .await;
        assert_eq!(status, 403, "{what} outside the prefix is refused");
    }
    // A multipart upload completes inside the prefix (the policy's
    // CompleteMultipartUpload + ListBucketMultipartUploadParts exist for
    // exactly this).
    let (status, body, ..) = s3(
        &client,
        &endpoint,
        (&access, &secret),
        "POST",
        &format!("/{bucket}/fleets/shop/big.bin?uploads"),
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 200, "initiate multipart upload: {body}");
    let upload = tag(&body, "UploadId").expect("upload id");
    let (status, _, etag, ..) = s3(
        &client,
        &endpoint,
        (&access, &secret),
        "PUT",
        &format!("/{bucket}/fleets/shop/big.bin?partNumber=1&uploadId={upload}"),
        &[],
        b"hello-mpu",
    )
    .await;
    assert_eq!(status, 200, "upload part");
    let etag = etag.expect("part etag");
    let complete = format!(
        "<CompleteMultipartUpload><Part><PartNumber>1</PartNumber><ETag>{etag}</ETag></Part></CompleteMultipartUpload>"
    );
    let (status, ..) = s3(
        &client,
        &endpoint,
        (&access, &secret),
        "POST",
        &format!("/{bucket}/fleets/shop/big.bin?uploadId={upload}"),
        &[],
        complete.as_bytes(),
    )
    .await;
    assert_eq!(status, 200, "complete multipart upload");
    let (status, body, ..) = s3(
        &client,
        &endpoint,
        (&access, &secret),
        "GET",
        &format!("/{bucket}/fleets/shop/big.bin"),
        &[],
        b"",
    )
    .await;
    assert_eq!(
        (status, body.as_str()),
        (200, "hello-mpu"),
        "multipart object reads back"
    );
    // Revoked: the store forgets the key entirely.
    provider.revoke(&minted.handle).await.expect("revoke");
    let (status, ..) = s3(
        &client,
        &endpoint,
        (&access, &secret),
        "GET",
        &format!("/{bucket}/fleets/shop/a.txt"),
        &[],
        b"",
    )
    .await;
    assert_ne!(status, 200, "revoked key is refused");
    // Tidy the bucket; the provider rows are the caller's business.
    for key in [
        "fleets/shop/a.txt",
        "fleets/shop/v.txt",
        "fleets/shop/big.bin",
    ] {
        let (status, ..) = s3(
            &client,
            &endpoint,
            (&root_access, &root_secret),
            "DELETE",
            &format!("/{bucket}/{key}"),
            &[],
            b"",
        )
        .await;
        assert!(
            (200..300).contains(&status) || status == 404,
            "cleanup object {key}: {status}"
        );
    }
    // Versioning is on: plain deletes leave versions and delete markers
    // behind, so remove every version of every key before dropping the bucket.
    let (status, body, ..) = s3(
        &client,
        &endpoint,
        (&root_access, &root_secret),
        "GET",
        &format!("/{bucket}/?prefix=fleets%2Fshop%2F&versions="),
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 200, "list versions: {body}");
    let mut cleaned = 0;
    for chunk in body
        .split("<Version>")
        .skip(1)
        .chain(body.split("<DeleteMarker>").skip(1))
    {
        let (Some(key), Some(version)) = (tag(chunk, "Key"), tag(chunk, "VersionId")) else {
            continue;
        };
        let (status, ..) = s3(
            &client,
            &endpoint,
            (&root_access, &root_secret),
            "DELETE",
            &format!("/{bucket}/{key}?versionId={version}"),
            &[],
            b"",
        )
        .await;
        assert!(
            (200..300).contains(&status) || status == 404,
            "delete version of {key}: {status}"
        );
        cleaned += 1;
    }
    assert!(cleaned > 0, "expected versioned objects to clean");
    let (status, ..) = s3(
        &client,
        &endpoint,
        (&root_access, &root_secret),
        "DELETE",
        &format!("/{bucket}"),
        &[],
        b"",
    )
    .await;
    assert!((200..300).contains(&status), "cleanup bucket: {status}");
}

/// A scope key no other test uses: the token cache is process-wide, so a
/// shared key would couple tests through it.
fn unique_scope(prefix: &str) -> String {
    format!("{prefix}:{}", crate::models::new_id())
}

/// Minted tokens boot the node: non-empty, no surrounding whitespace (Cello
/// refuses both), 32 random bytes in base64url.
#[test]
fn minted_tokens_are_boot_safe() {
    for _ in 0..8 {
        let token = mint_operator_token();
        assert_eq!(token.len(), 43, "32 bytes base64url, unpadded");
        assert!(
            token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
            "base64url only, no whitespace: {token:?}"
        );
        assert_ne!(mint_operator_token(), token, "mints differ");
    }
}

/// First use mints and stores; the second call reuses the row without
/// minting again, and the stored row carries ciphertext, not the token.
#[tokio::test]
async fn operator_token_mints_once_then_reuses() {
    let pool = memory_db().await;
    let cfg = config_for_tests();
    let scope = unique_scope("app");
    let first = operator_token(&pool, test_master(&cfg), &scope, "app-1")
        .await
        .expect("mint");
    let second = operator_token(&pool, test_master(&cfg), &scope, "app-1")
        .await
        .expect("reuse");
    assert_eq!(first, second, "the row is stable across calls");
    let (nonce, ciphertext) = db::get_operator_token(&pool, &scope)
        .await
        .expect("read row")
        .expect("row stored");
    assert_eq!(nonce.len(), 12, "96-bit GCM nonce");
    assert!(
        !ciphertext.is_empty() && ciphertext != first.as_bytes(),
        "the bucket snapshot must not carry the token"
    );
    pool.close().await;
}

/// App, environment and control scopes hold different tokens.
#[tokio::test]
async fn operator_tokens_differ_per_scope() {
    let pool = memory_db().await;
    let cfg = config_for_tests();
    let app = unique_scope("app");
    let env = unique_scope("env");
    let control = unique_scope("control");
    let a = operator_token(&pool, test_master(&cfg), &app, "app-1")
        .await
        .expect("app token");
    let e = operator_token(&pool, test_master(&cfg), &env, "app-1")
        .await
        .expect("env token");
    let c = operator_token(&pool, test_master(&cfg), &control, "_control")
        .await
        .expect("control token");
    assert_ne!(a, e);
    assert_ne!(a, c);
    assert_ne!(e, c);
    pool.close().await;
}

/// A token row sealed under another master key fails with `NeedsReissue`
/// instead of replacing itself; the explicit reissue path drops the row and
/// the next call mints fresh under the loaded key. Driven past the cache, as
/// a restarted runner reads it.
#[tokio::test]
async fn undecryptable_row_needs_explicit_reissue() {
    let pool = memory_db().await;
    let cfg = config_for_tests();
    let scope = unique_scope("app");
    let before = operator_token(&pool, test_master(&cfg), &scope, "app-1")
        .await
        .expect("mint");
    let mut rotated = cfg.clone();
    rotated.master_key = Some(MasterKey::generate());
    super::forget_operator_token(&scope);
    let err = ensure_operator_token_row(&pool, test_master(&rotated), &scope, "app-1")
        .await
        .expect_err("undecryptable row must not mint");
    assert!(
        err.downcast_ref::<super::CredentialError>().is_some(),
        "typed NeedsReissue, got {err:#}"
    );
    let report = super::reissue_undecryptable(&pool, &rotated)
        .await
        .expect("reissue");
    assert_eq!(report.scoped_marked_revoking, 0);
    assert_eq!(report.operator_tokens_dropped, 1);
    let after = ensure_operator_token_row(&pool, test_master(&rotated), &scope, "app-1")
        .await
        .expect("re-mint after explicit reissue");
    assert_ne!(before, after, "reissue mints a new token");
    let (nonce, ciphertext) = db::get_operator_token(&pool, &scope)
        .await
        .expect("read row")
        .expect("row stored");
    assert_eq!(
        decrypt(
            test_master(&rotated),
            super::OPERATOR_CTX,
            &super::operator_token_aad(&scope),
            &nonce,
            &ciphertext
        )
        .expect("replacement decrypts under the loaded key"),
        after
    );
    pool.close().await;
}

/// The token AAD is namespaced away from the scoped-credential table: a
/// token row does not decrypt under the bare scope, so a row transplanted
/// across tables is unreadable.
#[tokio::test]
async fn token_row_rejects_the_scoped_credential_aad() {
    let pool = memory_db().await;
    let cfg = config_for_tests();
    let scope = unique_scope("app");
    operator_token(&pool, test_master(&cfg), &scope, "app-1")
        .await
        .expect("mint");
    let (nonce, ciphertext) = db::get_operator_token(&pool, &scope)
        .await
        .expect("read row")
        .expect("row stored");
    assert!(
        decrypt(
            test_master(&cfg),
            super::SCOPED_CTX,
            &scope,
            &nonce,
            &ciphertext
        )
        .is_err(),
        "the bare-scope AAD must not open a token row"
    );
    pool.close().await;
}

/// Deletes drop the rows and the cached copies: one environment's token,
/// then every token of the app — so a recreated slug or label mints fresh and
/// a pool-less caller can no longer present the dead token.
#[tokio::test]
async fn deletes_drop_the_token_rows_and_cache() {
    let pool = memory_db().await;
    let cfg = config_for_tests();
    let app_id = format!("app-{}", crate::models::new_id());
    let app_scope = format!("app:{app_id}");
    let env_scope = unique_scope("env");
    let app_token = operator_token(&pool, test_master(&cfg), &app_scope, &app_id)
        .await
        .expect("app token");
    let env_token = operator_token(&pool, test_master(&cfg), &env_scope, &app_id)
        .await
        .expect("env token");
    assert_eq!(cached_operator_token(&env_scope), Some(env_token.clone()));
    delete_operator_token(&pool, &env_scope)
        .await
        .expect("drop env row");
    assert!(
        db::get_operator_token(&pool, &env_scope)
            .await
            .expect("read")
            .is_none(),
        "the environment row is gone"
    );
    assert_eq!(
        cached_operator_token(&env_scope),
        None,
        "the environment token is evicted with its row"
    );
    assert_eq!(
        cached_operator_token(&app_scope),
        Some(app_token),
        "the app's cached token survives an environment delete"
    );
    assert!(
        db::get_operator_token(&pool, &app_scope)
            .await
            .expect("read")
            .is_some(),
        "the app row survives an environment delete"
    );
    delete_app_operator_tokens(&pool, &app_id)
        .await
        .expect("drop app rows");
    assert!(
        db::get_operator_token(&pool, &app_scope)
            .await
            .expect("read")
            .is_none(),
        "the app delete drops every remaining row"
    );
    assert_eq!(
        cached_operator_token(&app_scope),
        None,
        "the app delete evicts every scope of the app"
    );
    pool.close().await;
}

/// Ensuring populates the cache the pool-less callers (reload POST, DO
/// probe, CLI env) read; a scope this process never ensured misses.
#[tokio::test]
async fn ensured_token_serves_pool_less_callers() {
    let pool = memory_db().await;
    let cfg = config_for_tests();
    let scope = unique_scope("app");
    assert_eq!(cached_operator_token(&scope), None, "cold cache misses");
    let token = operator_token(&pool, test_master(&cfg), &scope, "app-1")
        .await
        .expect("mint");
    assert_eq!(cached_operator_token(&scope), Some(token));
    assert_eq!(
        cached_operator_token(&unique_scope("app")),
        None,
        "other scopes still miss"
    );
    pool.close().await;
}

/// Stripping `S3_ENDPOINT` userinfo changes only what requests use: the
/// install tag and the store id still come from the endpoint as
/// configured, so an install that carried userinfo keeps its tag and its
/// stored keys still match their store and stay revocable.
#[test]
fn stripping_endpoint_userinfo_keeps_the_store_identity() {
    let configured = "http://user:pass@rustfs:9000";
    let mut cfg = config_for_tests();
    cfg.s3_endpoint_as_configured = configured.into();
    cfg.s3_endpoint = crate::config::strip_endpoint_userinfo(configured);
    let store = StoreAccess::from_config(&cfg);
    assert_eq!(
        store.endpoint, "http://rustfs:9000",
        "requests use no userinfo"
    );
    let provider = super::MinioAdmin::minio(store, &cfg.s3_bucket);
    assert_eq!(
        provider.install_tag(),
        super::install_tag(configured, &cfg.s3_bucket, &cfg.aws_region),
        "the tag is the one the configured endpoint always produced"
    );
    assert_eq!(
        super::store_id(&cfg, &provider),
        format!("{}|{configured}|{}", provider.name(), cfg.s3_bucket),
        "stored rows keep matching their store"
    );
}

/// A row and a slug for the credential tests: `db::delete_app` needs the app
/// row it writes its purge tombstone from, and the key rows carry its id.
async fn app_row(pool: &sqlx::SqlitePool, slug: &str) -> crate::models::App {
    db::create_app(
        pool,
        &config_for_tests(),
        db::NewApp {
            name: slug,
            slug,
            user_id: "u1",
            subdomain: "unused.localhost",
            listen: 30500,
            internal: 30501,
        },
    )
    .await
    .expect("app row")
}

/// F2: the row delete marks the app's and its environments' keys `revoking` in
/// the same transaction, so an interrupted delete cannot leave a `live` key
/// behind — and a same-slug create still revokes the old key at the store
/// before it mints for the new owner's prefix.
#[tokio::test]
async fn interrupted_delete_then_recreate_revokes_the_old_key_first() {
    let pool = memory_db().await;
    let (cfg, provider) = test_config(FakeProvider::new());
    let old = app_row(&pool, "reused").await;
    let old_scope = Scope::App {
        app_id: old.id.clone(),
        slug: "reused".into(),
    };
    ensure(&pool, &cfg, &provider, &old_scope)
        .await
        .expect("old key");
    // The delete starts and then dies before the store revoke (the sweep never
    // runs): the transaction already marked the row.
    db::delete_app(&pool, &old.id).await.expect("delete row");
    assert!(
        db::live_scoped_credential(&pool, &old_scope.key())
            .await
            .expect("read")
            .is_none(),
        "the delete's transaction stops handing the key out"
    );

    // Tenant B takes the same slug while the old key still exists at the store.
    let new = app_row(&pool, "reused").await;
    let new_scope = Scope::App {
        app_id: new.id.clone(),
        slug: "reused".into(),
    };
    provider.state.lock().expect("fake lock").fail_revoke = true;
    let blocked = ensure(&pool, &cfg, &provider, &new_scope).await;
    assert!(
        blocked.is_err(),
        "no key is minted on a prefix an older key still reaches"
    );
    assert_eq!(provider.mint_count(), 1, "nothing minted over the old key");

    provider.state.lock().expect("fake lock").fail_revoke = false;
    let fresh = ensure(&pool, &cfg, &provider, &new_scope)
        .await
        .expect("mint after the revoke");
    assert!(fresh.access_key.contains("fleets/reused/"));
    assert_eq!(
        provider.revoked(),
        vec!["user-1".to_string()],
        "the old key is revoked before the new owner's is minted"
    );
    assert_eq!(provider.mint_count(), 2);
    pool.close().await;
}

/// F2: a key a delete never got to mark (a crash before the atomic mark, or a
/// database from an older build) is still `live` but its app row is gone. Minting
/// for a re-created slug revokes it first — the periodic sweep only reads
/// `revoking` rows, so nothing else would.
#[tokio::test]
async fn a_live_key_of_a_deleted_app_is_revoked_before_the_reused_prefix() {
    let pool = memory_db().await;
    let (cfg, provider) = test_config(FakeProvider::new());
    let old = app_row(&pool, "reused2").await;
    let old_scope = Scope::App {
        app_id: old.id.clone(),
        slug: "reused2".into(),
    };
    ensure(&pool, &cfg, &provider, &old_scope)
        .await
        .expect("old key");
    // The interrupted delete of the old build: the app row is gone, the key row
    // was never marked.
    sqlx::query("DELETE FROM main.app WHERE id = ?")
        .bind(&old.id)
        .execute(&pool)
        .await
        .expect("row gone");
    sqlx::query("UPDATE main.scoped_credential SET state = 'live' WHERE handle = 'user-1'")
        .execute(&pool)
        .await
        .expect("still live");

    let new = app_row(&pool, "reused2").await;
    let new_scope = Scope::App {
        app_id: new.id.clone(),
        slug: "reused2".into(),
    };
    let fresh = ensure(&pool, &cfg, &provider, &new_scope)
        .await
        .expect("mint after the orphan revoke");
    assert!(fresh.access_key.contains("fleets/reused2/"));
    assert_eq!(
        provider.revoked(),
        vec!["user-1".to_string()],
        "the orphaned live key is revoked before the new one is minted"
    );
    pool.close().await;
}

/// A rename commits the row update and only then marks the old prefix's key
/// `revoking`; a crash in between leaves the old key `live`. A new app that
/// takes that freed prefix must have it revoked before it mints its own key,
/// or the old holder could read the new owner's objects.
#[tokio::test]
async fn a_live_key_whose_app_moved_away_is_revoked_before_the_reused_prefix() {
    let pool = memory_db().await;
    let (cfg, provider) = test_config(FakeProvider::new());
    let old = app_row(&pool, "reused3").await;
    let old_scope = Scope::App {
        app_id: old.id.clone(),
        slug: "reused3".into(),
    };
    ensure(&pool, &cfg, &provider, &old_scope)
        .await
        .expect("old key");
    // The rename's row write lands; the process dies before `revoke_app`
    // marks the row. The app row still exists, so the "app is gone" shape
    // does not cover this.
    db::rename_app(
        &pool,
        &old.id,
        "reused3",
        "other",
        "other.localhost",
        "git/other/",
        "s3://noite/fleets/other/",
    )
    .await
    .expect("row moved");
    assert!(
        db::live_scoped_credential(&pool, &old_scope.key())
            .await
            .expect("read")
            .is_some(),
        "the crash left the old prefix's key live"
    );

    let new = app_row(&pool, "reused3").await;
    let new_scope = Scope::App {
        app_id: new.id.clone(),
        slug: "reused3".into(),
    };
    let fresh = ensure(&pool, &cfg, &provider, &new_scope)
        .await
        .expect("mint after the stale-prefix revoke");
    assert!(fresh.access_key.contains("fleets/reused3/"));
    assert_eq!(
        provider.revoked(),
        vec!["user-1".to_string()],
        "the key whose app moved away is revoked before the new owner mints"
    );
    pool.close().await;
}

/// A fleet spawn builds its scope from an app snapshot taken before a slug
/// rename. The app id still exists, so the existence check alone would let
/// `ensure` return or mint a key for the slug A left — which another app can
/// own by now, handing A a key into B's objects. The current rows decide.
#[tokio::test]
async fn a_scope_from_a_pre_rename_snapshot_is_refused_and_mints_nothing() {
    let pool = memory_db().await;
    let (cfg, provider) = test_config(FakeProvider::new());
    let a = app_row(&pool, "s1").await;
    let stale = Scope::App {
        app_id: a.id.clone(),
        slug: "s1".into(),
    };
    ensure(&pool, &cfg, &provider, &stale)
        .await
        .expect("A's key");
    // A's rename commits its row (a crash before `revoke_app` leaves the old
    // key live — the stale snapshot replays the scope it read before).
    db::rename_app(
        &pool,
        &a.id,
        "s1",
        "s2",
        "s2.localhost",
        "git/s2/",
        "s3://noite/fleets/s2/",
    )
    .await
    .expect("row moved");
    // B takes the slug A used to own.
    let _ = app_row(&pool, "s1").await;

    let refused = ensure(&pool, &cfg, &provider, &stale)
        .await
        .expect_err("A's stale scope no longer names A's prefix");
    assert!(
        format!("{refused:#}").contains("no longer owns"),
        "the refusal names the stale prefix, got {refused:#}"
    );
    assert_eq!(provider.mint_count(), 1, "nothing is minted for B's prefix");
    assert!(
        provider.revoked().is_empty(),
        "B's key/prefix is not touched by A's stale request"
    );

    // The rename's own revoke (what `rename_slugged` does after the row
    // write) removes the old row, so the current scope can mint.
    revoke_app(&pool, &cfg, &a.id)
        .await
        .expect("revoke after rename");

    // A's current scope still works.
    let current = Scope::App {
        app_id: a.id.clone(),
        slug: "s2".into(),
    };
    let key = ensure(&pool, &cfg, &provider, &current)
        .await
        .expect("A's current prefix mints");
    assert!(key.access_key.contains("fleets/s2/"));
    pool.close().await;
}

/// A scoped key or operator token whose *environment* row is gone (a teardown
/// that could not mark/drop it and still removed the row) is an orphan too:
/// the app row surviving must not keep the key reachable forever.
#[tokio::test]
async fn boot_reconcile_marks_an_environment_key_whose_environment_row_is_gone() {
    let pool = memory_db().await;
    let (cfg, provider) = test_config(FakeProvider::new());
    let app = app_row(&pool, "envowner").await;
    let env = db::create_environment(
        &pool,
        &cfg,
        db::NewEnvironment {
            app_id: &app.id,
            slug: "envowner",
            label: "preview",
            kind: crate::models::EnvironmentKind::Branch,
            git_ref: "refs/heads/preview",
            created_by: "u1",
            listen: 30660,
            internal: 30661,
        },
    )
    .await
    .expect("environment row");
    let scope = Scope::Environment {
        env_id: env.id.clone(),
        app_id: app.id.clone(),
        slug: "envowner".into(),
        label: "preview".into(),
    };
    ensure(&pool, &cfg, &provider, &scope)
        .await
        .expect("environment key");
    operator_token(
        &pool,
        test_master(&cfg),
        &format!("env:{}", env.id),
        &app.id,
    )
    .await
    .expect("environment token");
    // The non-strict teardown path: the row goes, the credential rows stay.
    sqlx::query("DELETE FROM main.environment WHERE id = ?")
        .bind(&env.id)
        .execute(&pool)
        .await
        .expect("drop environment row");

    let report = super::reconcile_orphans(&pool).await.expect("reconcile");

    assert_eq!(report.keys_marked, 1, "the environment key is marked");
    assert_eq!(
        report.tokens_dropped, 1,
        "the environment token row is gone"
    );
    assert!(
        db::live_scoped_credential(&pool, &scope.key())
            .await
            .expect("read")
            .is_none(),
        "the environment key is never handed out again"
    );
    assert!(db::get_operator_token(&pool, &format!("env:{}", env.id))
        .await
        .expect("read")
        .is_none());
    // The app itself is untouched.
    assert!(db::live_scoped_credential(&pool, "app:envowner")
        .await
        .expect("read")
        .is_none());
    pool.close().await;
}

/// The platform plane's sealed operator rows are owned by the always-on
/// platform node, not by an app row: the boot orphan pass must keep them
/// byte-identical, or the node the boot spawns and the router it builds
/// disagree — every push webhook 401s (and the proxy token with it) while
/// deploys degrade to the tip sweep.
#[tokio::test]
async fn boot_reconcile_keeps_platform_owned_operator_rows() {
    let pool = memory_db().await;
    let (cfg, _) = test_config(FakeProvider::new());
    let master = test_master(&cfg);
    // Exactly as the platform ensure functions own them: scope-keyed,
    // `app_id = 'platform'`.
    for scope in ["platform", "platform-webhook", "platform-proxy"] {
        super::ensure_operator_token_row(&pool, master, scope, "platform")
            .await
            .expect("platform row");
    }
    async fn platform_row(pool: &sqlx::SqlitePool, scope: &str) -> (Vec<u8>, Vec<u8>) {
        db::get_operator_token(pool, scope)
            .await
            .expect("read")
            .expect("platform row present")
    }
    let before = (
        platform_row(&pool, "platform").await,
        platform_row(&pool, "platform-webhook").await,
        platform_row(&pool, "platform-proxy").await,
    );

    let report = super::reconcile_orphans(&pool).await.expect("reconcile");

    assert_eq!(
        report.tokens_dropped, 0,
        "platform rows are owned, never orphaned"
    );
    let after = (
        platform_row(&pool, "platform").await,
        platform_row(&pool, "platform-webhook").await,
        platform_row(&pool, "platform-proxy").await,
    );
    assert_eq!(
        after, before,
        "the sweep must not re-mint platform secrets mid-boot"
    );
    pool.close().await;
}

/// A mint that finishes after the app row was deleted must not leave a live
/// key behind (the sweep reads only `revoking` rows, so nothing would ever
/// revoke it): the fenced delete and the post-mint owner check close that.
#[tokio::test]
async fn a_mint_after_the_app_row_is_gone_leaves_no_live_key() {
    let pool = memory_db().await;
    let (cfg, provider) = test_config(FakeProvider::new());
    let app = app_row(&pool, "vanished").await;
    let scope = Scope::App {
        app_id: app.id.clone(),
        slug: "vanished".into(),
    };
    db::delete_app(&pool, &app.id).await.expect("fenced delete");

    let refused = ensure(&pool, &cfg, &provider, &scope).await;

    assert!(refused.is_err(), "no key is handed out for a deleted app");
    assert!(
        db::live_scoped_credential(&pool, &scope.key())
            .await
            .expect("read")
            .is_none(),
        "no live credential row is inserted for the deleted app"
    );
    assert_eq!(
        provider.mint_count(),
        0,
        "no key is minted once the app row is gone"
    );
    pool.close().await;
}

/// F2: the boot reconcile marks orphaned `scoped_credential` rows and drops
/// orphaned `fleet_operator_token` rows (keeping the reserved `_control` one,
/// which has no app row by design), so the periodic sweep can revoke the store side.
#[tokio::test]
async fn boot_reconcile_marks_key_and_token_rows_whose_app_is_gone() {
    let pool = memory_db().await;
    let (cfg, provider) = test_config(FakeProvider::new());
    let kept = app_row(&pool, "kept").await;
    let kept_scope = Scope::App {
        app_id: kept.id.clone(),
        slug: "kept".into(),
    };
    ensure(&pool, &cfg, &provider, &kept_scope)
        .await
        .expect("kept key");
    let gone = app_row(&pool, "gone").await;
    let gone_scope = Scope::App {
        app_id: gone.id.clone(),
        slug: "gone".into(),
    };
    ensure(&pool, &cfg, &provider, &gone_scope)
        .await
        .expect("orphan key");
    // The old build's interrupted delete: the app row goes, the key row stays
    // live (the delete's atomic mark never ran).
    sqlx::query("DELETE FROM main.app WHERE id = ?")
        .bind(&gone.id)
        .execute(&pool)
        .await
        .expect("orphan the app row");
    operator_token(&pool, test_master(&cfg), "app:gone", &gone.id)
        .await
        .expect("orphan token");
    operator_token(&pool, test_master(&cfg), "env:gone-env", &gone.id)
        .await
        .expect("orphan env token");
    operator_token(&pool, test_master(&cfg), "control", "_control")
        .await
        .expect("control token");

    let report = super::reconcile_orphans(&pool).await.expect("reconcile");
    assert_eq!(
        report,
        super::OrphanRows {
            keys_marked: 1,
            tokens_dropped: 2,
            failed: 0,
        }
    );
    assert!(
        db::live_scoped_credential(&pool, &gone_scope.key())
            .await
            .expect("read")
            .is_none(),
        "the orphaned key is marked, never handed out again"
    );
    assert!(db::live_scoped_credential(&pool, &kept_scope.key())
        .await
        .expect("read")
        .is_some());
    assert!(
        db::get_operator_token(&pool, "app:gone")
            .await
            .expect("read")
            .is_none(),
        "the orphaned token row is gone"
    );
    assert!(
        db::get_operator_token(&pool, "control")
            .await
            .expect("read")
            .is_some(),
        "a scope with no app row is kept"
    );
    assert_eq!(cached_operator_token("app:gone"), None, "cache evicted");
    assert_eq!(
        sweep(&pool, &cfg).await,
        0,
        "the marked key is revoked by the sweep, not left pending"
    );
    assert_eq!(provider.revoked(), vec!["user-2".to_string()]);
    pool.close().await;
}
