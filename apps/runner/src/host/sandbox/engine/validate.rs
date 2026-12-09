//! What a fleet may ask the engine: the exact Engine API surface Cello
//! 0.2.0 uses (`crates/cello/container.rs`, `docker.rs` in ryuzcorp/cello),
//! no more. Pure functions over method/path/query/JSON so tests pin every
//! accept and every refusal without a socket; [`super`] wires them to the
//! proxy loop.

use std::net::Ipv4Addr;

use bytes::Bytes;
use serde_json::Value;

use super::super::{
    install, FLEET_LABEL, INSTALL_LABEL, INTERNAL_BRIDGE, INTERNAL_NETWORK, OPEN_BRIDGE,
    OPEN_NETWORK,
};

/// Cello 0.3.6's fence ruleset, byte-identical to `FENCE_RULES` in
/// `crates/cello/container.rs`. The fence installer is the one
/// create a fleet may make outside the locked-down app shape, and its only
/// authority is that these rules are exactly Cello's own: a Cello bump must
/// re-verify this constant before the proxy accepts the new version's
/// installer.
pub const FENCE_RULES: &str = r#"table inet cello
delete table inet cello
table inet cello {
  chain input {
    type filter hook input priority -10; policy accept;
    iifname { "cello0", "cello1" } ct state established,related accept
    iifname { "cello0", "cello1" } reject
  }
  chain forward {
    type filter hook forward priority -10; policy accept;
    iifname { "cello0", "cello1" } ip daddr { 169.254.0.0/16, 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 100.64.0.0/10 } reject
    iifname { "cello0", "cello1" } ip6 daddr { fe80::/10, fc00::/7 } reject
  }
}
"#;

/// Cello 0.3.6's bridge-family fence table, byte-identical to
/// `BRIDGE_FENCE_RULES` in `crates/cello/container.rs`: the L2 half of the
/// fence, installed by the same installer behind the inet table. A Cello
/// bump must re-verify this constant together with [`FENCE_RULES`].
const BRIDGE_FENCE_RULES: &str = r#"table bridge cello
delete table bridge cello
table bridge cello {
  chain forward {
    type filter hook forward priority -10; policy accept;
    meta ibrname { "cello0", "cello1" } drop
  }
}
"#;

/// The input-chain lines Podman adds ahead of the reject, byte-identical to
/// `FENCE_PODMAN_DNS_INPUT` in `crates/cello/container.rs`: netavark serves
/// container DNS from the bridge gateway (aardvark-dns on port 53), which
/// the Docker-shaped input chain would reject, failing every lookup with
/// `EAI_AGAIN`. UDP carries the queries, TCP the truncated retries.
const FENCE_PODMAN_DNS_INPUT: &str = r#"    iifname { "cello0", "cello1" } udp dport 53 accept
    iifname { "cello0", "cello1" } tcp dport 53 accept"#;

/// What Cello 0.3.6 hands its fence installer on this node's engine
/// (`fence_install_payload(fence_base_rules(..))` in `container.rs`): the
/// inet table with the bridge table appended. Docker keeps [`FENCE_RULES`]
/// unchanged; Podman admits bridge DNS (port 53) ahead of the input
/// reject. The composition test below pins both shapes against literal
/// copies of Cello's bytes.
fn fence_payload_for(podman: bool) -> String {
    let base = if podman {
        FENCE_RULES.replacen(
            "    iifname { \"cello0\", \"cello1\" } reject",
            &format!("{FENCE_PODMAN_DNS_INPUT}\n    iifname {{ \"cello0\", \"cello1\" }} reject"),
            1,
        )
    } else {
        FENCE_RULES.to_string()
    };
    format!("{base}{BRIDGE_FENCE_RULES}")
}

/// The Docker shape: what Cello sends when the proxy's `/version` answer
/// does not name Podman.
fn fence_payload() -> String {
    fence_payload_for(false)
}

/// The fence installer's command, exactly as Cello 0.3.6 builds it
/// (`FENCE_SH` in `container.rs`): the nft apply plus the AppArmor
/// branch, which stays dormant without `CELLO_APPARMOR=1`.
const FENCE_CMD: &str = "printf '%s' \"$CELLO_NFT\" | nft -f - && if [ \"$CELLO_APPARMOR\" = 1 ]; then if [ \"$(cat /sys/module/apparmor/parameters/enabled 2>/dev/null)\" = \"Y\" ] && [ -d /sys/kernel/security/apparmor ] && [ -d /etc/apparmor.d ]; then echo 'CELLO_HOST_APPARMOR=1'; if ! command -v apparmor_parser >/dev/null 2>&1; then echo 'cello-fence image predates AppArmor support (no apparmor_parser); redeploy to rebuild the fence image' >&2; exit 3; fi; printf '%s' \"$CELLO_PROFILE\" > /tmp/cello-default && apparmor_parser -r /tmp/cello-default; else echo 'CELLO_HOST_APPARMOR=0'; fi; fi";
/// The AppArmor profile Cello 0.3.6 loads into the Podman fence
/// installer (`CELLO_APPARMOR_PROFILE` in `crates/cello/container.rs`,
/// sent as `CELLO_PROFILE` when the node sees host enforcement):
/// byte-identical, so the pinned installer cannot smuggle a weaker profile.
const CELLO_APPARMOR_PROFILE: &str = r#"# Adapted from the docker-default template
abi <abi/3.0>,
#include <tunables/global>

profile cello-default flags=(attach_disconnected,mediate_deleted) {
  #include <abstractions/base>

  network,
  # Disallow obsolete socket families removed from the Linux kernel.
  # AF_DECnet has no AppArmor family name, so it cannot be denied here.
  deny network ax25,
  deny network ipx,
  deny network appletalk,
  deny network netrom,
  deny network rose,
  deny network econet,
  deny network atmsvc,
  deny network irda,
  deny network wanpipe,
  deny network isdn,
  deny network caif,
  # Disallow AF_ALG (Linux kernel crypto API); see https://copy.fail/
  deny network alg,
  # Disallow AF_VSOCK to prevent host/guest communication.
  deny network vsock,
  capability,
  file,
  umount,

  deny @{PROC}/* w,   # deny write for all files directly in /proc (not in a subdir)
  # deny write to files not in /proc/<number>/** or /proc/sys/**
  deny @{PROC}/{[^1-9/],[^1-9/][^0-9/],[^1-9s/][^0-9y/][^0-9s/],[^1-9/][^0-9/][^0-9/][^0-9/]*}/** w,
  deny @{PROC}/sys/[^k]** w,  # deny /proc/sys except /proc/sys/k* (effectively /proc/sys/kernel)
  deny @{PROC}/sys/kernel/{?,??,[^s][^h][^m]**} w,  # deny everything except shm* in /proc/sys/kernel/
  deny @{PROC}/sysrq-trigger rwklx,
  deny @{PROC}/kcore rwklx,

  deny mount,

  deny /sys/[^f]*/** wklx,
  deny /sys/f[^s]*/** wklx,
  deny /sys/fs/[^c]*/** wklx,
  deny /sys/fs/c[^g]*/** wklx,
  deny /sys/fs/cg[^r]*/** wklx,
  deny /sys/firmware/** rwklx,
  deny /sys/devices/virtual/powercap/** rwklx,
  deny /sys/kernel/security/** rwklx,

  # Host (privileged) processes may send signals to container processes.
  signal (receive) peer=unconfined,
  # runc may send signals to container processes (for "podman stop").
  signal (receive) peer=runc,
  # crun may send signals to container processes (for "podman stop").
  signal (receive) peer=crun,
  # Container processes may send signals amongst themselves.
  signal (send,receive) peer="cello-default",
  # With kernel.apparmor_restrict_unprivileged_unconfined=1, an unprivileged
  # profile change is converted to stacking, producing a stacked label such
  # as "<name>//&unconfined".
  # Allow signals to peers with this stacked label as well.
  signal (send,receive) peer="cello-default//&unconfined",
  # The runtimes confine their supervisors, so an exec stacks our profile
  # with the runtime's label (podman lane: "cello-default//&crun", exact
  # label never plain "cello-default (enforce)"): same treatment as the
  # unconfined stack, or the same-profile peers never match.
  signal (send,receive) peer="cello-default//&crun",
  signal (send,receive) peer="cello-default//&runc",
  # allow processes within the container to trace each other, provided all other LSM and yama settings allow it.
  ptrace (trace,tracedby,read,readby) peer="cello-default",
  # Same stacked-label peer as the signal rule above.
  ptrace (trace,tracedby,read,readby) peer="cello-default//&unconfined",
  # Same runtime stacks as the signal rules above.
  ptrace (trace,tracedby,read,readby) peer="cello-default//&crun",
  ptrace (trace,tracedby,read,readby) peer="cello-default//&runc",
}
"#;

/// Strip an optional `/v1.NN` API prefix for matching. Cello sends
/// unversioned paths; a versioned caller is matched (and forwarded) on the
/// unversioned remainder.
pub fn strip_api_version(path: &str) -> &str {
    let Some(rest) = path.strip_prefix("/v1.") else {
        return path;
    };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return path;
    }
    match rest.get(digits..) {
        Some(remaining) if remaining.starts_with('/') => remaining,
        Some("") => "/",
        _ => path,
    }
}

/// A per-container operation Cello performs on its own containers.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum ContainerOp {
    Start,
    Wait,
    Kill,
    Inspect,
    Logs,
    Exec,
}

/// Where one request goes. The proxy still checks ownership (container
/// label, remembered exec id) before forwarding the [`Route::Container`],
/// [`Route::Remove`], [`Route::ExecStart`], [`Route::ExecInspect`] and
/// [`Route::ExecResize`] variants.
#[derive(Debug, PartialEq, Eq)]
pub enum Route<'a> {
    /// `GET /containers/json`: list, with filters rewritten to this fleet.
    List,
    /// `POST /containers/create`: app shape, or the fence installer.
    Create,
    /// A per-container op on one the fleet owns.
    Container { id: &'a str, op: ContainerOp },
    /// `DELETE /containers/{id}` on one the fleet owns.
    Remove { id: &'a str },
    /// `POST /exec/{id}/start` for a remembered exec id.
    ExecStart { id: &'a str },
    /// `GET /exec/{id}/json` for a remembered exec id.
    ExecInspect { id: &'a str },
    /// `POST /exec/{id}/resize` for a remembered exec id, with its query
    /// rebuilt by [`validate_exec_resize_query`].
    ExecResize { id: &'a str },
    /// `GET /images/{name}/json` for a `cello-image:` content tag.
    ImageInspect { name: &'a str },
    /// `POST /images/load`: always refused (the runner deployed the images).
    ImageLoad,
    /// `GET /version`: answered from the real engine, scrubbed to only what
    /// Cello reads (`Components[].Name`, which classifies the engine). Any
    /// API-version prefix is stripped before matching, as for every route.
    Version,
    /// `GET /networks/{name}` for a Cello bridge.
    NetworkInspect { name: &'a str },
    /// `GET /v4.0.0/libpod/networks/{name}/json` for a Cello bridge.
    /// Cello 0.3.6 reads Podman freshness from the native inspect because
    /// the compat inspect hides the consumed options; the path version is
    /// pinned to what Cello sends.
    LibpodNetworkInspect { name: &'a str },
    /// `POST /networks/create` with Cello's exact bridge body: the Docker
    /// two-option shape or the Podman bridge-name-only shape.
    NetworkCreate,
    /// Anything else: refused, with the reason Cello sees after `noite: `.
    Refused(&'static str),
}

/// Route one request. `path` must already be [`strip_api_version`]ed; the
/// query is only parsed by the routes that take one. Container and exec ids
/// are interpolated into the upstream path, so they must be plain names
/// (no `%`-escapes, no `.`/`..` segments): an encoded `/` would let the
/// daemon route the request somewhere the allowlist never looked.
pub fn classify<'a>(method: &str, path: &'a str) -> Route<'a> {
    let segments: Vec<&str> = path.split('/').collect();
    let segments = segments.as_slice();
    match (method, segments) {
        ("GET", ["", "containers", "json"]) => Route::List,
        ("POST", ["", "containers", "create"]) => Route::Create,
        ("DELETE", ["", "containers", id]) if valid_ref(id) => Route::Remove { id },
        (_, ["", "containers", id, op]) if valid_ref(id) => {
            let op = match (*op, method) {
                ("start", "POST") => ContainerOp::Start,
                ("wait", "POST") => ContainerOp::Wait,
                ("kill", "POST") => ContainerOp::Kill,
                ("json", "GET") => ContainerOp::Inspect,
                ("logs", "GET") => ContainerOp::Logs,
                ("exec", "POST") => ContainerOp::Exec,
                _ => return Route::Refused("no such container operation"),
            };
            Route::Container { id, op }
        }
        ("POST", ["", "exec", id, "start"]) if valid_ref(id) => Route::ExecStart { id },
        ("GET", ["", "exec", id, "json"]) if valid_ref(id) => Route::ExecInspect { id },
        ("POST", ["", "exec", id, "resize"]) if valid_ref(id) => Route::ExecResize { id },
        ("GET", ["", "images", name, "json"]) => Route::ImageInspect { name },
        ("POST", ["", "images", "load"]) => Route::ImageLoad,
        ("GET", ["", "version"]) => Route::Version,
        ("GET", ["", "networks", name]) if !name.is_empty() => Route::NetworkInspect { name },
        ("GET", ["", "v4.0.0", "libpod", "networks", name, "json"]) if !name.is_empty() => {
            Route::LibpodNetworkInspect { name }
        }
        ("POST", ["", "networks", "create"]) => Route::NetworkCreate,
        _ => Route::Refused("no such engine call"),
    }
}

/// A container name/id or exec id as the engine issues them: 1..=128 of
/// `[A-Za-z0-9_.-]`, starting alphanumeric (so never `.` or `..`).
fn valid_ref(id: &str) -> bool {
    id.len() <= 128
        && id.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// The validated `name` query of a create: `Some` app-container name, `None`
/// for the nameless fence installer. Anything else is refused.
pub fn create_name(query: Option<&str>) -> Result<Option<String>, String> {
    let Some(query) = query else {
        return Ok(None);
    };
    if query.is_empty() {
        return Ok(None);
    }
    let mut pairs = query.split('&');
    let Some(pair) = pairs.next() else {
        return Ok(None);
    };
    if pairs.next().is_some() {
        return Err("create takes only ?name=".to_string());
    }
    let Some(value) = pair.strip_prefix("name=") else {
        return Err("create takes only ?name=".to_string());
    };
    if !valid_container_name(value) {
        return Err(format!("bad container name {value:?}"));
    }
    Ok(Some(value.to_string()))
}

/// Cello's container names: `cello-` plus 24 hex digits (96 bits of
/// `sha256("node\nscope")`, `container.rs`).
fn valid_container_name(name: &str) -> bool {
    let Some(hex) = name.strip_prefix("cello-") else {
        return false;
    };
    hex.len() == 24 && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A Cello content tag: `cello-image:` plus the 64 hex digits of the layer +
/// config hash (`deploy.rs`).
pub fn valid_image_name(name: &str) -> bool {
    let Some(hex) = name.strip_prefix("cello-image:") else {
        return false;
    };
    hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The two bridges Cello joins its containers to (the sandbox plane, relay
/// and gateway read the same constants).
pub fn valid_network_name(name: &str) -> bool {
    name == OPEN_NETWORK || name == INTERNAL_NETWORK
}

/// Rewrite a `GET /containers/json` query so the list can only return this
/// fleet's containers: the `filters` object gains a
/// `label=noite.fleet=<fleet>` requirement. A missing or unparsable filters
/// value becomes exactly that requirement rather than an open list.
///
/// Keys are matched after percent-decoding, as the daemon matches them (a
/// `%66ilters` pair is the daemon's `filters`, and its first value wins),
/// and only the list's own scalar keys pass through; anything else is
/// dropped rather than forwarded unseen.
pub fn rewrite_list_query(query: Option<&str>, fleet: &str) -> String {
    let required = format!("{fleet_label}={fleet}", fleet_label = FLEET_LABEL);
    let mut kept: Vec<String> = Vec::new();
    let mut filters: Option<serde_json::Map<String, Value>> = None;
    for pair in query.unwrap_or("").split('&').filter(|p| !p.is_empty()) {
        let (raw_key, encoded) = pair.split_once('=').unwrap_or((pair, ""));
        let Ok(key) = percent_decode(raw_key) else {
            continue;
        };
        match key.as_str() {
            "filters" => {}
            "all" | "limit" | "size" => {
                kept.push(format!("{key}={encoded}"));
                continue;
            }
            _ => continue,
        }
        if filters.is_some() {
            continue;
        }
        let mut object: serde_json::Map<String, Value> = percent_decode(encoded)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        match object.get_mut("label") {
            Some(Value::Array(labels)) => {
                if !labels.iter().any(|l| l.as_str() == Some(&required)) {
                    labels.push(Value::String(required.clone()));
                }
            }
            _ => {
                object.insert(
                    "label".to_string(),
                    Value::Array(vec![Value::String(required.clone())]),
                );
            }
        }
        filters = Some(object);
    }
    let mut object = filters.unwrap_or_default();
    if !object
        .get("label")
        .and_then(Value::as_array)
        .is_some_and(|labels| labels.iter().any(|l| l.as_str() == Some(&required)))
    {
        object.insert(
            "label".to_string(),
            Value::Array(vec![Value::String(required)]),
        );
    }
    kept.push(format!(
        "filters={}",
        percent_encode(&Value::Object(object).to_string())
    ));
    kept.join("&")
}

/// Decode `%XX` sequences. `+` stays literal: Cello encodes with
/// `NON_ALPHANUMERIC`, which never emits a bare `+`.
fn percent_decode(raw: &str) -> Result<String, ()> {
    let bytes = raw.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = raw.get(i + 1..i + 3).ok_or(())?;
            let byte = u8::from_str_radix(hex, 16).map_err(|_| ())?;
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| ())
}

/// Encode like Cello's `NON_ALPHANUMERIC`: alphanumerics stay, every other
/// byte becomes `%XX`.
pub(crate) fn percent_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Whether every key of `object` is in `allowed`.
fn keys_subset(object: &serde_json::Map<String, Value>, allowed: &[&str]) -> Option<String> {
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            return Some(key.clone());
        }
    }
    None
}

fn is_string_array(value: &Value) -> bool {
    value
        .as_array()
        .is_some_and(|items| items.iter().all(|item| item.is_string()))
}

/// Validate an app-container create body (`container.rs` in ryuzcorp/cello),
/// returning it with the fleet label injected. `podman` is whether the real
/// engine behind the proxy is Podman (the runner's `NOITE_ENGINE`): only
/// then does Cello send the `apparmor=cello-default` opt. The shape is
/// exactly what Cello sends: anything else — privilege, host namespaces,
/// mounts, devices, port bindings, a caller-supplied runtime or resolv.conf
/// bind — is refused.
pub fn validate_app_create(body: &Value, fleet: &str, podman: bool) -> Result<Value, String> {
    let Some(object) = body.as_object() else {
        return Err("create body must be an object".to_string());
    };
    if let Some(key) = keys_subset(object, &["Image", "Env", "Labels", "HostConfig", "Cmd"]) {
        return Err(format!("create takes no {key:?}"));
    }
    let image = object.get("Image").and_then(Value::as_str).unwrap_or("");
    if !valid_image_name(image) {
        return Err("create Image must be a cello-image:<content key> tag".to_string());
    }
    if let Some(env) = object.get("Env") {
        if !is_string_array(env) {
            return Err("create Env must be an array of strings".to_string());
        }
    }
    if let Some(cmd) = object.get("Cmd") {
        if !is_string_array(cmd) {
            return Err("create Cmd must be an array of strings".to_string());
        }
    }
    if let Some(labels) = object.get("Labels") {
        let Some(labels) = labels.as_object() else {
            return Err("create Labels must be an object".to_string());
        };
        if labels.values().any(|v| !v.is_string()) {
            return Err("create Labels must map to strings".to_string());
        }
        if labels.keys().any(|k| k.starts_with("noite.")) {
            return Err("create Labels must not set noite.* labels".to_string());
        }
    }
    let Some(host) = object.get("HostConfig").and_then(Value::as_object) else {
        return Err("create needs its HostConfig".to_string());
    };
    validate_app_host_config(host, podman)?;
    let mut body = body.clone();
    let labels = body.as_object_mut().and_then(|o| {
        o.entry("Labels")
            .or_insert(Value::Object(Default::default()))
            .as_object_mut()
    });
    let Some(labels) = labels else {
        return Err("create Labels must be an object".to_string());
    };
    labels.insert(FLEET_LABEL.to_string(), Value::String(fleet.to_string()));
    labels.insert(
        INSTALL_LABEL.to_string(),
        Value::String(install().to_string()),
    );
    Ok(body)
}

/// The locked-down app-container `HostConfig` (`container.rs` in
/// ryuzcorp/cello, plus the instance-type limits). The security boundary —
/// bridge, dropped capabilities, no-new-privileges, pid ceiling — is
/// required; the harmless scheduling keys are validated when present.
/// `Runtime` and `Binds` are refused outright: Noite sets no container
/// runtime or DNS, so Cello never sends them, and either would hand a
/// fleet host paths or a weaker runtime. `podman` admits Cello's
/// `apparmor=cello-default` opt beside `no-new-privileges` (in that order,
/// exactly as `apparmor_security_opt` appends it): on Docker it is a
/// hand-made body, refused.
fn validate_app_host_config(
    host: &serde_json::Map<String, Value>,
    podman: bool,
) -> Result<(), String> {
    if let Some(key) = keys_subset(
        host,
        &[
            "NetworkMode",
            "PublishAllPorts",
            "CapDrop",
            "SecurityOpt",
            "PidsLimit",
            "Init",
            "NanoCpus",
            "Memory",
            "MemorySwap",
        ],
    ) {
        return Err(format!("HostConfig takes no {key:?}"));
    }
    match host.get("NetworkMode").and_then(Value::as_str) {
        Some(OPEN_NETWORK | INTERNAL_NETWORK) => {}
        _ => return Err("HostConfig NetworkMode must be cello or cello-internal".to_string()),
    }
    if host.get("CapDrop") != Some(&Value::Array(vec![Value::String("ALL".to_string())])) {
        return Err("HostConfig CapDrop must be [\"ALL\"]".to_string());
    }
    let plain = Value::Array(vec![Value::String("no-new-privileges".to_string())]);
    let confined = Value::Array(vec![
        Value::String("no-new-privileges".to_string()),
        Value::String("apparmor=cello-default".to_string()),
    ]);
    let security_opt = host.get("SecurityOpt");
    if security_opt != Some(&plain) && !(podman && security_opt == Some(&confined)) {
        return Err("HostConfig SecurityOpt must be [\"no-new-privileges\"]".to_string());
    }
    let pids = host.get("PidsLimit").and_then(Value::as_u64);
    if !pids.is_some_and(|pids| (1..=1024).contains(&pids)) {
        return Err("HostConfig PidsLimit must be 1..=1024".to_string());
    }
    if let Some(publish) = host.get("PublishAllPorts") {
        if publish != &Value::Bool(false) {
            return Err("HostConfig PublishAllPorts must be false".to_string());
        }
    }
    if let Some(init) = host.get("Init") {
        if init != &Value::Bool(true) {
            return Err("HostConfig Init must be true".to_string());
        }
    }
    // Every container has limits, never above the largest instance type
    // Cello knows (`standard-4`: 4 vCPU, 12 GiB; `container.rs`):
    // absent or zero would mean unlimited on the daemon, and a huge value
    // the same in practice. Swap is never extended beyond memory.
    let cpus = host.get("NanoCpus").and_then(Value::as_u64);
    if !cpus.is_some_and(|cpus| (1..=MAX_NANO_CPUS).contains(&cpus)) {
        return Err(format!("HostConfig NanoCpus must be 1..={MAX_NANO_CPUS}"));
    }
    let memory = host.get("Memory").and_then(Value::as_u64);
    if !memory.is_some_and(|memory| (1..=MAX_MEMORY_BYTES).contains(&memory)) {
        return Err(format!("HostConfig Memory must be 1..={MAX_MEMORY_BYTES}"));
    }
    if host.get("MemorySwap").and_then(Value::as_u64) != memory {
        return Err("HostConfig MemorySwap must equal Memory".to_string());
    }
    Ok(())
}

/// The largest instance type Cello knows (`standard-4`), as the daemon's
/// `NanoCpus` and `Memory` values.
const MAX_NANO_CPUS: u64 = 4_000_000_000;
const MAX_MEMORY_BYTES: u64 = 12 * 1024 * 1024 * 1024;

/// Validate the fence installer's create body (Cello 0.3.6's `container.rs`
/// in ryuzcorp/cello) and return the body Noite actually creates. This is the
/// one host-network container a fleet may ask for, so only Cello's installer
/// verbatim passes (node label aside, every byte is pinned, above all the
/// ruleset) and its image is replaced by `trusted_image`, the runner's own:
/// a `cello-image:` tag is whatever image a tenant deployed, and its `sh`
/// or `nft` would otherwise run in the host netns with `NET_ADMIN`. The
/// runner image carries `sh`, `nft` and (for the Podman AppArmor load)
/// `apparmor_parser`; the entrypoint is set explicitly because that image's
/// own entrypoint is the runner.
///
/// `podman` is whether the real engine behind the proxy is Podman (the
/// runner's `NOITE_ENGINE`). Cello sends three installer shapes: the Docker
/// one (admitted on either engine — on Podman the fence would only lack the
/// DNS admit lines, never widen anything), and two Podman ones, admitted
/// only when the engine really is Podman. The Podman plain shape carries
/// the DNS-admitting ruleset; the AppArmor shape additionally carries
/// `CELLO_APPARMOR=1` plus the exact `cello-default` profile with the
/// widened fence spec (the `MAC_ADMIN` capability, the unconfined run
/// itself, and the host securityfs/AppArmor binds the load needs).
/// Refusing Cello's own installer would wedge every sandbox start, so a
/// Cello bump must re-verify every pinned byte here first.
pub fn validate_fence_create(
    body: &Value,
    fleet: &str,
    trusted_image: &str,
    podman: bool,
) -> Result<Value, String> {
    let Some(object) = body.as_object() else {
        return Err("fence body must be an object".to_string());
    };
    if object.len() != 5
        || keys_subset(object, &["Image", "Env", "Cmd", "Labels", "HostConfig"]).is_some()
    {
        return Err("fence body must be exactly Cello's installer".to_string());
    }
    let image = object.get("Image").and_then(Value::as_str).unwrap_or("");
    if !image.starts_with("cello-image:") {
        return Err("fence Image must be a cello-image: tag".to_string());
    }
    let docker_env = Value::Array(vec![Value::String(format!(
        "CELLO_NFT={}",
        fence_payload()
    ))]);
    let podman_env = Value::Array(vec![Value::String(format!(
        "CELLO_NFT={}",
        fence_payload_for(true)
    ))]);
    let apparmor_env = Value::Array(vec![
        Value::String(format!("CELLO_NFT={}", fence_payload_for(true))),
        Value::String("CELLO_APPARMOR=1".to_string()),
        Value::String(format!("CELLO_PROFILE={CELLO_APPARMOR_PROFILE}")),
    ]);
    let env = object.get("Env");
    // Which installer Cello sent: the Podman shapes only exist when the
    // engine behind the proxy is Podman — Cello sends them only after
    // `/version` names Podman, so on Docker they are a hand-made body.
    #[derive(PartialEq, Eq)]
    enum Shape {
        Docker,
        Podman,
        PodmanApparmor,
    }
    let shape = if env == Some(&docker_env) {
        Shape::Docker
    } else if podman && env == Some(&podman_env) {
        Shape::Podman
    } else if podman && env == Some(&apparmor_env) {
        Shape::PodmanApparmor
    } else {
        return Err("fence Env must be exactly Cello's ruleset".to_string());
    };
    let cmd = ["sh", "-c", FENCE_CMD]
        .map(String::from)
        .map(Value::String)
        .to_vec();
    if object.get("Cmd") != Some(&Value::Array(cmd)) {
        return Err("fence Cmd must be exactly Cello's installer".to_string());
    }
    let labels = object.get("Labels").and_then(Value::as_object);
    let Some(labels) = labels else {
        return Err("fence Labels must be exactly Cello's installer".to_string());
    };
    if labels.len() != 2
        || !labels.get("cello.node").is_some_and(Value::is_string)
        || labels.get("cello.fence") != Some(&Value::String("1".to_string()))
    {
        return Err("fence Labels must be exactly Cello's installer".to_string());
    }
    let host = object.get("HostConfig").and_then(Value::as_object);
    let Some(host) = host else {
        return Err("fence HostConfig must be exactly Cello's installer".to_string());
    };
    // The fence spec Cello 0.3.6's `ensure_fence` builds per shape: the
    // plain installers stay `NET_ADMIN`-only, while the AppArmor load needs
    // the wider spec. Anything else is refused.
    let host_ok = match shape {
        Shape::Docker | Shape::Podman => {
            host.len() == 2
                && host.get("NetworkMode") == Some(&Value::String("host".to_string()))
                && host.get("CapAdd")
                    == Some(&Value::Array(vec![Value::String("NET_ADMIN".to_string())]))
        }
        Shape::PodmanApparmor => {
            host.len() == 4
                && host.get("NetworkMode") == Some(&Value::String("host".to_string()))
                && host.get("CapAdd")
                    == Some(&Value::Array(vec![
                        Value::String("NET_ADMIN".to_string()),
                        Value::String("MAC_ADMIN".to_string()),
                    ]))
                && host.get("SecurityOpt")
                    == Some(&Value::Array(vec![Value::String(
                        "apparmor=unconfined".to_string(),
                    )]))
                && host.get("Binds")
                    == Some(&Value::Array(vec![
                        Value::String("/sys/kernel/security:/sys/kernel/security".to_string()),
                        Value::String("/etc/apparmor.d:/etc/apparmor.d:ro".to_string()),
                    ]))
        }
    };
    if !host_ok {
        return Err("fence HostConfig must be exactly Cello's installer".to_string());
    }
    let node = labels.get("cello.node").cloned().unwrap_or(Value::Null);
    // Echo the admitted shape: every byte below was pinned above, and the
    // image becomes the runner's own.
    let (env, host_config) = match shape {
        Shape::Docker => (
            serde_json::json!([format!("CELLO_NFT={}", fence_payload())]),
            serde_json::json!({ "NetworkMode": "host", "CapAdd": ["NET_ADMIN"] }),
        ),
        Shape::Podman => (
            serde_json::json!([format!("CELLO_NFT={}", fence_payload_for(true))]),
            serde_json::json!({ "NetworkMode": "host", "CapAdd": ["NET_ADMIN"] }),
        ),
        Shape::PodmanApparmor => (
            serde_json::json!([
                format!("CELLO_NFT={}", fence_payload_for(true)),
                "CELLO_APPARMOR=1",
                format!("CELLO_PROFILE={CELLO_APPARMOR_PROFILE}"),
            ]),
            serde_json::json!({
                "NetworkMode": "host",
                "CapAdd": ["NET_ADMIN", "MAC_ADMIN"],
                "SecurityOpt": ["apparmor=unconfined"],
                "Binds": [
                    "/sys/kernel/security:/sys/kernel/security",
                    "/etc/apparmor.d:/etc/apparmor.d:ro",
                ],
            }),
        ),
    };
    Ok(serde_json::json!({
        "Image": trusted_image,
        "Entrypoint": ["sh", "-c", FENCE_CMD],
        "Env": env,
        "Labels": {
            "cello.node": node,
            "cello.fence": "1",
            FLEET_LABEL: fleet,
            INSTALL_LABEL: install(),
        },
        "HostConfig": host_config,
    }))
}

/// Validate an exec-create body (Cello `exec_create_body`,
/// `container.rs`, plus the attachless kill form): the stdio
/// wiring, command, environment, directory and user — no privilege bit, no
/// detach extras. The kill form is `sh -c` over a `/proc` scan for the
/// exec's `CELLO_EXEC_ID` marker, run as the exec's user when it had one.
/// `Tty` may be true (a PTY exec, whose attach flags Cello sends exactly as
/// for a plain one) or false.
pub fn validate_exec_create(body: &Value) -> Result<(), String> {
    let Some(object) = body.as_object() else {
        return Err("exec body must be an object".to_string());
    };
    if let Some(key) = keys_subset(
        object,
        &[
            "AttachStdin",
            "AttachStdout",
            "AttachStderr",
            "Tty",
            "Cmd",
            "Env",
            "WorkingDir",
            "User",
        ],
    ) {
        return Err(format!("exec takes no {key:?}"));
    }
    for key in ["AttachStdin", "AttachStdout", "AttachStderr"] {
        if let Some(value) = object.get(key) {
            if !value.is_boolean() {
                return Err(format!("exec {key} must be a boolean"));
            }
        }
    }
    if let Some(tty) = object.get("Tty") {
        if !tty.is_boolean() {
            return Err("exec Tty must be a boolean".to_string());
        }
    }
    let cmd = object.get("Cmd").and_then(Value::as_array);
    let Some(cmd) = cmd else {
        return Err("exec needs its Cmd".to_string());
    };
    if cmd.is_empty() || !cmd.iter().all(Value::is_string) {
        return Err("exec Cmd must be a non-empty array of strings".to_string());
    }
    if let Some(env) = object.get("Env") {
        if !is_string_array(env) {
            return Err("exec Env must be an array of strings".to_string());
        }
    }
    for key in ["WorkingDir", "User"] {
        if let Some(value) = object.get(key) {
            if !value.is_string() {
                return Err(format!("exec {key} must be a string"));
            }
        }
    }
    Ok(())
}

/// Validate an exec-start body: Cello's hijacked form
/// (`{"Detach": false, "Tty": false}`, `container.rs`, or `"Tty": true`
/// for a PTY exec) and its kill-via-exec form (`{"Detach": true}`).
pub fn validate_exec_start(body: &Value) -> Result<(), String> {
    let Some(object) = body.as_object() else {
        return Err("exec start body must be an object".to_string());
    };
    if let Some(key) = keys_subset(object, &["Detach", "Tty"]) {
        return Err(format!("exec start takes no {key:?}"));
    }
    if let Some(detach) = object.get("Detach") {
        if !detach.is_boolean() {
            return Err("exec start Detach must be a boolean".to_string());
        }
    }
    if let Some(tty) = object.get("Tty") {
        if !tty.is_boolean() {
            return Err("exec start Tty must be a boolean".to_string());
        }
    }
    Ok(())
}

/// Validate a `POST /exec/{id}/resize` query and rebuild it canonically:
/// exactly one `h` (rows) and one `w` (cols), each `1..=65535`, as Cello
/// sends them (`/exec/{id}/resize?h={rows}&w={cols}`). Missing, extra or
/// duplicate parameters, and non-numeric or out-of-range dimensions, are
/// refused; the proxy forwards only the rebuilt query, so nothing unseen
/// reaches the daemon.
pub fn validate_exec_resize_query(query: Option<&str>) -> Result<String, String> {
    let Some(query) = query.filter(|query| !query.is_empty()) else {
        return Err("resize needs ?h=<rows>&w=<cols>".to_string());
    };
    let mut rows: Option<u32> = None;
    let mut cols: Option<u32> = None;
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            return Err("resize takes only ?h=<rows>&w=<cols>".to_string());
        };
        let dim = match key {
            "h" => &mut rows,
            "w" => &mut cols,
            _ => return Err("resize takes only ?h=<rows>&w=<cols>".to_string()),
        };
        if dim.is_some() {
            return Err(format!("resize takes one {}", key));
        }
        if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("resize {} must be 1..=65535", key));
        }
        let size: u32 = value
            .parse()
            .map_err(|_| format!("resize {} must be 1..=65535", key))?;
        if !(1..=65535).contains(&size) {
            return Err(format!("resize {} must be 1..=65535", key));
        }
        *dim = Some(size);
    }
    match (rows, cols) {
        (Some(rows), Some(cols)) => Ok(format!("h={}&w={}", rows, cols)),
        _ => Err("resize needs ?h=<rows>&w=<cols>".to_string()),
    }
}

/// Validate a bridge create body: exactly Cello's (`container.rs`)
/// for one of the two bridges, with the matching isolation flag and host
/// interface name. The runner owns the bridges; anything else is refused.
pub fn validate_network_create(body: &Value) -> Result<(), String> {
    let Some(object) = body.as_object() else {
        return Err("network body must be an object".to_string());
    };
    if object.len() != 4
        || keys_subset(object, &["Name", "Driver", "Internal", "Options"]).is_some()
    {
        return Err("network body must be exactly Cello's bridge".to_string());
    }
    let name = object.get("Name").and_then(Value::as_str).unwrap_or("");
    if !valid_network_name(name) {
        return Err("network Name must be cello or cello-internal".to_string());
    }
    if object.get("Driver") != Some(&Value::String("bridge".to_string())) {
        return Err("network Driver must be bridge".to_string());
    }
    let internal = name == INTERNAL_NETWORK;
    if object.get("Internal") != Some(&Value::Bool(internal)) {
        return Err("network Internal must match its bridge".to_string());
    }
    let bridge = if internal {
        INTERNAL_BRIDGE
    } else {
        OPEN_BRIDGE
    };
    let options = object.get("Options").and_then(Value::as_object);
    let Some(options) = options else {
        return Err("network Options must be exactly Cello's bridge".to_string());
    };
    // Cello's exact bridge body, per engine: Docker carries `enable_icc`
    // plus the bridge name, Podman the bridge name alone (Cello 0.3.6
    // never sends the ICC option to Podman). Anything else is refused.
    let named =
        options.get("com.docker.network.bridge.name") == Some(&Value::String(bridge.to_string()));
    let isolated = options.get("com.docker.network.bridge.enable_icc")
        == Some(&Value::String("false".to_string()));
    let docker = options.len() == 2 && isolated && named;
    let podman = options.len() == 1 && named;
    if !(docker || podman) {
        return Err("network Options must be exactly Cello's bridge".to_string());
    }
    Ok(())
}

/// A network inspect answer without its member list: `Containers` (and the
/// per-container `Services` some daemons add) become empty, so a fleet never
/// learns another app's container names or addresses. The libpod native
/// inspect names the same list `containers` (lowercase, an array or map);
/// it is emptied in place, keeping its kind. A non-JSON answer
/// (an engine error) passes as is.
pub fn without_network_members(body: &[u8]) -> Bytes {
    let Ok(mut value) = serde_json::from_slice::<Value>(body) else {
        return Bytes::copy_from_slice(body);
    };
    if let Some(object) = value.as_object_mut() {
        for key in ["Containers", "Services"] {
            if object.contains_key(key) {
                object.insert(key.to_string(), Value::Object(Default::default()));
            }
        }
        if let Some(members) = object.get_mut("containers") {
            let empty = match members {
                Value::Array(_) => Value::Array(Vec::new()),
                _ => Value::Object(Default::default()),
            };
            *members = empty;
        }
    }
    Bytes::from(value.to_string())
}

/// A `GET /version` answer scrubbed to only what Cello reads: the component
/// names (`engine_kind_of` in `crates/cello/docker.rs` classifies the engine
/// from `Components[].Name` alone — `Podman Engine` beside conmon and the
/// OCI runtime, `Engine` on Docker). Versions, kernel, OS, architecture and
/// every other host detail are dropped: fleets learn the engine kind and
/// nothing else. A non-JSON answer (an engine error) becomes an empty
/// component list, which keeps Cello's Docker default — an unknown answer
/// must never flip Podman handling on.
pub fn scrub_version(body: &[u8]) -> Bytes {
    let components = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|version| version.get("Components").cloned())
        .and_then(|components| components.as_array().cloned())
        .map(|components| {
            components
                .iter()
                .filter_map(|component| {
                    component
                        .get("Name")
                        .and_then(Value::as_str)
                        .map(|name| serde_json::json!({ "Name": name }))
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Bytes::from(serde_json::json!({ "Components": components }).to_string())
}

/// Whether an inspected container is a fence installer: its label, or
/// host networking (no app container is ever created with it).
pub fn inspect_is_fence(info: &Value) -> bool {
    let labelled = ["/Config/Labels/cello.fence", "/Labels/cello.fence"]
        .iter()
        .any(|pointer| info.pointer(pointer).is_some());
    labelled || info.pointer("/HostConfig/NetworkMode") == Some(&Value::String("host".into()))
}

/// The fleet label on an inspected container, from either place the daemon
/// reports labels. `None` means unlabelled — owned by nobody.
pub fn inspect_fleet_label(info: &Value) -> Option<String> {
    for pointer in ["/Config/Labels", "/Labels"] {
        if let Some(label) = info
            .pointer(pointer)
            .and_then(|labels| labels.get(FLEET_LABEL))
            .and_then(Value::as_str)
        {
            return Some(label.to_string());
        }
    }
    None
}

/// The identity of an inspected container: its id and its name without the
/// daemon's leading slash.
pub fn inspect_identity(info: &Value) -> (Option<String>, Option<String>) {
    let id = info.get("Id").and_then(Value::as_str).map(str::to_string);
    let name = info
        .get("Name")
        .and_then(Value::as_str)
        .map(|name| name.trim_start_matches('/').to_string())
        .filter(|name| !name.is_empty());
    (id, name)
}

/// Every bridge address an inspect response reports for a container.
pub fn inspect_ips(info: &Value) -> Vec<Ipv4Addr> {
    info.pointer("/NetworkSettings/Networks")
        .and_then(Value::as_object)
        .map(|networks| {
            networks
                .values()
                .filter_map(|network| network.get("IPAddress").and_then(Value::as_str))
                .filter_map(|ip| ip.parse().ok())
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const IMAGE: &str =
        "cello-image:6a76000000000000000000000000000000000000000000000000000000000000";
    const NODE: &str = "node-test-1";

    /// Cello 0.2.0's app-container create body (`container.rs`) for
    /// the default `dev` instance type, with a tenant entrypoint.
    fn app_create_body() -> Value {
        json!({
            "Image": IMAGE,
            "Env": [
                "CLOUDFLARE_COUNTRY_A2=XX",
                "CLOUDFLARE_DEPLOYMENT_ID=xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx",
                "CLOUDFLARE_LOCATION=loc01",
                "CLOUDFLARE_REGION=REGN",
                "CLOUDFLARE_APPLICATION_ID=xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx",
                "CLOUDFLARE_DURABLE_OBJECT_ID=cell-scope-1",
                "MODEL=faux",
            ],
            "Labels": {
                "cello.node": NODE,
                "cello.cell": "cell-scope-1",
                "cello.class": "Sandbox",
                "cello.user.owner": "tenant",
            },
            "HostConfig": {
                "NetworkMode": "cello",
                "PublishAllPorts": false,
                "CapDrop": ["ALL"],
                "SecurityOpt": ["no-new-privileges"],
                "PidsLimit": 1024,
                "Init": true,
                "NanoCpus": 62_500_000_u64,
                "Memory": 268_435_456_u64,
                "MemorySwap": 268_435_456_u64,
            },
            "Cmd": ["bun", "run", "server.ts"],
        })
    }

    /// Cello 0.3.6's fence installer body (`container.rs`): the inet plus
    /// bridge tables in `CELLO_NFT`, the nft/AppArmor shell as `Cmd`.
    fn fence_create_body() -> Value {
        json!({
            "Image": IMAGE,
            "Env": [format!("CELLO_NFT={}", fence_payload())],
            "Cmd": ["sh", "-c", FENCE_CMD],
            "Labels": { "cello.node": NODE, "cello.fence": "1" },
            "HostConfig": { "NetworkMode": "host", "CapAdd": ["NET_ADMIN"] },
        })
    }

    /// Cello 0.3.6's Podman fence installer without host AppArmor: the
    /// DNS-admitting ruleset with the plain `NET_ADMIN` spec.
    fn fence_create_body_podman() -> Value {
        json!({
            "Image": IMAGE,
            "Env": [format!("CELLO_NFT={}", fence_payload_for(true))],
            "Cmd": ["sh", "-c", FENCE_CMD],
            "Labels": { "cello.node": NODE, "cello.fence": "1" },
            "HostConfig": { "NetworkMode": "host", "CapAdd": ["NET_ADMIN"] },
        })
    }

    /// Cello 0.3.6's Podman fence installer with host AppArmor: the profile
    /// load env plus the widened spec (`ensure_fence` in `container.rs`).
    fn fence_create_body_podman_apparmor() -> Value {
        json!({
            "Image": IMAGE,
            "Env": [
                format!("CELLO_NFT={}", fence_payload_for(true)),
                "CELLO_APPARMOR=1",
                format!("CELLO_PROFILE={CELLO_APPARMOR_PROFILE}"),
            ],
            "Cmd": ["sh", "-c", FENCE_CMD],
            "Labels": { "cello.node": NODE, "cello.fence": "1" },
            "HostConfig": {
                "NetworkMode": "host",
                "CapAdd": ["NET_ADMIN", "MAC_ADMIN"],
                "SecurityOpt": ["apparmor=unconfined"],
                "Binds": [
                    "/sys/kernel/security:/sys/kernel/security",
                    "/etc/apparmor.d:/etc/apparmor.d:ro",
                ],
            },
        })
    }

    /// Cello 0.3.6's kill scan (`kill_scan_script`, `container.rs`) for one
    /// exec id and signal, byte-identical to what the daemon receives: the
    /// NUL-split entry match, with a nonzero exit when nothing matched.
    fn kill_scan(id: u64, signal: u32) -> String {
        format!(
            "m=0;for d in /proc/[0-9]*;do if tr '\\0' '\\n' <\"$d/environ\" 2>/dev/null|grep -qx \"CELLO_EXEC_ID={id};\" 2>/dev/null;then kill -{signal} \"${{d#/proc/}}\" 2>/dev/null;m=$((m+1));fi;done;exit $((m == 0))"
        )
    }

    /// Cello's kill exec create (`kill_exec_body`, `container.rs`):
    /// the attachless `sh -c` scan, run as the exec's user when it had one.
    fn kill_exec_body(id: u64, signal: u32, user: Option<&str>) -> Value {
        let mut body = json!({
            "AttachStdin": false, "AttachStdout": false, "AttachStderr": false,
            "Cmd": ["sh", "-c", kill_scan(id, signal)],
        });
        if let Some(user) = user {
            body["User"] = json!(user);
        }
        body
    }

    #[test]
    fn version_prefix_strips_for_matching_only() {
        assert_eq!(strip_api_version("/containers/json"), "/containers/json");
        assert_eq!(
            strip_api_version("/v1.44/containers/json"),
            "/containers/json"
        );
        assert_eq!(
            strip_api_version("/v1.29/exec/abc/start"),
            "/exec/abc/start"
        );
        assert_eq!(strip_api_version("/v1.44"), "/");
        // Not a version: left alone, so classification refuses them.
        assert_eq!(
            strip_api_version("/v1/containers/json"),
            "/v1/containers/json"
        );
        assert_eq!(
            strip_api_version("/v1.x/containers/json"),
            "/v1.x/containers/json"
        );
        assert_eq!(
            strip_api_version("/v1.44x/containers/json"),
            "/v1.44x/containers/json"
        );
    }

    #[test]
    fn routes_match_cellos_calls_and_refuse_the_rest() {
        use ContainerOp::*;
        assert_eq!(classify("GET", "/containers/json"), Route::List);
        assert_eq!(classify("POST", "/containers/create"), Route::Create);
        for (op, method, tail) in [
            (Start, "POST", "start"),
            (Wait, "POST", "wait"),
            (Kill, "POST", "kill"),
            (Inspect, "GET", "json"),
            (Logs, "GET", "logs"),
            (Exec, "POST", "exec"),
        ] {
            assert_eq!(
                classify(method, &format!("/containers/abc/{tail}")),
                Route::Container { id: "abc", op }
            );
        }
        assert_eq!(
            classify("DELETE", "/containers/abc"),
            Route::Remove { id: "abc" }
        );
        assert_eq!(
            classify("POST", "/exec/abc/start"),
            Route::ExecStart { id: "abc" }
        );
        assert_eq!(
            classify("GET", "/exec/abc/json"),
            Route::ExecInspect { id: "abc" }
        );
        assert_eq!(
            classify("POST", "/exec/abc/resize"),
            Route::ExecResize { id: "abc" }
        );
        assert_eq!(
            classify("GET", &format!("/images/{IMAGE}/json")),
            Route::ImageInspect { name: IMAGE }
        );
        assert_eq!(classify("POST", "/images/load"), Route::ImageLoad);
        assert_eq!(
            classify("GET", "/networks/cello"),
            Route::NetworkInspect { name: "cello" }
        );
        // Cello 0.3.6 reads Podman freshness from the native inspect.
        assert_eq!(
            classify("GET", "/v4.0.0/libpod/networks/cello/json"),
            Route::LibpodNetworkInspect { name: "cello" }
        );
        assert_eq!(
            classify("GET", "/v4.0.0/libpod/networks/cello-internal/json"),
            Route::LibpodNetworkInspect {
                name: "cello-internal"
            }
        );
        assert_eq!(classify("POST", "/networks/create"), Route::NetworkCreate);
        // Cello 0.3.6 detects the engine from `GET /version` (unversioned,
        // like every Cello call): the answer is scrubbed to component names.
        assert_eq!(classify("GET", "/version"), Route::Version);
        // Cello never calls these: no ping handshake, no daemon
        // introspection, no runner-owned network deletes, no container
        // management beyond its own lifecycle.
        for (method, path) in [
            ("GET", "/_ping"),
            ("GET", "/info"),
            ("POST", "/containers/json"),
            ("POST", "/containers/abc/stop"),
            ("POST", "/containers/abc/restart"),
            ("POST", "/containers/abc/pause"),
            ("POST", "/containers/abc/rename"),
            ("POST", "/containers/abc/update"),
            ("POST", "/containers/abc/resize"),
            ("POST", "/containers/abc/attach"),
            ("GET", "/containers/abc/top"),
            ("GET", "/containers/abc/changes"),
            ("GET", "/containers/abc/export"),
            ("PUT", "/containers/abc/archive"),
            ("POST", "/containers/prune"),
            ("DELETE", "/exec/abc/start"),
            ("POST", "/images/create"),
            ("DELETE", "/images/abc"),
            ("POST", "/images/prune"),
            ("GET", "/images/json"),
            ("GET", "/networks"),
            ("DELETE", "/networks/cello"),
            ("POST", "/networks/cello/connect"),
            ("GET", "/volumes"),
            ("POST", "/volumes/create"),
            ("GET", "/plugins"),
            ("POST", "/auth"),
            ("GET", "/events"),
            ("POST", "/commit"),
            ("POST", "/build"),
            ("GET", "/distribution/abc/json"),
            // Ids are interpolated into the upstream path: an encoded `/`
            // or a dot segment would reroute the daemon past the allowlist.
            ("POST", "/containers/x%2F..%2F..%2Fbuild/start"),
            ("DELETE", "/containers/.."),
            ("GET", "/containers/../json"),
            ("POST", "/exec/%2E%2E/start"),
            ("GET", "/exec/.hidden/json"),
            ("GET", "/exec/abc/resize"),
            ("POST", "/exec/abc/resize/extra"),
            ("POST", "/exec/../resize"),
            ("POST", "/exec/%2E%2E/resize"),
        ] {
            assert!(
                matches!(classify(method, path), Route::Refused(_)),
                "{method} {path} refused"
            );
        }
        // Wrong methods on real routes refuse too.
        assert!(matches!(
            classify("DELETE", "/containers/abc/start"),
            Route::Refused(_)
        ));
        assert!(matches!(
            classify("POST", "/containers/abc/json"),
            Route::Refused(_)
        ));
        assert!(matches!(
            classify("GET", "/containers/abc/exec"),
            Route::Refused(_)
        ));
    }

    #[test]
    fn create_names_are_cello_shaped_or_absent() {
        assert_eq!(create_name(None), Ok(None));
        assert_eq!(create_name(Some("")), Ok(None));
        let name = "cello-0123456789abcdef01234567";
        assert_eq!(
            create_name(Some(&format!("name={name}"))),
            Ok(Some(name.to_string()))
        );
        for bad in [
            "name=",
            "name=cello-xyz",
            "name=cello-0123456789abcdef0123456",
            "name=cello-0123456789abcdef012345678",
            "name=cello-0123456789abcdef0123456g",
            "name=other-0123456789abcdef01234567",
            "name=cello-0123456789abcdef01234567&force=true",
            "force=true",
            "Name=cello-0123456789abcdef01234567",
        ] {
            assert!(create_name(Some(bad)).is_err(), "{bad} refused");
        }
    }

    #[test]
    fn image_names_are_content_tags() {
        assert!(valid_image_name(IMAGE));
        assert!(valid_image_name(&format!(
            "cello-image:{}",
            "ab".repeat(32)
        )));
        for bad in [
            "cello-image:short",
            "cello-image:",
            "cello-image:zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
            "alpine:3.20",
            "noite:latest",
            "",
        ] {
            assert!(!valid_image_name(bad), "{bad} refused");
        }
    }

    #[test]
    fn list_filters_gain_the_fleet_label_and_keep_cellos() {
        // Cello's real reap query shape: all=true plus one percent-encoded
        // {"label":["cello.node=N"]} filters object.
        let filters = percent_encode(&format!(r#"{{"label":["cello.node={NODE}"]}}"#));
        let rewritten = rewrite_list_query(Some(&format!("all=true&filters={filters}")), "shop");
        assert!(rewritten.starts_with("all=true&filters="), "{rewritten}");
        let encoded = rewritten.strip_prefix("all=true&filters=").unwrap();
        let object: Value = serde_json::from_str(&percent_decode(encoded).unwrap()).unwrap();
        let labels = object.pointer("/label").unwrap().as_array().unwrap();
        assert!(
            labels.contains(&json!(format!("cello.node={NODE}"))),
            "{labels:?}"
        );
        assert!(labels.contains(&json!("noite.fleet=shop")), "{labels:?}");
    }

    #[test]
    fn list_rewrite_never_leaves_an_open_list() {
        for query in [
            None,
            Some("all=true"),
            Some("all=true&filters=%7B%7D"),
            Some("all=true&filters=%5B%5D"),
            Some("all=true&filters=%%%"),
            Some("all=true&filters=%7B%22label%22%3A%22cello%2Enode%3Dx%22%7D"),
        ] {
            let rewritten = rewrite_list_query(query, "shop");
            let encoded = rewritten.rsplit("filters=").next().unwrap();
            let object: Value = serde_json::from_str(&percent_decode(encoded).unwrap()).unwrap();
            let labels = object.pointer("/label").unwrap().as_array().unwrap();
            assert_eq!(labels, &vec![json!("noite.fleet=shop")], "{query:?}");
        }
        // A second filters parameter cannot smuggle a wider list past the
        // rewrite: only one survives, and it carries the fleet.
        let encoded = percent_encode(r#"{"label":["cello.node=x"]}"#);
        let open = percent_encode(r#"{}"#);
        let rewritten = rewrite_list_query(
            Some(&format!("all=true&filters={encoded}&filters={open}")),
            "shop",
        );
        assert_eq!(rewritten.matches("filters=").count(), 1, "{rewritten}");
        assert!(rewritten.contains("noite"), "{rewritten}");
        // The daemon decodes keys: an encoded `filters` key is the same
        // parameter, so it is rewritten too, never forwarded beside ours.
        // Unknown keys are dropped.
        for query in [
            format!("all=true&%66ilters={open}"),
            format!("all=true&%66ilters={open}&filters={encoded}"),
            format!("all=true&%66%69%6c%74%65%72%73={open}&x%3Dy=1"),
        ] {
            let rewritten = rewrite_list_query(Some(&query), "shop");
            assert!(rewritten.starts_with("all=true&filters="), "{rewritten}");
            assert_eq!(rewritten.matches('&').count(), 1, "{rewritten}");
            let encoded = rewritten.rsplit("filters=").next().unwrap();
            let object: Value = serde_json::from_str(&percent_decode(encoded).unwrap()).unwrap();
            let labels = object.pointer("/label").unwrap().as_array().unwrap();
            assert!(labels.contains(&json!("noite.fleet=shop")), "{query}");
        }
    }

    #[test]
    fn app_create_accepts_cellos_body_and_injects_the_fleet() {
        let checked = validate_app_create(&app_create_body(), "shop", false).expect("cello's body");
        assert_eq!(checked.pointer("/Labels/noite.fleet"), Some(&json!("shop")));
        assert_eq!(
            checked.pointer("/Labels/cello.node"),
            Some(&json!(NODE)),
            "cello's own labels survive"
        );
        // The offline bridge and a body without Cmd (no tenant entrypoint)
        // are Cello's too.
        let mut offline = app_create_body();
        offline["HostConfig"]["NetworkMode"] = json!("cello-internal");
        offline.as_object_mut().unwrap().remove("Cmd");
        validate_app_create(&offline, "shop", false).expect("offline body");
    }

    #[test]
    fn app_create_refuses_every_dangerous_variant() {
        let base = app_create_body();
        let mut variant = base.clone();
        variant["Privileged"] = json!(true);
        let mut cases: Vec<(&str, Value)> = vec![("Privileged", variant)];
        let mut host_cases: Vec<(&str, Value)> = vec![
            ("CapAdd", json!(["NET_ADMIN"])),
            ("Binds", json!(["/:/host"])),
            ("Runtime", json!("runc")),
            ("PidMode", json!("host")),
            ("IpcMode", json!("host")),
            ("UsernsMode", json!("host")),
            ("Devices", json!([])),
            ("Mounts", json!([])),
            ("PortBindings", json!({})),
            ("VolumesFrom", json!([])),
            ("Sysctls", json!({})),
            ("NetworkMode host", json!("host")),
            ("NetworkMode default bridge", json!("bridge")),
            ("NetworkMode none", json!("none")),
            ("missing NetworkMode", Value::Null),
            ("CapDrop missing", Value::Null),
            ("CapDrop empty", json!([])),
            ("SecurityOpt missing", Value::Null),
            ("PidsLimit missing", Value::Null),
            ("PidsLimit zero", json!(0)),
            ("PidsLimit huge", json!(999_999)),
            ("PidsLimit float", json!(1024.0)),
            ("PublishAllPorts true", json!(true)),
            ("Init false", json!(false)),
            ("Memory negative", json!(-1)),
            ("Memory zero (unlimited)", json!(0)),
            ("Memory huge", json!(1_u64 << 50)),
            ("missing Memory", Value::Null),
            ("NanoCpus zero (unlimited)", json!(0)),
            ("missing NanoCpus", Value::Null),
            ("MemorySwap unlimited", json!(-1)),
        ]
        .into_iter()
        .map(|(name, value)| {
            let mut body = base.clone();
            let host = body["HostConfig"].as_object_mut().unwrap();
            let key = name
                .strip_prefix("missing ")
                .unwrap_or_else(|| name.split(' ').next().unwrap());
            if value.is_null() {
                host.remove(key);
            } else {
                host.insert(key.to_string(), value);
            }
            (name, body)
        })
        .collect();
        cases.append(&mut host_cases);
        let mut no_host = base.clone();
        no_host.as_object_mut().unwrap().remove("HostConfig");
        cases.push(("missing HostConfig", no_host));
        let mut foreign_label = base.clone();
        foreign_label["Labels"]["noite.fleet"] = json!("other");
        cases.push(("foreign noite.fleet label", foreign_label));
        let mut foreign_prefix = base.clone();
        foreign_prefix["Labels"]["noite.evil"] = json!("1");
        cases.push(("foreign noite.* label", foreign_prefix));
        let mut other_image = base.clone();
        other_image["Image"] = json!("alpine:3.20");
        cases.push(("non-Cello image", other_image));
        for loose in [
            "cello-image:evil",
            "cello-image:foo/bar",
            "cello-image:abc@sha256:00",
        ] {
            let mut body = base.clone();
            body["Image"] = json!(loose);
            cases.push(("loose cello-image tag", body));
        }
        for (name, body) in cases {
            assert!(
                validate_app_create(&body, "shop", false).is_err(),
                "{name} refused"
            );
        }
    }

    #[test]
    fn fence_payload_is_cellos_composition() {
        // The admitted payload must read exactly as Cello 0.3.6 composes it
        // (`fence_install_payload(fence_base_rules(..))`): the inet base
        // with the bridge table appended, no separator. A bump that changes
        // either half fails here until the halves are re-verified too.
        let cello = r#"table inet cello
delete table inet cello
table inet cello {
  chain input {
    type filter hook input priority -10; policy accept;
    iifname { "cello0", "cello1" } ct state established,related accept
    iifname { "cello0", "cello1" } reject
  }
  chain forward {
    type filter hook forward priority -10; policy accept;
    iifname { "cello0", "cello1" } ip daddr { 169.254.0.0/16, 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 100.64.0.0/10 } reject
    iifname { "cello0", "cello1" } ip6 daddr { fe80::/10, fc00::/7 } reject
  }
}
table bridge cello
delete table bridge cello
table bridge cello {
  chain forward {
    type filter hook forward priority -10; policy accept;
    meta ibrname { "cello0", "cello1" } drop
  }
}
"#;
        assert_eq!(fence_payload(), cello);
    }

    #[test]
    fn fence_create_runs_cellos_rules_from_the_runner_image() {
        const TRUSTED: &str = "sha256:runner-image";
        let checked = validate_fence_create(&fence_create_body(), "shop", TRUSTED, false)
            .expect("cello's fence");
        // Whatever cello-image tag Cello named, the host-network container
        // runs the runner's image with Cello's exact ruleset and command.
        assert_eq!(checked.pointer("/Image"), Some(&json!(TRUSTED)));
        assert_eq!(
            checked.pointer("/Entrypoint"),
            Some(&json!(["sh", "-c", FENCE_CMD]))
        );
        assert_eq!(checked.get("Cmd"), None);
        assert_eq!(
            checked.pointer("/Env"),
            Some(&json!([format!("CELLO_NFT={}", fence_payload())]))
        );
        assert_eq!(checked.pointer("/Labels/noite.fleet"), Some(&json!("shop")));
        assert_eq!(checked.pointer("/Labels/cello.node"), Some(&json!(NODE)));
        assert_eq!(
            checked.pointer("/HostConfig"),
            Some(&json!({ "NetworkMode": "host", "CapAdd": ["NET_ADMIN"] }))
        );
    }

    #[test]
    fn fence_create_refuses_anything_but_cellos_installer() {
        let base = fence_create_body();
        let mut altered_rules = base.clone();
        altered_rules["Env"] = json!([format!(
            "CELLO_NFT={}",
            fence_payload().replace("reject", "accept")
        )]);
        // The 0.3.5 installer (inet table only, nft-only command) is no
        // longer Cello's installer: accepting it would run the old fence.
        let mut stale_installer = base.clone();
        stale_installer["Env"] = json!([format!("CELLO_NFT={FENCE_RULES}")]);
        stale_installer["Cmd"] = json!(["sh", "-c", "printf '%s' \"$CELLO_NFT\" | nft -f -"]);
        // The bridge half alone is not the installer either.
        let mut bridge_only = base.clone();
        bridge_only["Env"] = json!([format!("CELLO_NFT={BRIDGE_FENCE_RULES}")]);
        let mut extra_env = base.clone();
        extra_env["Env"] = json!([format!("CELLO_NFT={}", fence_payload()), "EXTRA=1"]);
        let mut altered_cmd = base.clone();
        altered_cmd["Cmd"] = json!(["sh", "-c", "nft -f /etc/evil.nft"]);
        let mut extra_key = base.clone();
        extra_key["User"] = json!("0");
        let mut privileged_host = base.clone();
        privileged_host["HostConfig"]["Privileged"] = json!(true);
        let mut extra_cap = base.clone();
        extra_cap["HostConfig"]["CapAdd"] = json!(["NET_ADMIN", "SYS_ADMIN"]);
        let mut other_image = base.clone();
        other_image["Image"] = json!("alpine:3.20");
        let mut fence_zero = base.clone();
        fence_zero["Labels"]["cello.fence"] = json!("0");
        for (name, body) in [
            ("altered rules", altered_rules),
            ("stale 0.3.5 installer", stale_installer),
            ("bridge table alone", bridge_only),
            ("extra env", extra_env),
            ("altered cmd", altered_cmd),
            ("extra top-level key", extra_key),
            ("privileged fence", privileged_host),
            ("extra capability", extra_cap),
            ("non-Cello image", other_image),
            ("fence label off", fence_zero),
        ] {
            assert!(
                validate_fence_create(&body, "shop", "sha256:runner-image", false).is_err(),
                "{name} refused"
            );
        }
        // And the fence shape never passes the app validator either: host
        // networking is only ever the installer's.
        assert!(validate_app_create(&base, "shop", false).is_err());
    }

    #[test]
    fn exec_bodies_match_cellos_two_forms() {
        validate_exec_create(&json!({
            "AttachStdin": true, "AttachStdout": true, "AttachStderr": true,
            "Tty": false, "Cmd": ["bun", "x", "lint"],
            "Env": ["MODEL=faux"], "WorkingDir": "/work", "User": "1000",
        }))
        .expect("cello's exec");
        // The kill-via-exec form: no stdio, no Tty key at
        // all, a `sh -c` scan for the exec's marker.
        validate_exec_create(&kill_exec_body(12, 9, None)).expect("cello's kill exec");
        validate_exec_start(&json!({ "Detach": false, "Tty": false })).expect("hijacked start");
        validate_exec_start(&json!({ "Detach": true })).expect("detached start");
        for (name, body) in [
            (
                "privileged exec",
                json!({"Cmd": ["id"], "Privileged": true}),
            ),
            ("string tty", json!({"Cmd": ["id"], "Tty": "yes"})),
            ("detach extras", json!({"Cmd": ["id"], "Detach": true})),
            ("missing cmd", json!({"AttachStdout": true})),
            ("empty cmd", json!({"Cmd": []})),
            ("numeric tty start", json!({"Detach": false, "Tty": 1})),
            ("extra start key", json!({"Detach": false, "Cmd": ["id"]})),
        ] {
            let refused = if name.ends_with("start") {
                validate_exec_start(&body).is_err()
            } else {
                validate_exec_create(&body).is_err()
            };
            assert!(refused, "{name} refused");
        }
    }

    #[test]
    fn exec_accepts_cellos_pty_forms() {
        // Cello's PTY exec create: the same attach flags as a plain exec,
        // with `Tty` true (`container.rs` `exec_create_body`).
        validate_exec_create(&json!({
            "AttachStdin": true, "AttachStdout": true, "AttachStderr": true,
            "Tty": true, "Cmd": ["sh"],
            "Env": ["MODEL=faux"], "WorkingDir": "/work", "User": "1000",
        }))
        .expect("cello's pty exec");
        validate_exec_start(&json!({ "Detach": false, "Tty": true })).expect("pty start");
    }

    #[test]
    fn kill_exec_shape_matches_cello_exactly() {
        // The abort path kills through this shape: the scan
        // carries the target exec's marker and the signal, runs as the
        // exec's user when it had one, and starts detached.
        for (id, signal, user) in [(12, 9, None), (7, 15, Some("nobody"))] {
            let body = kill_exec_body(id, signal, user);
            validate_exec_create(&body).expect("cello's kill exec");
            let script = body["Cmd"][2].as_str().expect("scan script");
            assert!(script.contains(&format!("CELLO_EXEC_ID={id};")), "{script}");
            assert!(script.contains(&format!("kill -{signal} ")), "{script}");
            assert_eq!(
                body.get("User").and_then(Value::as_str),
                user,
                "kill runs as the exec's user"
            );
        }
        validate_exec_start(&json!({ "Detach": true })).expect("detached kill start");
        // Near-misses: the kill shape with anything extra or mistyped is
        // refused, exactly like any other exec.
        let base = kill_exec_body(12, 9, Some("nobody"));
        let mut privileged = base.clone();
        privileged["Privileged"] = json!(true);
        let mut detached = base.clone();
        detached["Detach"] = json!(true);
        let mut string_cmd = base.clone();
        string_cmd["Cmd"] = json!("sh -c true");
        let mut empty_cmd = base.clone();
        empty_cmd["Cmd"] = json!([]);
        let mut object_env = base.clone();
        object_env["Env"] = json!({"CELLO_EXEC_ID": "12;"});
        let mut string_tty = base.clone();
        string_tty["Tty"] = json!("no");
        let mut numeric_user = base.clone();
        numeric_user["User"] = json!(0);
        let mut numeric_dir = base.clone();
        numeric_dir["WorkingDir"] = json!(42);
        let mut missing_cmd = base.clone();
        missing_cmd
            .as_object_mut()
            .expect("kill body is an object")
            .remove("Cmd");
        for (name, body) in [
            ("privileged kill", privileged),
            ("detach extras", detached),
            ("string cmd", string_cmd),
            ("empty cmd", empty_cmd),
            ("missing cmd", missing_cmd),
            ("object env", object_env),
            ("string tty", string_tty),
            ("numeric user", numeric_user),
            ("numeric working dir", numeric_dir),
        ] {
            assert!(validate_exec_create(&body).is_err(), "{name} refused");
        }
    }

    #[test]
    fn resize_routes_match_only_the_resize_call() {
        assert_eq!(
            classify("POST", "/exec/abc/resize"),
            Route::ExecResize { id: "abc" }
        );
        for (method, path) in [
            ("GET", "/exec/abc/resize"),
            ("DELETE", "/exec/abc/resize"),
            ("POST", "/exec/abc/resize/extra"),
            ("POST", "/exec/../resize"),
            ("POST", "/exec/.hidden/resize"),
            ("POST", "/exec/%2E%2E/resize"),
            ("POST", "/exec//resize"),
        ] {
            assert!(
                matches!(classify(method, path), Route::Refused(_)),
                "{method} {path} refused"
            );
        }
    }

    #[test]
    fn resize_query_rebuilds_exactly_h_and_w() {
        assert_eq!(
            validate_exec_resize_query(Some("h=30&w=100")),
            Ok("h=30&w=100".to_string())
        );
        // Order is canonicalized, bounds are inclusive, leading zeroes are
        // normalized away.
        assert_eq!(
            validate_exec_resize_query(Some("w=100&h=30")),
            Ok("h=30&w=100".to_string())
        );
        assert_eq!(
            validate_exec_resize_query(Some("h=1&w=65535")),
            Ok("h=1&w=65535".to_string())
        );
        assert_eq!(
            validate_exec_resize_query(Some("h=007&w=0100")),
            Ok("h=7&w=100".to_string())
        );
        for bad in [
            None,
            Some(""),
            // Missing a dimension.
            Some("h=30"),
            Some("w=100"),
            Some("h=30&w="),
            // Extra parameters, including an empty one.
            Some("h=30&w=100&signal=9"),
            Some("h=30&w=100&"),
            Some("&h=30&w=100"),
            // Duplicates.
            Some("h=30&h=31&w=100"),
            Some("h=30&w=100&w=101"),
            // Non-numeric.
            Some("h=x&w=100"),
            Some("h=30&w=1e2"),
            Some("h=3.0&w=100"),
            Some("h=+30&w=100"),
            Some("h=%33%30&w=100"),
            Some("h= 30&w=100"),
            Some("H=30&w=100"),
            Some("h"),
            // Out of range.
            Some("h=0&w=100"),
            Some("h=30&w=0"),
            Some("h=65536&w=100"),
            Some("h=30&w=65536"),
            Some("h=99999999999999999999&w=100"),
        ] {
            assert!(validate_exec_resize_query(bad).is_err(), "{bad:?} refused");
        }
    }

    #[test]
    fn fence_is_recognised_by_label_or_host_network() {
        assert!(inspect_is_fence(
            &json!({"Config": {"Labels": {"cello.fence": "1"}}})
        ));
        assert!(inspect_is_fence(&json!({"Labels": {"cello.fence": "0"}})));
        assert!(inspect_is_fence(
            &json!({"HostConfig": {"NetworkMode": "host"}})
        ));
        assert!(!inspect_is_fence(&json!({
            "Config": {"Labels": {"cello.cell": "c"}},
            "HostConfig": {"NetworkMode": "cello"},
        })));
    }

    #[test]
    fn network_inspect_hides_every_member() {
        let upstream = json!({
            "Name": "cello",
            "Internal": false,
            "Options": {
                "com.docker.network.bridge.enable_icc": "false",
                "com.docker.network.bridge.name": "cello0",
            },
            "Containers": {
                "abc": { "Name": "cello-0123456789abcdef01234567", "IPv4Address": "172.19.0.2/16" },
            },
        });
        let filtered: Value =
            serde_json::from_slice(&without_network_members(upstream.to_string().as_bytes()))
                .unwrap();
        assert_eq!(filtered["Containers"], json!({}));
        // What Cello decides on survives.
        assert_eq!(filtered["Options"], upstream["Options"]);
        assert_eq!(filtered["Internal"], json!(false));
        // An engine error passes through untouched.
        assert_eq!(&without_network_members(b"not json")[..], b"not json");
    }

    #[test]
    fn network_create_accepts_only_cellos_two_bridges() {
        for (name, internal, bridge) in [
            ("cello", false, "cello0"),
            ("cello-internal", true, "cello1"),
        ] {
            validate_network_create(&json!({
                "Name": name, "Driver": "bridge", "Internal": internal,
                "Options": {
                    "com.docker.network.bridge.enable_icc": "false",
                    "com.docker.network.bridge.name": bridge,
                },
            }))
            .expect(name);
        }
        // Cello 0.3.6 on Podman sends the bridge name alone: no ICC
        // option, which Podman warns on and maps onto netavark isolate.
        for (name, internal, bridge) in [
            ("cello", false, "cello0"),
            ("cello-internal", true, "cello1"),
        ] {
            validate_network_create(&json!({
                "Name": name, "Driver": "bridge", "Internal": internal,
                "Options": { "com.docker.network.bridge.name": bridge },
            }))
            .expect(name);
        }
        assert!(valid_network_name("cello"));
        assert!(valid_network_name("cello-internal"));
        assert!(!valid_network_name("bridge"));
        assert!(!valid_network_name("evil"));
        for (name, body) in [
            (
                "icc on",
                json!({
                    "Name": "cello", "Driver": "bridge", "Internal": false,
                    "Options": {
                        "com.docker.network.bridge.enable_icc": "true",
                        "com.docker.network.bridge.name": "cello0",
                    },
                }),
            ),
            (
                "wrong bridge iface",
                json!({
                    "Name": "cello", "Driver": "bridge", "Internal": false,
                    "Options": {
                        "com.docker.network.bridge.enable_icc": "false",
                        "com.docker.network.bridge.name": "cello9",
                    },
                }),
            ),
            (
                "swapped isolation",
                json!({
                    "Name": "cello", "Driver": "bridge", "Internal": true,
                    "Options": {
                        "com.docker.network.bridge.enable_icc": "false",
                        "com.docker.network.bridge.name": "cello0",
                    },
                }),
            ),
            (
                "foreign bridge",
                json!({
                    "Name": "evil", "Driver": "bridge", "Internal": false,
                    "Options": {
                        "com.docker.network.bridge.enable_icc": "false",
                        "com.docker.network.bridge.name": "cello0",
                    },
                }),
            ),
            (
                "uppercase near-miss bridge name",
                json!({
                    "Name": "Cello", "Driver": "bridge", "Internal": false,
                    "Options": {
                        "com.docker.network.bridge.enable_icc": "false",
                        "com.docker.network.bridge.name": "cello0",
                    },
                }),
            ),
            (
                "overlay driver",
                json!({
                    "Name": "cello", "Driver": "overlay", "Internal": false,
                    "Options": {
                        "com.docker.network.bridge.enable_icc": "false",
                        "com.docker.network.bridge.name": "cello0",
                    },
                }),
            ),
        ] {
            assert!(validate_network_create(&body).is_err(), "{name} refused");
        }
    }

    #[test]
    fn inspect_helpers_read_labels_identity_and_addresses() {
        let info = json!({
            "Id": "abc123",
            "Name": "/cello-0123456789abcdef01234567",
            "Config": { "Labels": { "cello.node": NODE, "noite.fleet": "shop" } },
            "NetworkSettings": { "Networks": {
                "cello": { "IPAddress": "172.19.0.2" },
                "cello-internal": { "IPAddress": "" },
            } },
        });
        assert_eq!(inspect_fleet_label(&info).as_deref(), Some("shop"));
        assert_eq!(
            inspect_identity(&info),
            (
                Some("abc123".to_string()),
                Some("cello-0123456789abcdef01234567".to_string())
            )
        );
        assert_eq!(inspect_ips(&info), vec![Ipv4Addr::new(172, 19, 0, 2)]);
        assert_eq!(inspect_fleet_label(&json!({"Config": {}})), None);
        assert!(inspect_ips(&json!({})).is_empty());
    }

    #[test]
    fn version_routes_and_scrubs_to_component_names() {
        // The engine-detection call routes; anything around it refuses.
        assert_eq!(classify("GET", "/version"), Route::Version);
        // As the proxy matches it: an API-version prefix strips first.
        assert_eq!(
            classify("GET", strip_api_version("/v1.44/version")),
            Route::Version
        );
        assert!(matches!(classify("POST", "/version"), Route::Refused(_)));
        assert!(matches!(classify("GET", "/version/"), Route::Refused(_)));
        assert!(matches!(
            classify("GET", "/version/json"),
            Route::Refused(_)
        ));
        // A Podman answer keeps exactly the component names: versions,
        // kernel, OS, architecture and every other host detail stay
        // behind the proxy.
        let scrubbed = scrub_version(
            br#"{
                "Version": "4.9.3", "ApiVersion": "1.44", "MinAPIVersion": "1.24",
                "Os": "linux", "Arch": "amd64", "KernelVersion": "6.8.0",
                "Platform": { "Name": "linux/amd64/fedora-45" },
                "Components": [
                    { "Name": "Podman Engine", "Version": "4.9.3", "Details": { "APIVersion": "4.9.3" } },
                    { "Name": "Conmon", "Version": "conmon version 2.1.10" },
                    { "Name": "OCI Runtime (crun)", "Version": "crun version 1.14" }
                ]
            }"#,
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&scrubbed).unwrap(),
            json!({ "Components": [
                { "Name": "Podman Engine" },
                { "Name": "Conmon" },
                { "Name": "OCI Runtime (crun)" },
            ] })
        );
        // A Docker answer scrubs the same way; Cello's classifier reads
        // only these names either way.
        let scrubbed = scrub_version(
            br#"{"Version": "29.1.2", "Os": "linux",
                "Components": [{ "Name": "Engine", "Version": "29.1.2" }]}"#,
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&scrubbed).unwrap(),
            json!({ "Components": [{ "Name": "Engine" }] })
        );
        // No usable components keeps Cello's Docker default: an unknown
        // answer must never flip Podman handling on.
        for body in [
            &b"not json"[..],
            br#"{"Components": []}"#,
            br#"{"Version": "4.9.3"}"#,
            br#"{"Components": "Podman Engine"}"#,
            br#"{"Components": [{}, {"Name": 7}, {"Name": null}]}"#,
        ] {
            assert_eq!(
                serde_json::from_slice::<Value>(&scrub_version(body)).unwrap(),
                json!({ "Components": [] }),
                "{}",
                String::from_utf8_lossy(body)
            );
        }
    }

    #[test]
    fn fence_payload_podman_pins_cellos_dns_shape() {
        // The admitted Podman payload must read exactly as Cello 0.3.6
        // composes it (`fence_install_payload(fence_base_rules(Podman))`):
        // the Docker inet base with the bridge-DNS lines ahead of the
        // input reject, plus the bridge table. Anything else is refused
        // below; a bump that changes either half fails here first.
        let cello = r#"table inet cello
delete table inet cello
table inet cello {
  chain input {
    type filter hook input priority -10; policy accept;
    iifname { "cello0", "cello1" } ct state established,related accept
    iifname { "cello0", "cello1" } udp dport 53 accept
    iifname { "cello0", "cello1" } tcp dport 53 accept
    iifname { "cello0", "cello1" } reject
  }
  chain forward {
    type filter hook forward priority -10; policy accept;
    iifname { "cello0", "cello1" } ip daddr { 169.254.0.0/16, 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 100.64.0.0/10 } reject
    iifname { "cello0", "cello1" } ip6 daddr { fe80::/10, fc00::/7 } reject
  }
}
table bridge cello
delete table bridge cello
table bridge cello {
  chain forward {
    type filter hook forward priority -10; policy accept;
    meta ibrname { "cello0", "cello1" } drop
  }
}
"#;
        assert_eq!(fence_payload_for(true), cello);
        assert_eq!(fence_payload_for(false), fence_payload());
        // Docker keeps the reject with no DNS admit: widening host port 53
        // to Docker bridges would open host surface for no benefit.
        assert!(!fence_payload().contains("dport 53"));
    }

    #[test]
    fn fence_create_admits_podman_shapes_only_on_podman() {
        const TRUSTED: &str = "sha256:runner-image";
        // The plain Podman installer runs the runner's image with the
        // DNS-admitting ruleset.
        let checked = validate_fence_create(&fence_create_body_podman(), "shop", TRUSTED, true)
            .expect("cello's podman fence");
        assert_eq!(checked.pointer("/Image"), Some(&json!(TRUSTED)));
        assert_eq!(
            checked.pointer("/Entrypoint"),
            Some(&json!(["sh", "-c", FENCE_CMD]))
        );
        assert_eq!(
            checked.pointer("/Env"),
            Some(&json!([format!("CELLO_NFT={}", fence_payload_for(true))]))
        );
        assert_eq!(
            checked.pointer("/HostConfig"),
            Some(&json!({ "NetworkMode": "host", "CapAdd": ["NET_ADMIN"] }))
        );
        assert_eq!(checked.pointer("/Labels/noite.fleet"), Some(&json!("shop")));
        // The AppArmor installer additionally loads the exact profile with
        // the widened spec; the created container echoes those bytes.
        let checked =
            validate_fence_create(&fence_create_body_podman_apparmor(), "shop", TRUSTED, true)
                .expect("cello's apparmor fence");
        assert_eq!(checked.pointer("/Image"), Some(&json!(TRUSTED)));
        assert_eq!(
            checked.pointer("/Env"),
            Some(&json!([
                format!("CELLO_NFT={}", fence_payload_for(true)),
                "CELLO_APPARMOR=1",
                format!("CELLO_PROFILE={CELLO_APPARMOR_PROFILE}"),
            ]))
        );
        assert_eq!(
            checked.pointer("/HostConfig"),
            Some(&json!({
                "NetworkMode": "host",
                "CapAdd": ["NET_ADMIN", "MAC_ADMIN"],
                "SecurityOpt": ["apparmor=unconfined"],
                "Binds": [
                    "/sys/kernel/security:/sys/kernel/security",
                    "/etc/apparmor.d:/etc/apparmor.d:ro",
                ],
            }))
        );
        // The Docker installer still passes on a Podman node (it only
        // lacks the DNS admit lines, never widens anything).
        validate_fence_create(&fence_create_body(), "shop", TRUSTED, true)
            .expect("docker fence on podman");
        // The Podman shapes on a Docker node are hand-made: refused.
        assert!(
            validate_fence_create(&fence_create_body_podman(), "shop", TRUSTED, false).is_err()
        );
        assert!(validate_fence_create(
            &fence_create_body_podman_apparmor(),
            "shop",
            TRUSTED,
            false
        )
        .is_err());
    }

    #[test]
    fn fence_create_refuses_altered_podman_bytes() {
        const TRUSTED: &str = "sha256:runner-image";
        let podman_rules = fence_payload_for(true).replacen("udp dport 53", "udp dport 54", 1);
        let mut wrong_dns = fence_create_body_podman();
        wrong_dns["Env"] = json!([format!("CELLO_NFT={podman_rules}")]);
        let mut docker_rules_on_podman_spec = fence_create_body_podman_apparmor();
        docker_rules_on_podman_spec["Env"] = json!([
            format!("CELLO_NFT={}", fence_payload()),
            "CELLO_APPARMOR=1",
            format!("CELLO_PROFILE={CELLO_APPARMOR_PROFILE}"),
        ]);
        // One profile byte off: a smuggled profile never loads.
        let mut wrong_profile = fence_create_body_podman_apparmor();
        wrong_profile["Env"] = json!([
            format!("CELLO_NFT={}", fence_payload_for(true)),
            "CELLO_APPARMOR=1",
            format!(
                "CELLO_PROFILE={}",
                CELLO_APPARMOR_PROFILE.replacen("deny mount,", "allow mount,", 1)
            ),
        ]);
        let mut apparmor_off = fence_create_body_podman_apparmor();
        apparmor_off["Env"] = json!([
            format!("CELLO_NFT={}", fence_payload_for(true)),
            "CELLO_APPARMOR=0",
            format!("CELLO_PROFILE={CELLO_APPARMOR_PROFILE}"),
        ]);
        let mut plain_spec_with_apparmor_env = fence_create_body_podman_apparmor();
        plain_spec_with_apparmor_env["HostConfig"] =
            json!({ "NetworkMode": "host", "CapAdd": ["NET_ADMIN"] });
        let mut apparmor_spec_with_plain_env = fence_create_body_podman();
        apparmor_spec_with_plain_env["HostConfig"] = json!({
            "NetworkMode": "host",
            "CapAdd": ["NET_ADMIN", "MAC_ADMIN"],
            "SecurityOpt": ["apparmor=unconfined"],
            "Binds": [
                "/sys/kernel/security:/sys/kernel/security",
                "/etc/apparmor.d:/etc/apparmor.d:ro",
            ],
        });
        let mut missing_bind = fence_create_body_podman_apparmor();
        missing_bind["HostConfig"]["Binds"] = json!(["/sys/kernel/security:/sys/kernel/security"]);
        let mut writable_apparmor_d = fence_create_body_podman_apparmor();
        writable_apparmor_d["HostConfig"]["Binds"] = json!([
            "/sys/kernel/security:/sys/kernel/security",
            "/etc/apparmor.d:/etc/apparmor.d",
        ]);
        let mut extra_cap = fence_create_body_podman_apparmor();
        extra_cap["HostConfig"]["CapAdd"] = json!(["NET_ADMIN", "MAC_ADMIN", "SYS_ADMIN"]);
        let mut confined_fence = fence_create_body_podman_apparmor();
        confined_fence["HostConfig"]["SecurityOpt"] = json!(["apparmor=cello-default"]);
        for (name, body) in [
            ("wrong DNS port", wrong_dns),
            (
                "docker rules with apparmor env",
                docker_rules_on_podman_spec,
            ),
            ("altered profile", wrong_profile),
            ("apparmor flag off", apparmor_off),
            ("plain spec with apparmor env", plain_spec_with_apparmor_env),
            ("apparmor spec with plain env", apparmor_spec_with_plain_env),
            ("missing bind", missing_bind),
            ("writable apparmor.d bind", writable_apparmor_d),
            ("extra capability", extra_cap),
            ("confined fence run", confined_fence),
        ] {
            assert!(
                validate_fence_create(&body, "shop", TRUSTED, true).is_err(),
                "{name} refused"
            );
        }
    }

    #[test]
    fn app_create_admits_confinement_opt_only_on_podman() {
        // On Podman with the fence's AppArmor verdict, Cello runs workloads
        // under `cello-default`: the opt rides beside `no-new-privileges`.
        let mut confined = app_create_body();
        confined["HostConfig"]["SecurityOpt"] =
            json!(["no-new-privileges", "apparmor=cello-default"]);
        let checked = validate_app_create(&confined, "shop", true).expect("confined body");
        assert_eq!(checked.pointer("/Labels/noite.fleet"), Some(&json!("shop")));
        assert_eq!(
            checked.pointer("/HostConfig/SecurityOpt"),
            Some(&json!(["no-new-privileges", "apparmor=cello-default"]))
        );
        // On Docker the same opt is a hand-made body: refused.
        assert!(validate_app_create(&confined, "shop", false).is_err());
        // And only Cello's exact opt passes: order, extras and lookalikes
        // refuse even on Podman.
        let mut reversed = app_create_body();
        reversed["HostConfig"]["SecurityOpt"] =
            json!(["apparmor=cello-default", "no-new-privileges"]);
        let mut lone = app_create_body();
        lone["HostConfig"]["SecurityOpt"] = json!(["apparmor=cello-default"]);
        let mut unconfined = app_create_body();
        unconfined["HostConfig"]["SecurityOpt"] =
            json!(["no-new-privileges", "apparmor=unconfined"]);
        let mut third = app_create_body();
        third["HostConfig"]["SecurityOpt"] = json!([
            "no-new-privileges",
            "apparmor=cello-default",
            "apparmor=unconfined",
        ]);
        for (name, body) in [
            ("reversed opts", reversed),
            ("lone profile opt", lone),
            ("unconfined workload", unconfined),
            ("extra opt", third),
        ] {
            assert!(
                validate_app_create(&body, "shop", true).is_err(),
                "{name} refused"
            );
            assert!(
                validate_app_create(&body, "shop", false).is_err(),
                "{name} refused"
            );
        }
    }
}
