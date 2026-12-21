//! Tenant env vars, minus the platform-reserved names.
//!
//! Provenance is one closed type ([`EnvSource`]) rather than free-form text:
//! `''` is an operator's row, the three markers are the runner's provisioning
//! paths, and each merge asks the type which rows it may take. A marker the
//! type does not know cannot be read at all, so a hand-edited `source` can
//! never be silently treated as a user value.

use sqlx::SqlitePool;

use super::fence::{self, WriteRefusal};
use crate::models::{now_iso, AppEnv, EnvSource};

/// Tenant env vars (CF `.dev.vars` model: local file for dev, fleet env in
/// prod). Plaintext in SQLite like the other single-operator secrets — no
/// vault. Names are validated at the API layer; values capped at 32 KiB.
///
/// `source` marks runner-provisioned rows ([`EnvSource`]); user rows carry
/// `''`. The listing serves every row with its value (single-operator
/// premise; the control worker redacts values for the UI), while each deploy
/// input filters on the source (see [`worker_settings`] and [`tenant_env`]).
pub async fn list_env(pool: &SqlitePool, app_id: &str) -> sqlx::Result<Vec<AppEnv>> {
    sqlx::query_as::<_, AppEnv>(
        "SELECT app_id, name, value, updated_at, source FROM app_env WHERE app_id = ? ORDER BY name",
    )
    .bind(app_id)
    .fetch_all(pool)
    .await
}

/// One row with its source marker, for the provision helpers.
pub async fn get_env(pool: &SqlitePool, app_id: &str, name: &str) -> sqlx::Result<Option<AppEnv>> {
    sqlx::query_as::<_, AppEnv>(
        "SELECT app_id, name, value, updated_at, source FROM app_env WHERE app_id = ? AND name = ?",
    )
    .bind(app_id)
    .bind(name)
    .fetch_optional(pool)
    .await
}

pub async fn set_env(
    pool: &SqlitePool,
    app_id: &str,
    name: &str,
    value: &str,
) -> Result<(), WriteRefusal> {
    let mut tx = fence::begin_write(pool, app_id).await?;
    sqlx::query(
        r#"INSERT INTO app_env (app_id, name, value, updated_at, source) VALUES (?, ?, ?, ?, '')
           ON CONFLICT (app_id, name) DO UPDATE SET value = excluded.value,
           updated_at = excluded.updated_at, source = ''"#,
    )
    .bind(app_id)
    .bind(name)
    .bind(value)
    .bind(now_iso())
    .execute(&mut *tx)
    .await?;
    // A name is either secret or plaintext: the same transaction that writes
    // the plaintext row clears its sealed twin, so a quiesce can never split
    // the pair across two admissions.
    sqlx::query("DELETE FROM env_secret WHERE owner_kind = 'app' AND owner_id = ? AND name = ?")
        .bind(app_id)
        .bind(name)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// Store a runner-provisioned value, never overwriting: an existing row —
/// user-written or already provisioned — wins, and the caller reuses it.
/// Returns whether this call inserted the row.
pub async fn insert_provisioned(
    pool: &SqlitePool,
    app_id: &str,
    name: &str,
    value: &str,
    source: EnvSource,
) -> Result<bool, WriteRefusal> {
    let mut tx = fence::begin_write(pool, app_id).await?;
    let done = sqlx::query(
        "INSERT INTO app_env (app_id, name, value, updated_at, source) VALUES (?, ?, ?, ?, ?) \
         ON CONFLICT (app_id, name) DO NOTHING",
    )
    .bind(app_id)
    .bind(name)
    .bind(value)
    .bind(now_iso())
    .bind(source.as_str())
    .execute(&mut *tx)
    .await?;
    // Provisioning claims the name outright: a sealed row under it (a user
    // set the reserved name before the runner did) would leave plaintext and
    // sealed values for one name, which no other writer can produce and the
    // export cannot represent. Clear the twin in the same transaction, like
    // every admitted env write.
    sqlx::query("DELETE FROM env_secret WHERE owner_kind = 'app' AND owner_id = ? AND name = ?")
        .bind(app_id)
        .bind(name)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(done.rows_affected() == 1)
}

/// Overwrite a row with a provisioned value (token rotation): the value and
/// the marker are the runner's again, whatever the row held before.
pub async fn set_provisioned(
    pool: &SqlitePool,
    app_id: &str,
    name: &str,
    value: &str,
    source: EnvSource,
) -> Result<(), WriteRefusal> {
    let mut tx = fence::begin_write(pool, app_id).await?;
    sqlx::query(
        r#"INSERT INTO app_env (app_id, name, value, updated_at, source) VALUES (?, ?, ?, ?, ?)
           ON CONFLICT (app_id, name) DO UPDATE SET value = excluded.value,
           updated_at = excluded.updated_at, source = excluded.source"#,
    )
    .bind(app_id)
    .bind(name)
    .bind(value)
    .bind(now_iso())
    .bind(source.as_str())
    .execute(&mut *tx)
    .await?;
    // Rotation is the runner taking the name back: the sealed twin of the
    // value it replaces must not survive under the same name.
    sqlx::query("DELETE FROM env_secret WHERE owner_kind = 'app' AND owner_id = ? AND name = ?")
        .bind(app_id)
        .bind(name)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

pub async fn delete_env(pool: &SqlitePool, app_id: &str, name: &str) -> Result<(), WriteRefusal> {
    let mut tx = fence::begin_write(pool, app_id).await?;
    sqlx::query("DELETE FROM app_env WHERE app_id = ? AND name = ?")
        .bind(app_id)
        .bind(name)
        .execute(&mut *tx)
        .await?;
    // Delete clears both rows: a stale sealed value must never resurface
    // under a re-set plaintext name.
    sqlx::query("DELETE FROM env_secret WHERE owner_kind = 'app' AND owner_id = ? AND name = ?")
        .bind(app_id)
        .bind(name)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// What owns a sealed value: a project's `app_env` row or a preview
/// environment's `environment_env` row. Stored as `owner_kind` in
/// `env_secret` (`app` / `environment`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretOwner {
    App,
    Environment,
}

impl SecretOwner {
    fn as_str(self) -> &'static str {
        match self {
            SecretOwner::App => "app",
            SecretOwner::Environment => "environment",
        }
    }
}

/// One sealed value: the nonce plus ciphertext the deploy inject path
/// unseals with the instance master key. The plaintext is never stored.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct SealedEnv {
    pub name: String,
    pub nonce: Vec<u8>,
    pub ciphertext: Vec<u8>,
    pub updated_at: String,
}

impl SealedEnv {
    /// A name-only row written by a transfer import: the secret name was
    /// installed, its value never travelled. The empty nonce is the marker;
    /// listing masks it like any sealed name and the deploy inject path
    /// refuses until the owner sets a real value.
    pub fn is_name_only(&self) -> bool {
        self.nonce.is_empty() && self.ciphertext.is_empty()
    }
}

/// Record one imported secret name without a value (stack spec §7: secret
/// names travel, values never do). The row is the same `env_secret` a real
/// secret uses, so listing, deletion and re-setting see an ordinary name;
/// the empty nonce is the reset-required marker. Runs inside the caller's
/// transaction, which owns the destination's import lock.
pub(crate) async fn insert_secret_name<'e, E>(
    db: E,
    owner: SecretOwner,
    owner_id: &str,
    name: &str,
) -> sqlx::Result<()>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    sqlx::query(
        "INSERT INTO env_secret (owner_kind, owner_id, name, nonce, ciphertext, updated_at) \
         VALUES (?, ?, ?, x'', x'', ?) \
         ON CONFLICT (owner_kind, owner_id, name) DO UPDATE SET nonce = x'', \
         ciphertext = x'', updated_at = excluded.updated_at",
    )
    .bind(owner.as_str())
    .bind(owner_id)
    .bind(name)
    .bind(now_iso())
    .execute(db)
    .await?;
    Ok(())
}

/// The project that owns a preview environment. The migration fence is per
/// project, so a preview's env/sealed writes take the same barrier as the
/// app's own rows.
pub(crate) async fn environment_project(
    pool: &SqlitePool,
    environment_id: &str,
) -> sqlx::Result<String> {
    sqlx::query_scalar("SELECT app_id FROM environment WHERE id = ?")
        .bind(environment_id)
        .fetch_one(pool)
        .await
}

/// Store a sealed value, replacing any plaintext row under the same name:
/// a name is either secret or it is not, never both at once.
pub async fn set_sealed_env(
    pool: &SqlitePool,
    owner: SecretOwner,
    owner_id: &str,
    name: &str,
    nonce: &[u8],
    ciphertext: &[u8],
) -> Result<(), WriteRefusal> {
    // The environment's owning project never changes, so resolving it before
    // the transaction cannot open a fence window: the barrier below still
    // serializes against quiesce certification for that project.
    let app_id = match owner {
        SecretOwner::App => owner_id.to_string(),
        SecretOwner::Environment => environment_project(pool, owner_id)
            .await
            .map_err(WriteRefusal::Sql)?,
    };
    let mut tx = fence::begin_write(pool, &app_id).await?;
    sqlx::query(
        "INSERT INTO env_secret (owner_kind, owner_id, name, nonce, ciphertext, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?) \
         ON CONFLICT (owner_kind, owner_id, name) DO UPDATE SET nonce = excluded.nonce, \
         ciphertext = excluded.ciphertext, updated_at = excluded.updated_at",
    )
    .bind(owner.as_str())
    .bind(owner_id)
    .bind(name)
    .bind(nonce)
    .bind(ciphertext)
    .bind(now_iso())
    .execute(&mut *tx)
    .await?;
    match owner {
        SecretOwner::App => {
            sqlx::query("DELETE FROM app_env WHERE app_id = ? AND name = ?")
                .bind(owner_id)
                .bind(name)
                .execute(&mut *tx)
                .await?;
        }
        SecretOwner::Environment => {
            sqlx::query("DELETE FROM environment_env WHERE environment_id = ? AND name = ?")
                .bind(owner_id)
                .bind(name)
                .execute(&mut *tx)
                .await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

/// All sealed values of one owner, for masked listing and deploy inject.
pub async fn list_sealed_env(
    pool: &SqlitePool,
    owner: SecretOwner,
    owner_id: &str,
) -> sqlx::Result<Vec<SealedEnv>> {
    sqlx::query_as::<_, SealedEnv>(
        "SELECT name, nonce, ciphertext, updated_at FROM env_secret \
         WHERE owner_kind = ? AND owner_id = ? ORDER BY name",
    )
    .bind(owner.as_str())
    .bind(owner_id)
    .fetch_all(pool)
    .await
}

/// Drop one sealed value (the plaintext delete runs alongside: setting a
/// name non-secret clears its sealed row too).
///
/// Test-only: the admitted writers (`set_env`, `delete_env`, the preview
/// equivalents) clear the sealed twin inside their own fence transaction, so
/// no production path deletes a sealed row on its own.
#[cfg(test)]
pub async fn delete_sealed_env(
    pool: &SqlitePool,
    owner: SecretOwner,
    owner_id: &str,
    name: &str,
) -> Result<(), WriteRefusal> {
    let app_id = match owner {
        SecretOwner::App => owner_id.to_string(),
        SecretOwner::Environment => environment_project(pool, owner_id)
            .await
            .map_err(WriteRefusal::Sql)?,
    };
    let mut tx = fence::begin_write(pool, &app_id).await?;
    sqlx::query("DELETE FROM env_secret WHERE owner_kind = ? AND owner_id = ? AND name = ?")
        .bind(owner.as_str())
        .bind(owner_id)
        .bind(name)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// Drop every sealed value of one owner (the app/environment delete path).
pub async fn delete_sealed_for_owner(
    pool: &SqlitePool,
    owner: SecretOwner,
    owner_id: &str,
) -> sqlx::Result<u64> {
    sqlx::query("DELETE FROM env_secret WHERE owner_kind = ? AND owner_id = ?")
        .bind(owner.as_str())
        .bind(owner_id)
        .execute(pool)
        .await
        .map(|done| done.rows_affected())
}

/// Reserved prefixes/names the platform owns — tenant values for these are
/// dropped (logged) rather than injected into fleet/build/release env.
pub(crate) fn env_reserved(name: &str) -> bool {
    name == "PORT"
        || name == "HOST"
        || name.starts_with("AWS_")
        || name.starts_with("S3_")
        || name.starts_with("CELLO_")
        // The platform owns the OTLP export: a tenant row under
        // `OTEL_EXPORTER_OTLP_*` would ride the operator's collector with
        // the operator's headers, and `OTEL_TRACES_SAMPLER` could blind it.
        || name.starts_with("OTEL_")
        // Pre-0.1.0 names stay reserved: a `CELLD_*` row would land
        // verbatim in fleet process env, and Cello refuses to start with
        // any `CELLD_*` set — so the fleet would never boot.
        || name.starts_with("CELLD_")
        || name.starts_with("RUNNER_")
        || name.starts_with("NOITE_")
        || name.starts_with("BETTER_AUTH_")
        || name.starts_with("CADDY_")
        || name.starts_with("LD_")
        || name == "NODE_OPTIONS"
        // pnpm's tarball-worker fan-out (`PNPM_MAX_WORKERS` is the exact
        // count): the runner sizes it from the build leaf's budget, and a
        // tenant override could OOM a small leaf in fetch (31 workers on a
        // many-core box) or serialize every build. npm, Yarn and bun ignore
        // the name.
        || name == "PNPM_MAX_WORKERS"
        || (name.starts_with("BUN_") && name != "BUN_INSTALL_CACHE_DIR")
        // Engine selection is per-fleet proxy plumbing: a tenant override
        // would steer a fleet at another engine than its own proxy
        // socket (or at the host socket directly).
        || name == "DOCKER_HOST"
        // Fleet TLS trust and proxy routing: the platform passes these
        // only when the operator set them (`fleet_env::INHERITED`), so
        // ordering alone cannot win them, and a tenant row would survive
        // verbatim into fleet process env (store-TLS anchors via
        // rustls-native-certs; store, peer and control traffic via
        // reqwest's proxy autodetect). Both cases: the toolchains read
        // lowercase too. Dropped, not refused, like every reserved name,
        // from fleet, build and release env alike.
        || name == "SSL_CERT_FILE"
        || name == "SSL_CERT_DIR"
        || name == "HTTP_PROXY"
        || name == "HTTPS_PROXY"
        || name == "ALL_PROXY"
        || name == "NO_PROXY"
        || name == "http_proxy"
        || name == "https_proxy"
        || name == "all_proxy"
        || name == "no_proxy"
        // The Void proxy's namespace: per-app credentials that only the
        // proxy render consumes. Never process env — like `BETTER_AUTH_*`,
        // process-reserved but (on non-Void apps) Worker-allowed.
        || name.starts_with("VOID_PROXY_")
}

/// All settings as stored, unfiltered: the Worker-vars merge
/// (`crate::deploy::worker_vars`) refuses its own reserved names loudly instead of
/// dropping them, and allows every process-reserved prefix there. A read
/// failure is an error, not an empty list: deploying without the app's
/// settings would ship a Worker missing its secrets.
///
/// The filter is the runner-owned rows (`void-proxy-token`,
/// `void-sandbox-admission`): their names are reserved in the merge, so
/// the runner-owned merge (proxy token) and the sandbox controller render
/// (admission name) inject them alone. The auto-provisioned
/// `BETTER_AUTH_SECRET` (`auth-default`) stays in: it is an ordinary var
/// under an allowed name.
pub async fn worker_settings(
    pool: &SqlitePool,
    app_id: &str,
) -> sqlx::Result<Vec<(String, String)>> {
    Ok(list_env(pool, app_id)
        .await?
        .into_iter()
        .filter(|r| !r.source.is_runner_owned())
        .map(|r| (r.name, r.value))
        .collect())
}

/// Tenant env ready to inject into build, release and fleet process env,
/// minus reserved names. Feature flags are plain `FLAG_<NAME>` rows (`1`/`0`)
/// and flow through like any other var. Worker `vars` come from
/// [`worker_settings`] instead (different reserved set, refused not dropped).
///
/// Provisioned rows never reach process env: the proxy token
/// authenticates the Worker to its own fleet's proxy, the admission name
/// addresses the fleet's sandbox admission cell, and the auth secret is a
/// Worker secret. The proxy-only credential rows (`VOID_PROXY_*`) are
/// dropped by the process-reserved prefix rule — only the proxy render
/// consumes them.
/// (A user row under a reserved name fails the deploy at the Worker-vars
/// merge, before any fleet sees process env.)
pub async fn tenant_env(pool: &SqlitePool, app_id: &str) -> Vec<(String, String)> {
    match list_env(pool, app_id).await {
        Ok(rows) => rows
            .into_iter()
            .filter_map(|r| {
                if r.source.is_provisioned() {
                    None
                } else if env_reserved(&r.name) {
                    tracing::warn!(app_id, name = %r.name, "tenant env reserved; skipping");
                    None
                } else {
                    Some((r.name, r.value))
                }
            })
            .collect(),
        Err(e) => {
            tracing::warn!(app_id, error = %e, "tenant env list failed; deploying without");
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        delete_env, delete_sealed_env, env_reserved, get_env, insert_provisioned, list_env,
        set_env, set_provisioned, set_sealed_env, tenant_env, worker_settings, SecretOwner,
    };
    use crate::models::EnvSource;

    /// File-backed project + one preview row, so the fence transactions and
    /// the test share a real database (a `:memory:` pool spreads across
    /// connections).
    async fn app_and_preview() -> (
        sqlx::SqlitePool,
        crate::models::App,
        String,
        crate::testutil::TempDir,
    ) {
        let guard = crate::testutil::TempDir::new("noite-env-fence");
        let url = format!(
            "sqlite:{}?mode=rwc",
            guard.path().join("noite.sqlite").display()
        );
        let pool = crate::db::connect(&url).await.expect("boot");
        let cfg = crate::config::config_for_tests();
        let app = crate::db::create_app(
            &pool,
            &cfg,
            crate::db::NewApp {
                name: "env-fence",
                slug: "env-fence",
                user_id: "local",
                subdomain: "env-fence.localhost",
                listen: 30000,
                internal: 30001,
            },
        )
        .await
        .expect("seed app");
        sqlx::query(
            "INSERT INTO environment (id, app_id, label, kind, git_ref, created_by, fleet_bucket, \
             listen_port, internal_port, created_at, updated_at) \
             VALUES ('preview-1', ?, 'p1', 'branch', 'refs/heads/p1', 'local', \
             's3://noite/fleets/env-fence/p1', 30010, 30011, 't', 't')",
        )
        .bind(&app.id)
        .execute(&pool)
        .await
        .expect("seed preview");
        (pool, app, "preview-1".to_string(), guard)
    }

    /// Every exported settings writer refuses while the project is fenced,
    /// and the admitted write from before the fence survives into the
    /// certified snapshot. Resume releases the barrier again.
    #[tokio::test]
    async fn fenced_env_and_sealed_writes_refuse_until_resume() {
        let (pool, app, env_id, _guard) = app_and_preview().await;
        // Admitted before the fence: this is the write certification must see.
        set_env(&pool, &app.id, "BEFORE", "yes")
            .await
            .expect("unfenced write");
        let _ = crate::db::fence::begin(&pool, &app.id, "f1", "k1", "svc")
            .await
            .expect("begin");
        assert!(
            crate::db::fence::mark_quiesced(&pool, &app.id, "f1", "stopped")
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(
            get_env(&pool, &app.id, "BEFORE")
                .await
                .unwrap()
                .unwrap()
                .value,
            "yes",
            "admitted write is in the certified snapshot"
        );

        let refusals = [
            set_env(&pool, &app.id, "AFTER", "no").await.err(),
            insert_provisioned(&pool, &app.id, "PROV", "v", EnvSource::AuthDefault)
                .await
                .err(),
            set_provisioned(&pool, &app.id, "PROV2", "v", EnvSource::AuthDefault)
                .await
                .err(),
            delete_env(&pool, &app.id, "BEFORE").await.err(),
            set_sealed_env(
                &pool,
                SecretOwner::App,
                &app.id,
                "SEALED",
                &[0u8; 12],
                &[1, 2, 3],
            )
            .await
            .err(),
            delete_sealed_env(&pool, SecretOwner::App, &app.id, "SEALED")
                .await
                .err(),
            crate::db::set_env_override(&pool, &env_id, "PREVIEW", "v")
                .await
                .err(),
            crate::db::insert_env_override_provisioned(
                &pool,
                &env_id,
                "PREVIEW_PROV",
                "v",
                EnvSource::VoidProxyToken,
            )
            .await
            .err(),
            crate::db::set_env_override_provisioned(
                &pool,
                &env_id,
                "PREVIEW_PROV2",
                "v",
                EnvSource::VoidProxyToken,
            )
            .await
            .err(),
            crate::db::delete_env_override(&pool, &env_id, "PREVIEW")
                .await
                .err(),
            set_sealed_env(
                &pool,
                SecretOwner::Environment,
                &env_id,
                "PREVIEW_SEALED",
                &[0u8; 12],
                &[1, 2, 3],
            )
            .await
            .err(),
        ];
        for refusal in refusals {
            let err = refusal.expect("fenced write must refuse");
            assert_eq!(
                err.fenced().map(|row| row.state.as_str()),
                Some("quiesced"),
                "typed fence refusal: {err}"
            );
        }
        // Refused writes left nothing behind.
        assert!(get_env(&pool, &app.id, "AFTER").await.unwrap().is_none());
        assert!(get_env(&pool, &app.id, "BEFORE").await.unwrap().is_some());
        assert!(crate::db::list_env_override(&pool, &env_id)
            .await
            .unwrap()
            .is_empty());

        assert!(crate::db::fence::begin_resume(&pool, &app.id, "f1")
            .await
            .unwrap());
        assert!(
            crate::db::fence::finish_resume(&pool, &app.id, "f1", "active", "running")
                .await
                .unwrap()
        );
        set_env(&pool, &app.id, "AFTER", "ok")
            .await
            .expect("resume releases the barrier");
        crate::db::set_env_override(&pool, &env_id, "PREVIEW", "ok")
            .await
            .expect("resume releases the preview too");
    }

    /// The Worker-vars input is unfiltered: process-reserved names
    /// (`BETTER_AUTH_*` for Void auth, `PORT`, …) reach the merge, which
    /// refuses only its own runner-owned names.
    #[tokio::test]
    async fn worker_settings_keep_process_reserved_names() {
        let pool = crate::db::connect("sqlite::memory:").await.expect("boot");
        let cfg = crate::config::config_for_tests();
        let app = crate::db::create_app(
            &pool,
            &cfg,
            crate::db::NewApp {
                name: "env-app",
                slug: "env-app",
                user_id: "local",
                subdomain: "env-app.localhost",
                listen: 30000,
                internal: 30001,
            },
        )
        .await
        .expect("seed app");
        for (name, value) in [
            ("BETTER_AUTH_SECRET", "s3cret"),
            ("PORT", "9999"),
            ("MODEL", "x"),
            ("VOID_PROXY_SMTP_PASSWORD", "cred"),
        ] {
            set_env(&pool, &app.id, name, value).await.unwrap();
        }
        assert_eq!(list_env(&pool, &app.id).await.unwrap().len(), 4);
        // The proxy-only row rides the settings load: the deploy flow
        // splits it out for the proxy render before the app merges.
        assert_eq!(
            worker_settings(&pool, &app.id).await.unwrap(),
            vec![
                ("BETTER_AUTH_SECRET".to_string(), "s3cret".to_string()),
                ("MODEL".to_string(), "x".to_string()),
                ("PORT".to_string(), "9999".to_string()),
                ("VOID_PROXY_SMTP_PASSWORD".to_string(), "cred".to_string()),
            ]
        );
        // The process input still drops the reserved three.
        assert_eq!(
            tenant_env(&pool, &app.id).await,
            vec![("MODEL".to_string(), "x".to_string())]
        );
    }

    /// Provisioned rows route by marker: the auth secret rides the settings
    /// merges, the proxy token rides the runner-owned merge only, the
    /// sandbox admission name rides the controller render only, and none
    /// reaches process env. The listing keeps every row with its value
    /// (the control worker redacts values for the UI).
    #[tokio::test]
    async fn provisioned_rows_route_by_source_marker() {
        let pool = crate::db::connect("sqlite::memory:").await.expect("boot");
        let cfg = crate::config::config_for_tests();
        let app = crate::db::create_app(
            &pool,
            &cfg,
            crate::db::NewApp {
                name: "prov-app",
                slug: "prov-app",
                user_id: "local",
                subdomain: "prov-app.localhost",
                listen: 30000,
                internal: 30001,
            },
        )
        .await
        .expect("seed app");
        assert!(insert_provisioned(
            &pool,
            &app.id,
            "BETTER_AUTH_SECRET",
            "minted",
            EnvSource::AuthDefault
        )
        .await
        .unwrap());
        assert!(insert_provisioned(
            &pool,
            &app.id,
            "__VOID_PROXY_TOKEN",
            "tok",
            EnvSource::VoidProxyToken
        )
        .await
        .unwrap());
        assert!(insert_provisioned(
            &pool,
            &app.id,
            "__VOID_SANDBOX_ADMISSION_NAME",
            "admission",
            EnvSource::VoidSandboxAdmission
        )
        .await
        .unwrap());
        set_env(&pool, &app.id, "MODEL", "x").await.unwrap();

        assert_eq!(
            worker_settings(&pool, &app.id).await.unwrap(),
            vec![
                ("BETTER_AUTH_SECRET".to_string(), "minted".to_string()),
                ("MODEL".to_string(), "x".to_string()),
            ]
        );
        assert_eq!(
            tenant_env(&pool, &app.id).await,
            vec![("MODEL".to_string(), "x".to_string())]
        );
        assert_eq!(list_env(&pool, &app.id).await.unwrap().len(), 4);

        // Never overwriting: a second insert loses, whatever the marker.
        assert!(!insert_provisioned(
            &pool,
            &app.id,
            "BETTER_AUTH_SECRET",
            "other",
            EnvSource::AuthDefault
        )
        .await
        .unwrap());
        assert!(
            !insert_provisioned(&pool, &app.id, "MODEL", "other", EnvSource::AuthDefault)
                .await
                .unwrap()
        );
        assert_eq!(
            get_env(&pool, &app.id, "BETTER_AUTH_SECRET")
                .await
                .unwrap()
                .unwrap()
                .value,
            "minted"
        );
        // A user write over a provisioned row makes it a user row.
        set_env(&pool, &app.id, "BETTER_AUTH_SECRET", "mine")
            .await
            .unwrap();
        let row = get_env(&pool, &app.id, "BETTER_AUTH_SECRET")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.value, "mine");
        assert_eq!(row.source, EnvSource::User);
        // Rotation overwrites unconditionally and re-marks the row.
        set_provisioned(&pool, &app.id, "MODEL", "rot", EnvSource::VoidProxyToken)
            .await
            .unwrap();
        let row = get_env(&pool, &app.id, "MODEL").await.unwrap().unwrap();
        assert_eq!(row.value, "rot");
        assert_eq!(row.source, EnvSource::VoidProxyToken);
    }

    #[test]
    fn platform_names_stay_reserved() {
        for name in [
            "PORT",
            "HOST",
            "AWS_REGION",
            "S3_ENDPOINT",
            "CELLO_WATCH",
            // The fleet's auth token and network/memory fence: tenant rows
            // under these names must never reach fleet process env (the
            // spawn also applies tenant vars before platform knobs, so
            // platform wins by construction even so).
            "CELLO_OPERATOR_TOKEN",
            "CELLO_EGRESS",
            "CELLO_EGRESS_ALLOW",
            "CELLO_MEMORY_SCOPE",
            "CELLO_CACHE_SCOPE",
            // Pre-0.1.0 spellings stay reserved: a `CELLD_*` row would land
            // verbatim in fleet process env, and Cello refuses to start
            // with any `CELLD_*` set.
            "CELLD_WATCH",
            "CELLD_OPERATOR_TOKEN",
            "OTEL_EXPORTER_OTLP_HEADERS",
            "OTEL_TRACES_SAMPLER",
            "RUNNER_TOKEN",
            "NOITE_IMAGE",
            "BETTER_AUTH_URL",
            "CADDY_ADMIN",
            "LD_PRELOAD",
            "NODE_OPTIONS",
            // pnpm's tarball-worker fan-out is runner-sized (see
            // `env_reserved`): a tenant row under this name must never reach
            // build process env.
            "PNPM_MAX_WORKERS",
            "BUN_BEACON",
            // Engine selection is per-fleet proxy plumbing: a tenant override
            // would steer a fleet at another engine than its own proxy
            // socket (or at the host socket directly).
            "DOCKER_HOST",
            // Fleet TLS trust and proxy routing (see `env_reserved`): the
            // platform wins these by refusal, not by ordering.
            "SSL_CERT_FILE",
            "SSL_CERT_DIR",
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "NO_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
            "no_proxy",
            // The Void proxy's namespace: proxy-render input only.
            "VOID_PROXY_SMTP_PASSWORD",
            "NOITE_AI_API_KEY",
            "NOITE_AI_BASE_URL",
            "NOITE_AI_MODELS",
        ] {
            assert!(env_reserved(name), "{name} reserved");
        }
        assert!(!env_reserved("BUN_INSTALL_CACHE_DIR"));
        assert!(!env_reserved("MODEL"));
        assert!(!env_reserved("OPENAI_API_KEY"));
    }

    /// A user set a runner-reserved name as a sealed value; provisioning then
    /// claims the name. The provisioned write must clear the sealed twin in
    /// its own transaction, for the app and the preview (`insert` and the
    /// rotation `set` alike): one name never carries a plaintext and a sealed
    /// value at once, which is what the export and the merge assume.
    #[tokio::test]
    async fn provisioned_writes_clear_the_sealed_twin() {
        let (pool, app, env_id, _guard) = app_and_preview().await;
        for name in ["RUNNER_TOKEN", "CELLO_TOKEN"] {
            set_sealed_env(&pool, SecretOwner::App, &app.id, name, &[0u8; 12], &[9, 9])
                .await
                .expect("seal app name");
            set_sealed_env(
                &pool,
                SecretOwner::Environment,
                &env_id,
                name,
                &[0u8; 12],
                &[9, 9],
            )
            .await
            .expect("seal preview name");
        }
        assert!(insert_provisioned(
            &pool,
            &app.id,
            "RUNNER_TOKEN",
            "fresh",
            EnvSource::AuthDefault,
        )
        .await
        .expect("provision app name"));
        assert!(crate::db::insert_env_override_provisioned(
            &pool,
            &env_id,
            "RUNNER_TOKEN",
            "fresh",
            EnvSource::VoidProxyToken,
        )
        .await
        .expect("provision preview name"));
        assert!(
            crate::db::list_sealed_env(&pool, SecretOwner::App, &app.id)
                .await
                .unwrap()
                .iter()
                .all(|row| row.name != "RUNNER_TOKEN"),
            "the app's sealed twin survived provisioning"
        );
        assert!(
            crate::db::list_sealed_env(&pool, SecretOwner::Environment, &env_id)
                .await
                .unwrap()
                .iter()
                .all(|row| row.name != "RUNNER_TOKEN"),
            "the preview's sealed twin survived provisioning"
        );
        assert_eq!(
            get_env(&pool, &app.id, "RUNNER_TOKEN")
                .await
                .unwrap()
                .unwrap()
                .value,
            "fresh"
        );
        assert_eq!(
            crate::db::get_env_override(&pool, &env_id, "RUNNER_TOKEN")
                .await
                .unwrap()
                .unwrap()
                .value,
            "fresh"
        );
        // Rotation takes the name back the same way.
        set_sealed_env(
            &pool,
            SecretOwner::App,
            &app.id,
            "CELLO_TOKEN",
            &[0u8; 12],
            &[9, 9],
        )
        .await
        .expect("re-seal app name");
        set_sealed_env(
            &pool,
            SecretOwner::Environment,
            &env_id,
            "CELLO_TOKEN",
            &[0u8; 12],
            &[9, 9],
        )
        .await
        .expect("re-seal preview name");
        set_provisioned(
            &pool,
            &app.id,
            "CELLO_TOKEN",
            "rotated",
            EnvSource::AuthDefault,
        )
        .await
        .expect("rotate app value");
        crate::db::set_env_override_provisioned(
            &pool,
            &env_id,
            "CELLO_TOKEN",
            "rotated",
            EnvSource::VoidProxyToken,
        )
        .await
        .expect("rotate preview value");
        assert!(
            crate::db::list_sealed_env(&pool, SecretOwner::App, &app.id)
                .await
                .unwrap()
                .is_empty(),
            "the app's sealed twin survived rotation"
        );
        assert!(
            crate::db::list_sealed_env(&pool, SecretOwner::Environment, &env_id)
                .await
                .unwrap()
                .is_empty(),
            "the preview's sealed twin survived rotation"
        );
        assert_eq!(
            get_env(&pool, &app.id, "CELLO_TOKEN")
                .await
                .unwrap()
                .unwrap()
                .value,
            "rotated"
        );
        assert_eq!(
            crate::db::get_env_override(&pool, &env_id, "CELLO_TOKEN")
                .await
                .unwrap()
                .unwrap()
                .value,
            "rotated"
        );
    }
}
