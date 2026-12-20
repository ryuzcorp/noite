//! The vendored Cello engine manifest: the only authority on what the
//! bundled Cello sends the container engine.
//!
//! `cello-engine-manifest.json` is the `cello-engine-manifest-<version>.json`
//! release asset for the pinned Cello (`scripts/vendor-cello-manifest.ts`
//! proves it equals the release bytes; CI's pin-check re-proves it every
//! run). It is compiled in (`include_str!`) and parsed once here; every
//! security-exact value the proxy admits is compared against — or built
//! from — these bytes, never from a hand copy. A Cello bump replaces the
//! file, and the manifest diff is the pin review: anything Cello added,
//! moved or reworded either maps explicitly below or refuses closed.
//!
//! Trust note (stack spec §3.5): the manifest is a change detector and a
//! review gate, not a trust anchor. It ships with the binary it constrains,
//! so a compromised Cello could ship a permissive manifest — the safety is
//! the human reading the manifest diff at pin time. The boot check
//! ([`run_boot_check`]) binds the running binary to the vendored file so
//! skew between the two refuses instead of slipping through.
//!
//! What stays Noite policy (explicit, beside the manifest, never derived):
//! - `POST /images/load` is a call Cello genuinely sends, but fleets never
//!   may: the runner pre-deploys every image, and a fleet-supplied tar could
//!   re-tag any image on the host. The route classifies, the proxy refuses.
//! - `DELETE /networks/{name}` is a call Cello genuinely sends for a stale
//!   bridge, but the runner owns the bridges: a fleet deleting one breaks
//!   the plane. It classifies to an explicit policy refusal; Cello keeps
//!   the old bridge and warns.
//! - `Runtime`/`Binds` on workload creates: the manifest documents them as
//!   operator-only shapes, and this operator sets neither, so Cello never
//!   sends them. Anything carrying them is hand-made and refused.
//! - The list query is rewritten to this fleet, not pinned to the template:
//!   the rewrite constrains strictly more than the template allows.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

pub const MANIFEST_VERSION: &str = "cello-engine/v1";

/// The vendored release asset, byte for byte.
pub const VENDORED: &str = include_str!("cello-engine-manifest.json");

use serde_json::Value;
use sha2::{Digest, Sha256};

fn sha256_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// sha256 over bytes, lowercase hex. Public so validators hash canonical
/// request bodies exactly the way the manifest hashes its instances.
pub fn sha256_of(bytes: &[u8]) -> String {
    sha256_hex(bytes)
}
/// Canonical bytes a structured manifest hash covers (reference page
/// `engine-manifest.md`): object keys sorted, array order kept.
fn canonical(value: &Value) -> String {
    // The manifest parses without `preserve_order`, so maps are already
    // key-sorted; re-serializing is the canonical form. Every manifest
    // value is ASCII, so no escaping variance.
    value.to_string()
}

/// One compiled manifest request: method plus path segments, where
/// `{name}` is a named slot.
#[derive(Debug, Clone)]
struct RouteEntry {
    method: String,
    segments: Vec<Segment>,
    template: String,
}

/// One path segment of a compiled request template.
#[derive(Debug, Clone)]
enum Segment {
    Lit(String),
    Slot(String),
}

/// The per-engine values the proxy enforces or builds from.
struct VariantData {
    /// The `CELLO_NFT` bytes the installer carries on this variant.
    installed_payload: String,
    /// The inet base half (the composition test rebuilds the payload).
    #[cfg(test)]
    fence_ruleset: String,
    /// The bridge-table half (same).
    #[cfg(test)]
    bridge_fence_rules: String,
    /// The installer's `sh -c` body.
    #[cfg(test)]
    fence_shell: String,
    /// The `cello-default` profile (AppArmor shape only at runtime, but
    /// every variant carries the same reviewed bytes).
    #[cfg(test)]
    apparmor_profile: String,
    /// The kill-scan template with `{id}`/`{signal}` markers.
    #[cfg(test)]
    kill_scan_template: String,
    /// sha256 over each canonical network-create body (all instances).
    network_shas: HashSet<String>,
    /// Workload bounds (`standard-4` and the pid ceiling).
    nano_cpus_max: u64,
    memory_bytes_max: u64,
    pids_limit: u64,
    /// The workload `SecurityOpt` shapes: plain, and confined (Podman with
    /// the fence's AppArmor verdict).
    plain_security_opt: Vec<String>,
    confined_security_opt: Vec<String>,
    /// Allowed exec-create keys: the union of the plain and kill forms.
    exec_always: Vec<String>,
    exec_conditional: Vec<String>,
    /// The fence-create template with `{ruleset}`/`{image}`/`{node}`
    /// markers.
    fence_template: Value,
}

/// The parsed, self-checked manifest. Constructed once; every accessor
/// fails closed when construction did.
struct Parsed {
    #[cfg(test)]
    cello_version: String,
    docker: VariantData,
    podman: VariantData,
    podman_apparmor: VariantData,
    /// Every distinct `(method, path-template)` the manifest documents.
    routes: Vec<RouteEntry>,
    /// Every `(method, path-template)` with its query templates (some
    /// calls, like the two kill forms, carry several).
    queries: HashMap<(String, String), Vec<Option<String>>>,
}

static PARSED: LazyLock<Result<Parsed, String>> = LazyLock::new(|| load(VENDORED));

/// The parsed manifest, or why the vendored file cannot be trusted.
fn parsed() -> Result<&'static Parsed, String> {
    PARSED.as_ref().map_err(|e| e.clone())
}

fn get<'a>(object: &'a Value, key: &str) -> Result<&'a Value, String> {
    object
        .get(key)
        .ok_or_else(|| format!("engine manifest: missing {key}"))
}

fn check_string_hash(object: &Value, key: &str) -> Result<String, String> {
    let entry = get(object, key)?;
    let value = entry
        .get("value")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("engine manifest: {key} has no string value"))?;
    let sha = entry
        .get("sha256")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("engine manifest: {key} has no sha256"))?;
    if sha256_hex(value.as_bytes()) != sha {
        return Err(format!("engine manifest: {key} fails its sha256"));
    }
    Ok(value.to_string())
}

fn load_variant(name: &str, value: &Value) -> Result<VariantData, String> {
    let constants = get(value, "constants")?;
    let strings = [
        "fence_ruleset",
        "installed_payload",
        "fence_shell",
        "apparmor_profile",
    ];
    let mut checked = HashMap::new();
    for key in strings {
        checked.insert(key, check_string_hash(constants, key)?);
    }
    // The halves the installer composes are pinned too, so a bump that
    // moves a line between them fails here instead of passing a half.
    let _fence_ruleset = check_string_hash(constants, "fence_rules_docker")
        .or_else(|_| check_string_hash(constants, "fence_ruleset"))?;
    let _bridge_fence_rules = check_string_hash(constants, "bridge_fence_rules")?;
    let kill_scan = get(constants, "kill_scan")?;
    let kill_scan_template = kill_scan
        .get("template")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("engine manifest: {name} kill_scan has no template"))?
        .to_string();
    let kill_sha = kill_scan
        .get("sha256")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("engine manifest: {name} kill_scan has no sha256"))?;
    if sha256_hex(kill_scan_template.as_bytes()) != kill_sha {
        return Err(format!(
            "engine manifest: {name} kill_scan fails its sha256"
        ));
    }
    if kill_scan_template.matches("{id}").count() != 1
        || kill_scan_template.matches("{signal}").count() != 1
    {
        return Err(format!(
            "engine manifest: {name} kill_scan has no single {{id}}/{{signal}} slots"
        ));
    }
    let mut network_shas = HashSet::new();
    let bodies = get(constants, "network_create_bodies")?;
    let instances = bodies
        .get("instances")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("engine manifest: {name} network_create_bodies has no instances"))?;
    for instance in instances {
        let body = get(instance, "body")?;
        let sha = instance
            .get("sha256")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("engine manifest: {name} network instance has no sha256"))?;
        if sha256_hex(canonical(body).as_bytes()) != sha {
            return Err(format!(
                "engine manifest: {name} network instance fails its sha256"
            ));
        }
        network_shas.insert(sha.to_string());
    }
    let bounds = get(get(constants, "workload_bounds")?, "bounds")?;
    let u64_in = |key: &str| {
        bounds
            .get(key)
            .and_then(Value::as_u64)
            .ok_or_else(|| format!("engine manifest: {name} workload_bounds has no {key}"))
    };
    let exec_fields = |key: &str| {
        let entry = get(constants, key)?;
        let fields = get(entry, "fields")?;
        let strings = |set: &str| {
            get(fields, set)?
                .as_array()
                .ok_or_else(|| format!("engine manifest: {name} {key} {set} is no array"))?
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .ok_or_else(|| format!("engine manifest: {name} {key} {set} is no strings"))
                })
                .collect::<Result<Vec<_>, _>>()
        };
        Ok::<(Vec<String>, Vec<String>), String>((strings("always")?, strings("conditional")?))
    };
    let (always, conditional) = exec_fields("exec_create_fields")?;
    let (kill_always, kill_conditional) = exec_fields("kill_exec_fields")?;
    let mut exec_always: Vec<String> = always.into_iter().chain(kill_always).collect();
    exec_always.sort();
    exec_always.dedup();
    let mut exec_conditional: Vec<String> =
        conditional.into_iter().chain(kill_conditional).collect();
    exec_conditional.sort();
    exec_conditional.dedup();
    let fence_body = VariantRequests::find_fence(value)?;
    let fence_template = fence_body
        .get("template")
        .ok_or_else(|| format!("engine manifest: {name} fence body has no template"))?
        .clone();
    let fence_static_sha256 = fence_body
        .get("static_sha256")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("engine manifest: {name} fence body has no static_sha256"))?
        .to_string();
    if sha256_hex(canonical(&fence_template).as_bytes()) != fence_static_sha256 {
        return Err(format!(
            "engine manifest: {name} fence template fails its static_sha256"
        ));
    }
    let workload_template = VariantRequests::find_workload(value)?
        .get("template")
        .ok_or_else(|| format!("engine manifest: {name} workload body has no template"))?;
    // The confined workload opt lives on the AppArmor variant's template;
    // `load` copies it onto the other variants after parsing.
    let own_security_opt = get(get(workload_template, "HostConfig")?, "SecurityOpt")?
        .as_array()
        .ok_or_else(|| format!("engine manifest: {name} workload has no SecurityOpt"))?
        .iter()
        .map(|v| {
            v.as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("engine manifest: {name} SecurityOpt is no strings"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(VariantData {
        installed_payload: checked.remove("installed_payload").expect("checked above"),
        #[cfg(test)]
        fence_ruleset: _fence_ruleset,
        #[cfg(test)]
        bridge_fence_rules: _bridge_fence_rules,
        #[cfg(test)]
        fence_shell: checked.remove("fence_shell").expect("checked above"),
        #[cfg(test)]
        apparmor_profile: checked.remove("apparmor_profile").expect("checked above"),
        #[cfg(test)]
        kill_scan_template,
        network_shas,
        nano_cpus_max: u64_in("nano_cpus_max")?,
        memory_bytes_max: u64_in("memory_bytes_max")?,
        pids_limit: u64_in("pids_limit")?,
        plain_security_opt: own_security_opt.clone(),
        confined_security_opt: own_security_opt,
        exec_always,
        exec_conditional,
        fence_template,
    })
}

/// Request-table lookups over one variant's request list.
struct VariantRequests;

impl VariantRequests {
    fn list(value: &Value) -> Result<&Vec<Value>, String> {
        value
            .get("requests")
            .and_then(Value::as_array)
            .ok_or_else(|| "engine manifest: variant has no requests".to_string())
    }

    fn find_fence(value: &Value) -> Result<&Value, String> {
        Self::list(value)?
            .iter()
            .find(|r| r.get("name").and_then(Value::as_str) == Some("create-fence-container"))
            .and_then(|r| r.get("body"))
            .ok_or_else(|| "engine manifest: variant has no create-fence-container".to_string())
    }

    fn find_workload(value: &Value) -> Result<&Value, String> {
        Self::list(value)?
            .iter()
            .find(|r| r.get("name").and_then(Value::as_str) == Some("create-workload-container"))
            .and_then(|r| r.get("body"))
            .ok_or_else(|| "engine manifest: variant has no create-workload-container".to_string())
    }
}

fn parse_template(template: &str) -> Vec<Segment> {
    template
        .split('/')
        .map(|segment| {
            if segment.starts_with('{') && segment.ends_with('}') && segment.len() > 2 {
                Segment::Slot(segment[1..segment.len() - 1].to_string())
            } else {
                Segment::Lit(segment.to_string())
            }
        })
        .collect()
}

fn load(text: &str) -> Result<Parsed, String> {
    let document: Value =
        serde_json::from_str(text).map_err(|e| format!("engine manifest: unparsable: {e}"))?;
    let version = document
        .get("manifest_version")
        .and_then(Value::as_str)
        .ok_or_else(|| "engine manifest: missing manifest_version".to_string())?;
    if version != MANIFEST_VERSION {
        return Err(format!(
            "engine manifest: unknown version {version:?} (want {MANIFEST_VERSION:?}): refusing"
        ));
    }
    let variants = get(&document, "variants")?;
    let variant = |name: &str| {
        load_variant(
            name,
            get(variants, name).map_err(|_| format!("engine manifest: missing variant {name}"))?,
        )
    };
    // The confined workload opt is the AppArmor variant's shape; every
    // other variant carries the plain one.
    let mut docker = variant("docker")?;
    let podman = variant("podman")?;
    let podman_apparmor = variant("podman+apparmor")?;
    docker.confined_security_opt = podman_apparmor.confined_security_opt.clone();
    let mut routes: Vec<RouteEntry> = Vec::new();
    let mut seen = HashSet::new();
    let mut queries: HashMap<(String, String), Vec<Option<String>>> = HashMap::new();
    for name in ["docker", "podman", "podman+apparmor"] {
        let requests = get(variants, name)?
            .get("requests")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("engine manifest: {name} has no requests"))?;
        for request in requests {
            let method = request
                .get("method")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("engine manifest: {name} request has no method"))?;
            let template = request
                .get("path_template")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("engine manifest: {name} request has no path_template"))?;
            let query = request
                .get("query_template")
                .and_then(Value::as_str)
                .map(str::to_string);
            let slot = queries
                .entry((method.to_string(), template.to_string()))
                .or_default();
            // One entry per distinct template: Cello repeats calls (the
            // six idempotent removes), and validators match on the set.
            if !slot.contains(&query) {
                slot.push(query.clone());
            }
            if seen.insert((method.to_string(), template.to_string())) {
                routes.push(RouteEntry {
                    method: method.to_string(),
                    segments: parse_template(template),
                    template: template.to_string(),
                });
            }
        }
    }
    // The proxy admits the AppArmor installer only when the node really is
    // Podman, so the plain workload opt (shared by docker and podman) plus
    // the AppArmor variant's confined opt are the two workload shapes.
    Ok(Parsed {
        #[cfg(test)]
        cello_version: document
            .get("cello_version")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string(),
        docker,
        podman,
        podman_apparmor,
        routes,
        queries,
    })
}

/// The variant Cello runs on this engine: Docker, or Podman once `/version`
/// names it (the AppArmor installer is a shape of the Podman variant, not
/// a fourth engine).
#[cfg(test)]
fn active_variant(podman: bool) -> Result<&'static VariantData, String> {
    let manifest = parsed()?;
    Ok(if podman {
        &manifest.podman
    } else {
        &manifest.docker
    })
}

/// The manifest's own Cello version: the tripwire test pins it, so a bump
/// without a version change fails loudly.
#[cfg(test)]
pub fn cello_version() -> Result<String, String> {
    Ok(parsed()?.cello_version.clone())
}

/// The `CELLO_NFT` bytes Cello installs on this engine: the Docker inet
/// base plus the bridge table, or the Podman shape with the bridge-DNS
/// admit lines ahead of the input reject.
#[cfg(test)]
pub fn installed_payload(podman: bool) -> Result<String, String> {
    Ok(active_variant(podman)?.installed_payload.clone())
}

/// The inet base half (the composition test rebuilds the payload from the
/// halves, so a bump that moves a line between them fails loudly).
#[cfg(test)]
pub fn fence_ruleset() -> Result<String, String> {
    Ok(parsed()?.docker.fence_ruleset.clone())
}

/// The bridge-table half (same composition pin as [`fence_ruleset`]).
#[cfg(test)]
pub fn bridge_fence_rules() -> Result<String, String> {
    Ok(parsed()?.docker.bridge_fence_rules.clone())
}

/// The installer's `sh -c` body.
#[cfg(test)]
pub fn fence_shell() -> Result<String, String> {
    Ok(parsed()?.docker.fence_shell.clone())
}

/// The `cello-default` profile the AppArmor installer loads.
#[cfg(test)]
pub fn apparmor_profile() -> Result<String, String> {
    Ok(parsed()?.docker.apparmor_profile.clone())
}

/// The kill-scan script with its `{id}`/`{signal}` slots substituted: what
/// the daemon receives for a kill-via-exec. Both interpolations stay
/// numeric, so the command cannot inject.
#[cfg(test)]
pub fn kill_scan_script(id: u64, signal: u32) -> Result<String, String> {
    let template = parsed()?.docker.kill_scan_template.clone();
    Ok(template
        .replace("{id}", &id.to_string())
        .replace("{signal}", &signal.to_string()))
}

/// sha256 over every canonical network-create body the manifest carries
/// (both bridges, every engine): the proxy admits a bridge create only
/// when its canonical bytes hash to one of these.
pub fn network_body_shas() -> Result<HashSet<String>, String> {
    let manifest = parsed()?;
    Ok(manifest
        .docker
        .network_shas
        .iter()
        .chain(&manifest.podman.network_shas)
        .chain(&manifest.podman_apparmor.network_shas)
        .cloned()
        .collect())
}

/// The workload bounds: largest NanoCpus, largest Memory, pid ceiling.
pub fn workload_bounds() -> Result<(u64, u64, u64), String> {
    let bounds = &parsed()?.docker;
    Ok((
        bounds.nano_cpus_max,
        bounds.memory_bytes_max,
        bounds.pids_limit,
    ))
}

/// The workload `SecurityOpt` shapes: plain, and confined (Podman with the
/// fence's AppArmor verdict, beside `no-new-privileges` in that order).
pub fn workload_security_opts() -> Result<(Vec<String>, Vec<String>), String> {
    let manifest = parsed()?;
    Ok((
        manifest.docker.plain_security_opt.clone(),
        manifest.podman_apparmor.confined_security_opt.clone(),
    ))
}

/// Allowed exec-create keys: the union of the plain and kill forms.
pub fn exec_field_sets() -> Result<(Vec<String>, Vec<String>), String> {
    let manifest = parsed()?;
    Ok((
        manifest.docker.exec_always.clone(),
        manifest.docker.exec_conditional.clone(),
    ))
}

/// The fence-create template with `{ruleset}`/`{image}`/`{node}` markers.
fn fence_template(podman_apparmor: bool) -> Result<Value, String> {
    let manifest = parsed()?;
    Ok(if podman_apparmor {
        manifest.podman_apparmor.fence_template.clone()
    } else {
        // The Docker and Podman plain templates differ only in the
        // substituted ruleset; the shape (keys, Cmd, HostConfig) is the
        // same. The caller picks the payload for the match.
        manifest.docker.fence_template.clone()
    })
}

/// The expected fence-create shape for one installer kind: top-level keys,
/// the exact `Env` with the ruleset substituted, `Cmd`, label keys, and
/// `HostConfig`. The proxy compares the request against these and builds
/// the admitted create from them (with the runner's image).
pub struct FenceShape {
    /// Sorted top-level keys (`Image Env Cmd Labels HostConfig`).
    pub keys: Vec<String>,
    /// The exact `Env` array Cello sends.
    pub env: Value,
    /// The exact `Cmd` array.
    pub cmd: Value,
    /// Required label keys (`cello.node`, `cello.fence`).
    pub label_keys: Vec<String>,
    /// The exact `HostConfig`.
    pub host_config: Value,
}

/// Which installer Cello sent: the Docker shape (admitted on either
/// engine), the Podman plain shape, or the Podman AppArmor shape (both
/// admitted only when the engine really is Podman).
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum FenceShapeKind {
    Docker,
    Podman,
    PodmanApparmor,
}
/// Substitute the `{ruleset}` marker with one variant's installed payload.
fn substitute_ruleset(value: &Value, payload: &str) -> Value {
    match value {
        Value::String(s) => Value::String(s.replace("{ruleset}", payload)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|v| substitute_ruleset(v, payload))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), substitute_ruleset(v, payload)))
                .collect(),
        ),
        _ => value.clone(),
    }
}

fn fence_shape(kind: FenceShapeKind) -> Result<FenceShape, String> {
    let manifest = parsed()?;
    // The Docker and Podman plain installers share one template (same
    // `static_sha256` in the manifest); only the substituted ruleset and
    // the AppArmor shape differ.
    let (template, payload) = match kind {
        FenceShapeKind::Docker => (
            fence_template(false)?,
            manifest.docker.installed_payload.clone(),
        ),
        FenceShapeKind::Podman => (
            fence_template(false)?,
            manifest.podman.installed_payload.clone(),
        ),
        FenceShapeKind::PodmanApparmor => (
            fence_template(true)?,
            manifest.podman_apparmor.installed_payload.clone(),
        ),
    };
    let object = template
        .as_object()
        .ok_or_else(|| "engine manifest: fence template is no object".to_string())?;
    let mut keys: Vec<String> = object.keys().cloned().collect();
    keys.sort();
    let env = substitute_ruleset(
        object
            .get("Env")
            .ok_or_else(|| "engine manifest: fence template has no Env".to_string())?,
        &payload,
    );
    let cmd = object
        .get("Cmd")
        .ok_or_else(|| "engine manifest: fence template has no Cmd".to_string())?
        .clone();
    let labels = object
        .get("Labels")
        .and_then(Value::as_object)
        .ok_or_else(|| "engine manifest: fence template has no Labels".to_string())?;
    let mut label_keys: Vec<String> = labels.keys().cloned().collect();
    label_keys.sort();
    let host_config = object
        .get("HostConfig")
        .ok_or_else(|| "engine manifest: fence template has no HostConfig".to_string())?
        .clone();
    Ok(FenceShape {
        keys,
        env,
        cmd,
        label_keys,
        host_config,
    })
}

/// Every installer shape the proxy admits, with the match order: Docker
/// first (admitted on either engine — on Podman it only lacks the DNS
/// admit lines, never widens anything), then the Podman shapes.
pub fn fence_shapes(podman: bool) -> Result<Vec<(FenceShapeKind, FenceShape)>, String> {
    let mut shapes = vec![(FenceShapeKind::Docker, fence_shape(FenceShapeKind::Docker)?)];
    if podman {
        shapes.push((FenceShapeKind::Podman, fence_shape(FenceShapeKind::Podman)?));
        shapes.push((
            FenceShapeKind::PodmanApparmor,
            fence_shape(FenceShapeKind::PodmanApparmor)?,
        ));
    }
    Ok(shapes)
}

/// Match one request against the manifest's route table: method plus
/// path-template segments, with slot charset checks. Returns the matched
/// template and the slot values in template order.
pub fn match_route<'m>(method: &str, path: &'m str) -> Option<(&'static str, Vec<&'m str>)> {
    let manifest = parsed().ok()?;
    // The manifest never documents a trailing slash; the proxy strips one
    // API-version prefix before matching (see `strip_api_version`).
    let segments: Vec<&str> = path.split('/').collect();
    'entries: for entry in &manifest.routes {
        if entry.method != method || entry.segments.len() != segments.len() {
            continue;
        }
        let mut slots = Vec::new();
        for (template, actual) in entry.segments.iter().zip(segments.iter()) {
            match template {
                Segment::Lit(want) => {
                    if want != actual {
                        continue 'entries;
                    }
                }
                Segment::Slot(name) => {
                    // Slot charset gates (the semantic checks — name
                    // patterns, bridge membership, image tags — live in the
                    // handlers): container and exec ids must be plain
                    // names, so an encoded `/` can never reroute the
                    // daemon past the allowlist; network names must be
                    // non-empty; image tags pass through to the tag check.
                    let ok = match name.as_str() {
                        "id" | "exec_id" | "cell" | "name"
                            if entry.template.starts_with("/containers")
                                || entry.template.starts_with("/exec") =>
                        {
                            super::validate::valid_ref(actual)
                        }
                        "name" | "cell" => !actual.is_empty(),
                        _ => true,
                    };
                    if !ok {
                        continue 'entries;
                    }
                    slots.push(*actual);
                }
            }
        }
        // `manifest` is `&'static`, so the template borrow is too.
        return Some((entry.template.as_str(), slots));
    }
    None
}

/// The query templates one manifest call documents (`None` per entry means
/// the call sends no query). Unknown calls yield no entry.
pub fn query_templates(method: &str, template: &str) -> Option<Vec<Option<String>>> {
    parsed()
        .ok()?
        .queries
        .get(&(method.to_string(), template.to_string()))
        .cloned()
}

/// Every `(method, path-template)` the manifest documents, for the mapping
/// test that forces each one onto an explicit route or policy refusal.
#[cfg(test)]
pub fn all_route_templates() -> Vec<(String, String)> {
    parsed()
        .map(|manifest| {
            manifest
                .routes
                .iter()
                .map(|entry| (entry.method.clone(), entry.template.clone()))
                .collect()
        })
        .unwrap_or_default()
}

/// Manifest facts the proxy shares with the plane and the tests: the
/// bridge identities, so the names the proxy admits cannot drift from the
/// manifest's own network-create bodies.
#[cfg(test)]
pub mod facts {
    use std::sync::LazyLock;

    /// `(network name, internal, bridge interface)` for both Cello bridges,
    /// read from the docker network-create instances.
    pub fn bridges() -> Result<Vec<(String, bool, String)>, String> {
        let constants = docker_constants()?;
        let bodies = super::get(constants, "network_create_bodies")?;
        let instances = bodies
            .get("instances")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| "engine manifest: network instances missing".to_string())?;
        instances
            .iter()
            .map(|instance| {
                let body = super::get(instance, "body")?;
                let name = body
                    .get("Name")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| "engine manifest: network instance has no Name".to_string())?;
                let internal = body
                    .get("Internal")
                    .and_then(serde_json::Value::as_bool)
                    .ok_or_else(|| {
                        "engine manifest: network instance has no Internal".to_string()
                    })?;
                let bridge = body
                    .get("Options")
                    .and_then(|o| o.get("com.docker.network.bridge.name"))
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| {
                        "engine manifest: network instance has no bridge name".to_string()
                    })?;
                Ok((name.to_string(), internal, bridge.to_string()))
            })
            .collect()
    }

    /// The raw docker constants map: the parsed cache keeps only enforced
    /// values, while facts need the network instances beside their hashes.
    fn docker_constants() -> Result<&'static serde_json::Value, String> {
        static RAW: LazyLock<Result<serde_json::Value, String>> = LazyLock::new(|| {
            serde_json::from_str(super::VENDORED)
                .map_err(|e| format!("engine manifest: unparsable: {e}"))
        });
        RAW.as_ref()
            .map_err(|e| e.clone())?
            .get("variants")
            .and_then(|v| v.get("docker"))
            .and_then(|v| v.get("constants"))
            .ok_or_else(|| "engine manifest: docker constants missing".to_string())
    }
}

/// The boot gate: run the bundled cello's `engine-manifest` and prove its
/// output equals the vendored file.
pub mod boot {
    use super::{sha256_hex, MANIFEST_VERSION, VENDORED};

    /// Why the boot gate refused.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum BootError {
        /// The binary is absent or never answers: nothing dials the proxy
        /// without it (fleets spawn through the same binary), so the boot
        /// warns and `/ready` reports unverified instead of refusing.
        Missing(String),
        /// The binary answers, but its manifest is unknown or differs from
        /// the vendored file: the boot refuses.
        Rejected(String),
    }

    /// The verified pin state `/ready` reports.
    #[derive(Debug, Clone)]
    pub struct BootReport {
        pub cello_version: String,
        pub manifest_version: String,
        pub sha256: String,
        pub verified: bool,
        pub detail: String,
        /// The pinned binary advertises `--require-drain-proof`: the strict
        /// stop contract every fleet spawn passes. Command support is not in
        /// the engine manifest, so boot probes `--help` for it.
        pub drain_proof: bool,
        /// Why the drain-proof probe refused, or `ok`.
        pub drain_proof_detail: String,
    }

    static REPORT: std::sync::OnceLock<BootReport> = std::sync::OnceLock::new();

    /// Record the boot outcome for `/ready` (once; the first boot wins).
    pub fn record(report: BootReport) {
        let _ = REPORT.set(report);
    }

    /// The recorded boot outcome, if the boot ran the gate.
    pub fn report() -> Option<&'static BootReport> {
        REPORT.get()
    }

    /// Prove one `cello engine-manifest` output: known version and
    /// byte-equal to the vendored file. Pure, so tests drive refusal
    /// without a binary.
    pub fn verify_output(stdout: &str) -> Result<(String, String), BootError> {
        let document: serde_json::Value = serde_json::from_str(stdout)
            .map_err(|e| BootError::Rejected(format!("cello engine-manifest is no JSON: {e}")))?;
        let version = document
            .get("manifest_version")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                BootError::Rejected("cello engine-manifest has no manifest_version".to_string())
            })?;
        if version != MANIFEST_VERSION {
            return Err(BootError::Rejected(format!(
                "unknown engine manifest version {version:?} (want {MANIFEST_VERSION:?}): refusing boot"
            )));
        }
        let sha = sha256_hex(stdout.as_bytes());
        let vendored_sha = sha256_hex(VENDORED.as_bytes());
        if sha != vendored_sha {
            return Err(BootError::Rejected(format!(
                "cello engine-manifest sha256 {sha} != vendored {vendored_sha}: refusing boot"
            )));
        }
        let cello_version = document
            .get("cello_version")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        Ok((cello_version, sha))
    }

    /// Prove a `--help` transcript advertises the strict drain contract.
    /// Pure, so readiness tests drive refusal without a binary.
    pub fn verify_drain_proof_help(help: &str) -> Result<(), String> {
        if help.contains("--require-drain-proof") {
            Ok(())
        } else {
            Err(
                "cello --help does not list --require-drain-proof; fleet nodes cannot certify a migration quiesce"
                    .to_string(),
            )
        }
    }

    /// Probe the binary's `--help` for `--require-drain-proof`. A missing
    /// binary, a failed probe, or a transcript without the flag is false so
    /// `/ready` refuses; the manifest pin alone does not prove the flag.
    fn probe_drain_proof(cello_bin: &str) -> (bool, String) {
        match std::process::Command::new(cello_bin).arg("--help").output() {
            Ok(output) => {
                let mut help = String::from_utf8_lossy(&output.stdout).into_owned();
                help.push_str(&String::from_utf8_lossy(&output.stderr));
                if !output.status.success() {
                    return (
                        false,
                        format!(
                            "{cello_bin} --help exited {}; cannot prove --require-drain-proof is supported",
                            output.status
                        ),
                    );
                }
                match verify_drain_proof_help(&help) {
                    Ok(()) => (true, "ok".to_string()),
                    Err(detail) => (false, detail),
                }
            }
            Err(e) => (
                false,
                format!("cannot run {cello_bin} --help to prove --require-drain-proof: {e}"),
            ),
        }
    }

    /// Run `{cello_bin} engine-manifest` and verify its output.
    pub fn run_boot_check(cello_bin: &str) -> Result<BootReport, BootError> {
        let output = std::process::Command::new(cello_bin)
            .arg("engine-manifest")
            .output()
            .map_err(|e| {
                BootError::Missing(format!("cannot run {cello_bin} engine-manifest: {e}"))
            })?;
        if !output.status.success() {
            return Err(BootError::Rejected(format!(
                "{cello_bin} engine-manifest exited {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        let stdout = String::from_utf8(output.stdout)
            .map_err(|e| BootError::Rejected(format!("cello engine-manifest is no UTF-8: {e}")))?;
        let (cello_version, sha) = verify_output(&stdout)?;
        let (drain_proof, drain_proof_detail) = probe_drain_proof(cello_bin);
        Ok(BootReport {
            cello_version,
            manifest_version: MANIFEST_VERSION.to_string(),
            sha256: sha,
            verified: true,
            detail: "ok".to_string(),
            drain_proof,
            drain_proof_detail,
        })
    }
}

#[cfg(test)]
mod drain_proof_probe_tests {
    use super::boot::verify_drain_proof_help;

    #[test]
    fn help_with_the_flag_is_supported() {
        let help = "  --require-drain-proof\n                         Exit 0 only when ...\n";
        assert!(verify_drain_proof_help(help).is_ok());
    }

    #[test]
    fn help_without_the_flag_is_refused() {
        let help = "  --listen IP:PORT       Public Worker listener\n";
        let detail = verify_drain_proof_help(help).expect_err("an older binary is not supported");
        assert!(detail.contains("--require-drain-proof"), "{detail}");
    }
}
