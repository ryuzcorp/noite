//! Read-only validation of an operator transfer artifact (stack spec §7).
//!
//! An export writes `manifest.json` last and records its size/SHA-256 in the
//! `ExportReceipt` returned to the operator. This module checks a downloaded
//! artifact against that **trusted receipt**, supplied by the authenticated
//! operator over a channel other than the object store, and against the
//! expected project identity, operation key, certified fence id and the
//! configured artifact root. Nothing here is an importer: no object is
//! installed, no fence is changed, no Cello process is started and no secret
//! value is decrypted.
//!
//! Trust boundary:
//! - The store endpoint, credentials and root prefix come from the caller
//!   (`ArtifactSource`), never from the manifest.
//! - A manifest string never grants networking authority, an absolute local
//!   path, a command or a key outside the configured root.
//! - The receipt must already be authenticated. A caller that cannot prove it
//!   came from the export operation gets no security claim from this module.
//!
//! What is verified:
//! - the exact manifest key, length and SHA-256 against the receipt *before*
//!   the bytes are parsed;
//! - exact `noite-transfer-manifest-v1` shape (`deny_unknown_fields`) and the
//!   bound project id/slug, operation key, fence id, destination and counts;
//! - the normalized object families: the project document, one blank owner
//!   record per materialized cell at the source epoch, cell objects only for
//!   those cells (no LTX without an owner), optional git bundle, R2 objects,
//!   both portable KV blob namespaces, and D1 declarations mapped by their
//!   pinned Cello cell (declared-but-absent D1 stays accepted);
//! - downloaded manifest, project and owner bytes' size, SHA-256 and exact
//!   header set *before* their content is consumed;
//! - optional exact inventory (only where the scoped credential may list).
//!
//! What is not claimed: digest validation proves what the store returned at
//! verification time, not that every source writer had drained when the export
//! read it. The manifest's snapshot caveat is checked and returned, not
//! upgraded into a point-in-time guarantee.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::Deserialize;

use super::export::{
    d1_cell_scope, CellView, D1View, ExportReceipt, Manifest, ObjectEntry, ProjectDoc, ProjectHead,
    SecretsView, SourceView, EXCLUDED, SNAPSHOT_DETAIL,
};
use super::{
    destination_key, normalize_prefix, MANIFEST_FORMAT, MAX_FENCE_ID_BYTES, MAX_OBJECT_KEY_BYTES,
    MAX_OPERATION_KEY_BYTES, PROJECT_FORMAT,
};
use crate::config::canonical_transfer_endpoint;
use crate::db;
use crate::service::limits::LimitsView;
use crate::transfer::transfer::{self, Keys, Store};

/// Hard cap on the manifest bytes read into memory. The manifest is a small
/// inventory document; anything past this is a broken or hostile artifact.
pub(crate) const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;
/// Hard cap on the project document (limits, env and secret names only).
pub(crate) const MAX_PROJECT_BYTES: u64 = 4 * 1024 * 1024;
/// Hard cap on one blank owner record.
pub(crate) const MAX_OWNER_BYTES: u64 = 64 * 1024;
/// One object exceeds what the exporter's single-PUT path can ever write.
pub(crate) const MAX_OBJECT_BYTES: u64 = 5 * 1024 * 1024 * 1024;

/// Ceilings for one artifact inventory. A caller may lower them per project;
/// values above the ceiling are refused rather than treated as a larger
/// budget.
const HARD_MAX_OBJECTS: u64 = 1_000_000;
const HARD_MAX_BYTES: u64 = 100 * 1024 * 1024 * 1024 * 1024; // 100 TiB

/// The configured artifact location and operation-scoped credentials. The
/// manifest never supplies any of these.
pub(crate) struct ArtifactSource {
    /// Endpoint and bucket of the artifact store, from configuration.
    pub store: Store,
    /// Credentials scoped to the artifact root.
    pub keys: Keys,
    /// Preconfigured artifact root prefix; empty means the bucket root.
    pub root: String,
}

/// The trusted receipt and the identity the operator expects it to belong to.
pub(crate) struct ExpectedTransfer {
    pub project_id: String,
    pub project_slug: String,
    pub operation_key: String,
    pub fence_id: String,
    /// The receipt returned by the export operation, authenticated on another
    /// channel. Its manifest metadata is checked before the manifest is parsed.
    pub receipt: ExportReceipt,
    pub limits: ArtifactLimits,
    /// List the artifact root and refuse any object not in the manifest. Off
    /// by default: the scoped credential may only hold GetObject.
    pub strict_inventory: bool,
}

/// Bounds on one transfer inventory.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ArtifactLimits {
    pub max_objects: u64,
    pub max_bytes: u64,
}

impl Default for ArtifactLimits {
    fn default() -> Self {
        Self {
            max_objects: HARD_MAX_OBJECTS,
            max_bytes: HARD_MAX_BYTES,
        }
    }
}

/// One materialized cell, with its verified blank owner record and the exact
/// source objects that belong to it.
#[derive(Debug, Clone)]
pub(crate) struct VerifiedCell {
    pub cell: String,
    /// Source owner node recorded in the manifest (not the blank record).
    pub source_node: String,
    /// Source epoch; the destination writer starts at `epoch + 1`.
    pub epoch: u64,
    pub owner: ObjectEntry,
    /// Every cell object except `own.json`, sorted by key.
    pub data: Vec<ObjectEntry>,
}

/// The optional git bundle, checked against the manifest's `git` view.
#[derive(Debug, Clone)]
pub(crate) struct VerifiedGit {
    pub state: String,
    pub entry: Option<ObjectEntry>,
    pub head: Option<String>,
    pub refs: BTreeMap<String, String>,
}

/// The immutable, normalized plan a phase-4 importer consumes. Every entry is
/// a manifest object that already passed the envelope checks; the plan itself
/// installs nothing.
#[derive(Debug, Clone)]
pub(crate) struct VerifiedTransfer {
    pub manifest: Manifest,
    pub project: ProjectDoc,
    pub project_object: ObjectEntry,
    pub cells: Vec<VerifiedCell>,
    pub d1: Vec<D1View>,
    pub git: VerifiedGit,
    pub r2: Vec<ObjectEntry>,
    pub kv_blobs: Vec<ObjectEntry>,
    pub kv_blobs_v2: Vec<ObjectEntry>,
}

/// Stable API code for one verification refusal. The importer maps these to
/// 409s and keeps a store failure (an outage, not a bad artifact) separate.
impl ArtifactError {
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::Store(error) => error.code(),
            Self::Source(_) => "transfer_artifact_source_invalid",
            Self::Receipt(_) => "transfer_receipt_invalid",
            Self::Manifest(_) => "transfer_manifest_invalid",
            Self::Project(_) => "transfer_project_invalid",
            Self::Owner { .. } => "transfer_owner_record_invalid",
            Self::Object { .. } => "transfer_object_mismatch",
            Self::WakeNotExported { .. } => "transfer_wake_not_exported",
            Self::ExtraObject { .. } => "transfer_artifact_extra_object",
            Self::Limit(_) => "transfer_artifact_too_large",
        }
    }

    /// A store/transport failure says nothing about the artifact, so an
    /// importer must answer 5xx and let the caller retry. A missing or
    /// tampered object is a data mismatch (the artifact is wrong), not an
    /// outage, and stays a 409.
    pub(crate) fn is_store_failure(&self) -> bool {
        match self {
            Self::Store(error) => matches!(
                error,
                transfer::TransferError::Store { .. }
                    | transfer::TransferError::Transport { .. }
                    | transfer::TransferError::Spool { .. }
                    | transfer::TransferError::Listing { .. }
            ),
            _ => false,
        }
    }
}

/// Typed verification refusal. A store/transport failure is kept separate so
/// a caller can retry; every other variant is an artifact mismatch.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ArtifactError {
    #[error("transfer artifact store: {0}")]
    Store(#[from] transfer::TransferError),
    #[error("transfer artifact source is invalid: {0}")]
    Source(String),
    #[error("trusted export receipt is invalid: {0}")]
    Receipt(String),
    #[error("transfer manifest is invalid: {0}")]
    Manifest(String),
    #[error("transfer project document is invalid: {0}")]
    Project(String),
    #[error("cell {cell} owner record is invalid: {detail}")]
    Owner { cell: String, detail: String },
    #[error("object {key} is invalid: {detail}")]
    Object { key: String, detail: String },
    #[error("object {key} is a wake object; wake data is never exported")]
    WakeNotExported { key: String },
    #[error("object {key} is in the artifact store but not in the manifest")]
    ExtraObject { key: String },
    #[error("transfer artifact exceeds its inventory limit: {0}")]
    Limit(String),
}

/// Validate an exported artifact end to end without writing to any store.
pub(crate) async fn verify_transfer_artifact(
    source: &ArtifactSource,
    expected: &ExpectedTransfer,
) -> Result<VerifiedTransfer, ArtifactError> {
    let layout = Layout::build(source, expected)?;

    // The manifest is checked against the trusted receipt's exact key, length
    // and digest before a single byte is parsed.
    let manifest_limit = usize::try_from(MAX_MANIFEST_BYTES).unwrap_or(usize::MAX);
    let (manifest_bytes, manifest_fetched) = transfer::fetch_bounded(
        &source.store,
        &source.keys,
        &layout.manifest_key(),
        manifest_limit,
    )
    .await?;
    if manifest_fetched.size != expected.receipt.manifest_size {
        return Err(ArtifactError::Receipt(format!(
            "manifest length {} does not match the receipt's {}",
            manifest_fetched.size, expected.receipt.manifest_size
        )));
    }
    if manifest_fetched.sha256 != expected.receipt.manifest_sha256 {
        return Err(ArtifactError::Receipt(
            "manifest SHA-256 does not match the trusted receipt".into(),
        ));
    }
    compare_header_set(
        &layout.manifest_key(),
        &transfer::header_map(&manifest_fetched.headers),
        &generated_headers("application/json", &[("x-amz-meta-noite-kind", "manifest")]),
    )
    .map_err(|error| match error {
        ArtifactError::Object { detail, .. } => ArtifactError::Manifest(detail),
        other => other,
    })?;
    let manifest = parse_manifest(&manifest_bytes)?;
    let classification = validate_manifest(&layout, &expected.receipt, &manifest)?;

    // The project document and every blank owner record are small enough to
    // read bounded; their bytes are compared with the manifest entry before
    // the content is parsed.
    let project_entry = &manifest.objects[classification.project];
    let project = read_project(source, &layout, &manifest, project_entry).await?;
    let mut cells = Vec::with_capacity(manifest.cells.len());
    for view in &manifest.cells {
        let owner_index = classification
            .owners
            .get(&view.cell)
            .copied()
            .ok_or_else(|| ArtifactError::Owner {
                cell: view.cell.clone(),
                detail: "no owner record in the manifest object list".into(),
            })?;
        let owner_entry = &manifest.objects[owner_index];
        let owner = read_blank_owner(source, owner_entry, view).await?;
        let data = classification
            .cell_data
            .get(&view.cell)
            .map(|indices| {
                let mut objects: Vec<ObjectEntry> = indices
                    .iter()
                    .map(|index| manifest.objects[*index].clone())
                    .collect();
                objects.sort_by(|a, b| a.key.cmp(&b.key));
                objects
            })
            .unwrap_or_default();
        cells.push(VerifiedCell {
            cell: view.cell.clone(),
            source_node: view.node.clone(),
            epoch: view.epoch,
            owner,
            data,
        });
    }
    cells.sort_by(|a, b| a.cell.cmp(&b.cell));

    let git = build_git(&manifest, &classification)?;
    let mut r2: Vec<ObjectEntry> = classification
        .r2
        .iter()
        .map(|index| manifest.objects[*index].clone())
        .collect();
    r2.sort_by(|a, b| a.key.cmp(&b.key));
    let mut kv_blobs: Vec<ObjectEntry> = classification
        .kv_blobs
        .iter()
        .map(|index| manifest.objects[*index].clone())
        .collect();
    kv_blobs.sort_by(|a, b| a.key.cmp(&b.key));
    let mut kv_blobs_v2: Vec<ObjectEntry> = classification
        .kv_blobs_v2
        .iter()
        .map(|index| manifest.objects[*index].clone())
        .collect();
    kv_blobs_v2.sort_by(|a, b| a.key.cmp(&b.key));

    if layout.strict_inventory {
        ensure_no_extra_objects(source, &layout, &manifest).await?;
    }

    Ok(VerifiedTransfer {
        project,
        project_object: project_entry.clone(),
        cells,
        d1: manifest.d1.clone(),
        git,
        r2,
        kv_blobs,
        kv_blobs_v2,
        manifest,
    })
}

/// Stream one manifest object to `dest` while hashing it, then prove its
/// size, SHA-256 and exact header set match the entry before returning. A
/// mismatch removes the spool file: an unverified body is never handed back
/// for installation.
pub(crate) async fn spool_verified_object(
    source: &ArtifactSource,
    entry: &ObjectEntry,
    dest: &Path,
) -> Result<(), ArtifactError> {
    validate_object_envelope(entry)?;
    let fetched = match transfer::fetch_to_file_bounded(
        &source.store,
        &source.keys,
        &entry.key,
        dest,
        entry.size,
    )
    .await
    {
        Ok(fetched) => fetched,
        Err(transfer::TransferError::ReadLimit { .. }) => {
            let _ = tokio::fs::remove_file(dest).await;
            return Err(ArtifactError::Object {
                key: entry.key.clone(),
                detail: "body is larger than the manifest size".into(),
            });
        }
        Err(error) => {
            let _ = tokio::fs::remove_file(dest).await;
            return Err(error.into());
        }
    };
    if let Err(error) = compare_entry(entry, &fetched) {
        let _ = tokio::fs::remove_file(dest).await;
        return Err(error);
    }
    Ok(())
}

/// The configured artifact location, normalized and bound to the trusted
/// receipt.
struct Layout {
    root: String,
    fleet_prefix: String,
    project_id: String,
    slug: String,
    operation_key: String,
    fence_id: String,
    limits: ArtifactLimits,
    strict_inventory: bool,
}

impl Layout {
    fn build(source: &ArtifactSource, expected: &ExpectedTransfer) -> Result<Self, ArtifactError> {
        let operation_key = expected.operation_key.trim();
        if operation_key.is_empty()
            || operation_key.len() > MAX_OPERATION_KEY_BYTES
            || operation_key != expected.operation_key
        {
            return Err(ArtifactError::Source(format!(
                "operation key must be 1..={MAX_OPERATION_KEY_BYTES} bytes and already trimmed"
            )));
        }
        let fence_id = expected.fence_id.trim();
        if fence_id.is_empty()
            || fence_id.len() > MAX_FENCE_ID_BYTES
            || fence_id != expected.fence_id
        {
            return Err(ArtifactError::Source(format!(
                "fence id must be 1..={MAX_FENCE_ID_BYTES} bytes and already trimmed"
            )));
        }
        if !valid_identifier(&expected.project_id, 128) {
            return Err(ArtifactError::Source(
                "expected project id is not a bounded identifier".into(),
            ));
        }
        if !valid_slug(&expected.project_slug) {
            return Err(ArtifactError::Source(
                "expected project slug is not a bounded identifier".into(),
            ));
        }
        if expected.receipt.manifest_size > MAX_MANIFEST_BYTES {
            return Err(ArtifactError::Receipt(format!(
                "manifest length {} exceeds the {MAX_MANIFEST_BYTES}-byte read limit",
                expected.receipt.manifest_size
            )));
        }
        if expected.receipt.manifest_size == 0 {
            return Err(ArtifactError::Receipt("manifest length is zero".into()));
        }
        if !valid_sha256(&expected.receipt.manifest_sha256) {
            return Err(ArtifactError::Receipt(
                "manifest SHA-256 is not 64 lower-case hex characters".into(),
            ));
        }
        if expected.receipt.project_id != expected.project_id {
            return Err(ArtifactError::Receipt(
                "receipt names a different project id".into(),
            ));
        }
        if expected.receipt.operation_key != operation_key {
            return Err(ArtifactError::Receipt(
                "receipt names a different operation key".into(),
            ));
        }
        if expected.receipt.fence_id != fence_id {
            return Err(ArtifactError::Receipt(
                "receipt names a different certified fence".into(),
            ));
        }
        if expected.limits.max_objects == 0 || expected.limits.max_objects > HARD_MAX_OBJECTS {
            return Err(ArtifactError::Source(format!(
                "max objects must be 1..={HARD_MAX_OBJECTS}"
            )));
        }
        if expected.limits.max_bytes == 0 || expected.limits.max_bytes > HARD_MAX_BYTES {
            return Err(ArtifactError::Source(format!(
                "max bytes must be 1..={HARD_MAX_BYTES}"
            )));
        }
        if expected.receipt.objects > expected.limits.max_objects
            || expected.receipt.bytes > expected.limits.max_bytes
        {
            return Err(ArtifactError::Limit(
                "receipt inventory is past the configured limits".into(),
            ));
        }

        let endpoint = canonical_transfer_endpoint(&source.store.endpoint)
            .map_err(|detail| ArtifactError::Source(format!("artifact endpoint {detail}")))?;
        let receipt_endpoint = canonical_transfer_endpoint(&expected.receipt.destination.endpoint)
            .map_err(|detail| ArtifactError::Receipt(format!("receipt endpoint {detail}")))?;
        if endpoint != receipt_endpoint {
            return Err(ArtifactError::Source(
                "receipt endpoint is not the configured artifact store".into(),
            ));
        }
        if !valid_bucket(&source.store.bucket) {
            return Err(ArtifactError::Source(
                "artifact bucket is not a valid bucket name".into(),
            ));
        }
        if expected.receipt.destination.bucket != source.store.bucket {
            return Err(ArtifactError::Receipt(
                "receipt names a different artifact bucket".into(),
            ));
        }
        let root = normalize_prefix(Some(&source.root))
            .map_err(|error| ArtifactError::Source(format!("artifact root {error}")))?;
        if expected.receipt.destination.prefix != root {
            return Err(ArtifactError::Receipt(
                "receipt names a different artifact root".into(),
            ));
        }
        if expected.strict_inventory && root.is_empty() {
            return Err(ArtifactError::Source(
                "strict inventory needs a dedicated non-empty artifact root".into(),
            ));
        }
        let layout = Self {
            root,
            fleet_prefix: format!("fleets/{}/", expected.project_slug),
            project_id: expected.project_id.clone(),
            slug: expected.project_slug.clone(),
            operation_key: operation_key.to_string(),
            fence_id: fence_id.to_string(),
            limits: expected.limits,
            strict_inventory: expected.strict_inventory,
        };
        if expected.receipt.manifest_key != layout.manifest_key() {
            return Err(ArtifactError::Receipt(
                "receipt manifest key is not <root>/manifest.json".into(),
            ));
        }
        Ok(layout)
    }

    fn dest(&self, relative: &str) -> String {
        destination_key(&self.root, relative)
    }

    fn manifest_key(&self) -> String {
        self.dest("manifest.json")
    }

    fn project_key(&self) -> String {
        self.dest("project.json")
    }

    fn git_key(&self) -> String {
        self.dest(&format!("git/{}.bundle", self.slug))
    }

    fn cells_prefix(&self) -> String {
        format!("{}cells/", self.fleet_prefix)
    }

    fn owner_key(&self, cell: &str) -> String {
        self.dest(&format!("{}cells/{cell}/own.json", self.fleet_prefix))
    }

    fn owner_source_key(&self, cell: &str) -> String {
        format!("{}cells/{cell}/own.json", self.fleet_prefix)
    }
}

struct Classification {
    project: usize,
    owners: BTreeMap<String, usize>,
    cell_data: BTreeMap<String, Vec<usize>>,
    git: Option<usize>,
    r2: Vec<usize>,
    kv_blobs: Vec<usize>,
    kv_blobs_v2: Vec<usize>,
}

fn parse_manifest(bytes: &[u8]) -> Result<Manifest, ArtifactError> {
    serde_json::from_slice(bytes).map_err(|error| {
        ArtifactError::Manifest(format!(
            "manifest is not a valid {MANIFEST_FORMAT} document: {error}"
        ))
    })
}

fn parse_project(bytes: &[u8]) -> Result<ProjectDoc, ArtifactError> {
    serde_json::from_slice(bytes).map_err(|error| {
        ArtifactError::Project(format!(
            "project document is not a valid {PROJECT_FORMAT} document: {error}"
        ))
    })
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BlankOwner {
    node: String,
    epoch: u64,
}

async fn read_project(
    source: &ArtifactSource,
    layout: &Layout,
    manifest: &Manifest,
    entry: &ObjectEntry,
) -> Result<ProjectDoc, ArtifactError> {
    let limit = usize::try_from(MAX_PROJECT_BYTES).unwrap_or(usize::MAX);
    let (bytes, fetched) =
        transfer::fetch_bounded(&source.store, &source.keys, &entry.key, limit).await?;
    compare_entry(entry, &fetched)?;
    let project = parse_project(&bytes)?;
    validate_project_doc(layout, manifest, &project)?;
    Ok(project)
}

async fn read_blank_owner(
    source: &ArtifactSource,
    entry: &ObjectEntry,
    view: &CellView,
) -> Result<ObjectEntry, ArtifactError> {
    let limit = usize::try_from(MAX_OWNER_BYTES).unwrap_or(usize::MAX);
    let (bytes, fetched) =
        transfer::fetch_bounded(&source.store, &source.keys, &entry.key, limit).await?;
    compare_entry(entry, &fetched)?;
    let owner: BlankOwner =
        serde_json::from_slice(&bytes).map_err(|error| ArtifactError::Owner {
            cell: view.cell.clone(),
            detail: format!("owner record is not a blank owner document: {error}"),
        })?;
    if !owner.node.is_empty() {
        return Err(ArtifactError::Owner {
            cell: view.cell.clone(),
            detail: "owner record names a node; the export must write a blank record".into(),
        });
    }
    if owner.epoch != view.epoch {
        return Err(ArtifactError::Owner {
            cell: view.cell.clone(),
            detail: format!(
                "owner epoch {} does not match the manifest epoch {}",
                owner.epoch, view.epoch
            ),
        });
    }
    Ok(entry.clone())
}

fn validate_manifest(
    layout: &Layout,
    receipt: &ExportReceipt,
    manifest: &Manifest,
) -> Result<Classification, ArtifactError> {
    if manifest.format != MANIFEST_FORMAT {
        return Err(ArtifactError::Manifest(format!(
            "format is {:?}, expected {MANIFEST_FORMAT:?}",
            manifest.format
        )));
    }
    if manifest.operation_key != layout.operation_key {
        return Err(ArtifactError::Manifest(
            "manifest names a different operation key".into(),
        ));
    }
    if manifest.fence_id != layout.fence_id {
        return Err(ArtifactError::Manifest(
            "manifest names a different certified fence".into(),
        ));
    }
    if !valid_timestamp(&manifest.created_at) {
        return Err(ArtifactError::Manifest(
            "createdAt is not a bounded timestamp".into(),
        ));
    }
    if manifest.destination != receipt.destination {
        return Err(ArtifactError::Manifest(
            "manifest destination is not the trusted receipt's destination".into(),
        ));
    }
    validate_source(layout, &manifest.source)?;
    validate_project_head(layout, &manifest.project)?;
    if manifest.project.id != layout.project_id {
        return Err(ArtifactError::Manifest(
            "manifest project id does not match the expected project".into(),
        ));
    }
    validate_secrets(&manifest.secrets).map_err(ArtifactError::Manifest)?;
    validate_wake_and_snapshot(manifest)?;
    if receipt.fence_id != manifest.fence_id
        || receipt.operation_key != manifest.operation_key
        || receipt.project_id != manifest.project.id
    {
        return Err(ArtifactError::Receipt(
            "receipt identity does not match the manifest".into(),
        ));
    }
    if receipt.cells != manifest.cells {
        return Err(ArtifactError::Manifest(
            "manifest cells do not match the trusted receipt".into(),
        ));
    }
    if receipt.d1 != manifest.d1 {
        return Err(ArtifactError::Manifest(
            "manifest D1 inventory does not match the trusted receipt".into(),
        ));
    }
    if receipt.git != manifest.git {
        return Err(ArtifactError::Manifest(
            "manifest git inventory does not match the trusted receipt".into(),
        ));
    }
    if receipt.secrets != manifest.secrets {
        return Err(ArtifactError::Manifest(
            "manifest secret names do not match the trusted receipt".into(),
        ));
    }

    validate_cells(manifest)?;
    validate_d1(layout, &manifest.d1)?;
    let classification = classify_objects(layout, manifest)?;

    let objects = u64::try_from(manifest.objects.len())
        .map_err(|_| ArtifactError::Limit("object inventory is too large".into()))?;
    if manifest.counts.objects != objects {
        return Err(ArtifactError::Manifest(
            "counts.objects does not equal the object list length".into(),
        ));
    }
    let mut bytes = 0_u64;
    for entry in &manifest.objects {
        bytes = bytes
            .checked_add(entry.size)
            .ok_or_else(|| ArtifactError::Limit("object byte total overflows u64".into()))?;
    }
    if manifest.counts.bytes != bytes {
        return Err(ArtifactError::Manifest(
            "counts.bytes does not equal the sum of object sizes".into(),
        ));
    }
    if receipt.objects != objects || receipt.bytes != bytes {
        return Err(ArtifactError::Receipt(
            "receipt inventory totals do not match the manifest".into(),
        ));
    }
    if objects > layout.limits.max_objects {
        return Err(ArtifactError::Limit(format!(
            "{objects} objects exceed the {} object limit",
            layout.limits.max_objects
        )));
    }
    if bytes > layout.limits.max_bytes {
        return Err(ArtifactError::Limit(format!(
            "{bytes} bytes exceed the {} byte limit",
            layout.limits.max_bytes
        )));
    }

    validate_git(layout, manifest)?;
    Ok(classification)
}

fn validate_source(layout: &Layout, source: &SourceView) -> Result<(), ArtifactError> {
    if canonical_transfer_endpoint(&source.endpoint).is_err() {
        return Err(ArtifactError::Manifest(
            "source endpoint is not a bare origin".into(),
        ));
    }
    if !valid_bucket(&source.bucket) {
        return Err(ArtifactError::Manifest(
            "source bucket is not a valid bucket name".into(),
        ));
    }
    if source.fleet_prefix != layout.fleet_prefix {
        return Err(ArtifactError::Manifest(format!(
            "source fleet prefix {:?} does not match {:?}",
            source.fleet_prefix, layout.fleet_prefix
        )));
    }
    Ok(())
}

fn validate_project_head(layout: &Layout, head: &ProjectHead) -> Result<(), ArtifactError> {
    if !valid_identifier(&head.id, 128) {
        return Err(ArtifactError::Manifest(
            "project id is not a bounded identifier".into(),
        ));
    }
    if !valid_slug(&head.slug) {
        return Err(ArtifactError::Manifest(
            "project slug is not a bounded identifier".into(),
        ));
    }
    if head.slug != layout.slug {
        return Err(ArtifactError::Manifest(
            "manifest project slug does not match the expected project".into(),
        ));
    }
    if !valid_text(&head.name, 256) {
        return Err(ArtifactError::Manifest(
            "project name is not a bounded string".into(),
        ));
    }
    if !valid_text(&head.subdomain, 253) || head.subdomain.contains('/') {
        return Err(ArtifactError::Manifest(
            "project subdomain is not a bounded host label".into(),
        ));
    }
    if !db::PROJECT_STATES.contains(&head.state.as_str()) {
        return Err(ArtifactError::Manifest(format!(
            "project state {:?} is not a known state",
            head.state
        )));
    }
    if let Some(sha) = &head.last_deploy_sha {
        // `app.last_deploy_sha` stores the deploy's git ref as recorded; it
        // may be an abbreviated object id (the runner's own fixtures use
        // seven-character shas), so accept any bounded hex spelling rather
        // than only a full 40/64-character id.
        if sha.len() < 4 || sha.len() > 64 || !sha.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(ArtifactError::Manifest(
                "lastDeploySha is not a git object id".into(),
            ));
        }
    }
    if !valid_timestamp(&head.updated_at) {
        return Err(ArtifactError::Manifest(
            "project updatedAt is not a bounded timestamp".into(),
        ));
    }
    Ok(())
}

fn validate_wake_and_snapshot(manifest: &Manifest) -> Result<(), ArtifactError> {
    if manifest.wake.exported {
        return Err(ArtifactError::Manifest(
            "manifest claims wake data was exported; wake data is re-seeded from cells".into(),
        ));
    }
    if manifest.snapshot.atomic {
        return Err(ArtifactError::Manifest(
            "manifest claims an atomic snapshot; the export is fence-bound reads".into(),
        ));
    }
    if manifest.snapshot.detail != SNAPSHOT_DETAIL {
        return Err(ArtifactError::Manifest(
            "manifest does not carry the exact source-snapshot caveat".into(),
        ));
    }
    if manifest.excluded.len() != EXCLUDED.len()
        || manifest
            .excluded
            .iter()
            .zip(EXCLUDED)
            .any(|(actual, expected)| actual != expected)
    {
        return Err(ArtifactError::Manifest(
            "manifest does not carry the exact export exclusions".into(),
        ));
    }
    Ok(())
}

fn validate_cells(manifest: &Manifest) -> Result<(), ArtifactError> {
    let mut seen = BTreeSet::new();
    for view in &manifest.cells {
        if !valid_cell(&view.cell) {
            return Err(ArtifactError::Manifest(format!(
                "cell name {:?} is not a bounded cell address",
                view.cell
            )));
        }
        if !seen.insert(view.cell.as_str()) {
            return Err(ArtifactError::Manifest(format!(
                "cell {:?} is listed twice",
                view.cell
            )));
        }
        if view.node.len() > 256 || view.node.contains(char::is_control) {
            return Err(ArtifactError::Manifest(format!(
                "cell {:?} source node is not a bounded string",
                view.cell
            )));
        }
    }
    Ok(())
}

fn validate_d1(layout: &Layout, d1: &[D1View]) -> Result<(), ArtifactError> {
    let mut bindings: BTreeSet<&str> = BTreeSet::new();
    // Two bindings may address the same database (and therefore the same
    // identity/cell). Without a binding there is no address distinguishing a
    // repeated declaration, so one identity may appear only once that way.
    let mut bindingless_identities: BTreeSet<&str> = BTreeSet::new();
    let mut cells: BTreeMap<&str, &str> = BTreeMap::new();
    for view in d1 {
        if let Some(binding) = &view.binding {
            if !valid_text(binding, 128) || binding.contains(char::is_whitespace) {
                return Err(ArtifactError::Manifest(
                    "D1 binding is not a bounded name".into(),
                ));
            }
            if !bindings.insert(binding.as_str()) {
                return Err(ArtifactError::Manifest(format!(
                    "D1 binding {binding:?} is declared twice"
                )));
            }
        } else if !bindingless_identities.insert(view.identity.as_str()) {
            return Err(ArtifactError::Manifest(format!(
                "D1 identity {:?} is declared twice without a binding",
                view.identity
            )));
        }
        if !valid_text(&view.database, 256) || view.database.contains('/') {
            return Err(ArtifactError::Manifest(
                "D1 display name is not a bounded name".into(),
            ));
        }
        if !valid_text(&view.identity, 1024) {
            return Err(ArtifactError::Manifest(
                "D1 identity is not a bounded string".into(),
            ));
        }
        if !valid_cell(&view.cell) {
            return Err(ArtifactError::Manifest(
                "D1 cell is not a bounded cell address".into(),
            ));
        }
        // Recompute the pinned Cello address from the canonical identity: the
        // manifest cannot choose which cell the importer opens.
        if d1_cell_scope(&view.identity) != view.cell {
            return Err(ArtifactError::Manifest(format!(
                "D1 identity {:?} does not map to cell {:?}",
                view.identity, view.cell
            )));
        }
        if view.key_prefix != layout.dest(&format!("{}cells/{}", layout.fleet_prefix, view.cell)) {
            return Err(ArtifactError::Manifest(
                "D1 key prefix does not derive from the artifact root and cell".into(),
            ));
        }
        if view.verification != "required_at_import" {
            return Err(ArtifactError::Manifest(
                "D1 verification is not required_at_import".into(),
            ));
        }
        // Separate bindings for one identity/cell are allowed; one cell with
        // two different identities is not.
        if let Some(existing) = cells.insert(view.cell.as_str(), view.identity.as_str()) {
            if existing != view.identity {
                return Err(ArtifactError::Manifest(
                    "one D1 cell is mapped to two identities".into(),
                ));
            }
        }
    }
    Ok(())
}

fn classify_objects(layout: &Layout, manifest: &Manifest) -> Result<Classification, ArtifactError> {
    let mut seen_keys: BTreeSet<&str> = BTreeSet::new();
    let mut project: Option<usize> = None;
    let mut owners: BTreeMap<String, usize> = BTreeMap::new();
    let mut cell_data: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut git: Option<usize> = None;
    let mut r2 = Vec::new();
    let mut kv_blobs = Vec::new();
    let mut kv_blobs_v2 = Vec::new();

    for (index, entry) in manifest.objects.iter().enumerate() {
        validate_object_envelope(entry)?;
        if !seen_keys.insert(entry.key.as_str()) {
            return Err(ArtifactError::Object {
                key: entry.key.clone(),
                detail: "the same object key appears twice".into(),
            });
        }
        let source_key = entry.source_key.as_deref();
        if source_key.is_some_and(|key| key.starts_with(&format!("{}wake/", layout.fleet_prefix)))
            || entry
                .key
                .starts_with(&layout.dest(&format!("{}wake/", layout.fleet_prefix)))
        {
            return Err(ArtifactError::WakeNotExported {
                key: entry.key.clone(),
            });
        }
        if source_key.is_some_and(|key| key.starts_with(&format!("{}nodes/", layout.fleet_prefix)))
        {
            return Err(ArtifactError::Object {
                key: entry.key.clone(),
                detail: "node lease objects are not tenant data".into(),
            });
        }
        match entry.kind.as_str() {
            "project" => {
                if entry.key != layout.project_key() {
                    return Err(ArtifactError::Object {
                        key: entry.key.clone(),
                        detail: "project object is not at <root>/project.json".into(),
                    });
                }
                if source_key.is_some() {
                    return Err(ArtifactError::Object {
                        key: entry.key.clone(),
                        detail: "project object cannot name a source key".into(),
                    });
                }
                if project.replace(index).is_some() {
                    return Err(ArtifactError::Object {
                        key: entry.key.clone(),
                        detail: "more than one project object".into(),
                    });
                }
                compare_header_set(
                    &entry.key,
                    &entry.headers,
                    &generated_headers("application/json", &[("x-amz-meta-noite-kind", "project")]),
                )?;
                if entry.size == 0 || entry.size > MAX_PROJECT_BYTES {
                    return Err(ArtifactError::Object {
                        key: entry.key.clone(),
                        detail: format!(
                            "project object size {} is outside 1..={MAX_PROJECT_BYTES}",
                            entry.size
                        ),
                    });
                }
            }
            "owner" => {
                let cell = owner_cell(layout, entry)?;
                if owners.insert(cell.clone(), index).is_some() {
                    return Err(ArtifactError::Object {
                        key: entry.key.clone(),
                        detail: format!("cell {cell:?} has more than one owner record"),
                    });
                }
                let expected_source = layout.owner_source_key(&cell);
                if source_key != Some(expected_source.as_str()) {
                    return Err(ArtifactError::Object {
                        key: entry.key.clone(),
                        detail: "owner source key does not derive from the fleet prefix".into(),
                    });
                }
                compare_header_set(
                    &entry.key,
                    &entry.headers,
                    &generated_headers("application/json", &[]),
                )?;
                if entry.size == 0 || entry.size > MAX_OWNER_BYTES {
                    return Err(ArtifactError::Object {
                        key: entry.key.clone(),
                        detail: format!(
                            "owner record size {} is outside 1..={MAX_OWNER_BYTES}",
                            entry.size
                        ),
                    });
                }
            }
            "cell" => {
                let source = source_key.ok_or_else(|| ArtifactError::Object {
                    key: entry.key.clone(),
                    detail: "cell object has no source key".into(),
                })?;
                let relative = source
                    .strip_prefix(&layout.fleet_prefix)
                    .and_then(|rest| rest.strip_prefix("cells/"))
                    .ok_or_else(|| ArtifactError::Object {
                        key: entry.key.clone(),
                        detail: "cell source key is outside the fleet cells prefix".into(),
                    })?;
                let (cell, tail) =
                    relative
                        .split_once('/')
                        .ok_or_else(|| ArtifactError::Object {
                            key: entry.key.clone(),
                            detail: "cell source key has no object path".into(),
                        })?;
                if !valid_cell(cell) || tail.is_empty() {
                    return Err(ArtifactError::Object {
                        key: entry.key.clone(),
                        detail: "cell source key has a malformed cell address".into(),
                    });
                }
                if entry.key != layout.dest(source) {
                    return Err(ArtifactError::Object {
                        key: entry.key.clone(),
                        detail: "cell key does not derive from the source key and artifact root"
                            .into(),
                    });
                }
                cell_data.entry(cell.to_string()).or_default().push(index);
            }
            "r2" => {
                let source = source_key.ok_or_else(|| ArtifactError::Object {
                    key: entry.key.clone(),
                    detail: "R2 object has no source key".into(),
                })?;
                let tail = source
                    .strip_prefix(&layout.fleet_prefix)
                    .and_then(|rest| rest.strip_prefix("r2/"))
                    .ok_or_else(|| ArtifactError::Object {
                        key: entry.key.clone(),
                        detail: "R2 source key is outside the fleet r2 prefix".into(),
                    })?;
                if tail.is_empty() {
                    return Err(ArtifactError::Object {
                        key: entry.key.clone(),
                        detail: "R2 source key has no object path".into(),
                    });
                }
                if entry.key != layout.dest(source) {
                    return Err(ArtifactError::Object {
                        key: entry.key.clone(),
                        detail: "R2 key does not derive from the source key and artifact root"
                            .into(),
                    });
                }
                r2.push(index);
            }
            kind @ ("kv-blob" | "kv-blob-v2") => {
                let source = source_key.ok_or_else(|| ArtifactError::Object {
                    key: entry.key.clone(),
                    detail: "KV blob has no source key".into(),
                })?;
                let tail = source
                    .strip_prefix(&layout.fleet_prefix)
                    .and_then(|rest| match kind {
                        "kv-blob" => rest.strip_prefix("kv/blobs/"),
                        _ => rest.strip_prefix("kv/blobs-v2/"),
                    })
                    .ok_or_else(|| ArtifactError::Object {
                        key: entry.key.clone(),
                        detail: format!("{kind} source key is outside its portable namespace"),
                    })?;
                if tail.is_empty() {
                    return Err(ArtifactError::Object {
                        key: entry.key.clone(),
                        detail: format!("{kind} source key has no object path"),
                    });
                }
                if entry.key != layout.dest(source) {
                    return Err(ArtifactError::Object {
                        key: entry.key.clone(),
                        detail: format!(
                            "{kind} key does not derive from the source key and artifact root"
                        ),
                    });
                }
                match kind {
                    "kv-blob" => kv_blobs.push(index),
                    _ => kv_blobs_v2.push(index),
                }
            }
            "git" => {
                if entry.key != layout.git_key() {
                    return Err(ArtifactError::Object {
                        key: entry.key.clone(),
                        detail: "git bundle is not at <root>/git/<slug>.bundle".into(),
                    });
                }
                if source_key.is_some() {
                    return Err(ArtifactError::Object {
                        key: entry.key.clone(),
                        detail: "git bundle cannot name a source key".into(),
                    });
                }
                if git.replace(index).is_some() {
                    return Err(ArtifactError::Object {
                        key: entry.key.clone(),
                        detail: "more than one git bundle".into(),
                    });
                }
            }
            other => {
                return Err(ArtifactError::Object {
                    key: entry.key.clone(),
                    detail: format!("unsupported object kind {other:?}"),
                })
            }
        }
    }

    let project = project
        .ok_or_else(|| ArtifactError::Manifest("manifest has no project document object".into()))?;

    // Every manifest cell has exactly one blank owner; an owner or a cell
    // object for an undeclared cell is out of scope. This is also what keeps a
    // declared-but-absent D1 database accepted: it has no owner and no cell
    // objects, so it is not in `cells` and nothing is left over here.
    for view in &manifest.cells {
        if !owners.contains_key(&view.cell) {
            return Err(ArtifactError::Manifest(format!(
                "cell {:?} is materialized but has no blank owner record",
                view.cell
            )));
        }
    }
    if let Some(cell) = owners
        .keys()
        .find(|cell| !manifest.cells.iter().any(|view| &view.cell == *cell))
    {
        return Err(ArtifactError::Manifest(format!(
            "owner record for cell {cell:?} is not in the manifest cells"
        )));
    }
    if let Some(cell) = cell_data
        .keys()
        .next()
        .filter(|cell| !manifest.cells.iter().any(|view| &view.cell == *cell))
    {
        return Err(ArtifactError::Manifest(format!(
            "cell objects for {cell:?} have no owner record; no LTX without an owner"
        )));
    }

    Ok(Classification {
        project,
        owners,
        cell_data,
        git,
        r2,
        kv_blobs,
        kv_blobs_v2,
    })
}

/// Key syntax, digest, size and header-name checks shared by every object.
fn validate_object_envelope(entry: &ObjectEntry) -> Result<(), ArtifactError> {
    if !valid_object_key(&entry.key) {
        return Err(ArtifactError::Object {
            key: entry.key.clone(),
            detail: "object key is not a bounded relative S3 key".into(),
        });
    }
    if let Some(source) = &entry.source_key {
        if !valid_object_key(source) {
            return Err(ArtifactError::Object {
                key: entry.key.clone(),
                detail: "source key is not a bounded relative S3 key".into(),
            });
        }
    }
    if !valid_sha256(&entry.sha256) {
        return Err(ArtifactError::Object {
            key: entry.key.clone(),
            detail: "SHA-256 is not 64 lower-case hex characters".into(),
        });
    }
    if entry.size > MAX_OBJECT_BYTES {
        return Err(ArtifactError::Object {
            key: entry.key.clone(),
            detail: format!("object size {} exceeds {MAX_OBJECT_BYTES}", entry.size),
        });
    }
    if entry.kind.is_empty() || entry.kind.len() > 32 || entry.kind.contains(char::is_control) {
        return Err(ArtifactError::Object {
            key: entry.key.clone(),
            detail: "object kind is not a bounded token".into(),
        });
    }
    for (name, value) in &entry.headers {
        if name.bytes().any(|byte| byte.is_ascii_uppercase()) {
            return Err(ArtifactError::Object {
                key: entry.key.clone(),
                detail: format!("header {name:?} is not lower-case"),
            });
        }
        if !transfer::keeps_header(name) {
            return Err(ArtifactError::Object {
                key: entry.key.clone(),
                detail: format!("unsupported preserved header {name:?}"),
            });
        }
        if value.len() > transfer::MAX_HEADER_VALUE_BYTES {
            return Err(ArtifactError::Object {
                key: entry.key.clone(),
                detail: format!("header {name:?} is too large"),
            });
        }
        if value.chars().any(|c| c.is_control() && c != '\t') {
            return Err(ArtifactError::Object {
                key: entry.key.clone(),
                detail: format!("header {name:?} contains a control character"),
            });
        }
    }
    if !entry.headers.contains_key("content-type") {
        return Err(ArtifactError::Object {
            key: entry.key.clone(),
            detail: "object has no content-type".into(),
        });
    }
    Ok(())
}

fn owner_cell(layout: &Layout, entry: &ObjectEntry) -> Result<String, ArtifactError> {
    let relative = entry
        .key
        .strip_prefix(&layout.dest(&layout.cells_prefix()))
        .and_then(|rest| rest.strip_suffix("/own.json"))
        .ok_or_else(|| ArtifactError::Object {
            key: entry.key.clone(),
            detail: "owner object is not under <root>/<fleet>/cells/<cell>/own.json".into(),
        })?;
    if !valid_cell(relative) {
        return Err(ArtifactError::Object {
            key: entry.key.clone(),
            detail: "owner object has a malformed cell address".into(),
        });
    }
    if entry.key != layout.owner_key(relative) {
        return Err(ArtifactError::Object {
            key: entry.key.clone(),
            detail: "owner key does not derive from the artifact root and cell".into(),
        });
    }
    Ok(relative.to_string())
}

fn validate_git(layout: &Layout, manifest: &Manifest) -> Result<(), ArtifactError> {
    match manifest.git.state.as_str() {
        "empty" => {
            if manifest.git.key.is_some()
                || manifest.git.head.is_some()
                || manifest.git.size.is_some()
                || manifest.git.sha256.is_some()
                || !manifest.git.refs.is_empty()
            {
                return Err(ArtifactError::Manifest(
                    "git state is empty but the view carries a bundle".into(),
                ));
            }
        }
        "exported" => {
            let key = manifest.git.key.as_deref().ok_or_else(|| {
                ArtifactError::Manifest("git state is exported without a key".into())
            })?;
            if key != layout.git_key() {
                return Err(ArtifactError::Manifest(
                    "git bundle key does not derive from the artifact root".into(),
                ));
            }
            let size = manifest
                .git
                .size
                .ok_or_else(|| ArtifactError::Manifest("git bundle has no size".into()))?;
            if size == 0 || size > MAX_OBJECT_BYTES {
                return Err(ArtifactError::Manifest(
                    "git bundle size is outside the object bound".into(),
                ));
            }
            let sha = manifest
                .git
                .sha256
                .as_deref()
                .ok_or_else(|| ArtifactError::Manifest("git bundle has no SHA-256".into()))?;
            if !valid_sha256(sha) {
                return Err(ArtifactError::Manifest(
                    "git bundle SHA-256 is not 64 lower-case hex characters".into(),
                ));
            }
            if manifest.git.refs.is_empty() {
                return Err(ArtifactError::Manifest(
                    "git state is exported with no refs".into(),
                ));
            }
            for (name, value) in &manifest.git.refs {
                if !name.starts_with("refs/")
                    || name.len() > MAX_OBJECT_KEY_BYTES
                    || name.contains(char::is_control)
                {
                    return Err(ArtifactError::Manifest(
                        "git ref name is not a bounded refs/ name".into(),
                    ));
                }
                if !valid_hex(value, &[40, 64]) {
                    return Err(ArtifactError::Manifest(format!(
                        "git ref {name:?} is not a git object id"
                    )));
                }
            }
            if let Some(head) = &manifest.git.head {
                if !valid_hex(head, &[40, 64]) {
                    return Err(ArtifactError::Manifest(
                        "git HEAD is not a git object id".into(),
                    ));
                }
            }
        }
        other => {
            return Err(ArtifactError::Manifest(format!(
                "unsupported git state {other:?}"
            )))
        }
    }
    Ok(())
}

fn build_git(
    manifest: &Manifest,
    classification: &Classification,
) -> Result<VerifiedGit, ArtifactError> {
    let entry = classification
        .git
        .map(|index| manifest.objects[index].clone());
    if manifest.git.state == "exported" {
        let entry = entry.ok_or_else(|| {
            ArtifactError::Manifest("git state is exported but no bundle object exists".into())
        })?;
        let sha = manifest.git.sha256.as_deref().unwrap_or_default();
        if entry.size != manifest.git.size.unwrap_or_default() || entry.sha256 != sha {
            return Err(ArtifactError::Object {
                key: entry.key.clone(),
                detail: "git bundle entry does not match the manifest git view".into(),
            });
        }
        let mut expected = generated_headers(
            "application/x-git-bundle",
            &[
                ("x-amz-meta-noite-kind", "git-bundle"),
                ("x-amz-meta-noite-sha256", sha),
            ],
        );
        if let Some(head) = manifest.git.head.as_deref().filter(|head| {
            !head.is_empty()
                && head.len() <= 1024
                && head.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
        }) {
            expected.insert("x-amz-meta-noite-head".into(), head.into());
        }
        compare_header_set(&entry.key, &entry.headers, &expected)?;
        return Ok(VerifiedGit {
            state: manifest.git.state.clone(),
            entry: Some(entry),
            head: manifest.git.head.clone(),
            refs: manifest.git.refs.clone(),
        });
    }
    if entry.is_some() {
        return Err(ArtifactError::Manifest(
            "git state is empty but a git object exists".into(),
        ));
    }
    Ok(VerifiedGit {
        state: manifest.git.state.clone(),
        entry: None,
        head: None,
        refs: BTreeMap::new(),
    })
}

fn validate_project_doc(
    layout: &Layout,
    manifest: &Manifest,
    doc: &ProjectDoc,
) -> Result<(), ArtifactError> {
    if doc.format != PROJECT_FORMAT {
        return Err(ArtifactError::Project(format!(
            "format is {:?}, expected {PROJECT_FORMAT:?}",
            doc.format
        )));
    }
    if !valid_timestamp(&doc.exported_at) {
        return Err(ArtifactError::Project(
            "exportedAt is not a bounded timestamp".into(),
        ));
    }
    if doc.project != manifest.project {
        return Err(ArtifactError::Project(
            "project head differs from the manifest's project head".into(),
        ));
    }
    if doc.project.id != layout.project_id || doc.project.slug != layout.slug {
        return Err(ArtifactError::Project(
            "project head is not the expected project".into(),
        ));
    }
    validate_project_head(layout, &doc.project)?;
    if doc.secrets != manifest.secrets {
        return Err(ArtifactError::Project(
            "secret names differ from the manifest".into(),
        ));
    }
    validate_secrets(&doc.secrets).map_err(ArtifactError::Project)?;
    validate_limits(&doc.limits)?;

    if doc.env.len() > 10_000 {
        return Err(ArtifactError::Project("env inventory is too large".into()));
    }
    let mut names: BTreeSet<&str> = BTreeSet::new();
    for record in &doc.env {
        if !valid_text(&record.name, 256) {
            return Err(ArtifactError::Project(
                "env name is not a bounded string".into(),
            ));
        }
        if !names.insert(record.name.as_str()) {
            return Err(ArtifactError::Project(format!(
                "env name {:?} appears twice",
                record.name
            )));
        }
        let provisioned = match record.source.as_str() {
            "" => false,
            "auth-default" | "void-proxy-token" | "void-sandbox-admission" => true,
            other => {
                return Err(ArtifactError::Project(format!(
                    "env source {other:?} is not a known source"
                )))
            }
        };
        if provisioned && !record.value.is_empty() {
            return Err(ArtifactError::Project(format!(
                "provisioned env {:?} carries a value; the destination must re-mint it",
                record.name
            )));
        }
        if !valid_timestamp(&record.updated_at) {
            return Err(ArtifactError::Project(
                "env updatedAt is not a bounded timestamp".into(),
            ));
        }
    }
    // A name is either a secret or a plaintext var, never both. The destination
    // writers keep that invariant (setting one clears the other), so an
    // artifact that would install both must be refused rather than left for
    // the deploy overlay to resolve silently.
    for name in &doc.secrets.names {
        if names.contains(name.as_str()) {
            return Err(ArtifactError::Project(format!(
                "name {name:?} is both a plaintext env value and a secret"
            )));
        }
    }
    Ok(())
}

fn validate_secrets(secrets: &SecretsView) -> Result<(), String> {
    if secrets.exported {
        return Err("secrets are marked exported; values never leave the instance".into());
    }
    if !secrets.reset_required {
        return Err("secrets are not marked reset_required".into());
    }
    if secrets.names.len() > 10_000 {
        return Err("secret name inventory is too large".into());
    }
    let mut seen = BTreeSet::new();
    for name in &secrets.names {
        if !valid_text(name, 256) {
            return Err("secret name is not a bounded string".into());
        }
        if !seen.insert(name.as_str()) {
            return Err(format!("secret name {name:?} appears twice"));
        }
    }
    Ok(())
}

fn validate_limits(limits: &LimitsView) -> Result<(), ArtifactError> {
    let nonnegative = [
        limits.client_rpm,
        limits.app_rpm,
        limits.memory_mb,
        limits.cpu_max_percent,
        limits.pids_max,
        limits.sleep_after_s,
        limits.monthly_cap,
        limits.log_retention_days,
        limits.backups_keep,
    ];
    if nonnegative
        .iter()
        .any(|value| value.is_some_and(|value| value < 0))
    {
        return Err(ArtifactError::Project(
            "limits contain a negative value".into(),
        ));
    }
    if !matches!(limits.index_policy.as_str(), "index" | "noindex") {
        return Err(ArtifactError::Project(
            "index policy is not `index` or `noindex`".into(),
        ));
    }
    Ok(())
}

async fn ensure_no_extra_objects(
    source: &ArtifactSource,
    layout: &Layout,
    manifest: &Manifest,
) -> Result<(), ArtifactError> {
    let prefix = if layout.root.is_empty() {
        String::new()
    } else {
        format!("{}/", layout.root)
    };
    let listed = transfer::list(&source.store, &source.keys, &prefix).await?;
    let manifest_key = layout.manifest_key();
    let mut allowed: BTreeSet<&str> = manifest
        .objects
        .iter()
        .map(|entry| entry.key.as_str())
        .collect();
    allowed.insert(manifest_key.as_str());
    for object in listed {
        if !allowed.contains(object.key.as_str()) {
            return Err(ArtifactError::ExtraObject { key: object.key });
        }
    }
    Ok(())
}

fn compare_entry(entry: &ObjectEntry, fetched: &transfer::Fetched) -> Result<(), ArtifactError> {
    if fetched.size != entry.size {
        return Err(ArtifactError::Object {
            key: entry.key.clone(),
            detail: format!(
                "size mismatch: manifest says {}, store returned {}",
                entry.size, fetched.size
            ),
        });
    }
    if fetched.sha256 != entry.sha256 {
        return Err(ArtifactError::Object {
            key: entry.key.clone(),
            detail: "SHA-256 mismatch between the manifest and the store".into(),
        });
    }
    let got = transfer::header_map(&fetched.headers);
    if got != entry.headers {
        return Err(ArtifactError::Object {
            key: entry.key.clone(),
            detail: "header set differs from the manifest".into(),
        });
    }
    Ok(())
}

fn compare_header_set(
    key: &str,
    actual: &BTreeMap<String, String>,
    expected: &BTreeMap<String, String>,
) -> Result<(), ArtifactError> {
    if actual == expected {
        return Ok(());
    }
    let missing: Vec<&str> = expected
        .keys()
        .filter(|name| !actual.contains_key(*name))
        .map(String::as_str)
        .collect();
    let extra: Vec<&str> = actual
        .keys()
        .filter(|name| !expected.contains_key(*name))
        .map(String::as_str)
        .collect();
    Err(ArtifactError::Object {
        key: key.to_string(),
        detail: format!(
            "header set differs from the generated object: missing {missing:?}, extra {extra:?}"
        ),
    })
}

fn generated_headers(content_type: &str, extra: &[(&str, &str)]) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    headers.insert("content-type".to_string(), content_type.to_string());
    for (name, value) in extra {
        headers.insert(name.to_ascii_lowercase(), value.to_string());
    }
    headers
}

fn valid_object_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= MAX_OBJECT_KEY_BYTES
        && !key.starts_with('/')
        && !key.ends_with('/')
        && !key.contains('\0')
        && !key.contains('\\')
        && !key.contains(char::is_control)
        && key
            .split('/')
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn valid_hex(value: &str, lengths: &[usize]) -> bool {
    lengths.contains(&value.len())
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn valid_bucket(bucket: &str) -> bool {
    !bucket.is_empty()
        && bucket.len() <= 255
        && !bucket.contains('/')
        && !bucket.contains(char::is_control)
}

fn valid_identifier(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && !value.contains('/')
        && !value.contains(char::is_control)
}

fn valid_slug(value: &str) -> bool {
    valid_identifier(value, 128) && !value.contains(char::is_whitespace)
}

fn valid_cell(cell: &str) -> bool {
    !cell.is_empty()
        && cell.len() <= 256
        && cell != "."
        && cell != ".."
        && !cell.contains('/')
        && !cell.contains(char::is_control)
}

fn valid_text(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && !value.contains(char::is_control)
}

fn valid_timestamp(value: &str) -> bool {
    !value.is_empty() && value.len() <= 64 && !value.contains(char::is_control)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::service::limits::LimitDefaults;
    use crate::service::transfer::export::{
        CellView, Counts, DestinationView, EnvRecord, ExportReceipt, GitView, Manifest,
        ObjectEntry, ProjectDoc, ProjectHead, SecretsView, SnapshotView, SourceView, WakeView,
        EXCLUDED, SNAPSHOT_DETAIL,
    };

    type Stub = Arc<Mutex<BTreeMap<String, String>>>;

    struct Fixture {
        source: ArtifactSource,
        objects: Stub,
        manifest: Manifest,
        expected: ExpectedTransfer,
    }

    impl Fixture {
        fn manifest_key(&self) -> String {
            format!("{}/manifest.json", self.manifest.destination.prefix)
        }

        /// Recompute the manifest bytes, counts and the receipt's manifest
        /// metadata from the current model, and store the manifest. Used after
        /// a test mutates a field; the stub's other objects keep their
        /// original bodies.
        fn reseal(&mut self) {
            self.manifest.counts = Counts {
                objects: self.manifest.objects.len() as u64,
                bytes: self.manifest.objects.iter().map(|object| object.size).sum(),
            };
            let bytes = serde_json::to_vec_pretty(&self.manifest).unwrap();
            seed(
                &self.objects,
                &self.manifest_key(),
                &bytes,
                &[
                    ("content-type", "application/json"),
                    ("x-amz-meta-noite-kind", "manifest"),
                ],
            );
            self.expected.receipt.manifest_sha256 = transfer::sha256_hex(&bytes);
            self.expected.receipt.manifest_size = bytes.len() as u64;
            self.expected.receipt.objects = self.manifest.counts.objects;
            self.expected.receipt.bytes = self.manifest.counts.bytes;
            self.expected.receipt.cells = self.manifest.cells.clone();
            self.expected.receipt.d1 = self.manifest.d1.clone();
            self.expected.receipt.git = self.manifest.git.clone();
            self.expected.receipt.secrets = self.manifest.secrets.clone();
        }

        /// Replace one object's body and headers in the store and update its
        /// manifest entry, then reseal the manifest.
        fn replace_object(&mut self, key: &str, body: &[u8], headers: &[(&str, &str)]) {
            let entry = self
                .manifest
                .objects
                .iter_mut()
                .find(|entry| entry.key == key)
                .expect("object in manifest");
            entry.size = body.len() as u64;
            entry.sha256 = transfer::sha256_hex(body);
            entry.headers = header_map(headers);
            seed(&self.objects, key, body, headers);
            self.reseal();
        }

        fn entry(&self, kind: &str) -> &ObjectEntry {
            self.manifest
                .objects
                .iter()
                .find(|entry| entry.kind == kind)
                .expect("object kind in manifest")
        }

        async fn verify(&self) -> Result<VerifiedTransfer, ArtifactError> {
            verify_transfer_artifact(&self.source, &self.expected).await
        }
    }

    fn header_map(headers: &[(&str, &str)]) -> BTreeMap<String, String> {
        headers
            .iter()
            .map(|(name, value)| (name.to_ascii_lowercase(), value.to_string()))
            .collect()
    }

    fn seed(objects: &Stub, key: &str, body: &[u8], headers: &[(&str, &str)]) {
        let body = std::str::from_utf8(body).expect("stub bodies are UTF-8 in tests");
        crate::testutil::seed_s3_object_with_headers(objects, key, body, headers);
    }

    fn object(
        kind: &str,
        source_key: Option<&str>,
        key: String,
        body: &[u8],
        headers: &[(&str, &str)],
    ) -> ObjectEntry {
        ObjectEntry {
            kind: kind.to_string(),
            source_key: source_key.map(str::to_string),
            key,
            size: body.len() as u64,
            sha256: transfer::sha256_hex(body),
            headers: header_map(headers),
        }
    }

    fn head() -> ProjectHead {
        ProjectHead {
            id: "app_1".into(),
            slug: "acme".into(),
            name: "Acme".into(),
            subdomain: "acme".into(),
            state: "held".into(),
            last_deploy_sha: Some("abc1234".into()),
            updated_at: "2026-12-10T00:00:00.000Z".into(),
        }
    }

    fn secrets() -> SecretsView {
        SecretsView {
            exported: false,
            reset_required: true,
            names: vec!["API_KEY".into(), "DATABASE_URL".into()],
        }
    }

    fn limits() -> LimitsView {
        LimitsView {
            client_rpm: Some(60),
            app_rpm: None,
            memory_mb: Some(512),
            cpu_max_percent: None,
            pids_max: None,
            sleep_after_s: Some(0),
            index_policy: "index".into(),
            monthly_cap: None,
            log_retention_days: Some(7),
            backups_keep: Some(7),
            per_client: true,
            defaults: LimitDefaults {
                client_rpm: 120,
                app_rpm: 300,
                memory_mb: 512,
                memory_max_mb: Some(1024),
                cpu_max_percent: Some(100),
                cpu_max_percent_max: 6400,
                pids_max: 512,
                pids_max_max: 1024,
                default_sleep_after_s: 300,
            },
        }
    }

    fn project_doc() -> ProjectDoc {
        ProjectDoc {
            format: PROJECT_FORMAT.into(),
            exported_at: "2026-12-10T00:00:01.000Z".into(),
            project: head(),
            limits: limits(),
            env: vec![
                EnvRecord {
                    name: "MODE".into(),
                    value: "prod".into(),
                    updated_at: "2026-12-10T00:00:00.000Z".into(),
                    source: String::new(),
                },
                EnvRecord {
                    name: "BETTER_AUTH_SECRET".into(),
                    value: String::new(),
                    updated_at: "2026-12-10T00:00:00.000Z".into(),
                    source: "auth-default".into(),
                },
            ],
            secrets: secrets(),
        }
    }

    const ROOT: &str = "exports/acme";
    const FLEET: &str = "fleets/acme/";
    const HEAD_SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn git_view(key: String, body: &[u8]) -> (GitView, Vec<(String, String)>) {
        let sha = transfer::sha256_hex(body);
        let headers = vec![
            (
                "content-type".to_string(),
                "application/x-git-bundle".to_string(),
            ),
            (
                "x-amz-meta-noite-kind".to_string(),
                "git-bundle".to_string(),
            ),
            ("x-amz-meta-noite-sha256".to_string(), sha.clone()),
            ("x-amz-meta-noite-head".to_string(), HEAD_SHA.to_string()),
        ];
        (
            GitView {
                state: "exported".into(),
                key: Some(key),
                head: Some(HEAD_SHA.to_string()),
                refs: BTreeMap::from([("refs/heads/main".to_string(), HEAD_SHA.to_string())]),
                size: Some(body.len() as u64),
                sha256: Some(sha),
            },
            headers,
        )
    }

    async fn sample_fixture(unsorted: bool) -> Fixture {
        let (endpoint, objects) = crate::testutil::spawn_stateful_s3_stub().await;
        let store = Store::new(endpoint.clone(), "exports", "us-east-1");
        let destination = DestinationView {
            endpoint,
            bucket: "exports".into(),
            prefix: ROOT.into(),
        };

        let project_bytes = serde_json::to_vec_pretty(&project_doc()).unwrap();
        let project_key = format!("{ROOT}/project.json");
        let owner_key = format!("{ROOT}/{FLEET}cells/cell-a/own.json");
        let owner_source = format!("{FLEET}cells/cell-a/own.json");
        let cell_source = format!("{FLEET}cells/cell-a/state/00000001.sst");
        let r2_source = format!("{FLEET}r2/assets/logo.png");
        let kv_source = format!("{FLEET}kv/blobs/ab12");
        let kv_v2_source = format!("{FLEET}kv/blobs-v2/e7/ab12");
        let git_key = format!("{ROOT}/git/acme.bundle");
        let git_body = b"bundle-bytes";
        let (git, git_headers) = git_view(git_key.clone(), git_body);

        let owner_body = b"{\"node\":\"\",\"epoch\":7}".as_slice();
        let cell_body = b"ltx-one";
        let r2_body = b"png-bytes";
        let kv_body = b"kv-one";
        let kv_v2_body = b"kv-two";

        let project_headers = [
            ("content-type", "application/json"),
            ("x-amz-meta-noite-kind", "project"),
        ];
        let owner_headers = [("content-type", "application/json")];
        let copied = [("content-type", "application/octet-stream")];
        let git_header_refs: Vec<(&str, &str)> = git_headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();

        let mut manifest_objects = vec![
            object(
                "project",
                None,
                project_key.clone(),
                &project_bytes,
                &project_headers,
            ),
            object(
                "owner",
                Some(&owner_source),
                owner_key.clone(),
                owner_body,
                &owner_headers,
            ),
            object(
                "cell",
                Some(&cell_source),
                format!("{ROOT}/{cell_source}"),
                cell_body,
                &copied,
            ),
            object(
                "r2",
                Some(&r2_source),
                format!("{ROOT}/{r2_source}"),
                r2_body,
                &copied,
            ),
            object(
                "kv-blob",
                Some(&kv_source),
                format!("{ROOT}/{kv_source}"),
                kv_body,
                &copied,
            ),
            object(
                "kv-blob-v2",
                Some(&kv_v2_source),
                format!("{ROOT}/{kv_v2_source}"),
                kv_v2_body,
                &copied,
            ),
            object("git", None, git_key.clone(), git_body, &git_header_refs),
        ];
        if unsorted {
            manifest_objects.reverse();
        }

        seed(&objects, &project_key, &project_bytes, &project_headers);
        seed(&objects, &owner_key, owner_body, &owner_headers);
        seed(
            &objects,
            &format!("{ROOT}/{cell_source}"),
            cell_body,
            &copied,
        );
        seed(&objects, &format!("{ROOT}/{r2_source}"), r2_body, &copied);
        seed(&objects, &format!("{ROOT}/{kv_source}"), kv_body, &copied);
        seed(
            &objects,
            &format!("{ROOT}/{kv_v2_source}"),
            kv_v2_body,
            &copied,
        );
        seed(&objects, &git_key, git_body, &git_header_refs);

        let cell = CellView {
            cell: "cell-a".into(),
            node: "node-1".into(),
            epoch: 7,
        };
        let d1_cell = d1_cell_scope("orders");
        let d1 = D1View {
            binding: Some("ORDERS".into()),
            database: "orders".into(),
            identity: "orders".into(),
            cell: d1_cell.clone(),
            key_prefix: format!("{ROOT}/{FLEET}cells/{d1_cell}"),
            verification: "required_at_import".into(),
        };
        let counts = Counts {
            objects: manifest_objects.len() as u64,
            bytes: manifest_objects.iter().map(|object| object.size).sum(),
        };
        let manifest = Manifest {
            format: MANIFEST_FORMAT.into(),
            operation_key: "op-1".into(),
            fence_id: "fence-1".into(),
            created_at: "2026-12-10T00:00:02.000Z".into(),
            source: SourceView {
                endpoint: "http://127.0.0.1:9000".into(),
                bucket: "noite".into(),
                fleet_prefix: FLEET.into(),
            },
            destination: destination.clone(),
            project: head(),
            objects: manifest_objects,
            cells: vec![cell.clone()],
            d1: vec![d1.clone()],
            git: git.clone(),
            wake: WakeView { exported: false },
            snapshot: SnapshotView {
                atomic: false,
                detail: SNAPSHOT_DETAIL.into(),
            },
            secrets: secrets(),
            counts: counts.clone(),
            excluded: EXCLUDED.iter().map(|caveat| caveat.to_string()).collect(),
        };
        let manifest_bytes = serde_json::to_vec_pretty(&manifest).unwrap();
        seed(
            &objects,
            &format!("{ROOT}/manifest.json"),
            &manifest_bytes,
            &[
                ("content-type", "application/json"),
                ("x-amz-meta-noite-kind", "manifest"),
            ],
        );
        let receipt = ExportReceipt {
            operation_key: "op-1".into(),
            project_id: "app_1".into(),
            fence_id: "fence-1".into(),
            destination,
            manifest_key: format!("{ROOT}/manifest.json"),
            manifest_sha256: transfer::sha256_hex(&manifest_bytes),
            manifest_size: manifest_bytes.len() as u64,
            objects: counts.objects,
            bytes: counts.bytes,

            cells: vec![cell],
            d1: vec![d1],
            git,
            secrets: secrets(),
        };
        Fixture {
            source: ArtifactSource {
                store,
                keys: Keys {
                    access_key_id: "key".into(),
                    secret_access_key: "secret".into(),
                    session_token: None,
                },
                root: ROOT.into(),
            },
            objects,
            manifest,
            expected: ExpectedTransfer {
                project_id: "app_1".into(),
                project_slug: "acme".into(),
                operation_key: "op-1".into(),
                fence_id: "fence-1".into(),
                receipt,
                limits: ArtifactLimits::default(),
                strict_inventory: false,
            },
        }
    }

    #[tokio::test]
    async fn accepts_export_shaped_artifacts_sorted_and_unsorted() {
        for unsorted in [false, true] {
            let fixture = sample_fixture(unsorted).await;
            let before = fixture.objects.lock().unwrap().clone();
            let verified = fixture.verify().await.unwrap();
            assert_eq!(verified.cells.len(), 1);
            assert_eq!(verified.cells[0].cell, "cell-a");
            assert_eq!(verified.cells[0].epoch, 7);
            assert_eq!(verified.cells[0].data.len(), 1);
            assert_eq!(verified.r2.len(), 1);
            assert_eq!(verified.kv_blobs.len(), 1);
            assert_eq!(verified.kv_blobs_v2.len(), 1);
            assert!(verified.git.entry.is_some());
            assert_eq!(verified.d1.len(), 1);
            assert_eq!(verified.d1[0].cell, d1_cell_scope("orders"));
            assert_eq!(verified.project.project.slug, "acme");
            // Declared-but-absent D1 has no owner and no objects, which the
            // plan keeps legal.
            assert!(verified
                .cells
                .iter()
                .all(|cell| cell.cell != verified.d1[0].cell));
            // Verification is read-only.
            assert_eq!(before, *fixture.objects.lock().unwrap());
        }
    }

    #[tokio::test]
    async fn refuses_a_project_document_that_makes_one_name_env_and_secret() {
        let fixture = sample_fixture(false).await;
        let layout = Layout::build(&fixture.source, &fixture.expected).expect("layout");
        let mut manifest = fixture.manifest.clone();
        manifest.secrets.names.push("MODE".into());
        let mut doc = project_doc();
        doc.secrets = manifest.secrets.clone();
        let error = validate_project_doc(&layout, &manifest, &doc)
            .expect_err("an overlapping env/secret name is refused");
        assert!(
            matches!(&error, ArtifactError::Project(message) if message.contains("both")),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn refuses_a_corrupt_receipt_before_parsing_the_manifest() {
        let mut fixture = sample_fixture(false).await;
        fixture.expected.receipt.manifest_sha256 = "0".repeat(64);
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Receipt(_))
        ));

        let mut fixture = sample_fixture(false).await;
        fixture.expected.receipt.manifest_size += 1;
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Receipt(_))
        ));

        let mut fixture = sample_fixture(false).await;
        fixture.expected.receipt.manifest_key = "exports/acme/other.json".into();
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Receipt(_))
        ));

        let mut fixture = sample_fixture(false).await;
        fixture.expected.operation_key = "op-2".into();
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Receipt(_))
        ));

        let mut fixture = sample_fixture(false).await;
        fixture.expected.fence_id = "fence-2".into();
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Receipt(_))
        ));

        let mut fixture = sample_fixture(false).await;
        fixture.expected.project_id = "app_2".into();
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Receipt(_))
        ));

        let mut fixture = sample_fixture(false).await;
        fixture.expected.receipt.manifest_size = MAX_MANIFEST_BYTES + 1;
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Receipt(_))
        ));

        // A body with the right headers but a different hash is never parsed:
        // the receipt's digest fails first.
        let fixture = sample_fixture(false).await;
        seed(
            &fixture.objects,
            &format!("{ROOT}/manifest.json"),
            br#"{"format":"noite-transfer-manifest-v1"}"#,
            &[
                ("content-type", "application/json"),
                ("x-amz-meta-noite-kind", "manifest"),
            ],
        );
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Receipt(_))
        ));
    }

    #[tokio::test]
    async fn refuses_manifest_shape_and_caveat_edits() {
        let mut fixture = sample_fixture(false).await;
        fixture.manifest.format = "noite-transfer-manifest-v2".into();
        fixture.reseal();
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Manifest(_))
        ));

        let mut fixture = sample_fixture(false).await;
        let mut value = serde_json::to_value(&fixture.manifest).unwrap();
        value
            .as_object_mut()
            .unwrap()
            .insert("extra".into(), serde_json::json!(1));
        let bytes = serde_json::to_vec_pretty(&value).unwrap();
        seed(
            &fixture.objects,
            &format!("{ROOT}/manifest.json"),
            &bytes,
            &[
                ("content-type", "application/json"),
                ("x-amz-meta-noite-kind", "manifest"),
            ],
        );
        fixture.expected.receipt.manifest_sha256 = transfer::sha256_hex(&bytes);
        fixture.expected.receipt.manifest_size = bytes.len() as u64;
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Manifest(_))
        ));

        let mut fixture = sample_fixture(false).await;
        let mut value = serde_json::to_value(&fixture.manifest).unwrap();
        value["objects"][0]
            .as_object_mut()
            .unwrap()
            .insert("extra".into(), serde_json::json!(1));
        let bytes = serde_json::to_vec_pretty(&value).unwrap();
        seed(
            &fixture.objects,
            &format!("{ROOT}/manifest.json"),
            &bytes,
            &[
                ("content-type", "application/json"),
                ("x-amz-meta-noite-kind", "manifest"),
            ],
        );
        fixture.expected.receipt.manifest_sha256 = transfer::sha256_hex(&bytes);
        fixture.expected.receipt.manifest_size = bytes.len() as u64;
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Manifest(_))
        ));

        for mutate in [
            |manifest: &mut Manifest| manifest.wake.exported = true,
            |manifest: &mut Manifest| manifest.snapshot.atomic = true,
            |manifest: &mut Manifest| manifest.snapshot.detail = "atomic".into(),
            |manifest: &mut Manifest| {
                manifest.excluded.pop();
            },
        ] {
            let mut fixture = sample_fixture(false).await;
            mutate(&mut fixture.manifest);
            fixture.reseal();
            assert!(matches!(
                fixture.verify().await,
                Err(ArtifactError::Manifest(_))
            ));
        }
    }

    #[tokio::test]
    async fn binds_project_fence_and_key_derivation() {
        let mut fixture = sample_fixture(false).await;
        fixture.manifest.fence_id = "fence-2".into();
        fixture.reseal();
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Manifest(_))
        ));

        let mut fixture = sample_fixture(false).await;
        fixture.manifest.project.slug = "other".into();
        fixture.reseal();
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Manifest(_))
        ));

        let mut fixture = sample_fixture(false).await;
        fixture.manifest.project.id = "app_2".into();
        fixture.reseal();
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Manifest(_))
        ));

        let mut fixture = sample_fixture(false).await;
        fixture.manifest.source.fleet_prefix = "fleets/other/".into();
        fixture.reseal();
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Manifest(_))
        ));

        // An object key that does not derive from its source key and root.
        let mut fixture = sample_fixture(false).await;
        let index = cell_index(&fixture.manifest);
        fixture.manifest.objects[index].key =
            "other/fleets/acme/cells/cell-a/state/00000001.sst".into();
        fixture.reseal();
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Object { .. })
        ));

        // Path traversal in an otherwise authorized inventory.
        let mut fixture = sample_fixture(false).await;
        let index = cell_index(&fixture.manifest);
        fixture.manifest.objects[index].key = format!("{ROOT}/{FLEET}cells/cell-a/../escape");
        fixture.reseal();
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Object { .. })
        ));

        // A D1 key prefix that points outside the artifact root.
        let mut fixture = sample_fixture(false).await;
        fixture.manifest.d1[0].key_prefix = "exports/elsewhere".into();
        fixture.reseal();
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Manifest(_))
        ));
    }

    #[tokio::test]
    async fn refuses_out_of_scope_wake_objects_and_unknown_kinds() {
        let mut fixture = sample_fixture(false).await;
        let index = cell_index(&fixture.manifest);
        fixture.manifest.objects[index].source_key = Some(format!("{FLEET}wake/format.json"));
        fixture.manifest.objects[index].key = format!("{ROOT}/{FLEET}wake/format.json");
        fixture.reseal();
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::WakeNotExported { .. })
        ));

        // A node lease is never project data either.
        let mut fixture = sample_fixture(false).await;
        let index = cell_index(&fixture.manifest);
        fixture.manifest.objects[index].source_key = Some(format!("{FLEET}nodes/lease.json"));
        fixture.manifest.objects[index].key = format!("{ROOT}/{FLEET}nodes/lease.json");
        fixture.reseal();
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Object { .. })
        ));

        let mut fixture = sample_fixture(false).await;
        let index = cell_index(&fixture.manifest);
        fixture.manifest.objects[index].kind = "wake".into();
        fixture.reseal();
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Object { .. })
        ));

        // The same object key twice, even with different kinds.
        let mut fixture = sample_fixture(false).await;
        let project_key = fixture.manifest.objects[0].key.clone();
        fixture.manifest.objects[1].key = project_key;
        fixture.reseal();
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Object { .. })
        ));
    }

    #[tokio::test]
    async fn requires_one_blank_owner_per_materialized_cell() {
        // An owner record missing entirely.
        let mut fixture = sample_fixture(false).await;
        fixture
            .manifest
            .objects
            .retain(|entry| entry.kind != "owner");
        fixture.reseal();
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Manifest(_))
        ));

        // Cell objects with no materialized cell (no LTX without an owner).
        let mut fixture = sample_fixture(false).await;
        fixture.manifest.cells.clear();
        fixture.reseal();
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Manifest(_))
        ));

        // More than one owner record for one cell.
        let mut fixture = sample_fixture(false).await;
        let owner = fixture.entry("owner").clone();
        fixture.manifest.objects.push(owner);
        fixture.reseal();
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Object { .. })
        ));

        // Two manifest entries for one physical cell.
        let mut fixture = sample_fixture(false).await;
        fixture
            .manifest
            .cells
            .push(fixture.manifest.cells[0].clone());
        fixture.reseal();
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Manifest(_))
        ));
    }

    #[tokio::test]
    async fn valid_hash_wrong_content_is_not_verified() {
        // Project document with a hash that matches but the wrong format.
        let mut fixture = sample_fixture(false).await;
        let mut doc = project_doc();
        doc.format = "noite-transfer-project-v2".into();
        let bytes = serde_json::to_vec_pretty(&doc).unwrap();
        fixture.replace_object(
            &format!("{ROOT}/project.json"),
            &bytes,
            &[
                ("content-type", "application/json"),
                ("x-amz-meta-noite-kind", "project"),
            ],
        );
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Project(_))
        ));

        // Owner record with a valid digest that names a node.
        let mut fixture = sample_fixture(false).await;
        fixture.replace_object(
            &format!("{ROOT}/{FLEET}cells/cell-a/own.json"),
            br#"{"node":"node-1","epoch":7}"#,
            &[("content-type", "application/json")],
        );
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Owner { .. })
        ));

        // Blank owner at the wrong epoch.
        let mut fixture = sample_fixture(false).await;
        fixture.replace_object(
            &format!("{ROOT}/{FLEET}cells/cell-a/own.json"),
            br#"{"node":"","epoch":8}"#,
            &[("content-type", "application/json")],
        );
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Owner { .. })
        ));
    }

    #[tokio::test]
    async fn downloaded_object_bytes_and_headers_must_match() {
        // Same key, wrong bytes.
        let fixture = sample_fixture(false).await;
        let entry = fixture.entry("cell").clone();
        seed(
            &fixture.objects,
            &entry.key,
            b"tampered",
            &[("content-type", "application/octet-stream")],
        );
        let dir = crate::testutil::TempDir::new("noite-transfer-artifact");
        let spool = dir.path().join("object.bin");
        let error = spool_verified_object(&fixture.source, &entry, &spool)
            .await
            .unwrap_err();
        assert!(matches!(error, ArtifactError::Object { .. }));
        assert!(
            !spool.exists(),
            "a mismatched body must not be left spooled"
        );

        // Right bytes, an extra header.
        let fixture = sample_fixture(false).await;
        let entry = fixture.entry("cell").clone();
        seed(
            &fixture.objects,
            &entry.key,
            b"ltx-one",
            &[
                ("content-type", "application/octet-stream"),
                ("cache-control", "no-store"),
            ],
        );
        let dir = crate::testutil::TempDir::new("noite-transfer-artifact");
        let spool = dir.path().join("object.bin");
        let error = spool_verified_object(&fixture.source, &entry, &spool)
            .await
            .unwrap_err();
        assert!(matches!(error, ArtifactError::Object { .. }));
        assert!(!spool.exists());

        // Right bytes and headers: the same helper succeeds and retains the
        // spool for a later install step.
        let fixture = sample_fixture(false).await;
        let entry = fixture.entry("cell").clone();
        let dir = crate::testutil::TempDir::new("noite-transfer-artifact");
        let spool = dir.path().join("object.bin");
        spool_verified_object(&fixture.source, &entry, &spool)
            .await
            .unwrap();
        assert_eq!(tokio::fs::read(&spool).await.unwrap(), b"ltx-one");
    }

    #[tokio::test]
    async fn d1_mapping_allows_shared_identity_but_refuses_ambiguity() {
        // Two bindings may point at the same identity/cell.
        let mut fixture = sample_fixture(false).await;
        let view = fixture.manifest.d1[0].clone();
        fixture.manifest.d1.push(D1View {
            binding: Some("ORDERS_2".into()),
            database: "orders_2".into(),
            ..view
        });
        fixture.reseal();
        let verified = fixture.verify().await.unwrap();
        assert_eq!(verified.d1.len(), 2);
        assert_eq!(verified.d1[0].cell, verified.d1[1].cell);

        // A duplicate binding is ambiguous.
        let mut fixture = sample_fixture(false).await;
        let mut view = fixture.manifest.d1[0].clone();
        view.database = "orders_2".into();
        fixture.manifest.d1.push(view);
        fixture.reseal();
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Manifest(_))
        ));

        // The same display name and identity under a separate binding is the
        // supported shared-database shape, so it is accepted.
        let mut fixture = sample_fixture(false).await;
        let mut view = fixture.manifest.d1[0].clone();
        view.binding = Some("ORDERS_2".into());
        fixture.manifest.d1.push(view);
        fixture.reseal();
        let verified = fixture.verify().await.unwrap();
        assert_eq!(verified.d1.len(), 2);

        // A bindingless declaration repeated for one identity is ambiguous.
        let mut fixture = sample_fixture(false).await;
        let mut view = fixture.manifest.d1[0].clone();
        view.binding = None;
        fixture.manifest.d1[0].binding = None;
        fixture.manifest.d1.push(view);
        fixture.reseal();
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Manifest(_))
        ));

        // An identity whose pinned Cello cell does not match the manifest.
        let mut fixture = sample_fixture(false).await;
        fixture.manifest.d1[0].identity = "catalog".into();
        fixture.reseal();
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Manifest(_))
        ));
    }

    #[tokio::test]
    async fn inventory_limits_and_boundary_lengths() {
        let mut fixture = sample_fixture(false).await;
        fixture.expected.limits.max_objects = 1;
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Limit(_))
        ));

        let mut fixture = sample_fixture(false).await;
        fixture.expected.limits.max_bytes = 1;
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Limit(_))
        ));

        // 128-byte operation key is accepted end to end.
        let mut fixture = sample_fixture(false).await;
        let operation = "x".repeat(MAX_OPERATION_KEY_BYTES);
        fixture.manifest.operation_key = operation.clone();
        fixture.expected.operation_key = operation.clone();
        fixture.expected.receipt.operation_key = operation;
        fixture.reseal();
        fixture.verify().await.unwrap();

        let mut fixture = sample_fixture(false).await;
        fixture.expected.operation_key = "x".repeat(MAX_OPERATION_KEY_BYTES + 1);
        fixture.expected.receipt.operation_key = fixture.expected.operation_key.clone();
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Source(_))
        ));

        // 64-byte fence id is accepted; 65 is refused.
        let mut fixture = sample_fixture(false).await;
        let fence = "f".repeat(MAX_FENCE_ID_BYTES);
        fixture.manifest.fence_id = fence.clone();
        fixture.expected.fence_id = fence.clone();
        fixture.expected.receipt.fence_id = fence;
        fixture.reseal();
        fixture.verify().await.unwrap();

        let mut fixture = sample_fixture(false).await;
        fixture.expected.fence_id = "f".repeat(MAX_FENCE_ID_BYTES + 1);
        fixture.expected.receipt.fence_id = fixture.expected.fence_id.clone();
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Source(_))
        ));
    }

    #[tokio::test]
    async fn strict_inventory_refuses_unlisted_objects() {
        let mut fixture = sample_fixture(false).await;
        fixture.expected.strict_inventory = true;
        fixture.verify().await.unwrap();

        seed(
            &fixture.objects,
            &format!("{ROOT}/extra.txt"),
            b"extra",
            &[("content-type", "text/plain")],
        );
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::ExtraObject { .. })
        ));

        let mut fixture = sample_fixture(false).await;
        fixture.expected.strict_inventory = true;
        fixture.source.root = String::new();
        fixture.expected.receipt.destination.prefix = String::new();
        assert!(matches!(
            fixture.verify().await,
            Err(ArtifactError::Source(_))
        ));
    }

    #[test]
    fn object_envelope_bounds() {
        let key = |length: usize| "k".repeat(length);
        let valid = object(
            "cell",
            Some(&format!("{FLEET}cells/c/state/x")),
            key(MAX_OBJECT_KEY_BYTES),
            b"x",
            &[("content-type", "application/octet-stream")],
        );
        validate_object_envelope(&valid).unwrap();

        let mut too_long = valid.clone();
        too_long.key = key(MAX_OBJECT_KEY_BYTES + 1);
        assert!(matches!(
            validate_object_envelope(&too_long),
            Err(ArtifactError::Object { .. })
        ));

        let mut traversal = valid.clone();
        traversal.source_key = Some(format!("{FLEET}cells/c/../../etc/passwd"));
        assert!(matches!(
            validate_object_envelope(&traversal),
            Err(ArtifactError::Object { .. })
        ));

        let mut uppercase = valid.clone();
        uppercase
            .headers
            .insert("Content-Type".into(), "text/plain".into());
        assert!(matches!(
            validate_object_envelope(&uppercase),
            Err(ArtifactError::Object { .. })
        ));

        let mut unsupported = valid.clone();
        unsupported
            .headers
            .insert("content-length".into(), "1".into());
        assert!(matches!(
            validate_object_envelope(&unsupported),
            Err(ArtifactError::Object { .. })
        ));

        let mut long_value = valid.clone();
        long_value.headers.insert(
            "x-amz-meta-big".into(),
            "v".repeat(transfer::MAX_HEADER_VALUE_BYTES + 1),
        );
        assert!(matches!(
            validate_object_envelope(&long_value),
            Err(ArtifactError::Object { .. })
        ));

        let mut bad_digest = valid.clone();
        bad_digest.sha256 = "A".repeat(64);
        assert!(matches!(
            validate_object_envelope(&bad_digest),
            Err(ArtifactError::Object { .. })
        ));

        let mut missing_type = valid.clone();
        missing_type.headers.clear();
        assert!(matches!(
            validate_object_envelope(&missing_type),
            Err(ArtifactError::Object { .. })
        ));

        let mut huge = valid;
        huge.size = MAX_OBJECT_BYTES + 1;
        assert!(matches!(
            validate_object_envelope(&huge),
            Err(ArtifactError::Object { .. })
        ));
    }

    #[test]
    fn manifest_and_project_parsing_refuse_invalid_utf8_and_shape() {
        assert!(matches!(
            parse_manifest(&[0xff, 0xfe, 0xfd]),
            Err(ArtifactError::Manifest(_))
        ));
        assert!(matches!(
            parse_project(&[0x80]),
            Err(ArtifactError::Project(_))
        ));
        assert!(matches!(
            parse_manifest(br#"{"format":"noite-transfer-manifest-v1","extra":1}"#),
            Err(ArtifactError::Manifest(_))
        ));
        assert!(matches!(
            parse_project(br#"{"format":"noite-transfer-project-v1","extra":1}"#),
            Err(ArtifactError::Project(_))
        ));
    }

    fn cell_index(manifest: &Manifest) -> usize {
        manifest
            .objects
            .iter()
            .position(|entry| entry.kind == "cell")
            .expect("cell object")
    }
}
