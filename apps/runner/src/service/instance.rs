//! Install-level reads: health, readiness, and the state stream frame.
//!
//! `health`/`ready` answer for the whole install (not one project), so they
//! live here instead of beside the project CRUD in [`super::projects`].

use serde_json::json;

use crate::config::Tenancy;
use crate::AppState;
use crate::{Readiness, ReadyFailure};

/// Live cgroup contribution to `/ready`: a failed fleet limit trips
/// install-wide containment after boot, so `multi` and `cloud` refuse
/// exactly like a boot-time failure while `single` keeps warning.
pub(crate) fn cgroup_readiness(
    tenancy: &Tenancy,
    active: bool,
    detail: &str,
) -> Option<ReadyFailure> {
    (!active && tenancy.enforces_isolation()).then(|| ReadyFailure::Cgroups(detail.to_string()))
}

/// Install-level fleet caps `/ready` reports, so `make doctor` and the e2e
/// lane can see the ceilings a project's `PUT …/limits` is validated
/// against (per-project overrides are in the project's limits view).
pub(crate) fn fleet_limits_status(cfg: &crate::config::Config) -> serde_json::Value {
    use crate::service::limits::MAX_FLEET_CPU_PERCENT;
    let cpu_default = cfg.fleet_cpu_percent();
    json!({
        "memory_mb": cfg.fleet_memory_mb,
        "cpu_max": cfg.fleet_cpu_max,
        "cpu_max_percent": cpu_default,
        "cpu_max_percent_max": cpu_default.unwrap_or(MAX_FLEET_CPU_PERCENT as u32),
        "pids_max": crate::fleet::cgroups::FLEET_PIDS_MAX,
    })
}

/// The machine-readable external-ingress proof `/ready` publishes:
/// `trusted_uids` is the full configured list in trust order and
/// `trusted_uid` stays the first entry for pre-list readers. `policy` is
/// `owner-match` only after the live chain parsed, never just because a
/// table applied.
pub(crate) fn edge_ingress_value(uids: &[u32], bind: &str, ok: bool) -> serde_json::Value {
    json!({
        "mode": "external",
        "bind": bind,
        "trusted_uids": uids,
        "trusted_uid": uids.first(),
        "policy": if ok { "owner-match" } else { "invalid" },
        "netns": crate::host::netisolation::netns_inode(),
    })
}

pub async fn health(state: &AppState) -> serde_json::Value {
    // Busy when a deploy holds the runner: informational for operators
    // (in-process gates read the deploy map directly, not this endpoint).
    let busy = !crate::deploy::snapshot_claimed(&state.deploying)
        .await
        .is_empty();
    json!({ "busy": busy, "ok": true, "service": "noite-runner" })
}

/// Readiness for the edge (SPEC, Readiness; Farol: no control fleet): 200
/// only when all hold — first reconcile pass, bucket reachable (head-bucket
/// cached 5 s), multi-tenancy isolation checks passed, Caddy's last config
/// load accepted. Body names the failing ones so one healthcheck fits
/// Compose, Railway, Coolify and Fly.
pub async fn readiness(state: &AppState) -> (bool, serde_json::Value) {
    let reconciled = state.ready.load(std::sync::atomic::Ordering::Relaxed);
    // The slow probes run side by side, so none delays the others.
    let (bucket, isolation, (ingress, edge_ingress), (cgroups_active, cgroups_detail), source) = tokio::join!(
        bucket_probe(state),
        isolation_probe(state),
        ingress_probe(state),
        async { crate::fleet::cgroups::status() },
        source_probe(state),
    );
    let mut failures: Vec<ReadyFailure> = Vec::new();
    failures.extend(bucket);
    failures.extend(isolation);
    failures.extend(ingress);
    // Per-fleet cgroups (SPEC, Tenant isolation): the live status, not the
    // boot snapshot — a fleet limit refused after boot trips install-wide
    // containment, and `multi` refuses exactly like a boot-time failure
    // while `single` keeps warning. Reported on both answers so
    // `make doctor` and the e2e lane can assert containment is live, not
    // just "not failing".
    if let Some(failure) = cgroup_readiness(&state.config.tenancy, cgroups_active, &cgroups_detail)
    {
        failures.push(failure);
    }
    {
        let (ok, detail) = crate::edge::caddy::admin_status();
        if !ok {
            failures.push(ReadyFailure::Caddy(detail));
        }
    }
    failures.extend(source);
    // Fleet nodes are spawned with `--require-drain-proof`, the strict exit
    // status a migration quiesce trusts. The engine-manifest pin cannot prove
    // a CLI flag, so boot probes the binary's `--help`; an unproven flag
    // refuses readiness instead of serving fleets whose every quiesce would be
    // a 409. No recorded report is not a failure here: the boot gate records
    // one before the server starts, and test harnesses that never run `main`
    // keep their readiness surface.
    if let Some(report) = crate::sandbox::engine::manifest::boot::report() {
        if !report.drain_proof {
            failures.push(ReadyFailure::DrainProof(report.drain_proof_detail.clone()));
        }
    }
    let readiness = Readiness::resolve(reconciled, failures);
    let failing = readiness.failing();
    let credentials = state.isolation.read().await.credentials.clone();
    let snapshot = state.state_sync.snapshot_status();
    let credential_sweep = crate::credentials::orphan_sweep_status();
    // Sandbox plane: informational only, never fails the gate.
    let sandbox = crate::sandbox::plane::sandbox_status(state.config.sandbox_disabled);
    let cloud_without_isolation = state.config.tenancy.is_cloud() && !state.config.cookie_isolation;
    let body = json!({ "ok": failing.is_empty(), "service": "noite-runner",
        "tenancy": state.config.tenancy.as_str(),
        // Shared-domain cookie isolation: on by default in cloud, so off
        // there means an explicit opt-out (warned at boot). Informational
        // only — never fails the gate — but visible next to the tenancy.
        "cookie_isolation": {
            "enabled": state.config.cookie_isolation,
            "warning": cloud_without_isolation.then_some(
                "NOITE_COOKIE_ISOLATION=0 with NOITE_TENANCY=cloud: app cookies are not isolated on shared base domains"
            ),
        },
        "cgroups": { "active": cgroups_active, "detail": cgroups_detail },
        "edge_ingress": edge_ingress,
        // The install ceilings every project's CPU/pids override is
        // validated against; per-project values read from the limits view.
        "fleet_limits": fleet_limits_status(&state.config),
        "credentials": credentials,
        "credential_sweep": credential_sweep,
        "snapshot": snapshot,
        "sandbox": sandbox,
        // Informational: never fails the gate, but an operator reading
        // `make doctor` sees the charge and how close it is to the limit.
        "memory": crate::fleet::memory::usage().unwrap_or(serde_json::Value::Null),
        // The capped build leaf: a null here means cgroups were unavailable
        // and builds are uncapped, which `cgroups.detail` already explains.
        "build": crate::fleet::cgroups::build_status(),
        "failing": failing });
    (readiness.ok(), body)
}

/// Bucket HEAD for `/ready`, cached 5 s: one head-bucket per 5 s. It
/// errors only on transport/auth, which is exactly "unreachable".
async fn bucket_probe(state: &AppState) -> Option<ReadyFailure> {
    let now = std::time::Instant::now();
    let (ok, detail, at) = state.bucket_ok.read().await.clone();
    if now.duration_since(at).as_secs() >= 5 || !ok {
        let reachable = bucket_reachable(&state.config).await;
        *state.bucket_ok.write().await = (reachable.0, reachable.1.clone(), now);
        if !reachable.0 {
            return Some(ReadyFailure::Bucket(reachable.1));
        }
        return None;
    }
    if !ok {
        Some(ReadyFailure::Bucket(detail))
    } else {
        None
    }
}

/// Live isolation verdict: a capability that failed after boot blocks here
/// exactly like a boot-time failure. Only an enforcing install (`multi`,
/// `cloud`) blocks; single runs the checks and warns.
async fn isolation_probe(state: &AppState) -> Option<ReadyFailure> {
    let iso = state.isolation.read().await;
    let iso_failures = iso.failures();
    if iso.blocked() {
        Some(ReadyFailure::Isolation(iso_failures.join("; ")))
    } else {
        None
    }
}

/// External ingress: the loopback edge must still carry the strict nft
/// OUTPUT allowlist. A missing, widened or reordered live chain means a
/// tenant uid could spoof the visitor address, so `/ready` fails even if
/// every other probe is green. `edge_ingress` is the machine-readable
/// proof the co-located authority preflights (policy is `owner-match`
/// only after the live chain parsed, never just because a table applied).
///
/// SECURITY: this stays a live `nft` read on every request — never a cache.
/// A cached proof would keep reporting "owner-match" after the chain was
/// widened, and the gate would fail open.
async fn ingress_probe(state: &AppState) -> (Option<ReadyFailure>, serde_json::Value) {
    if !state.config.external_ingress {
        return (None, serde_json::Value::Null);
    }
    let uids = &state.config.external_ingress_uids;
    let (ok, detail) = if uids.is_empty() {
        (false, "NOITE_EXTERNAL_INGRESS_UID is not set".to_string())
    } else {
        crate::host::netisolation::ingress_status(uids, &state.config.tunnel_edge_bind).await
    };
    let failure = (!ok).then_some(ReadyFailure::Ingress(detail));
    (
        failure,
        edge_ingress_value(uids, &state.config.tunnel_edge_bind, ok),
    )
}

/// Project source plane: the supervised platform node answers its control
/// API while up. A stopped or unreachable node fails readiness so the
/// edge stops routing pushes to a runner that cannot store them; git
/// routes answer 502 until the node is back.
///
/// Bounded: the operator-token read waits on the pool and the control probe
/// waits on HTTP with no timeout of its own, so neither may hold `/ready`
/// past this. A timeout fails closed, like an unreachable node.
async fn source_probe(state: &AppState) -> Option<ReadyFailure> {
    let probed = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        match crate::source::platform::host_client(&state.pool, &state.config).await {
            Ok(client) => crate::source::platform::probe(&client).await.err(),
            Err(e) => Some(format!("no operator token: {e:#}")),
        }
    })
    .await;
    match probed {
        Ok(None) => None,
        Ok(Some(detail)) => Some(ReadyFailure::Source(detail)),
        Err(_) => Some(ReadyFailure::Source("source probe timed out".to_string())),
    }
}

pub(crate) async fn bucket_reachable(cfg: &crate::config::Config) -> (bool, String) {
    // One head-bucket per 5 s (cached by the caller): false only on
    // transport/auth failure, which is exactly "unreachable".
    if crate::host::s3::s3_head_bucket(cfg).await {
        (true, String::new())
    } else {
        (false, format!("head-bucket {} unreachable", cfg.s3_bucket))
    }
}
