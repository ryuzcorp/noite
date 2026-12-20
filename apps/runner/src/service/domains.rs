//! Custom hostnames: list, add, verify, remove. A claim starts `pending`
//! with a random per-claim token and becomes `verified` once the TXT record
//! at `_noite-challenge.<hostname>` proves ownership — or immediately in
//! `single` tenancy, where one trusted operator owns the DNS (SPEC, Custom
//! domains).
//!
//! ```text
//! absent  --add(multi)-->  pending(token)  --verify+TXT-->  verified
//! absent  --add(single)--> verified        (trusted operator owns the DNS)
//! pending --rival verify--> absent         (the winner drops losers' rows)
//! any     --remove-->      absent
//! ```
//!
//! The status is [`DomainStatus`]; both `add` paths and the one `verify`
//! transition live here and in `db::verify_domain`, which does the flip and
//! the loser cleanup in one transaction. Several apps may hold a pending
//! claim for one hostname; the first to verify wins and the losers' rows are
//! dropped — their panel then reads an ordinary 404, which is today's
//! contract (no `superseded` wire value exists). Only verified rows reach
//! the edge: `host/caddy.rs` writes routes for them and `host/edge.rs`
//! answers the on-demand TLS gate through `db::get_app_by_domain`, which
//! only resolves verified claims.
//!
//! Hostname grammar, platform-host refusal and the collision mapping live
//! here so the HTTP surface cannot drift. There is no background polling
//! loop: verification is one DNS lookup per explicit Verify call.

use crate::api_error::ApiError;
use crate::config::{normalize_host, Config, Tenancy};
use crate::db;
use crate::deploy::lifecycle::hostname_ok;
use crate::dns;
use crate::models::{AppDomain, DomainStatus};
use crate::AppState;

use super::environments::role_ok;
use super::projects::app_or_404;

/// Enforce one gate. A missing role is a refusal, never a default: the caller
/// (the control UI) always knows its role, and an unknown caller must not
/// inherit rights.
fn require(role: Option<&str>, need: &str) -> Result<(), ApiError> {
    match role {
        Some(role) if role_ok(role, need) => Ok(()),
        Some(role) => Err(ApiError::forbidden(format!(
            "role {role:?} may not {need} this app's domains"
        ))),
        None => Err(ApiError::forbidden(format!(
            "the {need} role is required for this operation"
        ))),
    }
}
/// Hostnames this platform answers for itself: the base domain and its
/// platform subdomains, plus every extra control hostname and its
/// subdomains (tenant sites serve under extra bases too — `tenant_bases` —
/// so a custom claim there would collide with the tenant site for one
/// address). An app may never claim one — `Host` dispatch would otherwise
/// fight the platform hosts.
fn platform_host(cfg: &Config, hostname: &str) -> bool {
    let hostname = normalize_host(hostname);
    let base = normalize_host(&cfg.base_domain);
    if !base.is_empty() && (hostname == base || hostname.ends_with(&format!(".{base}"))) {
        return true;
    }
    cfg.control_extra_hosts.iter().any(|raw| {
        let extra = normalize_host(raw);
        !extra.is_empty() && (hostname == extra || hostname.ends_with(&format!(".{extra}")))
    })
}

pub async fn list(
    state: &AppState,
    app_id: &str,
    role: Option<&str>,
) -> Result<Vec<AppDomain>, ApiError> {
    require(role, "view")?;
    db::list_domains_for(&state.pool, app_id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))
}

async fn push_edge(state: &AppState, what: &str) {
    if let Err(e) = crate::edge::edge_table::push_routes(&state.pool, &state.config).await {
        tracing::warn!(error = %format!("{e:#}"), "edge push after domain {what}");
    }
}

/// Where a new claim starts. `single` tenancy trusts the one operator who
/// owns the DNS, so the row is born verified; `multi` and `cloud` demand a TXT proof.
/// This is the only place the two add paths diverge.
fn initial_claim(tenancy: Tenancy, now: &str) -> (DomainStatus, Option<String>) {
    match tenancy {
        Tenancy::Single => (DomainStatus::Verified, Some(now.to_string())),
        Tenancy::Multi | Tenancy::Cloud => (DomainStatus::Pending, None),
    }
}

/// Whether the instance registered a Cloudflare zone for custom hostnames:
/// both the token and the zone must be present (the purge pair). Absent
/// means the TXT-proof flow below, unchanged.
fn cf_configured(state: &AppState) -> bool {
    state.config.cf_api_token.is_some() && state.config.cf_zone_id.is_some()
}

/// Register `hostname` on the instance's zone and track the CF object.
/// Fail-closed: a CF refusal fails the claim (with the claim row rolled
/// back by the caller), so a hostname we report never lacks its CF object.
async fn register_cf(
    state: &AppState,
    app_id: &str,
    hostname: &str,
) -> Result<crate::edge::cf_hostnames::CustomHostname, ApiError> {
    // A previous remove whose CF delete failed retains its tracking row:
    // reap that orphan first, so the upsert below never drops a live CF id.
    // A reap failure fails the claim — fail-closed and retried by the user —
    // because proceeding would orphan the old object for good.
    let stale = db::get_cf(&state.pool, hostname, app_id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    if let Some(old) = stale {
        if delete_cf_best_effort(state, &old.cf_id, hostname, "reap-before-register").await {
            db::take_cf(&state.pool, hostname, app_id)
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?;
        } else {
            return Err(ApiError::internal(
                "previous Cloudflare registration cleanup failed; retry the claim",
            ));
        }
    }
    let created = crate::edge::cf_hostnames::create_custom_hostname(&state.config, hostname)
        .await
        .map_err(|e| ApiError::internal(format!("cloudflare registration failed: {e:#}")))?;
    // The tracking stays keyed by our normalized hostname (every later
    // lookup uses it); the echo is a hard consistency check on CF's answer
    // — release builds included. On mismatch the stray object is deleted
    // best-effort and the claim fails, so no orphan is ever tracked.
    if created.hostname.to_lowercase() != hostname.to_lowercase() {
        delete_cf_best_effort(state, &created.id, &created.hostname, "echo-mismatch").await;
        return Err(ApiError::internal(
            "cloudflare registration echoed a different hostname",
        ));
    }
    db::upsert_cf(&state.pool, hostname, app_id, &created.id, &created.status)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(created)
}

/// Best-effort CF delete: returns whether the object is gone. A failure
/// only warns — but the caller keeps the tracking row, so the next
/// add/remove of the same hostname retries it. Never carries the token:
/// the client names kinds, never credentials.
pub(super) async fn delete_cf_best_effort(
    state: &AppState,
    cf_id: &str,
    hostname: &str,
    context: &str,
) -> bool {
    if let Err(e) = crate::edge::cf_hostnames::delete_custom_hostname(&state.config, cf_id).await {
        tracing::warn!(
            error = %format!("{e:#}"),
            hostname, context,
            "custom-hostname CF delete failed; tracking retained for the next add/remove retry"
        );
        return false;
    }
    true
}

/// Reap one tracked CF object: delete it at Cloudflare, drop the tracking
/// row only when the delete succeeds. A retained row is retried by the next
/// add (reap-before-register) or remove of the same hostname.
async fn reap_cf(state: &AppState, hostname: &str, app_id: &str, context: &str) {
    let tracked = match db::get_cf(&state.pool, hostname, app_id).await {
        Ok(tracked) => tracked,
        Err(e) => {
            tracing::warn!(error = %e, hostname, context, "CF tracking lookup failed");
            return;
        }
    };
    let Some(tracked) = tracked else {
        return;
    };
    if delete_cf_best_effort(state, &tracked.cf_id, hostname, context).await {
        if let Err(e) = db::take_cf(&state.pool, hostname, app_id).await {
            tracing::warn!(error = %e, hostname, context, "CF tracking delete failed");
        }
    }
}

/// Drop rival claims' CF objects after our verify won: their `app_domain`
/// rows are already gone (the flip drops them). The rival cannot retry —
/// the winner now owns the hostname — so the tracking row drops either way
/// and a failed delete logs the CF id for operator cleanup.
async fn cleanup_rival_cf(state: &AppState, hostname: &str, winner_app_id: &str) {
    let rivals = match db::rivals_cf(&state.pool, hostname, winner_app_id).await {
        Ok(rivals) => rivals,
        Err(e) => {
            tracing::warn!(error = %e, hostname, "rival CF lookup failed");
            return;
        }
    };
    for rival in rivals {
        if !delete_cf_best_effort(state, &rival.cf_id, hostname, "rival-cleanup").await {
            tracing::warn!(
                cf_id = %rival.cf_id, hostname,
                "rival CF object may be orphaned at Cloudflare; delete it by id"
            );
        }
        if let Err(e) = db::take_cf(&state.pool, hostname, &rival.app_id).await {
            tracing::warn!(error = %e, hostname, "rival CF tracking delete failed");
        }
    }
}

pub async fn add(
    state: &AppState,
    app_id: &str,
    hostname: &str,
    role: Option<&str>,
) -> Result<Vec<AppDomain>, ApiError> {
    require(role, "admin")?;
    let hostname = hostname.trim().trim_end_matches('.').to_lowercase();
    if !hostname_ok(&hostname) {
        return Err(ApiError::bad("invalid hostname"));
    }
    if platform_host(&state.config, &hostname) {
        return Err(ApiError::bad("hostname belongs to the platform"));
    }
    app_or_404(state, app_id).await?;
    // A verified claim elsewhere blocks this one outright. Pending claims
    // never block each other: the first to verify wins.
    match db::verified_domain_owner(&state.pool, &hostname).await {
        Ok(Some(owner)) if owner != app_id => {
            return Err(ApiError::conflict(
                "hostname is already verified by another app",
            ));
        }
        Ok(_) => {}
        Err(e) => return Err(ApiError::internal(e.to_string())),
    }
    // Re-claiming our own hostname is idempotent: the token the panel shows
    // stays the one the operator may already have published.
    match db::domain_claim(&state.pool, app_id, &hostname).await {
        Ok(Some(_)) => return list(state, app_id, role).await,
        Ok(None) => {}
        Err(e) => return Err(ApiError::internal(e.to_string())),
    }
    let now = crate::models::now_iso();
    let token = dns::new_token();
    let (status, verified_at) = initial_claim(state.config.tenancy, &now);
    // Re-check under the insert: a rival verified row committed between the
    // check above and now fails here on the partial unique index, and a
    // concurrent same-app claim loses the primary-key race. Only a unique
    // violation maps to 409 (re-reading for idempotency); anything else —
    // pool timeouts, I/O — is a 500. The message stays static: the storage
    // detail in the sqlx error is not for callers.
    if let Err(e) = db::add_domain(
        &state.pool,
        app_id,
        &hostname,
        status,
        &token,
        verified_at.as_deref(),
    )
    .await
    {
        let unique = e
            .as_database_error()
            .is_some_and(|e| e.is_unique_violation());
        if !unique {
            return Err(ApiError::internal(e.to_string()));
        }
        return match db::domain_claim(&state.pool, app_id, &hostname).await {
            Ok(Some(_)) => list(state, app_id, role).await,
            Ok(None) => Err(ApiError::conflict("hostname is already in use")),
            Err(read_err) => Err(ApiError::internal(read_err.to_string())),
        };
    }
    // With a CF zone configured the claim also lives at Cloudflare (Noite
    // owns every CF call): register now, while the claim is fresh. A CF
    // refusal fails the claim and rolls its row back, so a reported claim
    // never lacks its CF object.
    if cf_configured(state) {
        if let Err(e) = register_cf(state, app_id, &hostname).await {
            let _ = db::remove_domain(&state.pool, app_id, &hostname).await;
            return Err(e);
        }
    }
    push_edge(state, "add").await;
    list(state, app_id, role).await
}

/// Verify our pending claim: the TXT record at the challenge name must
/// contain our token. On success the claim flips to verified and rival
/// pending claims for the hostname are dropped (first to verify wins).
pub async fn verify(
    state: &AppState,
    app_id: &str,
    hostname: &str,
    role: Option<&str>,
) -> Result<Vec<AppDomain>, ApiError> {
    require(role, "admin")?;
    let hostname = hostname.trim().trim_end_matches('.').to_lowercase();
    if !hostname_ok(&hostname) {
        return Err(ApiError::bad("invalid hostname"));
    }
    app_or_404(state, app_id).await?;
    let claim = db::domain_claim(&state.pool, app_id, &hostname)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let Some(claim) = claim else {
        return Err(ApiError::not_found("hostname is not attached to this app"));
    };
    if claim.is_verified() {
        return list(state, app_id, role).await;
    }
    // A rival verified while we waited: the proof can never succeed now.
    match db::verified_domain_owner(&state.pool, &hostname).await {
        Ok(Some(owner)) if owner != app_id => {
            return Err(ApiError::conflict(
                "hostname was just verified by another app",
            ));
        }
        Ok(_) => {}
        Err(e) => return Err(ApiError::internal(e.to_string())),
    }
    let owner = dns::challenge_name(&hostname);
    let records = state
        .dns
        .txt_records(&owner)
        .await
        .map_err(|e| ApiError::bad(e.to_string()))?;
    if records.is_empty() {
        return Err(ApiError::bad(format!(
            "no TXT record at {owner} yet — create it, then verify again"
        )));
    }
    if !records.iter().any(|record| record.trim() == claim.token) {
        return Err(ApiError::bad(format!(
            "TXT record at {owner} does not contain this claim's token — check the value, then verify again"
        )));
    }
    // With a CF zone configured the flip additionally waits on Cloudflare:
    // our TXT proof shows ownership to us, but the edge serves through the
    // CF custom hostname, which reports `pending` until its own
    // verification completes. A poll that still reads pending returns the
    // (still pending) list, so the caller retries; only `active` flips.
    if cf_configured(state) {
        let tracked = match db::get_cf(&state.pool, &hostname, app_id).await {
            Ok(Some(tracked)) => tracked,
            Ok(None) => {
                register_cf(state, app_id, &hostname).await?;
                db::get_cf(&state.pool, &hostname, app_id)
                    .await
                    .map_err(|e| ApiError::internal(e.to_string()))?
                    .ok_or_else(|| ApiError::internal("custom-hostname tracking missing"))?
            }
            Err(e) => return Err(ApiError::internal(e.to_string())),
        };
        let polled = crate::edge::cf_hostnames::get_custom_hostname(&state.config, &tracked.cf_id)
            .await
            .map_err(|e| ApiError::internal(format!("cloudflare poll failed: {e:#}")))?;
        // The previous poll state is debug context only (statuses travel,
        // tokens never do); the row below records the new one.
        tracing::debug!(
            hostname,
            previous_cf_status = %tracked.cf_status,
            previous_poll_at = %tracked.updated_at,
            current_cf_status = %polled.status,
            "custom-hostname CF poll"
        );
        db::set_cf_status(&state.pool, &hostname, app_id, &polled.status)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;
        if !polled.is_active() {
            return list(state, app_id, role).await;
        }
    }
    match db::verify_domain(&state.pool, app_id, &hostname).await {
        Ok(db::VerifyOutcome::Verified) => {
            cleanup_rival_cf(state, &hostname, app_id).await;
            push_edge(state, "verify").await;
            list(state, app_id, role).await
        }
        // Already verified (a concurrent verify of ours): nothing to push.
        Ok(db::VerifyOutcome::AlreadyVerified) => list(state, app_id, role).await,
        // The partial index refused: a rival verified between our read and
        // the flip.
        Ok(db::VerifyOutcome::RivalWon) => {
            // We lost: the winner's flip dropped our claim row, and the
            // winner cleans our CF object — but reap our own tracking
            // anyway in case their cleanup raced us here. The tracking row
            // drops only when the delete succeeds.
            if cf_configured(state) {
                reap_cf(state, &hostname, app_id, "rival-lost").await;
            }
            Err(ApiError::conflict(
                "hostname was just verified by another app",
            ))
        }
        // Our row vanished: removed concurrently, or dropped by a rival's
        // verify. Re-read first so the answer stays precise.
        Ok(db::VerifyOutcome::Gone) => {
            match db::verified_domain_owner(&state.pool, &hostname).await {
                Ok(Some(owner)) if owner != app_id => Err(ApiError::conflict(
                    "hostname was just verified by another app",
                )),
                Ok(_) => Err(ApiError::not_found("hostname is not attached to this app")),
                Err(e) => Err(ApiError::internal(e.to_string())),
            }
        }
        Err(e) => Err(ApiError::internal(e.to_string())),
    }
}

pub async fn remove(
    state: &AppState,
    app_id: &str,
    hostname: &str,
    role: Option<&str>,
) -> Result<Vec<AppDomain>, ApiError> {
    require(role, "admin")?;
    let hostname = hostname.trim().trim_end_matches('.').to_lowercase();
    // The CF object is deleted first and its tracking row drops only when
    // the delete succeeds: a retained row is retried by the next add
    // (reap-before-register) or remove of the same hostname. A remove for
    // an already-gone claim still reaps, so a retained row never strands.
    if cf_configured(state) {
        reap_cf(state, &hostname, app_id, "remove").await;
    }
    match db::remove_domain(&state.pool, app_id, &hostname).await {
        Ok(0) => Err(ApiError::not_found("hostname is not attached to this app")),
        Ok(_) => {
            push_edge(state, "remove").await;
            list(state, app_id, role).await
        }
        Err(e) => Err(ApiError::internal(e.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// The tests act as an app admin: every service call carries the role
    /// the control UI would resolve and pass.
    const ADMIN: Option<&str> = Some("admin");

    async fn test_state(
        tenancy: Tenancy,
        extra_hosts: &[&str],
    ) -> (
        AppState,
        Arc<crate::dns::FakeResolver>,
        crate::testutil::TempDir,
    ) {
        let guard = crate::testutil::TempDir::new(&format!("noite-domains-{tenancy:?}"));
        let mut cfg = crate::config::config_for_tests();
        cfg.database_url = format!(
            "sqlite:{}?mode=rwc",
            guard.path().join("noite.sqlite").display()
        );
        cfg.tenancy = tenancy;
        cfg.control_extra_hosts = extra_hosts.iter().map(|host| host.to_string()).collect();
        test_state_with(cfg, guard).await
    }

    /// Same state, but the caller supplies the config: the CF tests point
    /// the client at the stub through `cf_api_base` (token + zone set).
    async fn test_state_with(
        cfg: crate::config::Config,
        guard: crate::testutil::TempDir,
    ) -> (
        AppState,
        Arc<crate::dns::FakeResolver>,
        crate::testutil::TempDir,
    ) {
        let fake = Arc::new(crate::dns::FakeResolver::default());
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
            dns: fake.clone(),
            bucket_ok: Arc::new(tokio::sync::RwLock::new((
                true,
                String::new(),
                std::time::Instant::now(),
            ))),
            started_at: chrono::Utc::now(),
            source_maps: Default::default(),
        };
        (state, fake, guard)
    }

    async fn seed_app(state: &AppState, slug: &str) -> crate::models::App {
        db::create_app(
            &state.pool,
            &state.config,
            db::NewApp {
                name: slug,
                slug,
                user_id: "local",
                subdomain: &format!("{slug}.localhost"),
                listen: 30000,
                internal: 30001,
            },
        )
        .await
        .expect("seed app")
    }

    #[tokio::test]
    async fn single_tenancy_verifies_on_claim() {
        let (state, _fake, _guard) = test_state(Tenancy::Single, &[]).await;
        let app = seed_app(&state, "solo").await;

        let rows = add(&state, &app.id, "app.example.com", ADMIN)
            .await
            .expect("add");
        assert_eq!(rows.len(), 1);
        assert!(rows[0].is_verified(), "single auto-verifies");
        assert!(rows[0].verified_at.is_some());

        // A verified hostname keeps resolving for the edge.
        let resolved = db::get_app_by_domain(&state.pool, "app.example.com")
            .await
            .expect("resolve");
        assert_eq!(resolved.map(|a| a.id), Some(app.id.clone()));
    }

    #[tokio::test]
    async fn pending_claim_resolves_nothing_until_verified() {
        let (state, fake, _guard) = test_state(Tenancy::Multi, &[]).await;
        let app = seed_app(&state, "pending").await;

        let rows = add(&state, &app.id, "shop.example.com", ADMIN)
            .await
            .expect("add");
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].is_verified());
        assert!(!rows[0].token.is_empty());

        // Pending: no route, no cert, no fallback resolution.
        let resolved = db::get_app_by_domain(&state.pool, "shop.example.com")
            .await
            .expect("resolve");
        assert!(resolved.is_none(), "a pending domain gets no TLS");

        // Wrong TXT value fails readably.
        fake.set(
            &dns::challenge_name("shop.example.com"),
            vec!["not-our-token".to_owned()],
        );
        let err = verify(&state, &app.id, "shop.example.com", ADMIN)
            .await
            .expect_err("wrong value must fail");
        assert!(
            err.to_string().contains("does not contain"),
            "readable reason: {err}"
        );

        // No record at all fails readably too.
        fake.set(&dns::challenge_name("shop.example.com"), Vec::new());
        let err = verify(&state, &app.id, "shop.example.com", ADMIN)
            .await
            .expect_err("missing record must fail");
        assert!(
            err.to_string().contains("no TXT record"),
            "readable reason: {err}"
        );

        // The right token flips the claim, which then resolves.
        let token = rows[0].token.clone();
        fake.set(&dns::challenge_name("shop.example.com"), vec![token]);
        let rows = verify(&state, &app.id, "shop.example.com", ADMIN)
            .await
            .expect("verify");
        assert!(rows[0].is_verified());
        let resolved = db::get_app_by_domain(&state.pool, "shop.example.com")
            .await
            .expect("resolve");
        assert_eq!(resolved.map(|a| a.id), Some(app.id.clone()));
    }

    #[tokio::test]
    async fn first_to_verify_wins_and_rivals_are_dropped() {
        let (state, fake, _guard) = test_state(Tenancy::Multi, &[]).await;
        let a = seed_app(&state, "rival-a").await;
        let b = seed_app(&state, "rival-b").await;
        let host = "contested.example.com";

        // Parallel pending claims coexist: no squatting by mere claim.
        add(&state, &a.id, host, ADMIN).await.expect("a claims");
        add(&state, &b.id, host, ADMIN).await.expect("b claims");
        let b_token = db::domain_claim(&state.pool, &b.id, host)
            .await
            .expect("read")
            .expect("b claim")
            .token;

        fake.set(&dns::challenge_name(host), vec![b_token]);
        verify(&state, &b.id, host, ADMIN)
            .await
            .expect("b verifies");

        // B's claim resolves; A's pending row is gone, and A can never win now.
        assert!(db::get_app_by_domain(&state.pool, host)
            .await
            .expect("resolve")
            .is_some_and(|app| app.id == b.id));
        assert!(db::domain_claim(&state.pool, &a.id, host)
            .await
            .expect("read")
            .is_none());
        let err = verify(&state, &a.id, host, ADMIN)
            .await
            .expect_err("loser must fail");
        assert!(
            err.to_string().contains("not attached"),
            "dropped row reads as detached: {err}"
        );

        // A fresh claim by the loser is refused while B holds the name.
        let err = add(&state, &a.id, host, ADMIN)
            .await
            .expect_err("add must fail");
        assert!(
            err.to_string().contains("already verified"),
            "clear refusal: {err}"
        );
    }

    #[tokio::test]
    async fn verify_without_a_resolver_fails_readably() {
        let (mut state, _fake, _guard) = test_state(Tenancy::Multi, &[]).await;
        state.dns = Arc::new(crate::dns::UnavailableResolver::new(
            "no nameservers".to_owned(),
        ));
        let app = seed_app(&state, "noresolv").await;
        add(&state, &app.id, "dark.example.com", ADMIN)
            .await
            .expect("claim");
        let err = verify(&state, &app.id, "dark.example.com", ADMIN)
            .await
            .expect_err("no resolver must fail");
        assert_eq!(err.to_string(), "DNS resolver unavailable: no nameservers");
    }

    #[test]
    fn platform_host_normalizes_the_configured_base_and_extras() {
        let mut cfg = crate::config::config_for_tests();
        cfg.base_domain = "example.com.".into();
        cfg.control_extra_hosts = vec!["Panel.Example.COM.".into()];
        for host in [
            "example.com",
            "console.example.com",
            "panel.example.com",
            "x.panel.example.com",
        ] {
            assert!(platform_host(&cfg, host), "{host} is a platform host");
        }
        assert!(!platform_host(&cfg, "notexample.com"));
    }

    #[tokio::test]
    async fn extra_hosts_and_their_subdomains_are_platform() {
        let (state, _fake, _guard) = test_state(Tenancy::Multi, &["noite.local"]).await;
        let app = seed_app(&state, "extra").await;
        for host in ["noite.local", "myapp.noite.local", "deep.myapp.noite.local"] {
            let err = add(&state, &app.id, host, ADMIN)
                .await
                .expect_err("platform host must be refused");
            assert_eq!(err.to_string(), "hostname belongs to the platform");
        }
        // A sibling suffix that merely shares the tail is claimable.
        add(&state, &app.id, "notnoite.local", ADMIN)
            .await
            .expect("non-platform suffix claims");
    }

    #[tokio::test]
    async fn conflict_messages_carry_no_storage_detail() {
        let (state, fake, _guard) = test_state(Tenancy::Multi, &[]).await;
        let a = seed_app(&state, "static-a").await;
        let b = seed_app(&state, "static-b").await;
        add(&state, &a.id, "held.example.com", ADMIN)
            .await
            .expect("a claims");
        let token = db::domain_claim(&state.pool, &a.id, "held.example.com")
            .await
            .expect("read")
            .expect("a claim")
            .token;
        fake.set(&dns::challenge_name("held.example.com"), vec![token]);
        verify(&state, &a.id, "held.example.com", ADMIN)
            .await
            .expect("a verifies");
        let err = add(&state, &b.id, "held.example.com", ADMIN)
            .await
            .expect_err("rival claim must conflict");
        assert_eq!(
            err.to_string(),
            "hostname is already verified by another app"
        );
    }

    #[tokio::test]
    async fn role_gates_hold_without_a_control_ui() {
        let (state, _fake, _guard) = test_state(Tenancy::Multi, &[]).await;
        let app = seed_app(&state, "gated").await;
        // No role is a refusal on every call, never a default.
        assert!(matches!(
            list(&state, &app.id, None).await,
            Err(ApiError::Forbidden(_))
        ));
        assert!(matches!(
            add(&state, &app.id, "gated.example.com", None).await,
            Err(ApiError::Forbidden(_))
        ));
        assert!(matches!(
            verify(&state, &app.id, "gated.example.com", None).await,
            Err(ApiError::Forbidden(_))
        ));
        assert!(matches!(
            remove(&state, &app.id, "gated.example.com", None).await,
            Err(ApiError::Forbidden(_))
        ));
        // A viewer reads but mutates nothing.
        list(&state, &app.id, Some("view"))
            .await
            .expect("view lists");
        assert!(matches!(
            add(&state, &app.id, "gated.example.com", Some("view")).await,
            Err(ApiError::Forbidden(_))
        ));
        // An admin passes everywhere.
        add(&state, &app.id, "gated.example.com", ADMIN)
            .await
            .expect("admin adds");
        remove(&state, &app.id, "gated.example.com", ADMIN)
            .await
            .expect("admin removes");
    }

    #[tokio::test]
    async fn concurrent_same_app_claims_stay_idempotent() {
        let (state, _fake, _guard) = test_state(Tenancy::Multi, &[]).await;
        let app = seed_app(&state, "racer").await;
        // Start together so the losers check before the winner commits and
        // lose the primary-key race instead of early-returning: a unique
        // violation with our own claim present must list, never 409.
        let barrier = Arc::new(tokio::sync::Barrier::new(8));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let state = state.clone();
            let app_id = app.id.clone();
            let barrier = barrier.clone();
            handles.push(tokio::spawn(async move {
                barrier.wait().await;
                add(&state, &app_id, "race.example.com", ADMIN).await
            }));
        }
        for handle in handles {
            let rows = handle
                .await
                .expect("task")
                .expect("concurrent claim stays idempotent");
            assert_eq!(rows.len(), 1);
        }
        let rows = list(&state, &app.id, ADMIN).await.expect("list");
        assert_eq!(rows.len(), 1, "one claim row, not eight");
    }
    /// CF-backed state: the client points at the stub (token + zone set,
    /// so the CF path engages) and the caller scripts its status.
    async fn cf_state() -> (
        AppState,
        Arc<crate::dns::FakeResolver>,
        crate::testutil::TempDir,
        crate::edge::cf_hostnames::test_stub::Stub,
    ) {
        use crate::edge::cf_hostnames::test_stub::Stub;
        let stub = Stub::start().await;
        let guard = crate::testutil::TempDir::new("noite-domains-cf");
        let mut cfg = stub.cfg();
        cfg.database_url = format!(
            "sqlite:{}?mode=rwc",
            guard.path().join("noite.sqlite").display()
        );
        cfg.tenancy = Tenancy::Multi;
        let (state, fake, guard) = test_state_with(cfg, guard).await;
        (state, fake, guard, stub)
    }

    #[tokio::test]
    async fn cf_add_registers_and_tracks() {
        let (state, _fake, _guard, stub) = cf_state().await;
        let app = seed_app(&state, "cf-add").await;
        let rows = add(&state, &app.id, "shop.example.com", ADMIN)
            .await
            .expect("add");
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].is_verified(), "multi-tenancy claim starts pending");
        // The CF object was registered, and the tracking row names it.
        let calls = stub.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "POST");
        assert_eq!(calls[0].2["hostname"], "shop.example.com");
        let tracked = db::get_cf(&state.pool, "shop.example.com", &app.id)
            .await
            .expect("read tracking")
            .expect("tracking row");
        assert_eq!(tracked.cf_id, "cf-host-1");
        assert_eq!(tracked.cf_status, "pending");
        assert!(!tracked.updated_at.is_empty());
    }

    #[tokio::test]
    async fn cf_verify_pending_stays_pending() {
        let (state, fake, _guard, _stub) = cf_state().await;
        let app = seed_app(&state, "cf-pending").await;
        let rows = add(&state, &app.id, "wait.example.com", ADMIN)
            .await
            .expect("add");
        fake.set(
            &dns::challenge_name("wait.example.com"),
            vec![rows[0].token.clone()],
        );
        // Cloudflare still reports pending: the claim stays pending and
        // the poll records what CF said.
        let rows = verify(&state, &app.id, "wait.example.com", ADMIN)
            .await
            .expect("verify answers pending");
        assert!(!rows[0].is_verified(), "pending CF never flips our claim");
        let tracked = db::get_cf(&state.pool, "wait.example.com", &app.id)
            .await
            .expect("read tracking")
            .expect("tracking row");
        assert_eq!(tracked.cf_status, "pending");
        assert!(
            db::get_app_by_domain(&state.pool, "wait.example.com")
                .await
                .expect("resolve")
                .is_none(),
            "a pending domain gets no TLS"
        );
    }

    #[tokio::test]
    async fn cf_verify_active_flips_and_records() {
        let (state, fake, _guard, stub) = cf_state().await;
        let app = seed_app(&state, "cf-active").await;
        let rows = add(&state, &app.id, "go.example.com", ADMIN)
            .await
            .expect("add");
        fake.set(
            &dns::challenge_name("go.example.com"),
            vec![rows[0].token.clone()],
        );
        stub.set_status("active");
        let rows = verify(&state, &app.id, "go.example.com", ADMIN)
            .await
            .expect("verify");
        assert!(rows[0].is_verified(), "active CF flips our claim");
        let tracked = db::get_cf(&state.pool, "go.example.com", &app.id)
            .await
            .expect("read tracking")
            .expect("tracking row");
        assert_eq!(tracked.cf_status, "active");
        assert!(
            db::get_app_by_domain(&state.pool, "go.example.com")
                .await
                .expect("resolve")
                .is_some_and(|a| a.id == app.id),
            "a verified hostname resolves"
        );
    }

    #[tokio::test]
    async fn cf_remove_deletes_the_object_best_effort() {
        let (state, _fake, _guard, stub) = cf_state().await;
        let app = seed_app(&state, "cf-remove").await;
        add(&state, &app.id, "bye.example.com", ADMIN)
            .await
            .expect("add");
        assert!(
            db::get_cf(&state.pool, "bye.example.com", &app.id)
                .await
                .expect("read tracking")
                .is_some(),
            "tracked before remove"
        );
        remove(&state, &app.id, "bye.example.com", ADMIN)
            .await
            .expect("remove");
        let calls = stub.calls();
        assert!(
            calls
                .iter()
                .any(|(method, _, body)| method == "DELETE" && body["id"] == "cf-host-1"),
            "the CF object is deleted: {calls:?}"
        );
        assert!(
            db::get_cf(&state.pool, "bye.example.com", &app.id)
                .await
                .expect("read tracking")
                .is_none(),
            "tracking goes with the claim"
        );
    }

    #[tokio::test]
    async fn cf_rival_cleanup_removes_the_loser_object() {
        let (state, fake, _guard, stub) = cf_state().await;
        let a = seed_app(&state, "cf-rival-a").await;
        let b = seed_app(&state, "cf-rival-b").await;
        let host = "duel.example.com";
        add(&state, &a.id, host, ADMIN).await.expect("a claims");
        add(&state, &b.id, host, ADMIN).await.expect("b claims");
        let b_token = db::domain_claim(&state.pool, &b.id, host)
            .await
            .expect("read")
            .expect("b claim")
            .token;
        fake.set(&dns::challenge_name(host), vec![b_token]);
        stub.set_status("active");
        verify(&state, &b.id, host, ADMIN)
            .await
            .expect("b verifies");
        // The loser's tracking row is gone and its CF object was deleted.
        assert!(
            db::get_cf(&state.pool, host, &a.id)
                .await
                .expect("read tracking")
                .is_none(),
            "loser tracking is reaped"
        );
        let calls = stub.calls();
        assert!(
            calls.iter().any(|(method, _, _)| method == "DELETE"),
            "the loser CF object is deleted: {calls:?}"
        );
        assert!(
            db::get_cf(&state.pool, host, &b.id)
                .await
                .expect("read tracking")
                .is_some(),
            "winner tracking stays"
        );
    }

    /// A CF echo of a different hostname fails the claim in every build
    /// (not just debug): the stray object is deleted and nothing is
    /// tracked, so no orphan survives the mismatch.
    #[tokio::test]
    async fn cf_echo_mismatch_fails_and_leaves_no_orphan() {
        let (state, _fake, _guard, stub) = cf_state().await;
        stub.set_echo("other.example.com");
        let app = seed_app(&state, "cf-echo").await;
        let err = add(&state, &app.id, "shop.example.com", ADMIN)
            .await
            .expect_err("an echo mismatch fails the claim");
        assert!(
            format!("{err}").contains("different hostname"),
            "mismatch names itself: {err}"
        );
        let calls = stub.calls();
        assert!(
            calls
                .iter()
                .any(|(method, _, body)| method == "DELETE" && body["id"] == "cf-host-1"),
            "the stray CF object is deleted: {calls:?}"
        );
        assert!(
            db::get_cf(&state.pool, "shop.example.com", &app.id)
                .await
                .expect("read tracking")
                .is_none(),
            "no tracking survives a mismatch"
        );
        assert!(
            db::domain_claim(&state.pool, &app.id, "shop.example.com")
                .await
                .expect("read claim")
                .is_none(),
            "the claim rolls back on mismatch"
        );
    }

    /// A failed CF delete retains the tracking row; the next remove of
    /// the same hostname retries the delete even though the claim is
    /// already gone.
    #[tokio::test]
    async fn cf_remove_retains_tracking_until_delete_succeeds() {
        let (state, _fake, _guard, stub) = cf_state().await;
        let app = seed_app(&state, "cf-orphan").await;
        add(&state, &app.id, "keep.example.com", ADMIN)
            .await
            .expect("add");
        stub.set_fail_delete(true);
        remove(&state, &app.id, "keep.example.com", ADMIN)
            .await
            .expect("the claim row still removes");
        assert!(
            db::get_cf(&state.pool, "keep.example.com", &app.id)
                .await
                .expect("read tracking")
                .is_some(),
            "tracking is retained while the CF delete fails"
        );
        stub.set_fail_delete(false);
        remove(&state, &app.id, "keep.example.com", ADMIN)
            .await
            .expect_err("the claim is already gone");
        assert!(
            db::get_cf(&state.pool, "keep.example.com", &app.id)
                .await
                .expect("read tracking")
                .is_none(),
            "the retry reaps the orphan"
        );
        let deletes = stub
            .calls()
            .iter()
            .filter(|(method, _, _)| method == "DELETE")
            .count();
        assert_eq!(deletes, 2, "both attempts reached Cloudflare");
    }

    /// A retained tracking row is reaped by the next add of the same
    /// hostname instead of being overwritten into an orphan.
    #[tokio::test]
    async fn cf_add_reaps_previously_retained_tracking() {
        let (state, _fake, _guard, stub) = cf_state().await;
        let app = seed_app(&state, "cf-reap").await;
        add(&state, &app.id, "again.example.com", ADMIN)
            .await
            .expect("add");
        stub.set_fail_delete(true);
        remove(&state, &app.id, "again.example.com", ADMIN)
            .await
            .expect("claim removes, CF delete fails");
        stub.set_fail_delete(false);
        add(&state, &app.id, "again.example.com", ADMIN)
            .await
            .expect("re-add reaps the retained object and succeeds");
        // Two DELETEs: the failed remove attempt plus the reap before the
        // new registration. Without the reap the count stays at one (the
        // overwrite would orphan the retained object).
        let deletes = stub
            .calls()
            .iter()
            .filter(|(method, _, body)| method == "DELETE" && body["id"] == "cf-host-1")
            .count();
        assert_eq!(
            deletes,
            2,
            "the retained object is deleted before re-registering: {:?}",
            stub.calls()
        );
        assert!(
            db::get_cf(&state.pool, "again.example.com", &app.id)
                .await
                .expect("read tracking")
                .is_some(),
            "the new registration is tracked"
        );
    }

    /// v1 `service::env::list` shows sealed-only names masked (empty
    /// value, secret flag) instead of hiding them.
    #[tokio::test]
    async fn v1_list_masks_sealed_only_names() {
        let (state, _fake, _guard) = test_state(Tenancy::Single, &[]).await;
        let app = seed_app(&state, "mask-v1").await;
        crate::service::env::set(&state, &app.id, "PLAIN", "one")
            .await
            .expect("plaintext set");
        crate::service::env::set_secret(
            &state,
            crate::db::SecretOwner::App,
            &app.id,
            "TOKEN",
            "shh",
        )
        .await
        .expect("sealed set");
        let rows = crate::service::env::list(&state, &app.id)
            .await
            .expect("list");
        let plain = rows
            .iter()
            .find(|r| r.name == "PLAIN")
            .expect("plaintext row");
        assert_eq!(plain.value, "one");
        assert!(!plain.secret, "plaintext rows are not flagged");
        let masked = rows
            .iter()
            .find(|r| r.name == "TOKEN")
            .expect("sealed name listed");
        assert!(masked.value.is_empty(), "sealed value never travels");
        assert!(masked.secret, "sealed names carry the secret flag");
    }
}
