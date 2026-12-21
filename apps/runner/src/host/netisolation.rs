//! Per-uid egress policy for builds — and, in cloud tenancy, for fleets
//! (SPEC, Egress policy; stack spec §4.4).
//!
//! Each app's builds/release commands run as their own uid from the reserved
//! per-app range (`db::ensure_app_build_uid`, `config::BUILD_UID_BASE`) via
//! `Command::uid`. In cloud tenancy each project's fleets AND builds share
//! that project's own uid from the per-project range (`db::ensure_app_uid`,
//! `config::APP_UID_BASE`). The runner installs, at boot, an nftables table
//! that applies to *new* connections from those uids only: no loopback
//! (tenants → operator APIs, the runner, Caddy's admin), no
//! RFC1918/link-local/CG NAT (RustFS, peers, cloud metadata), IPv6
//! loopback/ULA/link-local closed, DNS (53) allowed, everything else
//! (internet) accepted. Each range is one `skuid lo-hi` match per rule, so
//! an app allocated any uid in the range is policed. Replies on connections
//! others opened always pass. The cloud range additionally rejects mail
//! submission (25/465/587) and allows each fleet's own loopback ports only
//! to the uid that owns them, ahead of the loopback reject.
//!
//! Tenant fleets used to be policed here too (the same rejects, keyed on
//! the fleet uid); their Worker egress is now enforced inside Cello
//! (`CELLO_EGRESS=public` plus the store exception, set at spawn), which
//! sees Workers where nft sees only uids — and the operator API the
//! loopback blocks protected is token-guarded on top. Cello cannot police
//! non-Worker processes, so the build/release half stays here (NO-15).
//! Sandbox container dials cross no other rule in this chain: fleet TCP
//! toward Cello's bridges is redirected (nft `nat` output, the
//! `noite_gateway` table) to the runner's gateway listener on
//! 127.0.0.1:8071, which admits only dials to containers the connecting
//! fleet owns (`crate::sandbox::gateway`), and those flows pass on the
//! chain's accept policy. In cloud tenancy the output chain explicitly
//! allows the app uid range TCP to that exact IPv4 loopback port ahead of
//! the loopback reject, because the filter hook sees the post-NAT
//! destination.
//!
//! One dynamic allowance punches a scoped hole ahead of the rejects: the
//! object store's addresses (release commands hold the scope key; builds
//! hold no keys of their own, so the store's unauthenticated surface is all
//! they can reach).
//!
//! Requires `CAP_NET_ADMIN`. The runner probes at boot (`nft list tables`)
//! and exposes the result in `/ready` detail and `make doctor`. Where no
//! capabilities exist, installs run `single` tenancy (Step C bwrap fallback
//! is documented but not implemented until Railway lacks NET_ADMIN).

use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

static NFT_OK: AtomicBool = AtomicBool::new(false);
/// Storage allowance the applied table carries (to notice when it moves).
static APPLIED_STORAGE: Mutex<Storage> = Mutex::new(Storage {
    addrs: Vec::new(),
    port: 0,
});

/// The object store the policy lets policed uids reach: its resolved
/// addresses and port. Builds hold no keys of their own, so the store's
/// unauthenticated surface is all they can reach; release commands hold the
/// scope's own key. (Tenant fleets reach the same store through Cello's own
/// exempt traffic plus the `CELLO_EGRESS_ALLOW` exception.)
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Storage {
    pub addrs: Vec<IpAddr>,
    pub port: u16,
}

/// Resolve `S3_ENDPOINT` (e.g. `http://rustfs:9000`) to the addresses the
/// build range may dial. Empty when it does not resolve.
pub async fn storage_target(endpoint: &str) -> Storage {
    let Ok(url) = reqwest::Url::parse(endpoint) else {
        return Storage::default();
    };
    let (Some(host), Some(port)) = (url.host_str(), url.port_or_known_default()) else {
        return Storage::default();
    };
    let mut addrs: Vec<IpAddr> = tokio::net::lookup_host((host, port))
        .await
        .map(|it| it.map(|sa| sa.ip()).collect())
        .unwrap_or_default();
    addrs.sort();
    addrs.dedup();
    Storage { addrs, port }
}
static NFT_REASON: std::sync::OnceLock<String> = std::sync::OnceLock::new();

fn reason(msg: String) {
    let _ = NFT_REASON.set(msg);
}

/// Record why the policy is not installed (single tenancy).
pub fn skip(why: &str) {
    reason(why.to_string());
    NFT_OK.store(false, Ordering::Relaxed);
}

fn applied_storage() -> Storage {
    APPLIED_STORAGE
        .lock()
        .map(|applied| applied.clone())
        .unwrap_or_default()
}

/// Record the storage allowance the installed table carries, after a successful apply.
fn record_applied_storage(storage: &Storage) {
    if let Ok(mut applied) = APPLIED_STORAGE.lock() {
        applied.clone_from(storage);
    }
}

/// What one install polices: the per-app build range plus, in cloud
/// tenancy, the per-project range (one uid per project for fleets AND
/// builds) with per-uid loopback allowances for each fleet's own ports.
/// The local uids allowed to dial the external-ingress loopback edge, in
/// trust order (first is primary). The strict OUTPUT allowlist accepts
/// exactly these uids on that ip:port and rejects every other uid there,
/// so a tenant/build/fleet uid cannot present spoofed
/// `X-Forwarded-For` / `CF-Connecting-IP` to Caddy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IngressEdge {
    pub uids: Vec<u32>,
    pub host: IpAddr,
    pub port: u16,
}

/// Parse the operator's ingress uids and the canonical loopback edge bind.
pub fn ingress_edge(uids: &[u32], raw_bind: &str) -> Result<IngressEdge, String> {
    if uids.is_empty() {
        return Err(
            "ingress edge has no trusted uid (NOITE_EXTERNAL_INGRESS_UID is not set)".to_string(),
        );
    }
    let bind = crate::edge::tunnel::parse_edge_bind(Some(raw_bind))?;
    let host = bind
        .host
        .parse::<IpAddr>()
        .map_err(|_| format!("ingress edge host {:?} is not an IP literal", bind.host))?;
    Ok(IngressEdge {
        uids: uids.to_vec(),
        host,
        port: bind.port,
    })
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Policy {
    pub build: Option<(u32, u32)>,
    pub app: Option<(u32, u32)>,
    /// Per-uid loopback allowances `(uid, ports)`: a cloud fleet's own
    /// cello dials its own node there (migrations at deploy, the internal
    /// API the runner drives), so exactly those stay reachable for that uid
    /// ahead of the loopback reject; every other fleet's ports stay closed.
    pub own_ports: Vec<(u32, Vec<u16>)>,
    /// The external-ingress loopback allowlist (None outside external mode).
    pub ingress: Option<IngressEdge>,
    /// The platform source node's own fence (None outside enforcing
    /// tenancies, where uid drops are off and the node runs as the runner
    /// user). The node holds every project's source plus the operator
    /// token, so unlike tenants it gets a default-deny posture: DNS, the
    /// object store, the runner's loopback port (push webhooks and the
    /// platform proxy's API origin) and — only when configured — the AI
    /// upstream; everything else, including private ranges, tenant fleet
    /// ports and mail submission, is rejected.
    pub platform: Option<PlatformEgress>,
}

/// The platform source node's egress fence: its dedicated uid, the one
/// runner loopback port it may dial, and the AI upstream's resolved
/// addresses (empty = no AI base URL configured = no public egress at
/// all). Re-resolved on the refresh tick, so CDN rotations are picked up
/// without a restart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlatformEgress {
    pub uid: u32,
    pub runner_port: u16,
    pub ai_addrs: Vec<IpAddr>,
    pub ai_port: u16,
}

/// What [`current_policy`] needs to fence the platform node: its dedicated
/// uid, the runner's loopback port, the node's own listener ports (never
/// allowlisted for tenants), and the AI upstream base URL (blank = no AI
/// egress). The addresses resolve inside [`current_policy`] and on every
/// refresh tick.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlatformSpec {
    pub uid: u32,
    pub runner_port: u16,
    pub listen_port: u16,
    pub internal_port: u16,
    pub ai_base_url: String,
}

/// Strip the platform listeners from tenant loopback allowances: a tenant
/// fleet's own-ports entry must never aim at the operator API, even when a
/// row (or a misconfiguration the boot validation missed) names a platform
/// port. Entries left empty are dropped, so no uid keeps an empty allow.
pub fn without_platform_ports(
    own_ports: Vec<(u32, Vec<u16>)>,
    platform_ports: &[u16],
) -> Vec<(u32, Vec<u16>)> {
    own_ports
        .into_iter()
        .filter_map(|(uid, ports)| {
            let kept: Vec<u16> = ports
                .into_iter()
                .filter(|port| !platform_ports.contains(port))
                .collect();
            (!kept.is_empty()).then_some((uid, kept))
        })
        .collect()
}

/// Whether this boot installs an nft table: enforcing tenancy plus anything
/// to police — a tenant range or the platform node's own fence. `multi` with
/// `RUNNER_BUILD_UID_BASE=none` (and no app range) still installs a
/// platform-only table whenever the platform node runs as its dedicated uid;
/// `single` never installs.
pub fn install_needed(enforcing: bool, build: bool, app: bool, platform: bool) -> bool {
    enforcing && (build || app || platform)
}

/// Keep the storage allowance current: the bundled store's container address
/// can change when it restarts, and a stale table would cut release
/// commands off from their bucket. Re-resolves every 30 s and re-applies on
/// change. An empty discovery keeps the applied values: a failed lookup must
/// not cut live traffic. (The sandbox gateway table re-applies on its own
/// refresh.)
pub fn spawn_policy_refresh(
    pool: sqlx::SqlitePool,
    build: Option<(u32, u32)>,
    app: Option<(u32, u32)>,
    ingress: Option<IngressEdge>,
    endpoint: String,
    platform: Option<PlatformSpec>,
) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(30)).await;
            let storage = storage_target(&endpoint).await;
            if storage.addrs.is_empty() {
                continue;
            }
            let policy = current_policy(&pool, build, app, ingress.clone(), platform.clone()).await;
            if applied_storage() == storage && applied_policy() == policy {
                continue;
            }
            tracing::info!(
                storage = ?storage.addrs,
                app_range = ?app,
                "object store moved or fleet ports changed; re-applying egress policy"
            );
            ensure(&policy, &storage).await;
        }
    });
}

/// Resolve the AI upstream (`NOITE_AI_BASE_URL`) to the addresses and port
/// the platform fence allows. Empty when unconfigured, unresolvable, or
/// resolving only to refused addresses: the platform node then has no
/// public egress at all.
pub async fn ai_target(base_url: &str) -> (Vec<IpAddr>, u16) {
    let Ok(url) = reqwest::Url::parse(base_url.trim()) else {
        return (Vec::new(), 0);
    };
    let Some(host) = url.host_str().filter(|host| !host.is_empty()) else {
        return (Vec::new(), 0);
    };
    let port = url.port_or_known_default().unwrap_or(443);
    // A literal IP host never touches DNS (and a poisoned record for it
    // cannot exist); hostnames resolve here and again on the refresh tick.
    let literal = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
        .ok();
    let mut addrs = match literal {
        Some(ip) => vec![ip],
        None => tokio::net::lookup_host((host, port))
            .await
            .map(|it| it.map(|sa| sa.ip()).collect::<Vec<_>>())
            .unwrap_or_default(),
    };
    addrs.sort();
    addrs.dedup();
    let kept = filter_ai_addrs(&addrs, literal);
    if kept.is_empty() {
        return (Vec::new(), 0);
    }
    (kept, port)
}

/// Drop resolved AI upstream addresses that must never open for the
/// platform uid. A poisoned DNS answer (re-resolved every 30 s) naming
/// loopback, the metadata address, a private range or other non-public
/// space would otherwise punch the platform fence, so those answers are
/// refused here and logged instead of silently closing the proxy's AI path.
/// Loopback, link-local, unspecified, multicast and
/// documentation/benchmark/reserved ranges always drop; RFC1918, CGNAT and
/// ULA drop too unless the operator configured that exact literal IP as
/// the AI host (operator intent for an in-cluster upstream). The store
/// allowance beside it is intentionally unfiltered: the bundled store
/// legitimately lives on a private address.
fn filter_ai_addrs(addrs: &[IpAddr], literal: Option<IpAddr>) -> Vec<IpAddr> {
    let mut kept = Vec::new();
    let mut dropped = Vec::new();
    for ip in addrs {
        if ai_addr_refused(ip, literal) {
            dropped.push(*ip);
        } else {
            kept.push(*ip);
        }
    }
    if !dropped.is_empty() {
        tracing::warn!(dropped = ?dropped, "AI upstream resolved to refused addresses; dropping them from the platform fence");
    }
    kept
}

fn ai_addr_refused(ip: &IpAddr, literal: Option<IpAddr>) -> bool {
    // Operator intent: the configured host is exactly this private-use IP.
    if Some(*ip) == literal && is_private_use(ip) {
        return false;
    }
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || is_link_local(ip)
        || is_documentation_or_reserved(ip)
        || is_private_use(ip)
}

/// RFC1918, CGNAT (`100.64.0.0/10`) and ULA (`fc00::/7`): the ranges a
/// literal AI host may name on purpose, and a hostname answer may not.
fn is_private_use(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4_in(v4, [100, 64, 0, 0], 10),
        IpAddr::V6(v6) => (v6.segments()[0] & 0xfe00) == 0xfc00,
    }
}

/// Link-local on either family (`169.254.0.0/16`, `fe80::/10`): the cloud
/// metadata address lives here, so even a literal link-local AI host drops.
fn is_link_local(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4_in(v4, [169, 254, 0, 0], 16),
        IpAddr::V6(v6) => (v6.segments()[0] & 0xffc0) == 0xfe80,
    }
}

/// Documentation, benchmarking and reserved ranges: never a real AI
/// upstream (`192.0.2/24`, `198.51.100/24`, `203.0.113/24`, `198.18/15`,
/// `192.0.0/24`, `240/4`, `2001:db8::/32`).
fn is_documentation_or_reserved(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4_in(v4, [192, 0, 2, 0], 24)
                || v4_in(v4, [198, 51, 100, 0], 24)
                || v4_in(v4, [203, 0, 113, 0], 24)
                || v4_in(v4, [198, 18, 0, 0], 15)
                || v4_in(v4, [192, 0, 0, 0], 24)
                || v4.octets()[0] >= 240
        }
        IpAddr::V6(v6) => v6.segments()[0] == 0x2001 && v6.segments()[1] == 0x0db8,
    }
}

fn v4_in(ip: &Ipv4Addr, net: [u8; 4], prefix: u32) -> bool {
    let mask = if prefix >= 32 {
        u32::MAX
    } else {
        u32::MAX << (32 - prefix)
    };
    (u32::from_be_bytes(ip.octets()) & mask) == (u32::from_be_bytes(net) & mask)
}

/// The policy this boot enforces: the configured ranges plus today's fleet
/// ports from the database, so a new app's ports enter the table on the
/// next refresh without a restart. The platform fence resolves its AI
/// upstream here too, so a CDN rotation lands on the next refresh tick.
pub async fn current_policy(
    pool: &sqlx::SqlitePool,
    build: Option<(u32, u32)>,
    app: Option<(u32, u32)>,
    ingress: Option<IngressEdge>,
    platform: Option<PlatformSpec>,
) -> Policy {
    let own_ports = if app.is_some() {
        cloud_own_ports(pool).await
    } else {
        Vec::new()
    };
    let mut platform_egress = None;
    let mut own_ports = own_ports;
    if let Some(spec) = platform {
        own_ports = without_platform_ports(own_ports, &[spec.listen_port, spec.internal_port]);
        let (ai_addrs, ai_port) = ai_target(&spec.ai_base_url).await;
        platform_egress = Some(PlatformEgress {
            uid: spec.uid,
            runner_port: spec.runner_port,
            ai_addrs,
            ai_port,
        });
    }
    Policy {
        build,
        app,
        own_ports,
        ingress,
        platform: platform_egress,
    }
}

/// Every cloud fleet's own loopback ports, keyed by its project uid: one
/// entry per uid holding the app fleet's pair plus every preview
/// environment's pair under the same project. A uid with no live fleet
/// gets no allowance. Best-effort: a database read failure closes the
/// allowances (the rejects still hold) rather than failing the refresh.
pub async fn cloud_own_ports(pool: &sqlx::SqlitePool) -> Vec<(u32, Vec<u16>)> {
    let uids = crate::db::alloc::app_uid_map(pool)
        .await
        .unwrap_or_default();
    if uids.is_empty() {
        return Vec::new();
    }
    let mut ports: std::collections::HashMap<u32, Vec<u16>> = std::collections::HashMap::new();
    let mut push = |uid: u32, listen: Option<i64>, internal: Option<i64>| {
        let entry = ports.entry(uid).or_default();
        for port in [listen, internal].into_iter().flatten() {
            if let Ok(port) = u16::try_from(port) {
                if port != 0 {
                    entry.push(port);
                }
            }
        }
    };
    if let Ok(apps) = crate::db::list_all_apps(pool).await {
        for app in &apps {
            if let Some(&uid) = uids.get(&app.id) {
                push(uid, app.listen_port, app.internal_port);
            }
        }
    }
    if let Ok(envs) = crate::db::environments::list_environment_ports_scoped(pool).await {
        for (app_id, listen, internal) in &envs {
            if let Some(&uid) = uids.get(app_id) {
                push(uid, *listen, *internal);
            }
        }
    }
    let mut out: Vec<(u32, Vec<u16>)> = ports
        .into_iter()
        .filter_map(|(uid, mut ps)| {
            ps.sort_unstable();
            ps.dedup();
            (!ps.is_empty()).then_some((uid, ps))
        })
        .collect();
    out.sort();
    out
}

/// The policy the installed table carries (to notice when fleet ports move).
static APPLIED_POLICY: std::sync::Mutex<Policy> = std::sync::Mutex::new(Policy {
    build: None,
    app: None,
    own_ports: Vec::new(),
    ingress: None,
    platform: None,
});

fn applied_policy() -> Policy {
    APPLIED_POLICY
        .lock()
        .map(|applied| applied.clone())
        .unwrap_or_default()
}

/// Record what the installed table carries, after a successful apply.
fn record_applied(policy: &Policy, storage: &Storage) {
    record_applied_storage(storage);
    if let Ok(mut applied) = APPLIED_POLICY.lock() {
        applied.clone_from(policy);
    }
}

/// Current nft status for `/ready` and doctor.
pub fn status() -> (bool, String) {
    let ok = NFT_OK.load(Ordering::Relaxed);
    let detail = NFT_REASON
        .get()
        .cloned()
        .unwrap_or_else(|| "not probed".to_string());
    (ok, detail)
}

/// The nftables `skuid` match for a uid range: nft takes a `lo-hi` range, so
/// a whole range is one rule instead of one rule per app. `None` (uid drops
/// disabled) emits nothing.
fn range_skuid(range: Option<(u32, u32)>) -> Option<String> {
    let (base, range) = range?;
    Some(if range <= 1 {
        base.to_string()
    } else {
        format!("{base}-{}", base.saturating_add(range - 1))
    })
}

/// The nftables ruleset for the policed ranges.
///
/// Order matters: the first matching rule wins. Replies go first (see
/// below), then DNS, which must be accepted
/// before the private/loopback rejects, because the container resolver
/// lives exactly there (Docker's embedded DNS is 127.0.0.11, Podman's is
/// the network gateway, e.g. 10.89.0.1). Rejecting it first would break
/// every name lookup, and with it `bun install`.
///
/// The leading `table …` + `delete table …` pair makes the reload one
/// atomic transaction: `nft -f` applies the whole file or nothing, and a
/// table that did not exist yet is created empty first so the delete
/// cannot fail.
fn ruleset(policy: &Policy, storage: &Storage) -> String {
    // Order matters: the first matching rule wins. Replies go first (see
    // below), then DNS, which must be accepted
    // before the private/loopback rejects, because the container resolver
    // lives exactly there (Docker's embedded DNS is 127.0.0.11, Podman's is
    // the network gateway, e.g. 10.89.0.1). Rejecting it first would break
    // every name lookup, and with it `bun install`.
    //
    // The leading `table …` + `delete table …` pair makes the reload one
    // atomic transaction: `nft -f` applies the whole file or nothing, and a
    // table that did not exist yet is created empty first so the delete
    // cannot fail.
    let mut rules = Vec::new();
    // External ingress first, before every other allow (including the
    // established/replies rule): the trusted uids may reach the edge
    // socket, every other local uid is rejected on that exact ip:port. A
    // tenant never reaches the DNS/storage/own-port accepts for this
    // socket, and an already-established tenant flow is cut too.
    if let Some(ingress) = &policy.ingress {
        let family = if ingress.host.is_ipv4() { "ip" } else { "ip6" };
        for uid in &ingress.uids {
            rules.push(format!(
                "    meta skuid {uid} {family} daddr {} tcp dport {} accept",
                ingress.host, ingress.port
            ));
        }
        rules.push(format!(
            "    {family} daddr {} tcp dport {} reject",
            ingress.host, ingress.port
        ));
    }
    // Replies first: these rules only restrict connections a tenant *opens*.
    // A reject must never swallow a reply on a connection someone else
    // opened.
    rules.push("    ct state established,related accept".to_string());
    // DNS is matched on the port the socket dialed (conntrack's original
    // tuple), not the packet's: Docker's embedded resolver answers on
    // 127.0.0.11:53 through a DNAT to a random high port, and that NAT
    // (output hook, priority -100) runs before this chain, so a plain
    // `dport 53` never matched and the loopback reject below refused every
    // lookup (`bun install` failed with ConnectionRefused on Docker only).
    //
    // Each range is one rule: every uid in it shares the policy. With no
    // range configured nothing is policed (the caller skips the install;
    // this shape only ever renders in tests).
    let build_id = range_skuid(policy.build);
    let app_id = range_skuid(policy.app);
    let identities: Vec<&String> = build_id.iter().chain(app_id.iter()).collect();
    for id in &identities {
        rules.push(format!(
            "    meta skuid {id} meta l4proto {{ tcp, udp }} ct original proto-dst 53 accept"
        ));
    }
    // Release commands hold the scope's own key (SPEC, Scoped credentials),
    // and the object store in Compose sits on a private address
    // (rustfs:9000): allow exactly those addresses and port, ahead of the
    // private-range rejects. Builds hold no keys of their own, so the
    // store's unauthenticated surface is all they can reach.
    let (v4, v6): (Vec<IpAddr>, Vec<IpAddr>) =
        storage.addrs.iter().copied().partition(IpAddr::is_ipv4);
    let join = |ips: &[IpAddr]| {
        ips.iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    };
    for id in &identities {
        if !v4.is_empty() {
            rules.push(format!(
                "    meta skuid {id} ip daddr {{ {} }} tcp dport {} accept",
                join(&v4),
                storage.port
            ));
        }
        if !v6.is_empty() {
            rules.push(format!(
                "    meta skuid {id} ip6 daddr {{ {} }} tcp dport {} accept",
                join(&v6),
                storage.port
            ));
        }
    }
    // The platform source node's own fence: default-deny for the one uid
    // that holds every project's source plus the operator token. DNS (same
    // resolver position as tenants), the object store (bucket durability),
    // the AI upstream when configured (re-resolved on the refresh tick;
    // absent entirely when no AI base URL is set), and the runner's
    // loopback port (push webhooks, the platform proxy's API origin) — then
    // loopback, private ranges, mail submission, and a catch-all that
    // rejects everything else for this uid. Tenant fleet ports stay closed
    // here by construction: only the runner port is allowlisted.
    if let Some(p) = &policy.platform {
        let id = p.uid.to_string();
        rules.push(format!(
            "    meta skuid {id} meta l4proto {{ tcp, udp }} ct original proto-dst 53 accept"
        ));
        if !v4.is_empty() {
            rules.push(format!(
                "    meta skuid {id} ip daddr {{ {} }} tcp dport {} accept",
                join(&v4),
                storage.port
            ));
        }
        if !v6.is_empty() {
            rules.push(format!(
                "    meta skuid {id} ip6 daddr {{ {} }} tcp dport {} accept",
                join(&v6),
                storage.port
            ));
        }
        let (ai_v4, ai_v6): (Vec<IpAddr>, Vec<IpAddr>) =
            p.ai_addrs.iter().copied().partition(IpAddr::is_ipv4);
        if !ai_v4.is_empty() {
            rules.push(format!(
                "    meta skuid {id} ip daddr {{ {} }} tcp dport {} accept",
                join(&ai_v4),
                p.ai_port
            ));
        }
        if !ai_v6.is_empty() {
            rules.push(format!(
                "    meta skuid {id} ip6 daddr {{ {} }} tcp dport {} accept",
                join(&ai_v6),
                p.ai_port
            ));
        }
        rules.push(format!(
            "    meta skuid {id} ip daddr 127.0.0.1 tcp dport {} accept",
            p.runner_port
        ));
        rules.push(format!("    meta skuid {id} ip daddr 127.0.0.0/8 reject"));
        rules.push(format!("    meta skuid {id} ip6 daddr ::1 reject"));
        rules.push(format!(
            "    meta skuid {id} ip daddr {{ 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 169.254.0.0/16, 100.64.0.0/10 }} reject"
        ));
        rules.push(format!(
            "    meta skuid {id} ip6 daddr {{ fc00::/7, fe80::/10 }} reject"
        ));
        rules.push(format!(
            "    meta skuid {id} tcp dport {{ 25, 465, 587 }} reject"
        ));
        rules.push(format!("    meta skuid {id} reject"));
    }
    // A cloud fleet's own cello dials its own node on loopback (migrations
    // at deploy, the token-guarded internal API), so exactly its own ports
    // stay reachable for its uid ahead of the loopback reject; every other
    // fleet's ports stay closed. Sorted by uid for a stable table.
    let mut own_ports = policy.own_ports.clone();
    own_ports.sort();
    for (uid, ports) in &own_ports {
        if ports.is_empty() {
            continue;
        }
        let list = ports
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        rules.push(format!(
            "    meta skuid {uid} ip daddr 127.0.0.1 tcp dport {{ {list} }} accept"
        ));
        rules.push(format!(
            "    meta skuid {uid} ip6 daddr ::1 tcp dport {{ {list} }} accept"
        ));
    }
    // In cloud tenancy the sandbox gateway's nft output redirect rewrites
    // fleet dials to Cello's bridges into its loopback listener on
    // 127.0.0.1:GATEWAY_PORT. The filter hook runs after the nat hook, so
    // the general loopback reject below would drop legitimate redirected
    // sandbox dials: allow exactly the gateway's IPv4 loopback port for the
    // app uid range, ahead of the rejects. The gateway binds IPv4 only, and
    // no other loopback port opens.
    if let Some(id) = &app_id {
        rules.push(format!(
            "    meta skuid {id} ip daddr 127.0.0.1 tcp dport {} accept",
            crate::sandbox::GATEWAY_PORT
        ));
    }
    // No mail submission from cloud tenants: apps send email through an
    // HTTP API. (The multi build range keeps its current shape.)
    if let Some(id) = &app_id {
        rules.push(format!(
            "    meta skuid {id} tcp dport {{ 25, 465, 587 }} reject"
        ));
    }
    // No new connection to loopback, any protocol: that is where the
    // operator APIs, the runner and Caddy's admin listen.
    for id in &identities {
        rules.push(format!("    meta skuid {id} ip daddr 127.0.0.0/8 reject"));
        rules.push(format!("    meta skuid {id} ip6 daddr ::1 reject"));
        rules.push(format!(
            "    meta skuid {id} ip daddr {{ 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 169.254.0.0/16, 100.64.0.0/10 }} reject"
        ));
        rules.push(format!(
            "    meta skuid {id} ip6 daddr {{ fc00::/7, fe80::/10 }} reject"
        ));
    }
    format!(
        r#"table inet noite
delete table inet noite
table inet noite {{
  chain output {{
    type filter hook output priority 0; policy accept;
{}
  }}
}}"#,
        rules.join("\n")
    )
}

/// Install the table (idempotent: the ruleset replaces it atomically). Best-effort: records the
/// reason and returns false when `nft` is missing or CAP_NET_ADMIN is absent.
pub async fn ensure(policy: &Policy, storage: &Storage) -> bool {
    let rules = ruleset(policy, storage);
    // Probe first: missing binary or capability surfaces here.
    match nft_run(&["list", "tables"], None).await {
        Ok(()) => {}
        Err(e) => {
            reason(format!("nft unavailable ({e}); single tenancy only"));
            NFT_OK.store(false, Ordering::Relaxed);
            return false;
        }
    }
    // `nft -f -` reads the ruleset from stdin.
    match nft_run(&["-f", "-"], Some(rules.as_str())).await {
        Ok(()) => {
            reason("nft noite table installed".to_string());
            NFT_OK.store(true, Ordering::Relaxed);
            record_applied(policy, storage);
            tracing::info!(build_range = ?policy.build, app_range = ?policy.app, "nft egress policy installed");
            true
        }
        Err(e) => {
            reason(format!("nft apply failed ({e}); single tenancy only"));
            NFT_OK.store(false, Ordering::Relaxed);
            tracing::warn!(error = %e, "nft egress policy not installed");
            false
        }
    }
}

/// Run `nft` in this container's netns (shared with the sandbox gateway
/// table, which lives in its own table but the same namespace), returning its
/// stdout. `kill_on_drop` plus the timeout bounds a wedged netlink call.
async fn nft_capture(args: &[&str], stdin_text: Option<&str>) -> Result<String, String> {
    let mut cmd = tokio::process::Command::new("nft");
    cmd.args(args)
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .stdin(if stdin_text.is_some() {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn().map_err(|e| format!("spawn nft: {e}"))?;
    if let Some(text) = stdin_text {
        use tokio::io::AsyncWriteExt;
        if let Some(mut pipe) = child.stdin.take() {
            pipe.write_all(text.as_bytes())
                .await
                .map_err(|_| "nft stdin write failed".to_string())?;
        }
    }
    match tokio::time::timeout(Duration::from_secs(10), child.wait_with_output()).await {
        Ok(Ok(out)) if out.status.success() => {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        }
        Ok(Ok(out)) => Err(String::from_utf8_lossy(&out.stderr).into_owned()),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("nft timed out".to_string()),
    }
}

/// Apply or inspect `nft` without exposing stdout.
pub(crate) async fn nft_run(args: &[&str], stdin_text: Option<&str>) -> Result<(), String> {
    nft_capture(args, stdin_text).await.map(|_| ())
}

/// Whether the live output chain carries the strict ingress allowlist:
/// exactly one accept per trusted uid on the edge ip:port, in config
/// order, followed by a global reject on the same ip:port, with no other
/// uid accepted. Reads the installed chain every time (a flushed or
/// widened table fails `/ready`), bounded so a wedged netlink call cannot
/// hang readiness.
pub async fn ingress_status(uids: &[u32], raw_bind: &str) -> (bool, String) {
    let edge = match ingress_edge(uids, raw_bind) {
        Ok(edge) => edge,
        Err(e) => return (false, e),
    };
    let text = match tokio::time::timeout(
        Duration::from_secs(2),
        nft_capture(&["list", "chain", "inet", "noite", "output"], None),
    )
    .await
    {
        Ok(Ok(text)) => text,
        Ok(Err(e)) => return (false, format!("ingress allowlist unreadable: {e}")),
        Err(_) => return (false, "ingress allowlist probe timed out".to_string()),
    };
    match check_ingress_rules(&text, &edge) {
        Ok(()) => (
            true,
            format!(
                "ingress allowlist uids [{}] on {}:{}",
                uids.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(","),
                edge.host,
                edge.port
            ),
        ),
        Err(e) => (false, e),
    }
}

/// This process's network-namespace inode, for the `/ready` ingress proof.
/// The co-located authority must report the same value before it trusts the
/// loopback hop; a different netns cannot reach this loopback in the first
/// place, but the explicit value keeps a future socket/TCP change honest.
pub fn netns_inode() -> String {
    std::fs::metadata("/proc/self/ns/net")
        .map(|meta| {
            use std::os::unix::fs::MetadataExt;
            meta.ino().to_string()
        })
        .unwrap_or_else(|_| "unknown".to_string())
}

/// The strict-rule parse behind [`ingress_status`], split out so a unit test
/// pins missing, widened and reordered rules without a live netns.
pub fn check_ingress_rules(chain: &str, edge: &IngressEdge) -> Result<(), String> {
    let family = if edge.host.is_ipv4() { "ip" } else { "ip6" };
    let expected_accepts: Vec<String> = edge
        .uids
        .iter()
        .map(|uid| {
            format!(
                "meta skuid {uid} {family} daddr {} tcp dport {} accept",
                edge.host, edge.port
            )
        })
        .collect();
    let expected_reject = format!(
        "{family} daddr {} tcp dport {} reject",
        edge.host, edge.port
    );
    let rules: Vec<&str> = chain
        .lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty()
                && !line.starts_with("table ")
                && !line.starts_with("chain ")
                && *line != "}"
                && !line.starts_with("type filter")
        })
        .collect();

    let normalize = |line: &str| line.split_whitespace().collect::<Vec<_>>().join(" ");
    for (index, expected) in expected_accepts.iter().enumerate() {
        let actual = rules.get(index).copied().unwrap_or("");
        if normalize(actual) != *expected {
            return Err(format!(
                "ingress allowlist does not start with the trusted accepts on {family} daddr {} tcp dport {} (rule {} is {actual:?})",
                edge.host, edge.port, index
            ));
        }
    }
    let reject_at = expected_accepts.len();
    let actual_reject = rules.get(reject_at).copied().unwrap_or("");
    let actual_reject = normalize(actual_reject);
    if actual_reject != expected_reject
        && !actual_reject.starts_with(&format!("{expected_reject} with "))
    {
        return Err(format!(
            "ingress allowlist does not follow the trusted accepts with the global reject on {family} daddr {} tcp dport {}",
            edge.host, edge.port
        ));
    }
    for line in rules.iter().skip(reject_at + 1) {
        if !line.ends_with(" accept") {
            continue;
        }
        // Established replies and the DNS allowance cannot match the edge
        // socket. Every other later accept must be proven not to cover the
        // edge port; a broad no-dport accept or a set/range containing it
        // fails closed.
        if line.contains("ct state") || line.contains("ct original proto-dst") {
            continue;
        }
        if accept_covers_port(line, edge.port) {
            return Err(format!(
                "ingress allowlist has a later accept that can cover {family} daddr {} tcp dport {}: {line}",
                edge.host, edge.port
            ));
        }
    }
    Ok(())
}

/// Whether an accept rule's `dport` expression admits `port` (or the rule is
/// broad enough to admit every port). Used only for later accepts: the two
/// proof rules themselves are compared token-for-token above.
fn accept_covers_port(line: &str, port: u16) -> bool {
    let tokens: Vec<&str> = line.split_whitespace().collect();
    let Some(at) = tokens.iter().position(|token| *token == "dport") else {
        return true;
    };
    let spec = tokens[at + 1..tokens.len().saturating_sub(1)].join(" ");
    let spec = spec.trim().trim_start_matches('{').trim_end_matches('}');
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((low, high)) = part.split_once('-') {
            if let (Ok(low), Ok(high)) = (low.trim().parse::<u16>(), high.trim().parse::<u16>()) {
                if low <= port && port <= high {
                    return true;
                }
            } else {
                return true;
            }
        } else if let Ok(value) = part.parse::<u16>() {
            if value == port {
                return true;
            }
        } else {
            // A named service or unparsed set: fail closed, not proof.
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::{applied_policy, applied_storage, record_applied, ruleset, Policy, Storage};
    use std::net::IpAddr;

    const BUILD: Option<(u32, u32)> = Some((10030, 1024));
    const APP: Option<(u32, u32)> = Some((200_000, 1024));

    fn multi_policy() -> Policy {
        Policy {
            build: BUILD,
            app: None,
            own_ports: Vec::new(),
            ingress: None,
            platform: None,
        }
    }

    fn cloud_policy() -> Policy {
        Policy {
            build: BUILD,
            app: APP,
            own_ports: vec![(200_000, vec![30001, 31001])],
            ingress: None,
            platform: None,
        }
    }

    fn ingress_policy() -> Policy {
        Policy {
            build: BUILD,
            app: APP,
            own_ports: Vec::new(),
            ingress: Some(super::IngressEdge {
                uids: vec![20_000],
                host: "127.0.0.1".parse().unwrap(),
                port: 8091,
            }),
            platform: None,
        }
    }

    fn platform_policy() -> Policy {
        Policy {
            build: BUILD,
            app: APP,
            own_ports: vec![(200_000, vec![30001, 31001])],
            ingress: None,
            platform: Some(super::PlatformEgress {
                uid: crate::config::PLATFORM_UID,
                runner_port: 8080,
                ai_addrs: vec!["9.9.9.9".parse().unwrap()],
                ai_port: 443,
            }),
        }
    }

    #[test]
    fn ingress_allowlist_is_strict_and_precedes_the_loopback_reject() {
        let rules = ruleset(&ingress_policy(), &Storage::default());
        let accept = rules
            .find("meta skuid 20000 ip daddr 127.0.0.1 tcp dport 8091 accept")
            .expect("trusted uid accept");
        let reject = rules
            .find("ip daddr 127.0.0.1 tcp dport 8091 reject")
            .expect("global edge reject");
        let loopback = rules
            .find("meta skuid 10030-11053 ip daddr 127.0.0.0/8 reject")
            .expect("general loopback reject");
        assert!(accept < reject, "accept must come before the reject");
        assert!(
            reject < loopback,
            "edge reject must come before the broad block"
        );
        // The trusted uid is not in the tenant ranges and is the only accept
        // on that exact socket.
        assert_eq!(rules.matches("tcp dport 8091 accept").count(), 1);
    }

    #[test]
    fn ingress_allowlist_check_rejects_missing_widened_and_reordered_rules() {
        let edge = super::IngressEdge {
            uids: vec![20_000],
            host: "127.0.0.1".parse().unwrap(),
            port: 8091,
        };
        let good = "chain output {\n meta skuid 20000 ip daddr 127.0.0.1 tcp dport 8091 accept\n ip daddr 127.0.0.1 tcp dport 8091 reject\n ct state established,related accept\n meta skuid 20000 ip daddr { 10.0.0.7 } tcp dport 9000 accept\n}\n";
        assert!(super::check_ingress_rules(good, &edge).is_ok());
        // nft renders the default reject as `reject with icmp port-unreachable`.
        assert!(super::check_ingress_rules(
            "chain output {\n meta skuid 20000 ip daddr 127.0.0.1 tcp dport 8091 accept\n ip daddr 127.0.0.1 tcp dport 8091 reject with icmp port-unreachable\n}\n",
            &edge
        )
        .is_ok());
        for bad in [
            // missing either proof rule
            "chain output {\n ip daddr 127.0.0.1 tcp dport 8091 reject\n}\n",
            // range uid: contains the trusted uid as a substring, but admits tenants
            "chain output {\n meta skuid 20000-201023 ip daddr 127.0.0.1 tcp dport 8091 accept\n ip daddr 127.0.0.1 tcp dport 8091 reject\n}\n",
            // another uid and a port prefix
            "chain output {\n meta skuid 200001 ip daddr 127.0.0.1 tcp dport 8091 accept\n ip daddr 127.0.0.1 tcp dport 8091 reject\n}\n",
            "chain output {\n meta skuid 20000 ip daddr 127.0.0.1 tcp dport 80910 accept\n ip daddr 127.0.0.1 tcp dport 80910 reject\n}\n",
            // broad prefix before the proof rules
            "chain output {\n ip daddr 127.0.0.0/8 tcp dport 8091 accept\n meta skuid 20000 ip daddr 127.0.0.1 tcp dport 8091 accept\n ip daddr 127.0.0.1 tcp dport 8091 reject\n}\n",
            // reject before accept
            "chain output {\n ip daddr 127.0.0.1 tcp dport 8091 reject\n meta skuid 20000 ip daddr 127.0.0.1 tcp dport 8091 accept\n}\n",
            // a later accept for the same port or a set containing it
            "chain output {\n meta skuid 20000 ip daddr 127.0.0.1 tcp dport 8091 accept\n ip daddr 127.0.0.1 tcp dport 8091 reject\n meta skuid 10030 ip daddr 127.0.0.1 tcp dport 8091 accept\n}\n",
            "chain output {\n meta skuid 20000 ip daddr 127.0.0.1 tcp dport 8091 accept\n ip daddr 127.0.0.1 tcp dport 8091 reject\n meta skuid 10030 ip daddr 127.0.0.1 tcp dport { 9000, 8091 } accept\n}\n",
            // a broad no-dport accept after the proof rules
            "chain output {\n meta skuid 20000 ip daddr 127.0.0.1 tcp dport 8091 accept\n ip daddr 127.0.0.1 tcp dport 8091 reject\n meta skuid 10030 accept\n}\n",
        ] {
            assert!(
                super::check_ingress_rules(bad, &edge).is_err(),
                "accepted widened chain: {bad}"
            );
        }
    }

    #[test]
    fn ingress_allowlist_renders_one_accept_per_trusted_uid_before_the_reject() {
        let policy = Policy {
            ingress: Some(super::IngressEdge {
                uids: vec![1001, 999],
                host: "127.0.0.1".parse().unwrap(),
                port: 8091,
            }),
            ..ingress_policy()
        };
        let rules = ruleset(&policy, &Storage::default());
        let first = rules
            .find("meta skuid 1001 ip daddr 127.0.0.1 tcp dport 8091 accept")
            .expect("first trusted uid accept");
        let second = rules
            .find("meta skuid 999 ip daddr 127.0.0.1 tcp dport 8091 accept")
            .expect("second trusted uid accept");
        let reject = rules
            .find("ip daddr 127.0.0.1 tcp dport 8091 reject")
            .expect("global edge reject");
        assert!(first < second, "accepts keep config order");
        assert!(second < reject, "both accepts precede the global reject");
        assert_eq!(rules.matches("tcp dport 8091 accept").count(), 2);
    }

    #[test]
    fn ingress_allowlist_check_requires_every_trusted_uid_accept_in_order() {
        let edge = super::IngressEdge {
            uids: vec![1001, 999],
            host: "127.0.0.1".parse().unwrap(),
            port: 8091,
        };
        let good = "chain output {\n meta skuid 1001 ip daddr 127.0.0.1 tcp dport 8091 accept\n meta skuid 999 ip daddr 127.0.0.1 tcp dport 8091 accept\n ip daddr 127.0.0.1 tcp dport 8091 reject with icmp port-unreachable\n}\n";
        assert!(super::check_ingress_rules(good, &edge).is_ok());
        for bad in [
            // second trusted accept missing
            "chain output {\n meta skuid 1001 ip daddr 127.0.0.1 tcp dport 8091 accept\n ip daddr 127.0.0.1 tcp dport 8091 reject\n}\n",
            // accepts swapped
            "chain output {\n meta skuid 999 ip daddr 127.0.0.1 tcp dport 8091 accept\n meta skuid 1001 ip daddr 127.0.0.1 tcp dport 8091 accept\n ip daddr 127.0.0.1 tcp dport 8091 reject\n}\n",
            // an untrusted uid accepted after the reject
            "chain output {\n meta skuid 1001 ip daddr 127.0.0.1 tcp dport 8091 accept\n meta skuid 999 ip daddr 127.0.0.1 tcp dport 8091 accept\n ip daddr 127.0.0.1 tcp dport 8091 reject\n meta skuid 10030 ip daddr 127.0.0.1 tcp dport 8091 accept\n}\n",
        ] {
            assert!(
                super::check_ingress_rules(bad, &edge).is_err(),
                "accepted widened chain: {bad}"
            );
        }
        assert!(super::ingress_edge(&[], "127.0.0.1:8091").is_err());
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "needs root, nft and CAP_NET_ADMIN; runs in the cloud privileged job"]
    fn hostile_ingress_owner_allowlist_enforced() {
        use std::os::unix::process::CommandExt;

        if unsafe { libc::geteuid() } != 0 {
            eprintln!("skip: ingress enforcement probe needs root");
            return;
        }
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let trusted = 23_456u32;
        let tenant = 23_457u32;
        let policy = Policy {
            ingress: Some(super::IngressEdge {
                uids: vec![trusted],
                host: "127.0.0.1".parse().unwrap(),
                port,
            }),
            ..Default::default()
        };
        let rt = tokio::runtime::Runtime::new().unwrap();
        assert!(
            rt.block_on(super::ensure(&policy, &Storage::default())),
            "nft policy must install"
        );
        let bind = format!("127.0.0.1:{port}");
        let (ok, detail) = rt.block_on(super::ingress_status(&[trusted], &bind));
        assert!(
            ok,
            "live /ready proof must parse the applied chain: {detail}"
        );
        let probe = |uid: u32| {
            std::process::Command::new("/bin/bash")
                .arg("-c")
                .arg(format!("exec 3<>/dev/tcp/127.0.0.1/{port}"))
                .current_dir("/")
                .uid(uid)
                .status()
                .expect("spawn ingress probe")
        };
        let tenant_status = probe(tenant);
        assert!(
            !tenant_status.success(),
            "a tenant uid must not dial the loopback edge"
        );
        assert!(
            wait_accept(&listener, std::time::Duration::from_millis(400)).is_none(),
            "a tenant connection reached the edge listener"
        );
        let trusted_status = probe(trusted);
        assert!(
            trusted_status.success(),
            "the trusted uid must dial the loopback edge"
        );
        assert!(
            wait_accept(&listener, std::time::Duration::from_secs(2)).is_some(),
            "the trusted connection was not accepted"
        );
        // A broad rule inserted before the proof must make /ready fail even
        // though the exact trusted accept/reject are still present.
        let port_s = port.to_string();
        rt.block_on(super::nft_run(
            &[
                "insert",
                "rule",
                "inet",
                "noite",
                "output",
                "ip",
                "daddr",
                "127.0.0.0/8",
                "tcp",
                "dport",
                &port_s,
                "accept",
            ],
            None,
        ))
        .expect("insert adversarial rule");
        let (ok, detail) = rt.block_on(super::ingress_status(&[trusted], &bind));
        assert!(!ok, "widened live chain must fail /ready: {detail}");
        let _ = rt.block_on(super::nft_run(&["delete", "table", "inet", "noite"], None));
    }

    #[cfg(unix)]
    fn wait_accept(
        listener: &std::net::TcpListener,
        timeout: std::time::Duration,
    ) -> Option<std::net::TcpStream> {
        let start = std::time::Instant::now();
        while start.elapsed() < timeout {
            if let Ok((stream, _)) = listener.accept() {
                return Some(stream);
            }
            std::thread::park_timeout(std::time::Duration::from_millis(5));
        }
        None
    }

    #[test]
    fn dns_is_accepted_before_any_private_or_loopback_reject() {
        let storage = Storage {
            addrs: vec!["10.89.0.7".parse().unwrap()],
            port: 9000,
        };
        let rules = ruleset(&multi_policy(), &storage);
        let first_reject = rules.find(" reject").expect("has rejects");
        let uid = "10030-11053";
        // Pre-NAT port: Docker DNATs its resolver off port 53.
        let accept = rules
            .find(&format!(
                "meta skuid {uid} meta l4proto {{ tcp, udp }} ct original proto-dst 53 accept"
            ))
            .expect("dns accept present");
        assert!(accept < first_reject, "dns for {uid} must come first");
        // Release commands reach the object store before private ranges close.
        let store = rules
            .find(&format!(
                "meta skuid {uid} ip daddr {{ 10.89.0.7 }} tcp dport 9000 accept"
            ))
            .expect("storage allowance");
        assert!(
            store < first_reject,
            "storage must be allowed before the rejects for {uid}"
        );
        // Replies to inbound connections pass before anything is rejected.
        let replies = rules
            .find("ct state established,related accept")
            .expect("reply rule");
        assert!(
            replies < first_reject,
            "established/related must come first"
        );
        // Atomic replace: the file recreates the table in one transaction.
        assert!(rules.starts_with("table inet noite\ndelete table inet noite\n"));
    }

    /// The whole per-app build range is covered by one `skuid lo-hi` rule for
    /// every reject class: a build for any app is closed off, not just the
    /// first uid (or the old single shared build uid).
    #[test]
    fn build_uid_range_is_closed_off_in_every_rule() {
        let storage = Storage::default();
        let rules = ruleset(&multi_policy(), &storage);
        let range = "10030-11053";
        for prefix in [
            format!("meta skuid {range} ip daddr 127.0.0.0/8 reject"),
            format!("meta skuid {range} ip6 daddr ::1 reject"),
            format!(
                "meta skuid {range} ip daddr {{ 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 169.254.0.0/16, 100.64.0.0/10 }} reject"
            ),
            format!("meta skuid {range} ip6 daddr {{ fc00::/7, fe80::/10 }} reject"),
        ] {
            assert!(rules.contains(&prefix), "missing: {prefix}");
        }
        // The old single uid must not appear anywhere: it is no longer used.
        assert!(
            !rules.contains("10010"),
            "stale shared build uid in ruleset"
        );
        assert!(
            !rules.contains("skuid 10030 ip daddr"),
            "range not used for rejects"
        );
    }

    /// The install decision: enforcing tenancy plus anything to police. A
    /// platform-only install (no tenant ranges, e.g. `multi` with
    /// `RUNNER_BUILD_UID_BASE=none`) still installs the fence; single never
    /// does, and enforcing with nothing to police stays off.
    #[test]
    fn install_needed_covers_the_platform_only_shape() {
        assert!(super::install_needed(true, true, false, false));
        assert!(super::install_needed(true, false, true, false));
        assert!(super::install_needed(true, false, false, true));
        assert!(!super::install_needed(true, false, false, false));
        assert!(!super::install_needed(false, true, true, true));
        assert!(!super::install_needed(false, false, false, false));
        // And the platform-only table it installs carries the fence with no
        // tenant identity on it.
        let uid = crate::config::PLATFORM_UID.to_string();
        let rules = ruleset(
            &Policy {
                platform: Some(super::PlatformEgress {
                    uid: crate::config::PLATFORM_UID,
                    runner_port: 8080,
                    ai_addrs: Vec::new(),
                    ai_port: 0,
                }),
                ..Default::default()
            },
            &Storage::default(),
        );
        assert!(
            rules.contains(&format!(
                "meta skuid {uid} ip daddr 127.0.0.1 tcp dport 8080 accept"
            )),
            "platform-only table keeps the runner-port allow: {rules}"
        );
        assert!(
            rules.contains(&format!("meta skuid {uid} reject")),
            "platform-only table keeps default-deny: {rules}"
        );
        assert!(
            !rules.contains("skuid 10030"),
            "no tenant identity: {rules}"
        );
        assert!(
            !rules.contains("skuid 200000"),
            "no tenant identity: {rules}"
        );
    }

    /// A one-uid range degrades to a single match (and no `lo-hi`).
    #[test]
    fn single_uid_range_emits_a_plain_match() {
        let rules = ruleset(
            &Policy {
                build: Some((10030, 1)),
                ..Default::default()
            },
            &Storage::default(),
        );
        assert!(rules.contains("meta skuid 10030 ip daddr 127.0.0.0/8 reject"));
        assert!(
            !rules.contains("10030-"),
            "a one-uid range must not be a lo-hi"
        );
    }

    /// No build uids (uid drops disabled): nothing is policed — the caller
    /// skips the install instead of writing a reply-only table.
    #[test]
    fn without_build_uids_nothing_is_policed() {
        let rules = ruleset(&Policy::default(), &Storage::default());
        assert!(
            !rules.contains("meta skuid"),
            "no identity may be keyed on without a build range"
        );
        assert!(
            rules.contains("ct state established,related accept"),
            "the reply rule still renders"
        );
    }

    /// The fleet-uid half is gone: Worker egress is enforced inside Cello
    /// (`CELLO_EGRESS`), so no rule here may key on the fleet uid — neither
    /// rejects nor the old gateway-redirect ACCEPT (redirected flows pass on
    /// the chain's accept policy now).
    #[test]
    fn no_fleet_uid_rule_remains() {
        let storage = Storage {
            addrs: vec!["10.89.0.7".parse().unwrap()],
            port: 9000,
        };
        let rules = ruleset(&multi_policy(), &storage);
        assert!(
            !rules.contains("skuid 10020"),
            "no fleet-uid rule may remain:\n{rules}"
        );
        assert!(
            !rules.contains("ct status dnat"),
            "the gateway ACCEPT left with the fleet half"
        );
        // No direct path to the bridges anywhere in this chain: the
        // `noite_gateway` redirect owns that path now.
        assert!(
            !rules.contains("meta l4proto tcp accept"),
            "no direct bridge ACCEPT may remain"
        );
    }

    /// Port of Outer hostile test 2: the cloud per-project range closes
    /// every egress target the fixtures probe — SMTP, loopback, RFC 1918,
    /// link-local/metadata, CGNAT and ULA — and the allowances sort before
    /// the first reject, so a fleet keeps its bucket, its resolver and its
    /// own ports while nothing else is reachable.
    #[test]
    fn cloud_app_range_blocks_every_fixture_egress_target() {
        let storage = Storage {
            addrs: vec!["10.89.0.7".parse().unwrap()],
            port: 9000,
        };
        let rules = ruleset(&cloud_policy(), &storage);
        let range = "200000-201023";
        for blocked in [
            format!("meta skuid {range} tcp dport {{ 25, 465, 587 }} reject"),
            format!("meta skuid {range} ip daddr 127.0.0.0/8 reject"),
            format!("meta skuid {range} ip6 daddr ::1 reject"),
            format!(
                "meta skuid {range} ip daddr {{ 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 169.254.0.0/16, 100.64.0.0/10 }} reject"
            ),
            format!("meta skuid {range} ip6 daddr {{ fc00::/7, fe80::/10 }} reject"),
        ] {
            assert!(rules.contains(&blocked), "missing rule: {blocked}");
        }
        // SMTP is rejected before anything private: mail submission never
        // gets a chance to route.
        let smtp = rules.find("dport { 25, 465, 587 }").expect("smtp reject");
        let loopback = rules.find("127.0.0.0/8").expect("loopback reject");
        assert!(smtp < loopback, "smtp rejects before loopback");
        // The allowances the fixtures depend on staying open sort first.
        let first_reject = rules.find(" reject").expect("has rejects");
        for open in [
            "ct original proto-dst 53 accept",
            "tcp dport 9000 accept",
            "ct state established,related accept",
        ] {
            let at = rules
                .find(open)
                .unwrap_or_else(|| panic!("missing: {open}"));
            assert!(at < first_reject, "{open} sorts before the rejects");
        }
    }

    /// A cloud fleet reaches its own loopback ports and nothing else there:
    /// the per-uid allowance sorts ahead of the range's loopback reject, a
    /// sibling uid's ports stay closed, and the multi shape (no app range)
    /// carries no such allowance.
    #[test]
    fn cloud_own_ports_accept_before_the_loopback_reject() {
        let rules = ruleset(&cloud_policy(), &Storage::default());
        let allow_v4 = "meta skuid 200000 ip daddr 127.0.0.1 tcp dport { 30001, 31001 } accept";
        let allow_v6 = "meta skuid 200000 ip6 daddr ::1 tcp dport { 30001, 31001 } accept";
        let allow_at = rules.find(allow_v4).expect("own-ports accept");
        assert!(rules.contains(allow_v6), "missing: {allow_v6}");
        let loopback = rules
            .find("meta skuid 200000-201023 ip daddr 127.0.0.0/8 reject")
            .expect("range loopback reject");
        assert!(allow_at < loopback, "own ports sort before the reject");
        assert!(
            !rules.contains("skuid 200001 "),
            "a sibling uid gets no allowance"
        );
        let multi = ruleset(&multi_policy(), &Storage::default());
        assert!(
            !multi.contains("dport { 30001"),
            "the multi shape carries no own-ports allowance"
        );
    }

    /// Redirected cloud sandbox dials land on the gateway's loopback
    /// listener after the nat hook; the filter chain must allow exactly the
    /// gateway port ahead of the loopback reject, and never widen it.
    #[test]
    fn cloud_gateway_port_is_allowed_before_the_loopback_reject() {
        let gateway_port = crate::sandbox::GATEWAY_PORT;
        let policy = Policy {
            build: BUILD,
            app: APP,
            own_ports: Vec::new(),
            ingress: None,
            platform: None,
        };
        let rules = ruleset(&policy, &Storage::default());
        let allow =
            format!("meta skuid 200000-201023 ip daddr 127.0.0.1 tcp dport {gateway_port} accept");
        let allow_at = rules.find(&allow).expect("cloud gateway allow");
        let loopback = rules
            .find("meta skuid 200000-201023 ip daddr 127.0.0.0/8 reject")
            .expect("range loopback reject");
        assert!(allow_at < loopback, "gateway allow sorts before reject");
        // The only loopback accept for the cloud app range is the exact
        // gateway port on IPv4 127.0.0.1: no broad or IPv6 ::1 allowance and
        // no other port.
        let loopback_accepts: Vec<&str> = rules
            .lines()
            .filter(|line| {
                line.contains("meta skuid 200000-201023")
                    && line.contains("ip daddr 127.0.0.1")
                    && line.trim_end().ends_with(" accept")
            })
            .map(str::trim)
            .collect();
        assert_eq!(loopback_accepts, vec![allow.as_str()], "{rules}");
        assert!(
            !rules.contains(&format!("::1 tcp dport {gateway_port}")),
            "the gateway listens on IPv4 only: {rules}"
        );
        // Non-cloud shapes have no app range and no gateway allowance.
        let multi = ruleset(&multi_policy(), &Storage::default());
        assert!(!multi.contains(&format!("tcp dport {gateway_port}")));
        assert!(!multi.contains("meta skuid 200000-201023"));
    }

    /// Fail-before companion: the multi shape polices the build range only —
    /// no app-range rejects, no SMTP reject, no per-uid allowances. A cloud
    /// guarantee asserted above is absent here by construction.
    #[test]
    fn multi_shape_carries_no_cloud_rules() {
        let rules = ruleset(&multi_policy(), &Storage::default());
        assert!(!rules.contains("200000"), "no app range in multi");
        assert!(
            !rules.contains("dport { 25, 465, 587 }"),
            "no SMTP reject in multi"
        );
        assert!(
            !rules.contains("127.0.0.1 tcp dport"),
            "no own-ports allowance in multi"
        );
    }

    /// Recording applied state is a full assignment: the store's addresses
    /// change length when the store restarts, and a slice copy here once
    /// panicked on the first length change and crash-looped the runner.
    #[test]
    fn recording_applied_state_handles_length_changes() {
        record_applied(&Policy::default(), &Storage::default());
        assert!(applied_storage().addrs.is_empty());
        let storage = Storage {
            addrs: vec!["10.89.0.7".parse().unwrap(), "10.89.0.8".parse().unwrap()],
            port: 9000,
        };
        record_applied(&multi_policy(), &storage);
        assert_eq!(applied_storage(), storage);
        assert_eq!(applied_policy(), multi_policy());
        record_applied(&Policy::default(), &Storage::default());
        assert!(applied_storage().addrs.is_empty());
    }

    /// The platform node's fence is default-deny: DNS, the object store,
    /// the AI upstream and the one runner loopback port stay open, and the
    /// allow for the runner port sorts ahead of the loopback reject. Tenant
    /// fleet ports stay closed: no other loopback accept exists for the
    /// platform uid.
    #[test]
    fn platform_fence_allows_only_dns_store_ai_and_runner_port() {
        let storage = Storage {
            addrs: vec!["10.89.0.7".parse().unwrap()],
            port: 9000,
        };
        let rules = ruleset(&platform_policy(), &storage);
        let uid = crate::config::PLATFORM_UID.to_string();
        for open in [
            format!("meta skuid {uid} meta l4proto {{ tcp, udp }} ct original proto-dst 53 accept"),
            format!("meta skuid {uid} ip daddr {{ 10.89.0.7 }} tcp dport 9000 accept"),
            format!("meta skuid {uid} ip daddr {{ 9.9.9.9 }} tcp dport 443 accept"),
            format!("meta skuid {uid} ip daddr 127.0.0.1 tcp dport 8080 accept"),
        ] {
            assert!(rules.contains(&open), "missing: {open}");
        }
        let runner_allow = rules
            .find("tcp dport 8080 accept")
            .expect("runner-port allow");
        let loopback = rules
            .find(&format!("meta skuid {uid} ip daddr 127.0.0.0/8 reject"))
            .expect("platform loopback reject");
        assert!(
            runner_allow < loopback,
            "runner port sorts before the reject"
        );
        // Exactly one loopback accept for the platform uid: the runner port
        // on IPv4. No tenant fleet port, no IPv6 loopback, nothing else.
        let loopback_accepts: Vec<&str> = rules
            .lines()
            .filter(|line| {
                line.contains(&format!("meta skuid {uid}"))
                    && line.contains("127.0.0.1")
                    && line.trim_end().ends_with(" accept")
            })
            .map(str::trim)
            .collect();
        assert_eq!(
            loopback_accepts,
            vec![format!("meta skuid {uid} ip daddr 127.0.0.1 tcp dport 8080 accept").as_str()],
            "{rules}"
        );
        assert!(
            !rules.contains(&format!("meta skuid {uid} ip6 daddr ::1 tcp dport")),
            "no IPv6 loopback accept for the platform uid: {rules}"
        );
    }

    /// The platform fence closes everything else for its uid: private
    /// ranges, mail submission, and a catch-all default-deny after the last
    /// allow. A tenant fleet's ports (30001 here) match no allow.
    #[test]
    fn platform_fence_rejects_private_mail_and_everything_else() {
        let rules = ruleset(&platform_policy(), &Storage::default());
        let uid = crate::config::PLATFORM_UID.to_string();
        for blocked in [
            format!("meta skuid {uid} ip daddr 127.0.0.0/8 reject"),
            format!("meta skuid {uid} ip6 daddr ::1 reject"),
            format!(
                "meta skuid {uid} ip daddr {{ 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 169.254.0.0/16, 100.64.0.0/10 }} reject"
            ),
            format!("meta skuid {uid} ip6 daddr {{ fc00::/7, fe80::/10 }} reject"),
            format!("meta skuid {uid} tcp dport {{ 25, 465, 587 }} reject"),
            format!("meta skuid {uid} reject"),
        ] {
            assert!(rules.contains(&blocked), "missing: {blocked}");
        }
        let catch_all = rules
            .find(&format!("meta skuid {uid} reject"))
            .expect("catch-all");
        let platform_allows: Vec<usize> = rules
            .match_indices(&format!("meta skuid {uid} "))
            .filter_map(|(at, _)| {
                rules[at..]
                    .find('\n')
                    .map(|end| (at, rules[at..at + end].trim_end()))
            })
            .filter(|(_, line)| line.ends_with(" accept"))
            .map(|(at, _)| at)
            .collect();
        assert!(
            !platform_allows.is_empty() && platform_allows.iter().all(|at| *at < catch_all),
            "default-deny sorts after every platform allow"
        );
        // The tenant's own port still renders for the tenant uid, but no
        // platform-uid line may name it.
        let platform_lines: Vec<&str> = rules
            .lines()
            .filter(|line| line.contains(&format!("meta skuid {uid}")))
            .collect();
        assert!(
            !platform_lines.iter().any(|line| line.contains("30001")),
            "no tenant fleet port opens for the platform uid: {platform_lines:?}"
        );
    }

    /// No AI base URL means no public egress for the platform uid: only
    /// DNS, the store and the runner loopback port render as accepts.
    #[test]
    fn platform_fence_without_ai_has_no_public_allow() {
        let policy = Policy {
            platform: Some(super::PlatformEgress {
                uid: crate::config::PLATFORM_UID,
                runner_port: 8080,
                ai_addrs: Vec::new(),
                ai_port: 0,
            }),
            ..platform_policy()
        };
        let storage = Storage {
            addrs: vec!["10.89.0.7".parse().unwrap()],
            port: 9000,
        };
        let rules = ruleset(&policy, &storage);
        let uid = crate::config::PLATFORM_UID.to_string();
        assert!(
            !rules.contains("9.9.9.9"),
            "no AI host may render without a base URL: {rules}"
        );
        let accepts: Vec<&str> = rules
            .lines()
            .filter(|line| {
                line.contains(&format!("meta skuid {uid}")) && line.trim_end().ends_with(" accept")
            })
            .map(str::trim)
            .collect();
        assert_eq!(
            accepts.len(),
            3,
            "only DNS, the store and the runner port stay open: {accepts:?}"
        );
    }

    /// Tenant own-ports allowances never cover the platform listeners: a
    /// tenant fleet's loopback dials cannot aim at the operator API, even
    /// when the database names a platform port. The filter drops emptied
    /// entries, so no uid keeps a vacuous allow.
    #[test]
    fn tenant_own_ports_never_cover_the_platform_listeners() {
        let filtered = super::without_platform_ports(
            vec![(200_000, vec![30001, 18901, 18902]), (200_001, vec![18902])],
            &[18901, 18902],
        );
        assert_eq!(filtered, vec![(200_000, vec![30001])]);
        let policy = Policy {
            own_ports: filtered,
            ..cloud_policy()
        };
        let rules = ruleset(&policy, &Storage::default());
        for port in [18901u16, 18902] {
            assert!(
                !rules.contains(&port.to_string()),
                "platform port {port} must not render in a tenant allowance: {rules}"
            );
        }
        assert!(
            rules.contains("meta skuid 200000 ip daddr 127.0.0.1 tcp dport { 30001 } accept"),
            "the tenant's own port survives the filter: {rules}"
        );
        assert!(
            !rules.contains("skuid 200001 "),
            "an entry left with only platform ports is dropped: {rules}"
        );
    }

    /// No usable AI base URL means no AI allowance: blank and malformed
    /// values resolve to nothing without touching the network, so the
    /// platform fence renders with no public egress for them.
    #[tokio::test]
    async fn ai_target_is_empty_without_a_usable_url() {
        assert_eq!(super::ai_target("").await, (Vec::new(), 0));
        assert_eq!(super::ai_target("   ").await, (Vec::new(), 0));
        assert_eq!(super::ai_target("not a url").await, (Vec::new(), 0));
        assert_eq!(super::ai_target("https://").await, (Vec::new(), 0));
    }

    /// The full resolve path, offline: literals never touch DNS, so a
    /// loopback literal closes AI egress while a private literal opens
    /// exactly itself with the URL's port.
    #[tokio::test]
    async fn ai_target_honours_literals_without_dns() {
        assert_eq!(
            super::ai_target("http://127.0.0.1:9/").await,
            (Vec::new(), 0)
        );
        assert_eq!(
            super::ai_target("https://10.1.2.3:8443/v1").await,
            (vec!["10.1.2.3".parse().unwrap()], 8443)
        );
    }

    /// A poisoned DNS answer must not punch the platform fence: loopback,
    /// link-local (including the metadata address), unspecified, multicast,
    /// documentation/benchmark/reserved and private ranges all drop for a
    /// hostname upstream, while a public address survives beside them.
    #[test]
    fn ai_filter_drops_poisoned_answers() {
        let poisoned = [
            "127.0.0.1",
            "127.0.0.2",
            "::1",
            "0.0.0.0",
            "::",
            "169.254.169.254",
            "169.254.0.1",
            "fe80::1",
            "224.0.0.1",
            "ff02::1",
            "192.0.2.1",
            "198.51.100.7",
            "203.0.113.7",
            "198.18.0.1",
            "192.0.0.1",
            "240.0.0.1",
            "2001:db8::1",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "100.64.0.1",
            "100.127.255.255",
            "fd00::1",
            "fc00::1",
        ];
        let ips: Vec<IpAddr> = poisoned
            .iter()
            .map(|s| s.parse().expect("fixture"))
            .collect();
        assert!(
            super::filter_ai_addrs(&ips, None).is_empty(),
            "every poisoned answer must drop"
        );
        let public: IpAddr = "9.9.9.9".parse().unwrap();
        let mut mixed = ips.clone();
        mixed.push(public);
        assert_eq!(super::filter_ai_addrs(&mixed, None), vec![public]);
    }

    /// A literal private IP as the configured host is operator intent:
    /// exactly that address stays, while any other private answer and every
    /// always-refused range still drop — and a link-local literal (the
    /// metadata address) drops too.
    #[test]
    fn ai_filter_keeps_a_literal_private_upstream() {
        let intent: IpAddr = "10.1.2.3".parse().unwrap();
        assert_eq!(
            super::filter_ai_addrs(&[intent], Some(intent)),
            vec![intent]
        );
        // Another private answer under the same literal still drops: intent
        // covers exactly the configured address.
        let other: IpAddr = "10.9.9.9".parse().unwrap();
        assert_eq!(
            super::filter_ai_addrs(&[intent, other], Some(intent)),
            vec![intent]
        );
        // Hostname answers to private space always drop, literal or not.
        assert!(super::filter_ai_addrs(&[intent], None).is_empty());
        // Link-local and loopback literals are never intent: the metadata
        // address must not open even when configured literally.
        let meta: IpAddr = "169.254.169.254".parse().unwrap();
        assert!(super::filter_ai_addrs(&[meta], Some(meta)).is_empty());
        let lo: IpAddr = "127.0.0.1".parse().unwrap();
        assert!(super::filter_ai_addrs(&[lo], Some(lo)).is_empty());
        // ULA and CGNAT literals are intent too.
        let ula: IpAddr = "fd00::1".parse().unwrap();
        assert_eq!(super::filter_ai_addrs(&[ula], Some(ula)), vec![ula]);
        let cgnat: IpAddr = "100.64.0.1".parse().unwrap();
        assert_eq!(super::filter_ai_addrs(&[cgnat], Some(cgnat)), vec![cgnat]);
    }
}
