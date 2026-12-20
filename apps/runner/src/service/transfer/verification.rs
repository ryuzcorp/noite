//! Read-only transfer verification projection (stack spec §7).
//!
//! `GET /api/v1/projects/{id}/transfer/verification` answers exactly what the
//! journal already durably holds, in one SQLite read snapshot: the app row,
//! its production `deployment_target`, the target's serving
//! `target_deployment`, its recorded domain claims and Cloudflare
//! observations, and its `project_state`.
//!
//! It is deliberately a projection, not a move step:
//! - it never writes, wakes, publishes a route, calls a store, appends an
//!   event/audit row, or calls Cello;
//! - it never accepts a hostname, SHA, generation, operation key or any other
//!   caller assertion; every value is read from the rows above;
//! - the structural manifest is derived only from `app.deployed_config`, with
//!   no raw config, `vars`, `env`, secret names or secret values in the
//!   response. A hash of the canonical structural identifiers binds the
//!   actual recorded config;
//! - domain rows report the database claim status and the observed
//!   `domain_cf` status separately. No row is marked active from a digest.
//!   Because `domain_cf` records no zone id, the seal says explicitly that
//!   the zone provenance is configured-but-not-recorded (or not configured);
//!   it never claims Cloudflare zone provenance from a hash.
//!
//! The status vocabulary is `ok`, `no_target`, `no_serving_deployment`, or
//! `drift`; issues name every missing or mismatched association found in the
//! same snapshot.

use std::collections::BTreeMap;

use anyhow::Result;
use serde::Serialize;
use sqlx::{FromRow, SqliteConnection, SqlitePool};
use utoipa::ToSchema;

use crate::transfer::transfer::sha256_hex;

const STATUS_OK: &str = "ok";
const STATUS_NO_TARGET: &str = "no_target";
const STATUS_NO_SERVING_DEPLOYMENT: &str = "no_serving_deployment";
const STATUS_DRIFT: &str = "drift";

const MANIFEST_SOURCE: &str = "app.deployed_config";
const CANONICAL_VERSION: u32 = 1;

/// One independent, project-authorized read-only verification projection.
#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TransferVerification {
    /// `ok | no_target | no_serving_deployment | drift`.
    pub status: String,
    /// Every missing/mismatched association found in this snapshot, sorted.
    pub issues: Vec<VerificationIssue>,
    /// The production target row, when it exists.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<VerificationTarget>,
    /// The attempt named by `target.serving_deployment_id`, when found.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt: Option<VerificationAttempt>,
    /// Structural identities derived from the recorded deployed config.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest: Option<VerificationManifest>,
    /// Whether the observed manifest is durably bound to the exact serving
    /// attempt: `verified`, `verified_no_config`, `mismatch`, `unproven`, or
    /// `no_serving_attempt`.
    ///
    /// `target_deployment.activated_config_fingerprint` is written in the
    /// same generation-checked UPDATE as the serving flip. The projection
    /// recomputes the fingerprint of the observed `app.deployed_config` and
    /// compares it to that exact serving row. `verified_no_config` is the
    /// positive match of the explicit no-config value; `unproven` is a
    /// legacy row with no recorded fingerprint (or no matching attempt), and
    /// `mismatch` is a different effective config with the same SHA.
    pub manifest_association: String,
    /// Every domain claim for the project, from `app_domain` rows.
    pub domains: Vec<VerificationDomain>,
    /// Seal over verified claims plus the zone provenance word; absent when
    /// there are no verified claims.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub domain_seal: Option<VerificationDomainSeal>,
    /// `project_state.state`, or `active` when no row exists.
    pub project_state: String,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct VerificationIssue {
    pub code: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct VerificationTarget {
    pub id: String,
    pub app_id: String,
    pub kind: String,
    pub source_ref: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desired_sha: Option<String>,
    pub current_generation: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub serving_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub serving_deployment_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned_reason: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct VerificationAttempt {
    pub id: String,
    pub target_id: String,
    pub generation: i64,
    pub sha: String,
    pub intent: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deploy_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// Canonical structural manifest, excluding every raw/non-structural field.
#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct VerificationManifest {
    pub algorithm: String,
    pub sha256: String,
    pub canonical_version: u32,
    pub source: String,
    pub bindings: TransferBindings,
}

/// Structural binding identities, sorted by canonical JSON. Duplicate
/// declarations are preserved.
#[derive(Debug, Clone, Default, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TransferBindings {
    pub d1: Vec<D1Binding>,
    pub kv: Vec<KvBinding>,
    pub r2: Vec<R2Binding>,
    pub durable_objects: Vec<DurableObjectBinding>,
    pub queues: Vec<QueueBinding>,
    pub workflows: Vec<WorkflowBinding>,
    /// Exact `triggers.crons` schedules from the deployed config, sorted.
    pub crons: Vec<String>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct D1Binding {
    pub binding: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub database_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub database_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct KvBinding {
    pub binding: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct R2Binding {
    pub binding: String,
    pub bucket_name: String,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DurableObjectBinding {
    pub name: String,
    pub class_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub script_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct QueueBinding {
    /// `producer | consumer`.
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binding: Option<String>,
    pub queue: String,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowBinding {
    pub binding: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub class_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub script_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct VerificationDomain {
    pub hostname: String,
    /// `pending | verified`, exactly the `app_domain.status` value.
    pub claim_status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verified_at: Option<String>,
    /// The last `domain_cf.cf_status` seen for this claim, when any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_cf_status: Option<String>,
    /// `configured-not-recorded` or `not-configured`. Never a claim of
    /// Cloudflare zone provenance.
    pub zone_provenance: String,
}

/// Seal over verified claims and the configured zone identity word.
#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct VerificationDomainSeal {
    pub algorithm: String,
    pub sha256: String,
    /// Hash of the configured zone id, not the id itself. `None` when no zone
    /// is configured. This is an identity, not proof any claim was created in
    /// that zone: the database records no zone per claim.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zone_digest: Option<String>,
    /// `configured-not-recorded` or `not-configured`.
    pub zone_provenance: String,
    /// Number of verified claims covered by `sha256`.
    pub verified_domains: usize,
}

#[derive(Debug, FromRow)]
struct AppRow {
    deployed_config: Option<String>,
    last_deploy_sha: Option<String>,
}

#[derive(Debug, FromRow)]
struct TargetRow {
    id: String,
    app_id: String,
    kind: String,
    source_ref: String,
    desired_sha: Option<String>,
    current_generation: i64,
    serving_sha: Option<String>,
    serving_deployment_id: Option<String>,
    pinned_sha: Option<String>,
    pinned_reason: Option<String>,
    created_at: String,
    updated_at: String,
}

#[derive(Debug, FromRow)]
struct AttemptRow {
    id: String,
    target_id: String,
    generation: i64,
    sha: String,
    intent: String,
    status: String,
    deploy_id: Option<String>,
    activated_config_fingerprint: Option<String>,
    created_at: String,
    updated_at: String,
}

#[derive(Debug, FromRow)]
struct DomainRow {
    hostname: String,
    status: String,
    verified_at: Option<String>,
}

#[derive(Debug, FromRow)]
struct CfRow {
    hostname: String,
    cf_status: String,
}

/// Read the projection in the caller's SQLite transaction. `None` means no
/// `app` row exists. This entry point never begins or ends a transaction, so
/// a write transaction can take the same snapshot the public read does; the
/// caller owns commit/rollback.
pub async fn project_verification_in(
    conn: &mut SqliteConnection,
    cf_zone_id: Option<&str>,
    project_id: &str,
) -> Result<Option<TransferVerification>> {
    let app: Option<AppRow> =
        sqlx::query_as("SELECT deployed_config, last_deploy_sha FROM app WHERE id = ?")
            .bind(project_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some(app) = app else {
        return Ok(None);
    };

    let target: Option<TargetRow> = sqlx::query_as(
        "SELECT id, app_id, kind, source_ref, desired_sha, current_generation, \
         serving_sha, serving_deployment_id, pinned_sha, pinned_reason, created_at, updated_at \
         FROM deployment_target WHERE app_id = ? AND source_ref = 'production'",
    )
    .bind(project_id)
    .fetch_optional(&mut *conn)
    .await?;

    let attempt: Option<AttemptRow> = match target
        .as_ref()
        .and_then(|target| target.serving_deployment_id.as_deref())
    {
        Some(deployment_id) => {
            sqlx::query_as(
                "SELECT id, target_id, generation, sha, intent, status, deploy_id, \
                 activated_config_fingerprint, created_at, updated_at \
                 FROM target_deployment WHERE id = ?",
            )
            .bind(deployment_id)
            .fetch_optional(&mut *conn)
            .await?
        }
        None => None,
    };

    let domains: Vec<DomainRow> = sqlx::query_as(
        "SELECT hostname, status, verified_at FROM app_domain WHERE app_id = ? ORDER BY hostname",
    )
    .bind(project_id)
    .fetch_all(&mut *conn)
    .await?;

    let cf_rows: Vec<CfRow> = sqlx::query_as(
        "SELECT hostname, cf_status FROM domain_cf WHERE app_id = ? ORDER BY hostname",
    )
    .bind(project_id)
    .fetch_all(&mut *conn)
    .await?;

    let project_state: Option<String> =
        sqlx::query_scalar("SELECT state FROM project_state WHERE app_id = ?")
            .bind(project_id)
            .fetch_optional(&mut *conn)
            .await?;

    let mut issues = Vec::new();
    let mut status = STATUS_OK.to_string();
    let mut manifest_association = "no_serving_attempt";
    let observed_config_fingerprint =
        crate::config_fingerprint::activated_config_fingerprint(app.deployed_config.as_deref());
    let no_config_fingerprint = crate::config_fingerprint::no_config_fingerprint();
    let observed_config_absent = app
        .deployed_config
        .as_deref()
        .is_none_or(|config| config.trim().is_empty());
    let mut no_config_expected = false;

    let target_view = target.as_ref().map(|row| VerificationTarget {
        id: row.id.clone(),
        app_id: row.app_id.clone(),
        kind: row.kind.clone(),
        source_ref: row.source_ref.clone(),
        desired_sha: row.desired_sha.clone(),
        current_generation: row.current_generation,
        serving_sha: row.serving_sha.clone(),
        serving_deployment_id: row.serving_deployment_id.clone(),
        pinned_sha: row.pinned_sha.clone(),
        pinned_reason: row.pinned_reason.clone(),
        created_at: row.created_at.clone(),
        updated_at: row.updated_at.clone(),
    });

    let attempt_view = attempt.as_ref().map(|row| VerificationAttempt {
        id: row.id.clone(),
        target_id: row.target_id.clone(),
        generation: row.generation,
        sha: row.sha.clone(),
        intent: row.intent.clone(),
        status: row.status.clone(),
        deploy_id: row.deploy_id.clone(),
        created_at: row.created_at.clone(),
        updated_at: row.updated_at.clone(),
    });

    if target.is_none() {
        status = STATUS_NO_TARGET.to_string();
        issue(
            &mut issues,
            "no_production_target",
            "the project has no production deployment target",
        );
    } else if let Some(target) = target.as_ref() {
        let serving_sha = target.serving_sha.as_deref();
        let serving_deployment_id = target.serving_deployment_id.as_deref();
        if serving_sha.is_none() || serving_deployment_id.is_none() {
            status = STATUS_NO_SERVING_DEPLOYMENT.to_string();
            issue(
                &mut issues,
                "no_serving_deployment",
                "the production target names no serving deployment",
            );
        } else {
            match attempt.as_ref() {
                None => issue(
                    &mut issues,
                    "serving_attempt_missing",
                    "the serving deployment id does not name a target_deployment row",
                ),
                Some(attempt) => {
                    if attempt.target_id != target.id {
                        issue(
                            &mut issues,
                            "serving_attempt_target_mismatch",
                            "the serving attempt belongs to another target",
                        );
                    }
                    if Some(attempt.sha.as_str()) != serving_sha {
                        issue(
                            &mut issues,
                            "serving_attempt_sha_mismatch",
                            "the serving attempt sha differs from the target serving sha",
                        );
                    }
                    if attempt.status != "serving" {
                        issue(
                            &mut issues,
                            "serving_attempt_not_serving",
                            "the serving attempt is not in the serving state",
                        );
                    }
                    if target.current_generation != attempt.generation {
                        issue(
                            &mut issues,
                            "generation_drift",
                            "the target current generation differs from the serving attempt generation",
                        );
                    }
                }
            }
            let attempt_matches = attempt.as_ref().is_some_and(|attempt| {
                attempt.target_id == target.id && Some(attempt.sha.as_str()) == serving_sha
            });
            if !attempt_matches {
                manifest_association = "unproven";
                issue(
                    &mut issues,
                    "manifest_association_unproven",
                    "the serving pointer does not name a matching target_deployment row",
                );
            } else {
                let attempt = attempt.as_ref().expect("matched serving attempt");
                match attempt.activated_config_fingerprint.as_deref() {
                    Some(recorded) if recorded == observed_config_fingerprint => {
                        if recorded == no_config_fingerprint {
                            manifest_association = "verified_no_config";
                            no_config_expected = true;
                        } else {
                            manifest_association = "verified";
                        }
                    }
                    Some(_) => {
                        manifest_association = "mismatch";
                        issue(
                            &mut issues,
                            "manifest_association_mismatch",
                            "the serving attempt activated a different effective config than app.deployed_config records",
                        );
                    }
                    None => {
                        manifest_association = "unproven";
                        issue(
                            &mut issues,
                            "manifest_association_unproven",
                            "the serving attempt has no recorded activation fingerprint (legacy/unproven)",
                        );
                    }
                }
            }
            if target.desired_sha.as_deref() != serving_sha {
                issue(
                    &mut issues,
                    "desired_sha_ahead",
                    "the target desired sha differs from the serving sha",
                );
            }
            if app.last_deploy_sha.as_deref() != serving_sha {
                issue(
                    &mut issues,
                    "legacy_serving_mismatch",
                    "the legacy app last_deploy_sha differs from the target serving sha",
                );
            }
        }
    }

    let (manifest, manifest_issues) = if no_config_expected && observed_config_absent {
        // The activation explicitly expected no config and the observed row
        // agrees; that is a positive match, not a missing manifest.
        (None, Vec::new())
    } else {
        manifest_from_deployed_config(app.deployed_config.as_deref())
    };
    issues.extend(manifest_issues);

    let zone_provenance = if cf_zone_id.is_some() {
        "configured-not-recorded"
    } else {
        "not-configured"
    };
    let zone_digest =
        cf_zone_id.map(|zone| sha256_hex(format!("noite-cf-zone-v1\0{zone}").as_bytes()));

    let cf_by_host: BTreeMap<&str, &str> = cf_rows
        .iter()
        .map(|row| (row.hostname.as_str(), row.cf_status.as_str()))
        .collect();

    let domain_views: Vec<VerificationDomain> = domains
        .iter()
        .map(|row| VerificationDomain {
            hostname: row.hostname.clone(),
            claim_status: row.status.clone(),
            verified_at: row.verified_at.clone(),
            observed_cf_status: cf_by_host
                .get(row.hostname.as_str())
                .map(|v| (*v).to_string()),
            zone_provenance: zone_provenance.to_string(),
        })
        .collect();

    let domain_seal = domain_seal(&domain_views, zone_digest.as_deref(), zone_provenance)?;

    if status == STATUS_OK && !issues.is_empty() {
        status = STATUS_DRIFT.to_string();
    }
    sort_issues(&mut issues);

    Ok(Some(TransferVerification {
        status,
        issues,
        target: target_view,
        attempt: attempt_view,
        manifest,
        manifest_association: manifest_association.to_string(),
        domains: domain_views,
        domain_seal,
        project_state: project_state.unwrap_or_else(|| "active".to_string()),
    }))
}

/// Public read wrapper: one deferred transaction around the same projection
/// a write transaction can call directly.
pub async fn project_verification(
    pool: &SqlitePool,
    cf_zone_id: Option<&str>,
    project_id: &str,
) -> Result<Option<TransferVerification>> {
    let mut tx = pool.begin().await?;
    let result = project_verification_in(&mut tx, cf_zone_id, project_id).await;
    match result {
        Ok(value) => {
            tx.rollback().await?;
            Ok(value)
        }
        Err(error) => {
            let _ = tx.rollback().await;
            Err(error)
        }
    }
}

fn issue(issues: &mut Vec<VerificationIssue>, code: &str, detail: &str) {
    issues.push(VerificationIssue {
        code: code.to_string(),
        detail: detail.to_string(),
    });
}

fn sort_issues(issues: &mut Vec<VerificationIssue>) {
    issues.sort_by(|a, b| a.code.cmp(&b.code).then_with(|| a.detail.cmp(&b.detail)));
    issues.dedup_by(|a, b| a.code == b.code && a.detail == b.detail);
}

/// Parse only the structural binding identities out of the recorded
/// wrangler config. Returns `None` when there is no manifest or when any
/// declaration is unidentifiable; in both cases issues explain why.
fn manifest_from_deployed_config(
    deployed_config: Option<&str>,
) -> (Option<VerificationManifest>, Vec<VerificationIssue>) {
    let mut issues = Vec::new();
    let Some(raw) = deployed_config.filter(|raw| !raw.trim().is_empty()) else {
        issue(
            &mut issues,
            "missing_deployed_manifest",
            "app.deployed_config is absent or empty",
        );
        return (None, issues);
    };
    let value: serde_json::Value = match serde_json::from_str(raw) {
        Ok(value) => value,
        Err(_) => {
            issue(
                &mut issues,
                "malformed_deployed_manifest",
                "app.deployed_config is not valid JSON",
            );
            return (None, issues);
        }
    };
    if !value.is_object() {
        issue(
            &mut issues,
            "malformed_deployed_manifest",
            "app.deployed_config is not a JSON object",
        );
        return (None, issues);
    }

    let mut bindings = TransferBindings::default();
    let mut parse_issues = Vec::new();
    bindings.d1 = parse_array_section(&value, "d1_databases", &mut parse_issues, parse_d1);
    bindings.kv = parse_array_section(&value, "kv_namespaces", &mut parse_issues, parse_kv);
    bindings.r2 = parse_array_section(&value, "r2_buckets", &mut parse_issues, parse_r2);
    bindings.durable_objects = parse_durable_objects(&value, &mut parse_issues);
    bindings.queues = parse_queues(&value, &mut parse_issues);
    bindings.workflows =
        parse_array_section(&value, "workflows", &mut parse_issues, parse_workflow);
    bindings.crons = parse_crons(&value, &mut parse_issues);
    issues.extend(parse_issues);

    if !issues.is_empty() {
        return (None, issues);
    }

    if sort_bindings(&mut bindings).is_err() {
        issue(
            &mut issues,
            "malformed_deployed_manifest",
            "the structural manifest could not be canonicalized",
        );
        return (None, issues);
    }

    let canonical = match serde_json::to_value(&bindings).and_then(|value| canonical_json(&value)) {
        Ok(canonical) => canonical,
        Err(_) => {
            issue(
                &mut issues,
                "malformed_deployed_manifest",
                "the structural manifest could not be canonicalized",
            );
            return (None, issues);
        }
    };
    let sha256 = sha256_hex(
        format!("noite-transfer-verification-manifest-v{CANONICAL_VERSION}\0{canonical}")
            .as_bytes(),
    );

    (
        Some(VerificationManifest {
            algorithm: "sha256".to_string(),
            sha256,
            canonical_version: CANONICAL_VERSION,
            source: MANIFEST_SOURCE.to_string(),
            bindings,
        }),
        issues,
    )
}

type BindingParser<T> = fn(
    &serde_json::Map<String, serde_json::Value>,
    &str,
    usize,
    &mut Vec<VerificationIssue>,
) -> Option<T>;

fn parse_array_section<T>(
    value: &serde_json::Value,
    section: &str,
    issues: &mut Vec<VerificationIssue>,
    parse: BindingParser<T>,
) -> Vec<T> {
    let Some(raw) = value.get(section) else {
        return Vec::new();
    };
    let Some(entries) = raw.as_array() else {
        issue(
            issues,
            "malformed_binding_section",
            &format!("{section} is not an array"),
        );
        return Vec::new();
    };
    let mut out = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let Some(object) = entry.as_object() else {
            issue(
                issues,
                "malformed_binding_declaration",
                &format!("{section}[{index}] is not an object"),
            );
            continue;
        };
        if let Some(parsed) = parse(object, section, index, issues) {
            out.push(parsed);
        }
    }
    out
}

fn parse_durable_objects(
    value: &serde_json::Value,
    issues: &mut Vec<VerificationIssue>,
) -> Vec<DurableObjectBinding> {
    let Some(raw) = value.get("durable_objects") else {
        return Vec::new();
    };
    let Some(object) = raw.as_object() else {
        issue(
            issues,
            "malformed_binding_section",
            "durable_objects is not an object",
        );
        return Vec::new();
    };
    let Some(raw_bindings) = object.get("bindings") else {
        return Vec::new();
    };
    let Some(entries) = raw_bindings.as_array() else {
        issue(
            issues,
            "malformed_binding_section",
            "durable_objects.bindings is not an array",
        );
        return Vec::new();
    };
    let mut out = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let Some(entry) = entry.as_object() else {
            issue(
                issues,
                "malformed_binding_declaration",
                &format!("durable_objects.bindings[{index}] is not an object"),
            );
            continue;
        };
        let name = string_field(entry, "name");
        let class_name = string_field(entry, "class_name");
        match (name, class_name) {
            (Some(name), Some(class_name)) => out.push(DurableObjectBinding {
                name,
                class_name,
                script_name: string_field(entry, "script_name"),
            }),
            _ => issue(
                issues,
                "unidentified_binding_declaration",
                &format!("durable_objects.bindings[{index}] has no non-empty name and class_name"),
            ),
        }
    }
    out
}

fn parse_queues(
    value: &serde_json::Value,
    issues: &mut Vec<VerificationIssue>,
) -> Vec<QueueBinding> {
    let Some(raw) = value.get("queues") else {
        return Vec::new();
    };
    if let Some(entries) = raw.as_array() {
        let mut out = Vec::with_capacity(entries.len());
        for (index, entry) in entries.iter().enumerate() {
            let Some(entry) = entry.as_object() else {
                issue(
                    issues,
                    "malformed_binding_declaration",
                    &format!("queues[{index}] is not an object"),
                );
                continue;
            };
            if let Some(parsed) = parse_queue(entry, "producer", index, issues) {
                out.push(parsed);
            }
        }
        return out;
    }
    let Some(object) = raw.as_object() else {
        issue(
            issues,
            "malformed_binding_section",
            "queues is neither an object nor an array",
        );
        return Vec::new();
    };
    let mut out = Vec::new();
    for role in ["producers", "consumers"] {
        let Some(raw_entries) = object.get(role) else {
            continue;
        };
        let Some(entries) = raw_entries.as_array() else {
            issue(
                issues,
                "malformed_binding_section",
                &format!("queues.{role} is not an array"),
            );
            continue;
        };
        for (index, entry) in entries.iter().enumerate() {
            let Some(entry) = entry.as_object() else {
                issue(
                    issues,
                    "malformed_binding_declaration",
                    &format!("queues.{role}[{index}] is not an object"),
                );
                continue;
            };
            let role = if role == "producers" {
                "producer"
            } else {
                "consumer"
            };
            if let Some(parsed) = parse_queue(entry, role, index, issues) {
                out.push(parsed);
            }
        }
    }
    out
}

fn parse_queue(
    entry: &serde_json::Map<String, serde_json::Value>,
    role: &str,
    index: usize,
    issues: &mut Vec<VerificationIssue>,
) -> Option<QueueBinding> {
    let binding = string_field(entry, "binding");
    let queue = string_field(entry, "queue");
    let Some(queue) = queue else {
        issue(
            issues,
            "unidentified_binding_declaration",
            &format!("{role}[{index}] has no non-empty queue"),
        );
        return None;
    };
    if role == "producer" && binding.is_none() {
        issue(
            issues,
            "unidentified_binding_declaration",
            &format!("producer[{index}] has no non-empty binding"),
        );
        return None;
    }
    Some(QueueBinding {
        role: role.to_string(),
        binding,
        queue,
    })
}

/// The deployed cron representation is Wrangler's `triggers.crons` array.
/// Void manifest `schedules[].cron` is translated into exactly this shape by
/// `api::void_platform::manifest::cello_config` before it is recorded, so
/// there is no second deployed representation to guess at. A malformed
/// `triggers`/`crons` or a non-string/empty entry is a typed error; an absent
/// `triggers` or an explicit empty array is a real empty projection.
fn parse_crons(value: &serde_json::Value, issues: &mut Vec<VerificationIssue>) -> Vec<String> {
    let Some(raw_triggers) = value.get("triggers") else {
        return Vec::new();
    };
    let Some(triggers) = raw_triggers.as_object() else {
        issue(
            issues,
            "malformed_cron_section",
            "triggers is not an object",
        );
        return Vec::new();
    };
    let Some(raw_crons) = triggers.get("crons") else {
        return Vec::new();
    };
    let Some(entries) = raw_crons.as_array() else {
        issue(
            issues,
            "malformed_cron_section",
            "triggers.crons is not an array",
        );
        return Vec::new();
    };
    let mut out = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        match entry.as_str().filter(|cron| !cron.trim().is_empty()) {
            Some(cron) => out.push(cron.to_string()),
            None => issue(
                issues,
                "unidentified_cron",
                &format!("triggers.crons[{index}] is not a non-empty string"),
            ),
        }
    }
    out
}

fn parse_d1(
    entry: &serde_json::Map<String, serde_json::Value>,
    section: &str,
    index: usize,
    issues: &mut Vec<VerificationIssue>,
) -> Option<D1Binding> {
    let binding = string_field(entry, "binding");
    let database_name = string_field(entry, "database_name");
    let database_id = string_field(entry, "database_id");
    if binding.is_none() || (database_name.is_none() && database_id.is_none()) {
        issue(
            issues,
            "unidentified_binding_declaration",
            &format!("{section}[{index}] has no non-empty binding and database identity"),
        );
        return None;
    }
    Some(D1Binding {
        binding: binding.unwrap_or_default(),
        database_name,
        database_id,
    })
}

fn parse_kv(
    entry: &serde_json::Map<String, serde_json::Value>,
    section: &str,
    index: usize,
    issues: &mut Vec<VerificationIssue>,
) -> Option<KvBinding> {
    let binding = string_field(entry, "binding");
    let id = string_field(entry, "id");
    let preview_id = string_field(entry, "preview_id");
    if binding.is_none() || (id.is_none() && preview_id.is_none()) {
        issue(
            issues,
            "unidentified_binding_declaration",
            &format!("{section}[{index}] has no non-empty binding and namespace id"),
        );
        return None;
    }
    Some(KvBinding {
        binding: binding.unwrap_or_default(),
        id,
        preview_id,
    })
}

fn parse_r2(
    entry: &serde_json::Map<String, serde_json::Value>,
    section: &str,
    index: usize,
    issues: &mut Vec<VerificationIssue>,
) -> Option<R2Binding> {
    let binding = string_field(entry, "binding");
    let bucket_name = string_field(entry, "bucket_name");
    if binding.is_none() || bucket_name.is_none() {
        issue(
            issues,
            "unidentified_binding_declaration",
            &format!("{section}[{index}] has no non-empty binding and bucket_name"),
        );
        return None;
    }
    Some(R2Binding {
        binding: binding.unwrap_or_default(),
        bucket_name: bucket_name.unwrap_or_default(),
    })
}

fn parse_workflow(
    entry: &serde_json::Map<String, serde_json::Value>,
    section: &str,
    index: usize,
    issues: &mut Vec<VerificationIssue>,
) -> Option<WorkflowBinding> {
    let binding = string_field(entry, "binding");
    let name = string_field(entry, "name");
    let class_name = string_field(entry, "class_name");
    if binding.is_none() || (name.is_none() && class_name.is_none()) {
        issue(
            issues,
            "unidentified_binding_declaration",
            &format!("{section}[{index}] has no non-empty binding and workflow identity"),
        );
        return None;
    }
    Some(WorkflowBinding {
        binding: binding.unwrap_or_default(),
        name,
        class_name,
        script_name: string_field(entry, "script_name"),
    })
}

fn string_field(entry: &serde_json::Map<String, serde_json::Value>, field: &str) -> Option<String> {
    entry
        .get(field)
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
}

fn sort_bindings(bindings: &mut TransferBindings) -> serde_json::Result<()> {
    sort_entries(&mut bindings.d1)?;
    sort_entries(&mut bindings.kv)?;
    sort_entries(&mut bindings.r2)?;
    sort_entries(&mut bindings.durable_objects)?;
    sort_entries(&mut bindings.queues)?;
    sort_entries(&mut bindings.workflows)?;
    bindings.crons.sort();
    Ok(())
}

fn sort_entries<T: Serialize>(entries: &mut Vec<T>) -> serde_json::Result<()> {
    let mut keyed = Vec::with_capacity(entries.len());
    for entry in entries.drain(..) {
        keyed.push((canonical_json(&serde_json::to_value(&entry)?)?, entry));
    }
    keyed.sort_by(|a, b| a.0.cmp(&b.0));
    *entries = keyed.into_iter().map(|(_, entry)| entry).collect();
    Ok(())
}

/// Deterministic JSON with recursively sorted object keys. Array order is
/// preserved (callers sort structural arrays before hashing).
fn canonical_json(value: &serde_json::Value) -> serde_json::Result<String> {
    match value {
        serde_json::Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = String::from("{");
            for (index, key) in keys.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(*key)?);
                out.push(':');
                out.push_str(&canonical_json(&map[*key])?);
            }
            out.push('}');
            Ok(out)
        }
        serde_json::Value::Array(entries) => {
            let mut out = String::from("[");
            for (index, entry) in entries.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&canonical_json(entry)?);
            }
            out.push(']');
            Ok(out)
        }
        other => serde_json::to_string(other),
    }
}

fn domain_seal(
    domains: &[VerificationDomain],
    zone_digest: Option<&str>,
    zone_provenance: &str,
) -> Result<Option<VerificationDomainSeal>> {
    let mut verified: Vec<&VerificationDomain> = domains
        .iter()
        .filter(|domain| domain.claim_status == "verified")
        .collect();
    if verified.is_empty() {
        return Ok(None);
    }
    verified.sort_by(|a, b| a.hostname.cmp(&b.hostname));

    let covered: Vec<serde_json::Value> = verified
        .iter()
        .map(|domain| {
            let mut entry = serde_json::Map::new();
            entry.insert(
                "hostname".to_string(),
                serde_json::Value::String(domain.hostname.clone()),
            );
            entry.insert(
                "claimStatus".to_string(),
                serde_json::Value::String(domain.claim_status.clone()),
            );
            entry.insert(
                "observedCfStatus".to_string(),
                domain
                    .observed_cf_status
                    .as_ref()
                    .map(|status| serde_json::Value::String(status.clone()))
                    .unwrap_or(serde_json::Value::Null),
            );
            entry.insert(
                "zoneProvenance".to_string(),
                serde_json::Value::String(domain.zone_provenance.clone()),
            );
            serde_json::Value::Object(entry)
        })
        .collect();

    let canonical = canonical_json(&serde_json::Value::Array(covered))?;
    let sha256 = sha256_hex(
        format!(
            "noite-transfer-verification-domains-v1\0{}\0{}",
            canonical,
            zone_digest.unwrap_or("")
        )
        .as_bytes(),
    );
    Ok(Some(VerificationDomainSeal {
        algorithm: "sha256".to_string(),
        sha256,
        zone_digest: zone_digest.map(str::to_string),
        zone_provenance: zone_provenance.to_string(),
        verified_domains: verified.len(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(raw: &str) -> (Option<VerificationManifest>, Vec<VerificationIssue>) {
        manifest_from_deployed_config(Some(raw))
    }

    #[test]
    fn structural_manifest_is_stable_and_excludes_non_structural_fields() {
        let first = r#"{
            "name": "shop",
            "vars": {"TOKEN": "super-secret", "URL": "https://example.test"},
            "secrets": {"API_KEY": "also-secret"},
            "d1_databases": [
                {"binding": "B", "database_name": "b", "database_id": "id-b", "migrations_dir": "m"},
                {"binding": "A", "database_name": "a"}
            ],
            "triggers": {"crons": ["0 0 * * *", "*/5 * * * *"]}
        }"#;
        let second = r#"{
            "d1_databases": [
                {"binding": "A", "database_name": "a"},
                {"binding": "B", "database_name": "b", "database_id": "id-b"}
            ],
            "triggers": {"crons": ["*/5 * * * *", "0 0 * * *"]},
            "vars": {"URL": "https://other.test"},
            "name": "renamed"
        }"#;
        let (a, issues) = manifest(first);
        assert!(issues.is_empty(), "{issues:?}");
        let (b, issues) = manifest(second);
        assert!(issues.is_empty(), "{issues:?}");
        let a = a.expect("manifest a");
        let b = b.expect("manifest b");
        assert_eq!(a.sha256, b.sha256);
        assert_eq!(a.bindings.d1.len(), 2);
        assert_eq!(a.bindings.d1[0].binding, "A");
        assert_eq!(a.bindings.d1[1].binding, "B");
        assert_eq!(a.bindings.crons, vec!["*/5 * * * *", "0 0 * * *"]);
        let serialized = serde_json::to_string(&a).unwrap();
        assert!(!serialized.contains("super-secret"));
        assert!(!serialized.contains("also-secret"));
        assert!(!serialized.contains("migrations_dir"));
    }

    #[test]
    fn duplicate_declarations_are_preserved_and_affect_the_digest() {
        let one = r#"{"r2_buckets": [{"binding": "B", "bucket_name": "bucket"}]}"#;
        let twice = r#"{"r2_buckets": [{"binding": "B", "bucket_name": "bucket"}, {"binding": "B", "bucket_name": "bucket"}]}"#;
        let (a, _) = manifest(one);
        let (b, _) = manifest(twice);
        let a = a.expect("one");
        let b = b.expect("two");
        assert_eq!(b.bindings.r2.len(), 2);
        assert_ne!(a.sha256, b.sha256);
    }

    #[test]
    fn absent_or_malformed_config_has_no_manifest_hash() {
        let (absent, issues) = manifest_from_deployed_config(None);
        assert!(absent.is_none());
        assert_eq!(issues[0].code, "missing_deployed_manifest");
        let (malformed, issues) = manifest("{not json");
        assert!(malformed.is_none());
        assert_eq!(issues[0].code, "malformed_deployed_manifest");
        let (non_object, issues) = manifest("[]");
        assert!(non_object.is_none());
        assert_eq!(issues[0].code, "malformed_deployed_manifest");
    }

    #[test]
    fn unidentifiable_declarations_are_errors_not_empty_entries() {
        let (manifest, issues) = manifest(
            r#"{
                "d1_databases": [{"binding": "", "database_name": ""}],
                "kv_namespaces": [{"binding": "KV"}],
                "r2_buckets": [{"binding": "R2"}],
                "durable_objects": {"bindings": [{"name": "DO"}]},
                "queues": {"producers": [{"queue": "q"}]},
                "workflows": [{"binding": "WF"}]
            }"#,
        );
        assert!(manifest.is_none());
        let unidentified = issues
            .iter()
            .filter(|issue| issue.code == "unidentified_binding_declaration")
            .count();
        assert_eq!(unidentified, 6, "{issues:?}");
    }

    #[test]
    fn all_supported_structural_sections_are_read() {
        let (manifest, issues) = manifest(
            r#"{
                "d1_databases": [{"binding": "DB", "database_name": "db"}],
                "kv_namespaces": [{"binding": "KV", "id": "kv-id"}],
                "r2_buckets": [{"binding": "R2", "bucket_name": "bucket"}],
                "durable_objects": {"bindings": [{"name": "DO", "class_name": "Room", "script_name": "worker"}]},
                "queues": {
                    "producers": [{"binding": "Q", "queue": "jobs"}],
                    "consumers": [{"queue": "jobs"}]
                },
                "workflows": [{"binding": "WF", "name": "workflow", "class_name": "Wf"}]
            }"#,
        );
        assert!(issues.is_empty(), "{issues:?}");
        let manifest = manifest.expect("manifest");
        assert_eq!(manifest.bindings.d1.len(), 1);
        assert_eq!(manifest.bindings.kv.len(), 1);
        assert_eq!(manifest.bindings.r2.len(), 1);
        assert_eq!(manifest.bindings.durable_objects.len(), 1);
        assert_eq!(manifest.bindings.queues.len(), 2);
        assert_eq!(manifest.bindings.workflows.len(), 1);
    }

    #[test]
    fn deployed_cron_schedules_are_exact_or_typed_errors() {
        let (parsed, issues) = manifest(r#"{"triggers":{"crons":["0 0 * * *","*/5 * * * *"]}}"#);
        assert!(issues.is_empty(), "{issues:?}");
        let parsed = parsed.expect("manifest");
        assert_eq!(parsed.bindings.crons, vec!["*/5 * * * *", "0 0 * * *"]);

        let (no_cron, issues) = manifest(r#"{"triggers":{"crons":[]}}"#);
        assert!(issues.is_empty(), "{issues:?}");
        assert!(no_cron.expect("manifest").bindings.crons.is_empty());

        let (malformed, issues) = manifest(r#"{"triggers":{"crons":"* * * * *"}}"#);
        assert!(malformed.is_none());
        assert_eq!(issues[0].code, "malformed_cron_section");

        let (unidentified, issues) = manifest(r#"{"triggers":{"crons":[""]}}"#);
        assert!(unidentified.is_none());
        assert_eq!(issues[0].code, "unidentified_cron");
    }
}
