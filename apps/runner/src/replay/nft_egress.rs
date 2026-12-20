//! Per-side host nftables egress fence for Replay fleets (stack spec §7.2).
//!
//! Every Replay side runs in its own cgroup v2 leaf (`crate::fleet::cgroups`). This
//! module owns the kernel-enforced half of the replay fence: one dedicated
//! `inet noite_replay` table (hook `output`, priority `-10`) whose rules are
//! keyed by each active side's cgroup v2 id (`meta cgroup <id>`; the id is
//! the kernfs inode of the leaf directory). Inside a fenced cgroup only
//! loopback, the configured object-store addresses/port and DNS port 53 to
//! the host's configured nameservers are accepted; everything else is
//! dropped. The table is re-rendered atomically for every active side under
//! one process-wide lock, so concurrent replays never clobber each other's
//! rules.
//!
//! This is a mandatory fence: [`install`] and [`verify_side_fence`] fail
//! closed, and the provisioner refuses to boot a side without both. The
//! `CELLO_EGRESS=public` env policy stays as defense in depth, not as the
//! fence.
//!
//! [`verify_side_fence`] forks a probe child, moves it into the side's
//! cgroup leaf itself, and dials a reachable public canary with a bounded
//! timeout. A connection that succeeds condemns the fence and fails
//! provisioning; any setup error is also a refusal, never a pass.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use crate::host::netisolation::Storage;

/// Dedicated table for replay side fences (never shares `inet noite`).
pub const TABLE: &str = "noite_replay";

/// Bounded budget for the from-inside probe child's nonblocking connect poll.
const PROBE_POLL_TIMEOUT: Duration = Duration::from_millis(750);

/// Bounded time the parent waits for the probe child to exit.
const PROBE_WAIT_TIMEOUT: Duration = Duration::from_millis(2_000);

/// Reachable public canary: Cloudflare's public HTTPS listener.
const PROBE_CANARY: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 443);

/// One active side's fence parameters. The object-store addresses/port and
/// DNS nameservers are part of the rendered rules for that cgroup.
#[derive(Clone, Debug, PartialEq, Eq)]
struct FenceTarget {
    storage: Storage,
    nameservers: Vec<IpAddr>,
}

#[derive(Default)]
struct FenceRegistry {
    active: BTreeMap<u64, FenceTarget>,
}

/// Process-wide active side fences, keyed by cgroup v2 id. One lock covers
/// registry mutation plus the atomic nft re-render.
static FENCE_REGISTRY: LazyLock<tokio::sync::Mutex<FenceRegistry>> =
    LazyLock::new(|| tokio::sync::Mutex::new(FenceRegistry::default()));

/// The cgroup v2 id of a leaf: the kernfs inode of its directory, the same
/// value `meta cgroup` matches. Refuses anything that is not a real cgroup v2
/// leaf (`cgroup.procs` absent) or an id of zero.
pub fn cgroup_id(dir: &Path) -> Result<u64, String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if !dir.join("cgroup.procs").is_file() {
            return Err(format!("{} is not a cgroup v2 leaf", dir.display()));
        }
        let meta = std::fs::metadata(dir)
            .map_err(|e| format!("cgroup leaf {} unreadable: {e}", dir.display()))?;
        if !meta.is_dir() {
            return Err(format!("{} is not a cgroup v2 directory", dir.display()));
        }
        let id = meta.ino();
        if id == 0 {
            return Err(format!("cgroup leaf {} has id zero", dir.display()));
        }
        Ok(id)
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Err("cgroup v2 replay fence is unix-only".to_string())
    }
}

/// The host's configured DNS nameservers (`/etc/resolv.conf`), sorted and
/// deduplicated. Unreadable or malformed lines yield an empty list: loopback
/// and store addresses still pass, and DNS is simply not widened to an
/// unconfigured server.
pub fn system_nameservers() -> Vec<IpAddr> {
    std::fs::read_to_string("/etc/resolv.conf")
        .map(|text| parse_resolv_conf(&text))
        .unwrap_or_default()
}

fn parse_resolv_conf(text: &str) -> Vec<IpAddr> {
    let mut out = Vec::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        if parts.next() == Some("nameserver") {
            if let Some(ip) = parts.next().and_then(|raw| raw.parse::<IpAddr>().ok()) {
                out.push(ip);
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Install (or re-render) the replay fence with `cgroup_id` added to the
/// active set. The whole table is replaced in one `nft -f` transaction for
/// every active side under the registry lock. Any failure rolls the registry
/// entry back and returns an error: the caller must not start the side.
pub async fn install(
    cgroup_id: u64,
    storage: &Storage,
    nameservers: &[IpAddr],
) -> Result<(), String> {
    if cgroup_id == 0 {
        return Err("replay fence cgroup id must not be zero".to_string());
    }
    let mut registry = FENCE_REGISTRY.lock().await;
    let previous = registry.active.insert(
        cgroup_id,
        FenceTarget {
            storage: storage.clone(),
            nameservers: nameservers.to_vec(),
        },
    );
    let rules = render_ruleset(&registry.active);
    match crate::host::netisolation::nft_run(&["-f", "-"], Some(&rules)).await {
        Ok(()) => Ok(()),
        Err(error) => {
            match previous {
                Some(previous) => {
                    registry.active.insert(cgroup_id, previous);
                }
                None => {
                    registry.active.remove(&cgroup_id);
                }
            }
            Err(format!("nft replay fence install failed: {error}"))
        }
    }
}

/// Remove a side's cgroup id from the fence and re-render the table for the
/// remaining active sides (or delete the table when none remain). Atomic
/// under the registry lock. Best-effort at teardown; errors are reported to
/// the caller so they can be logged.
pub async fn uninstall(cgroup_id: u64) -> Result<(), String> {
    let mut registry = FENCE_REGISTRY.lock().await;
    if registry.active.remove(&cgroup_id).is_none() {
        return Ok(());
    }
    if registry.active.is_empty() {
        match crate::host::netisolation::nft_run(&["delete", "table", "inet", TABLE], None).await {
            Ok(()) => Ok(()),
            Err(error) if is_missing_table(&error) => Ok(()),
            Err(error) => Err(format!("nft replay fence table delete failed: {error}")),
        }
    } else {
        let rules = render_ruleset(&registry.active);
        match crate::host::netisolation::nft_run(&["-f", "-"], Some(&rules)).await {
            Ok(()) => Ok(()),
            Err(error) => Err(format!("nft replay fence re-render failed: {error}")),
        }
    }
}

/// Delete a stale table left by an earlier runner process and clear the
/// in-process registry. Called once at runner boot; a missing table is fine.
pub async fn reset_on_boot() {
    let mut registry = FENCE_REGISTRY.lock().await;
    registry.active.clear();
    match crate::host::netisolation::nft_run(&["delete", "table", "inet", TABLE], None).await {
        Ok(()) => {}
        Err(error) if is_missing_table(&error) => {}
        Err(error) => {
            tracing::warn!(error = %error, "replay egress table reset failed");
        }
    }
}

fn is_missing_table(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("no such file or directory") || lower.contains("does not exist")
}

/// Render the complete replay table for every active side, sorted by cgroup
/// id for deterministic output. The leading `table` + `delete table` pair
/// makes each `nft -f` reload one atomic transaction, the same pattern the
/// platform-wide `inet noite` table uses.
fn render_ruleset(active: &BTreeMap<u64, FenceTarget>) -> String {
    let mut rules = Vec::new();
    for (id, target) in active {
        rules.push(format!("    meta cgroup {id} ip daddr 127.0.0.0/8 accept"));
        rules.push(format!("    meta cgroup {id} ip6 daddr ::1 accept"));

        let mut addrs = target.storage.addrs.clone();
        addrs.sort();
        addrs.dedup();
        let (v4, v6): (Vec<IpAddr>, Vec<IpAddr>) = addrs.into_iter().partition(IpAddr::is_ipv4);
        if !v4.is_empty() {
            rules.push(format!(
                "    meta cgroup {id} ip daddr {{ {} }} tcp dport {} accept",
                join_ips(&v4),
                target.storage.port
            ));
        }
        if !v6.is_empty() {
            rules.push(format!(
                "    meta cgroup {id} ip6 daddr {{ {} }} tcp dport {} accept",
                join_ips(&v6),
                target.storage.port
            ));
        }

        let mut nameservers = target.nameservers.clone();
        nameservers.sort();
        nameservers.dedup();
        let (dns4, dns6): (Vec<IpAddr>, Vec<IpAddr>) =
            nameservers.into_iter().partition(IpAddr::is_ipv4);
        for (family, addrs) in [("ip", dns4), ("ip6", dns6)] {
            if addrs.is_empty() {
                continue;
            }
            rules.push(format!(
                "    meta cgroup {id} {family} daddr {{ {} }} udp dport 53 accept",
                join_ips(&addrs)
            ));
            rules.push(format!(
                "    meta cgroup {id} {family} daddr {{ {} }} tcp dport 53 accept",
                join_ips(&addrs)
            ));
        }

        rules.push(format!("    meta cgroup {id} drop"));
    }
    format!(
        "table inet {TABLE}\ndelete table inet {TABLE}\ntable inet {TABLE} {{\n  chain output {{\n    type filter hook output priority -10; policy accept;\n{}\n  }}\n}}\n",
        rules.join("\n")
    )
}

fn join_ips(ips: &[IpAddr]) -> String {
    ips.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Verify the fence from inside the side's cgroup: a probe child moves
/// itself into the leaf (`cgroup.procs`), opens a socket there, and dials the
/// public canary with a bounded timeout. Any successful connection, setup
/// failure, signal death or timeout is an error (fail closed); only a clean
/// blocked dial passes.
pub async fn verify_side_fence(cgroup_dir: &Path) -> Result<(), String> {
    verify_cgroup_egress_blocked(cgroup_dir, PROBE_CANARY, PROBE_POLL_TIMEOUT).await
}

/// Testable core of [`verify_side_fence`]: the child's exit code carries the
/// verdict (`0` blocked, `3` connected, any other code fail-closed).
pub(crate) async fn verify_cgroup_egress_blocked(
    cgroup_dir: &Path,
    canary: SocketAddr,
    poll_timeout: Duration,
) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::process::CommandExt as _;

        let SocketAddr::V4(canary_v4) = canary else {
            return Err("replay fence canary must be IPv4".to_string());
        };
        let procs_path = cgroup_dir.join("cgroup.procs");
        let procs_c = std::ffi::CString::new(procs_path.as_os_str().as_bytes())
            .map_err(|_| "cgroup.procs path contains NUL".to_string())?;
        let port_be = canary_v4.port().to_be();
        let ip_be = u32::from_ne_bytes(canary_v4.ip().octets());
        let poll_ms = i32::try_from(poll_timeout.as_millis()).unwrap_or(i32::MAX);

        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.arg("-c").arg("exit 97").kill_on_drop(true);
        // SAFETY: `pre_exec` runs between fork and exec in the child and
        // calls only raw libc syscalls with preallocated buffers (no
        // allocation, no locks). `_exit` never returns, so exec is never
        // reached; failures surface through the exit code.
        unsafe {
            cmd.as_std_mut().pre_exec(move || {
                // 1. Place this probe process in the side's cgroup leaf.
                let pid = libc::getpid();
                let fd = libc::open(procs_c.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
                if fd < 0 {
                    libc::_exit(4);
                }
                let mut buf = [0u8; 32];
                let mut n = 0usize;
                let mut v = pid.max(0) as u64;
                let mut tmp = [0u8; 24];
                let mut t = 0usize;
                if v == 0 {
                    buf[0] = b'0';
                    n = 1;
                } else {
                    while v > 0 {
                        tmp[t] = b'0' + (v % 10) as u8;
                        v /= 10;
                        t += 1;
                    }
                    while t > 0 {
                        t -= 1;
                        buf[n] = tmp[t];
                        n += 1;
                    }
                }
                let mut off = 0usize;
                while off < n {
                    let written =
                        libc::write(fd, buf[off..].as_ptr() as *const libc::c_void, n - off);
                    if written <= 0 {
                        libc::close(fd);
                        libc::_exit(4);
                    }
                    off += written as usize;
                }
                libc::close(fd);

                // 2. Dial the canary with a nonblocking socket and bounded poll.
                let sfd = libc::socket(
                    libc::AF_INET,
                    libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                    0,
                );
                if sfd < 0 {
                    libc::_exit(4);
                }
                let mut addr: libc::sockaddr_in = std::mem::zeroed();
                addr.sin_family = libc::AF_INET as libc::sa_family_t;
                addr.sin_port = port_be;
                addr.sin_addr = libc::in_addr { s_addr: ip_be };
                let rc = libc::connect(
                    sfd,
                    &addr as *const libc::sockaddr_in as *const libc::sockaddr,
                    std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
                );
                if rc == 0 {
                    libc::close(sfd);
                    libc::_exit(3);
                }
                let err = std::io::Error::last_os_error()
                    .raw_os_error()
                    .unwrap_or_default();
                if err != libc::EINPROGRESS {
                    // An immediate error is not proof of a fenced dial (it can
                    // also be a host/network failure): refuse verification.
                    libc::close(sfd);
                    libc::_exit(4);
                }
                let mut pfd = libc::pollfd {
                    fd: sfd,
                    events: libc::POLLOUT,
                    revents: 0,
                };
                let ready = loop {
                    let pr = libc::poll(&mut pfd, 1, poll_ms);
                    if pr < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
                    {
                        continue;
                    }
                    break pr;
                };
                if ready < 0 {
                    // poll itself failed: not positive evidence of a fence.
                    libc::close(sfd);
                    libc::_exit(4);
                }
                if ready == 0 {
                    // Timed out: the SYN was dropped by the fence.
                    libc::close(sfd);
                    libc::_exit(0);
                }
                let mut so_error: libc::c_int = 0;
                let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
                let got = libc::getsockopt(
                    sfd,
                    libc::SOL_SOCKET,
                    libc::SO_ERROR,
                    &mut so_error as *mut libc::c_int as *mut libc::c_void,
                    &mut len,
                );
                libc::close(sfd);
                if got != 0 {
                    libc::_exit(4);
                }
                if so_error == 0 {
                    libc::_exit(3);
                }
                // A failed connect (e.g. ECONNREFUSED) is not proof the fence
                // dropped the SYN: fail closed instead of accepting it.
                libc::_exit(4);
                #[allow(unreachable_code)]
                Ok(())
            });
        }
        let mut child = cmd.spawn().map_err(|e| format!("spawn fence probe: {e}"))?;
        let wait_budget = poll_timeout.saturating_add(Duration::from_millis(500));
        match tokio::time::timeout(wait_budget.max(PROBE_WAIT_TIMEOUT), child.wait()).await {
            Ok(Ok(status)) => classify_probe_status(status.code()),
            Ok(Err(error)) => Err(format!("wait fence probe: {error}")),
            Err(_) => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                Err("egress fence probe timed out".to_string())
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (cgroup_dir, canary, poll_timeout);
        Err("egress fence probe is unix-only".to_string())
    }
}

fn classify_probe_status(code: Option<i32>) -> Result<(), String> {
    match code {
        Some(0) => Ok(()),
        Some(3) => Err(
            "outbound dial from the side cgroup connected: replay egress fence is not blocking egress"
                .to_string(),
        ),
        Some(other) => Err(format!("egress fence probe failed with exit code {other}")),
        None => Err("egress fence probe was killed by a signal".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(storage: Storage, nameservers: &[&str]) -> FenceTarget {
        FenceTarget {
            storage,
            nameservers: nameservers.iter().map(|raw| raw.parse().unwrap()).collect(),
        }
    }

    #[test]
    fn ruleset_fences_loopback_store_and_dns_then_drops() {
        let mut active = BTreeMap::new();
        active.insert(
            4242,
            target(
                Storage {
                    addrs: vec![
                        "10.0.0.7".parse().unwrap(),
                        "fd00::7".parse().unwrap(),
                        "10.0.0.7".parse().unwrap(),
                    ],
                    port: 9000,
                },
                &["9.9.9.9", "fd00::53", "9.9.9.9"],
            ),
        );
        let rules = render_ruleset(&active);
        assert!(rules.starts_with(
            "table inet noite_replay\ndelete table inet noite_replay\ntable inet noite_replay {\n  chain output {\n    type filter hook output priority -10; policy accept;\n"
        ));
        assert!(rules.contains("meta cgroup 4242 ip daddr 127.0.0.0/8 accept"));
        assert!(rules.contains("meta cgroup 4242 ip6 daddr ::1 accept"));
        assert!(rules.contains("meta cgroup 4242 ip daddr { 10.0.0.7 } tcp dport 9000 accept"));
        assert!(rules.contains("meta cgroup 4242 ip6 daddr { fd00::7 } tcp dport 9000 accept"));
        assert!(rules.contains("meta cgroup 4242 ip daddr { 9.9.9.9 } udp dport 53 accept"));
        assert!(rules.contains("meta cgroup 4242 ip6 daddr { fd00::53 } tcp dport 53 accept"));
        assert!(rules.ends_with("    meta cgroup 4242 drop\n  }\n}\n"));
        // The broad drop comes after every allow for the cgroup.
        let drop_at = rules.find("meta cgroup 4242 drop").unwrap();
        let loopback_at = rules.find("ip daddr 127.0.0.0/8 accept").unwrap();
        let store_at = rules.find("tcp dport 9000 accept").unwrap();
        assert!(loopback_at < store_at && store_at < drop_at);
    }

    #[test]
    fn ruleset_renders_every_active_cgroup_and_survives_removal() {
        let mut active = BTreeMap::new();
        active.insert(
            100,
            target(
                Storage {
                    addrs: vec!["10.0.0.5".parse().unwrap()],
                    port: 9000,
                },
                &["1.1.1.1"],
            ),
        );
        active.insert(
            200,
            target(
                Storage {
                    addrs: vec!["10.0.0.6".parse().unwrap()],
                    port: 9443,
                },
                &[],
            ),
        );
        let both = render_ruleset(&active);
        assert!(both.contains("meta cgroup 100 ip daddr 127.0.0.0/8 accept"));
        assert!(both.contains("meta cgroup 200 ip daddr 127.0.0.0/8 accept"));
        assert!(both.contains("meta cgroup 100 ip daddr { 10.0.0.5 } tcp dport 9000 accept"));
        assert!(both.contains("meta cgroup 200 ip daddr { 10.0.0.6 } tcp dport 9443 accept"));
        assert!(both.contains("meta cgroup 100 ip daddr { 1.1.1.1 } udp dport 53 accept"));
        assert!(!both.contains("meta cgroup 200 ip daddr { 1.1.1.1 }"));
        // Deterministic order: lower cgroup id first.
        assert!(
            both.find("meta cgroup 100 drop").unwrap() < both.find("meta cgroup 200 drop").unwrap()
        );

        active.remove(&100);
        let remaining = render_ruleset(&active);
        assert!(!remaining.contains("meta cgroup 100"));
        assert!(remaining.contains("meta cgroup 200 drop"));
    }

    #[test]
    fn ruleset_without_nameservers_has_no_dns_allow() {
        let mut active = BTreeMap::new();
        active.insert(
            7,
            target(
                Storage {
                    addrs: Vec::new(),
                    port: 9000,
                },
                &[],
            ),
        );
        let rules = render_ruleset(&active);
        assert!(!rules.contains("dport 53"));
        assert!(rules.contains("meta cgroup 7 ip daddr 127.0.0.0/8 accept"));
        assert!(rules.contains("meta cgroup 7 drop"));
    }

    #[test]
    fn resolv_conf_parsing_takes_only_nameserver_addresses() {
        let parsed = parse_resolv_conf(
            "search lan\nnameserver 10.0.0.2\nnameserver ::1\nnameserver not-an-ip\n# nameserver 8.8.8.8\nnameserver 10.0.0.2\n",
        );
        assert_eq!(
            parsed,
            vec![
                "10.0.0.2".parse::<IpAddr>().unwrap(),
                "::1".parse::<IpAddr>().unwrap()
            ]
        );
    }

    #[test]
    fn probe_status_classification_fails_closed() {
        assert!(classify_probe_status(Some(0)).is_ok());
        let connected = classify_probe_status(Some(3)).expect_err("connected must fail");
        assert!(connected.contains("connected"), "got {connected}");
        assert!(classify_probe_status(Some(4)).is_err());
        assert!(classify_probe_status(Some(97)).is_err());
        assert!(classify_probe_status(None).is_err());
    }

    #[tokio::test]
    async fn probe_verification_refuses_a_failed_connect() {
        let dir = std::env::temp_dir().join(format!(
            "noite-replay-failed-connect-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("probe dir");
        std::fs::write(dir.join("cgroup.procs"), b"").expect("writable cgroup.procs");
        let canary = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1);
        let error = verify_cgroup_egress_blocked(&dir, canary, Duration::from_millis(250))
            .await
            .expect_err("a refused/unreachable canary must not prove the fence");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            error.contains("exit code 4"),
            "failed connect must fail closed, got {error}"
        );
    }

    #[tokio::test]
    async fn probe_verification_fails_closed_without_a_cgroup_leaf() {
        let missing = std::env::temp_dir().join(format!(
            "noite-replay-missing-cgroup-{}",
            std::process::id()
        ));
        let error = verify_cgroup_egress_blocked(&missing, PROBE_CANARY, Duration::from_millis(50))
            .await
            .expect_err("a probe that cannot enter the cgroup must refuse");
        assert!(
            error.contains("exit code 4"),
            "missing cgroup leaf must surface as probe failure, got {error}"
        );
    }
}
