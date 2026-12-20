//! Cloudflare Tunnel ingress (stack spec §5.1).
//!
//! Outbound `cloudflared` supervised alongside the runner through the
//! existing platform-child supervisor (`crate::fleet::children::Supervised`, the
//! same backoff/SIGTERM-then-SIGKILL lifecycle as Caddy). No public inbound
//! ports are required at the origin: the tunnel is a dumb outbound pipe to
//! a loopback-only edge listener, and every routing, TLS-ask and grant
//! decision stays in Caddy and the runner exactly as in direct mode.
//!
//! Separation of the three planes (nothing here changes the other two):
//! * Tunnel edge — plaintext HTTP on [`TUNNEL_EDGE_BIND`] (loopback only).
//!   The tunnel forwards visitor traffic here; Caddy answers with the same
//!   route table as direct mode (TLS is terminated by Cloudflare, so this
//!   listener never does on-demand TLS itself).
//! * Direct Caddy HTTPS — the existing `:80`/`:443` sites from
//!   `crate::edge::caddy::static_caddyfile`. Untouched; used when
//!   `NOITE_INGRESS` is not `tunnel`.
//! * Tailscale — an independent tailnet listener, wired separately. The
//!   [`PublicApiMode::TailscaleOnly`] default keeps `/api/v1/*`, `/api/v1/mcp`,
//!   Git and the `id` host off the public tunnel even when the tunnel is up
//!   (enforced by the Caddy render, which 404s the `api`/`git`/`id` routes on the tunnel
//!   listener; `grants` lifts that guard).
//!
//! Trust boundaries this module enforces (fail closed, never fail open):
//! * No default secret: the tunnel runs only with operator-provided
//!   credentials (a token file or a credentials file minted in the
//!   operator's own Cloudflare account). Enabled-but-uncredentialed is a
//!   boot error, never an unauthenticated run.
//! * Secrets never enter argv or logs: the token travels in the child's
//!   `TUNNEL_TOKEN` environment, never in `--token`; `Debug` redacts it.
//! * No management surface is forwarded: the generated ingress file (only
//!   used in credentials-file mode — token mode takes its service URLs from
//!   the operator's Cloudflare dashboard, which the runner cannot audit)
//!   maps every public hostname to the loopback edge only. The admin
//!   socket, RustFS, the container engine socket and Caddy's admin `:2019`
//!   are never tunnel targets (see the token-mode warnings in
//!   `docs/reference/environment-variables.mdx#tunnel`).
//! * Unknown `NOITE_TUNNEL_PUBLIC_API` is a boot error: the module refuses
//!   to guess how much API to expose publicly.
//! * DNS and Cloudflare-account management are explicitly out of scope: this
//!   module never calls the Cloudflare API, never registers hostnames and
//!   never provisions tunnels. Hostname registration stays the operator's
//!   manual action in their own zone/dashboard; Caddy's Host allowlist and
//!   the runner's grant checks still refuse anything unconfigured.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::fleet::children::Supervised;

/// Default loopback edge listener the tunnel forwards to. Plain HTTP on
/// purpose: Cloudflare terminates visitor TLS, exactly like the
/// behind-proxy `:80` site. Fixed (not derived from app rows) so the tunnel
/// target can never be steered at a tenant-chosen address; an override via
/// `NOITE_TUNNEL_EDGE_UPSTREAM` must still be loopback (see [`parse_edge_bind`]).
pub const TUNNEL_EDGE_BIND: &str = "127.0.0.1:8091";

/// The one tunnel edge address: the Caddy listener (`crate::edge::caddy` renders
/// its site `bind` and scoped `servers` block from this) and the cloudflared
/// target (`TunnelConfig::edge_upstream`) share the parse below, so the two
/// can never diverge — a `NOITE_TUNNEL_EDGE_UPSTREAM` the Caddy render does
/// not bind is a boot error, never a tunnel forwarding into the void.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EdgeBind {
    /// Unbracketed host for Caddy's `bind` directive (`127.0.0.1`, `::1`).
    /// `localhost` canonicalizes to `127.0.0.1` so the address compares
    /// equal without a DNS lookup.
    pub host: String,
    pub port: u16,
}

impl EdgeBind {
    /// `host:port` authority (`[::1]:8091` for v6): the `servers` block
    /// address and the cloudflared target share this one string.
    pub fn authority(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// URL form of [`EdgeBind::authority`] for cloudflared `service` entries.
    pub fn url(&self) -> String {
        format!("http://{}", self.authority())
    }
}

/// Parse `NOITE_TUNNEL_EDGE_UPSTREAM` (or its absence) into the canonical
/// edge bind. Accepts a bare `ip:port` authority or an `http(s)://` URL
/// with an optional path; anything non-loopback — or without an explicit
/// port — is an error, since the tunnel target must be exactly what Caddy
/// binds.
pub fn parse_edge_bind(raw: Option<&str>) -> Result<EdgeBind, String> {
    let raw = raw
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or(TUNNEL_EDGE_BIND);
    if !is_loopback_authority(raw) {
        return Err(format!(
            "NOITE_TUNNEL_EDGE_UPSTREAM={raw:?} must stay loopback (e.g. {TUNNEL_EDGE_BIND})"
        ));
    }
    let mut rest = raw.trim();
    if let Some((_, after)) = rest.rsplit_once("://") {
        rest = after;
    }
    rest = rest.split(['/', '?']).next().unwrap_or(rest);
    let (host, port) = if let Some(stripped) = rest.strip_prefix('[') {
        let (host, port) = stripped.rsplit_once("]:").ok_or_else(|| {
            format!(
                "NOITE_TUNNEL_EDGE_UPSTREAM={raw:?} must be [ip]:port (e.g. {TUNNEL_EDGE_BIND})"
            )
        })?;
        (host.to_string(), port)
    } else if rest.matches(':').count() > 1 {
        return Err(format!(
            "NOITE_TUNNEL_EDGE_UPSTREAM={raw:?} must be [ip]:port for IPv6 (e.g. [::1]:8091)"
        ));
    } else {
        let (host, port) = rest.rsplit_once(':').ok_or_else(|| {
            format!(
                "NOITE_TUNNEL_EDGE_UPSTREAM={raw:?} needs an explicit port (e.g. {TUNNEL_EDGE_BIND})"
            )
        })?;
        (host.to_string(), port)
    };
    let port: u16 = port.parse().map_err(|_| {
        format!(
            "NOITE_TUNNEL_EDGE_UPSTREAM={raw:?} needs an explicit port (e.g. {TUNNEL_EDGE_BIND})"
        )
    })?;
    if port == 0 {
        return Err(format!(
            "NOITE_TUNNEL_EDGE_UPSTREAM={raw:?} needs an explicit port (e.g. {TUNNEL_EDGE_BIND})"
        ));
    }
    if host.eq_ignore_ascii_case("localhost") {
        return Ok(EdgeBind {
            host: "127.0.0.1".to_string(),
            port,
        });
    }
    let host = host.trim_matches(['[', ']']).to_string();
    if host
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
    {
        Ok(EdgeBind { host, port })
    } else {
        Err(format!(
            "NOITE_TUNNEL_EDGE_UPSTREAM={raw:?} must stay loopback (e.g. {TUNNEL_EDGE_BIND})"
        ))
    }
}

const TUNNEL_BIN_DEFAULT: &str = "cloudflared";

/// Go heap soft limit for `cloudflared` when the operator has not set
/// `GOMEMLIMIT`: the tunnel client's steady heap sits well below this; capping
/// it keeps a small install's edge within its container budget.
const TUNNEL_GOMEMLIMIT: &str = "128MiB";

/// How much of the runner API the public tunnel may carry. Fail closed: an
/// unknown value is an error, and the default (unset) is the least
/// exposure, not the most.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicApiMode {
    /// `/api/v1/*`, `/api/v1/mcp`, Git and the `id` host stay off the tunnel; API/MCP/Git/ID are
    /// reached over Tailscale (or not at all). The tunnel carries tenant
    /// sites and the signed GitHub webhook receiver only. Default.
    TailscaleOnly,
    /// Authenticated API/MCP/Git routes are reachable through the tunnel;
    /// every route still enforces its own runner grant (anonymous hits get
    /// 401 and the preview-auth redirect, never data).
    GrantsViaTunnel,
}

impl PublicApiMode {
    pub(crate) fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_lowercase().as_str() {
            "tailscale-only" | "tailscale" | "private" => Ok(Self::TailscaleOnly),
            "grants" | "tunnel" | "authenticated" => Ok(Self::GrantsViaTunnel),
            other => Err(format!(
                "NOITE_TUNNEL_PUBLIC_API={other:?}: expected `tailscale-only` or `grants`"
            )),
        }
    }
}

/// Operator-provided tunnel credentials. Both shapes are minted in the
/// operator's own Cloudflare account; this module never creates them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TunnelCredentials {
    /// Contents of `NOITE_TUNNEL_TOKEN_FILE`: a file holding the tunnel
    /// token. The token travels to `cloudflared` in `TUNNEL_TOKEN`, never
    /// in argv.
    TokenFile(PathBuf),
    /// `NOITE_TUNNEL_ID` plus `NOITE_TUNNEL_CREDENTIALS_FILE` (the
    /// `<tunnel-id>.json` from `cloudflared tunnel create`). Paths appear
    /// in argv; file contents never do.
    CredentialsFile {
        tunnel_id: String,
        credentials_file: PathBuf,
    },
}

/// Validated tunnel configuration. Build with [`TunnelConfig::from_env`];
/// `Ok(None)` means the tunnel is not enabled (any `NOITE_INGRESS` other
/// than `tunnel`, or unset), so existing installs are unaffected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TunnelConfig {
    /// Loopback authority `cloudflared` forwards to, as the canonical
    /// [`EdgeBind::authority`]. Always loopback; defaults to
    /// [`TUNNEL_EDGE_BIND`]. Parsed by [`parse_edge_bind`], the same parse
    /// `crate::edge::caddy` renders its listener from, so the tunnel target and the
    /// Caddy bind cannot diverge.
    pub edge_upstream: String,
    pub credentials: TunnelCredentials,
    pub cloudflared_bin: String,
    /// Directory for the generated ingress file (credentials-file mode).
    /// Token mode needs none (hostnames attach in the operator's
    /// dashboard); the field is then unused.
    pub config_dir: PathBuf,
    /// Metrics bind for `cloudflared --metrics`. Always passed (unset
    /// defaults to `127.0.0.1:0`, an ephemeral loopback port outside the
    /// fleet range): without the flag the release binary binds the first
    /// free port of `localhost:20241`–`20245`, inside `NOITE_FLEET_PORTS`,
    /// and serves `/debug/pprof/*`, `/diag/*` and `/config` there. Never a
    /// public listener.
    pub metrics_bind: String,
    pub public_api: PublicApiMode,
}

/// Whether `NOITE_INGRESS` enables the tunnel. Anything unrecognised is an
/// error (fail closed); unset or anything else leaves direct mode alone.
/// `Config::from_env` reads this as off on error: the boot still runs
/// [`TunnelConfig::from_env`], which refuses the unknown value before
/// serving, so an operator typo cannot silently run direct. `external`
/// (stack spec §4.1) is a valid non-tunnel mode: the edge listens on
/// loopback only and no `cloudflared` is supervised.
pub(crate) fn ingress_enabled(raw: Option<&str>) -> Result<bool, String> {
    match raw {
        None => Ok(false),
        Some(v) if v.trim().is_empty() => Ok(false),
        Some(v) => match v.trim().to_lowercase().as_str() {
            "tunnel" | "cloudflare" | "cloudflared" => Ok(true),
            "direct" | "caddy" | "off" | "none" | "external" => Ok(false),
            other => Err(format!(
                "NOITE_INGRESS={other:?}: expected `tunnel`, `direct`, `external` or `off`"
            )),
        },
    }
}

/// Whether `NOITE_INGRESS` is `external` (stack spec §4.1): the edge serves
/// loopback only, no `cloudflared` is supervised, and no platform API host
/// is routed publicly. Unknown values are refused here too, so a typo
/// cannot silently run a public edge.
pub(crate) fn external_ingress(raw: Option<&str>) -> Result<bool, String> {
    match raw {
        None => Ok(false),
        Some(v) if v.trim().is_empty() => Ok(false),
        Some(v) => match v.trim().to_lowercase().as_str() {
            "external" => Ok(true),
            "tunnel" | "cloudflare" | "cloudflared" | "direct" | "caddy" | "off" | "none" => {
                Ok(false)
            }
            other => Err(format!(
                "NOITE_INGRESS={other:?}: expected `tunnel`, `direct`, `external` or `off`"
            )),
        },
    }
}

/// Loopback authorities only: `127/8`, `::1`, or `localhost` (with optional
/// port). Everything else — including other RFC 1918 hosts — is refused so
/// the edge target and the metrics bind can never be steered off-box.
fn is_loopback_authority(raw: &str) -> bool {
    let host = raw
        .trim()
        .rsplit_once("://")
        .map_or(raw.trim(), |(_, rest)| rest);
    let host = host.split('/').next().unwrap_or(host);
    // Strip one bracket pair for v6 literals; reject a port on bare v6
    // (ambiguous) rather than guessing.
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.rsplit_once("]:"))
        .map_or_else(|| host.split(':').next().unwrap_or(host), |(h, _)| h);
    let host = host.trim_matches(['[', ']']);
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return ip.is_loopback();
    }
    // `127.0.0.1:8091` lost its port above only for single-colon hosts; a
    // dotted host that still carries `:port` falls here — strip and recheck.
    if let Some((h, _)) = host.rsplit_once(':') {
        if let Ok(ip) = h.parse::<std::net::IpAddr>() {
            return ip.is_loopback();
        }
    }
    false
}

/// Default `--metrics` bind: an ephemeral loopback port, outside any fleet
/// range. `127.0.0.1` (not `localhost`) so cloudflared binds the requested
/// port instead of its fixed `localhost:20241`–`20245` fallback list.
const TUNNEL_METRICS_DEFAULT: &str = "127.0.0.1:0";

/// Port of a loopback `ip:port` / `[v6]:port` authority. The bind passed the
/// loopback check already; this only extracts the explicit port one was
/// required to carry.
fn metrics_port(bind: &str) -> Result<u16, String> {
    let rest = bind
        .trim()
        .rsplit_once("://")
        .map_or(bind.trim(), |(_, r)| r);
    let rest = rest.split(['/', '?']).next().unwrap_or(rest);
    let port = if let Some(stripped) = rest.strip_prefix('[') {
        stripped.rsplit_once("]:").map(|(_, p)| p).unwrap_or("")
    } else {
        rest.rsplit_once(':').map(|(_, p)| p).unwrap_or("")
    };
    port.parse::<u16>().map_err(|_| {
        format!("NOITE_TUNNEL_METRICS={bind:?} needs an explicit port (e.g. 127.0.0.1:0)")
    })
}

/// Fleet port range from the same map (`NOITE_FLEET_PORTS`, default
/// `20000-29999`; mirrors `config::parse_fleet_ports`). A metrics bind
/// inside it would steal a fleet's port on boot.
fn fleet_ports(env: &HashMap<String, String>) -> (u16, u16) {
    const DEFAULT: (u16, u16) = (20000, 29999);
    let raw = read_env(env, "NOITE_FLEET_PORTS");
    let Some(raw) = raw else { return DEFAULT };
    let Some((lo, hi)) = raw.split_once('-').and_then(|(a, b)| {
        let (Ok(lo), Ok(hi)) = (a.trim().parse::<u16>(), b.trim().parse::<u16>()) else {
            return None;
        };
        (lo != 0 && hi > lo).then_some((lo, hi))
    }) else {
        return DEFAULT;
    };
    (lo, hi)
}

/// Credential files (token or tunnel credentials) must not be
/// group- or other-readable: tenant builds run as per-app uids in the same
/// filesystem, isolated only by Unix permissions. Mount mode `0600` owned by
/// root, or place the file under `/data` (which the runner hardens).
fn refuse_group_or_other_readable(path: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path)
        .map_err(|e| anyhow::anyhow!("tunnel credential file {} unreadable: {e}", path.display()))?
        .permissions()
        .mode();
    if mode & 0o077 != 0 {
        anyhow::bail!(
            "tunnel credential file {} is group- or other-readable (mode {:o}): chmod 0600 or move it under /data",
            path.display(),
            mode & 0o777
        );
    }
    Ok(())
}
fn read_env(env: &HashMap<String, String>, key: &str) -> Option<String> {
    env.get(key).and_then(|v| {
        if v.trim().is_empty() {
            None
        } else {
            Some(v.trim().to_string())
        }
    })
}

impl TunnelConfig {
    /// Read tunnel intent from the environment. Pure over the given map so
    /// tests (and the parent's staged precommit) exercise it without
    /// touching the process env; the parent passes the real env at boot.
    pub fn from_map(env: &HashMap<String, String>) -> Result<Option<Self>, String> {
        if !ingress_enabled(env.get("NOITE_INGRESS").map(String::as_str))? {
            return Ok(None);
        }
        let token_file = read_env(env, "NOITE_TUNNEL_TOKEN_FILE");
        let tunnel_id = read_env(env, "NOITE_TUNNEL_ID");
        let credentials_file = read_env(env, "NOITE_TUNNEL_CREDENTIALS_FILE");
        let credentials = match (token_file, tunnel_id, credentials_file) {
            (Some(token), None, None) => TunnelCredentials::TokenFile(PathBuf::from(token)),
            (None, Some(id), Some(cf)) => TunnelCredentials::CredentialsFile {
                tunnel_id: id,
                credentials_file: PathBuf::from(cf),
            },
            (Some(_), _, _) => {
                return Err(
                    "NOITE_TUNNEL_TOKEN_FILE is exclusive with NOITE_TUNNEL_ID/NOITE_TUNNEL_CREDENTIALS_FILE: set exactly one credential shape".to_string(),
                );
            }
            _ => {
                return Err(
                    "NOITE_INGRESS=tunnel needs credentials: NOITE_TUNNEL_TOKEN_FILE or (NOITE_TUNNEL_ID + NOITE_TUNNEL_CREDENTIALS_FILE)".to_string(),
                );
            }
        };
        let edge_upstream =
            parse_edge_bind(read_env(env, "NOITE_TUNNEL_EDGE_UPSTREAM").as_deref())?.authority();
        let metrics_bind = match read_env(env, "NOITE_TUNNEL_METRICS") {
            None => TUNNEL_METRICS_DEFAULT.to_string(),
            Some(bind) => {
                if !is_loopback_authority(&bind) {
                    return Err(format!(
                        "NOITE_TUNNEL_METRICS={bind:?} must stay loopback (e.g. 127.0.0.1:0)"
                    ));
                }
                let port = metrics_port(&bind)?;
                let (lo, hi) = fleet_ports(env);
                if port != 0 && (lo..=hi).contains(&port) {
                    return Err(format!(
                        "NOITE_TUNNEL_METRICS={bind:?} is inside NOITE_FLEET_PORTS ({lo}-{hi}): pick a port outside the fleet range"
                    ));
                }
                bind
            }
        };
        let public_api = match read_env(env, "NOITE_TUNNEL_PUBLIC_API") {
            None => PublicApiMode::TailscaleOnly,
            Some(raw) => PublicApiMode::parse(&raw)?,
        };
        Ok(Some(Self {
            edge_upstream,
            credentials,
            cloudflared_bin: read_env(env, "NOITE_TUNNEL_BIN")
                .unwrap_or_else(|| TUNNEL_BIN_DEFAULT.to_string()),
            config_dir: read_env(env, "NOITE_TUNNEL_CONFIG_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/data/run/cloudflared")),
            metrics_bind,
            public_api,
        }))
    }

    /// [`from_map`](Self::from_map) over the live process environment.
    pub fn from_env() -> Result<Option<Self>, String> {
        Self::from_map(&std::env::vars().collect())
    }

    /// Redacted one-liner for boot logs and `/ready`-style status: tunnel
    /// id (non-secret routing handle), edge target, exposure — never token
    /// or file contents.
    pub fn describe(&self) -> String {
        let cred = match &self.credentials {
            TunnelCredentials::TokenFile(_) => "token-file".to_string(),
            TunnelCredentials::CredentialsFile { tunnel_id, .. } => {
                format!("tunnel {}", tunnel_id)
            }
        };
        format!(
            "tunnel {cred} -> {} ({:?})",
            self.edge_upstream, self.public_api
        )
    }
}

/// Render the credentials-file-mode ingress: the single catch-all rule
/// forwards every public hostname to the loopback edge. `cloudflared`
/// rejects anything but exactly one catch-all, and it must be last
/// (ingress.go `ruleShouldNotBeCatchAllError`), so there is no trailing
/// `http_status:404` rule after it. Hostname registration itself stays the
/// operator's dashboard action — this file only pins where admitted traffic
/// may go.
///
/// Token mode needs no file (hostnames attach in the operator's dashboard
/// and land on the same loopback edge); Caddy's Host allowlist plus runner
/// grants still refuse anything unconfigured.
pub fn ingress_yaml(edge_url: &str) -> String {
    format!(
        "# Managed by the noite runner (NOITE_INGRESS=tunnel). Do not edit:\n\
         # every hostname below forwards to the loopback edge only.\n\
         ingress:\n\
         - service: {edge_url}\n"
    )
}

/// Write the generated ingress file for credentials-file mode. Returns the
/// file path for `--config`. The upstream is canonicalized through
/// [`parse_edge_bind`], so the file always carries the same loopback URL the
/// Caddy edge listener binds — a value Caddy would not bind fails here
/// instead of writing an ingress that forwards into the void.
pub async fn write_ingress_file(dir: &Path, edge_upstream: &str) -> anyhow::Result<PathBuf> {
    let edge_url = parse_edge_bind(Some(edge_upstream))
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .url();
    tokio::fs::create_dir_all(dir).await?;
    let path = dir.join("noite-tunnel.yaml");
    let body = ingress_yaml(&edge_url);
    // `cloudflared` rewrites nothing here; skip the write when unchanged so
    // a restart does not flap the child.
    let same = tokio::fs::read_to_string(&path)
        .await
        .is_ok_and(|prev| prev == body);
    if !same {
        tokio::fs::write(&path, body).await?;
    }
    Ok(path)
}

/// Read the token file into memory. Called once at spawn (not baked into a
/// default), so a missing/unreadable file fails the boot loudly instead of
/// starting an unauthenticated child. Group- or other-readable files are
/// refused: tenant builds share the filesystem, isolated only by Unix
/// permissions.
fn read_token_file(path: &Path) -> anyhow::Result<String> {
    refuse_group_or_other_readable(path)?;
    let raw = std::fs::read_to_string(path)?;
    let token = raw.trim().to_string();
    if token.is_empty() {
        anyhow::bail!("tunnel token file {} is empty", path.display());
    }
    Ok(token)
}

/// Resolved spawn plan: every fallible step (token file read, ingress path
/// presence) is settled before the supervisor owns the child, so respawns
/// after a crash never re-read secrets and never fail halfway.
struct SpawnPlan {
    bin: String,
    metrics_bind: String,
    credentials: TunnelCredentials,
    ingress_path: Option<PathBuf>,
    token: Option<String>,
}

fn plan(cfg: &TunnelConfig, ingress_path: Option<&Path>) -> anyhow::Result<SpawnPlan> {
    let token = match &cfg.credentials {
        TunnelCredentials::TokenFile(path) => Some(read_token_file(path)?),
        TunnelCredentials::CredentialsFile {
            credentials_file, ..
        } => {
            refuse_group_or_other_readable(credentials_file)?;
            None
        }
    };
    if matches!(cfg.credentials, TunnelCredentials::CredentialsFile { .. })
        && ingress_path.is_none()
    {
        anyhow::bail!(
            "credentials-file mode needs a generated ingress --config (see write_ingress_file)"
        );
    }
    Ok(SpawnPlan {
        bin: cfg.cloudflared_bin.clone(),
        metrics_bind: cfg.metrics_bind.clone(),
        credentials: cfg.credentials.clone(),
        ingress_path: ingress_path.map(Path::to_path_buf),
        token,
    })
}

/// Render the child command from a resolved plan. Infallible by
/// construction: secrets are already in hand, paths already validated.
fn command_of(plan: &SpawnPlan) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(&plan.bin);
    cmd.args(["tunnel", "--no-autoupdate"]);
    // Unless the operator set one, cap the Go heap so the tunnel client
    // stays inside the edge's memory budget on small boxes.
    if std::env::var_os("GOMEMLIMIT").is_none() {
        cmd.env("GOMEMLIMIT", TUNNEL_GOMEMLIMIT);
    }
    // Always explicit (default `127.0.0.1:0`): without the flag cloudflared
    // picks a fixed `localhost:20241`–`20245` port inside the fleet range.
    cmd.args(["--metrics", &plan.metrics_bind]);
    match &plan.credentials {
        TunnelCredentials::TokenFile(_) => {
            // Env, not argv: `--token <secret>` would expose the token in
            // the process table. `cloudflared` honours `TUNNEL_TOKEN`.
            if let Some(token) = &plan.token {
                cmd.env("TUNNEL_TOKEN", token);
            }
            cmd.arg("run");
        }
        TunnelCredentials::CredentialsFile {
            tunnel_id,
            credentials_file,
        } => {
            // Presence checked in `plan`; the path is the operator's file,
            // never secret contents.
            let ingress = plan
                .ingress_path
                .as_ref()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();
            let credentials_file = credentials_file.to_string_lossy().into_owned();
            cmd.args([
                "--config",
                &ingress,
                "--credentials-file",
                &credentials_file,
                "run",
                tunnel_id,
            ]);
        }
    }
    // The child inherits no management sockets: it only dials Cloudflare
    // outbound and forwards to the loopback edge. stdio stays inherited so
    // its log lines reach the container log like Caddy's. The forward target
    // comes only from the ingress file (credentials-file mode) or the remote
    // config (token mode): `TUNNEL_EDGE` is cloudflared's hidden `--edge`
    // flag (the address of Cloudflare's own tunnel server), never the
    // forward target, so it must not be set here.
    cmd
}

/// Build the `cloudflared` command for a validated config. Secrets travel
/// in the child's environment (`TUNNEL_TOKEN`), never in argv: `ps` and
/// the runner log only ever see file paths and the tunnel id.
///
/// `ingress_path` is required for [`TunnelCredentials::CredentialsFile`]
/// (the file [`write_ingress_file`] returned) and ignored for token mode.
// Covered by unit tests; the supervised spawn path uses `command_of`
// directly. Kept as the inspectable constructor for the tunnel child.
#[cfg(test)]
pub fn build_command(
    cfg: &TunnelConfig,
    ingress_path: Option<&Path>,
) -> anyhow::Result<tokio::process::Command> {
    Ok(command_of(&plan(cfg, ingress_path)?))
}

/// Start `cloudflared` under the platform-child supervisor. Async only
/// because credentials-file mode writes the ingress file first; the
/// supervision itself (restart with backoff, SIGTERM-then-SIGKILL stop) is
/// the shared [`Supervised`] lifecycle Caddy uses.
pub async fn supervise_tunnel(cfg: &TunnelConfig) -> anyhow::Result<Supervised> {
    let ingress_path = match &cfg.credentials {
        TunnelCredentials::TokenFile(_) => None,
        TunnelCredentials::CredentialsFile { .. } => {
            Some(write_ingress_file(&cfg.config_dir, &cfg.edge_upstream).await?)
        }
    };
    let resolved = plan(cfg, ingress_path.as_deref())?;
    debug_assert!(
        resolved.token.as_deref().is_some_and(|t| !t.is_empty())
            || !matches!(resolved.credentials, TunnelCredentials::TokenFile(_)),
        "token mode must carry TUNNEL_TOKEN env"
    );
    tracing::info!(detail = %cfg.describe(), "starting cloudflared");
    Ok(Supervised::start("cloudflared", move || {
        command_of(&resolved)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serialise tests that mutate the shared fake-env maps (threads share
    /// one process env; these take maps, so the lock only orders map
    /// builders that reuse fixture files).
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    fn token_file(dir: &std::path::Path, token: &str) -> PathBuf {
        let path = dir.join("token");
        std::fs::write(&path, token).unwrap();
        chmod_0600(&path);
        path
    }

    fn credential_file(dir: &std::path::Path) -> PathBuf {
        let path = dir.join("creds.json");
        std::fs::write(&path, "{}").unwrap();
        chmod_0600(&path);
        path
    }

    fn chmod_0600(path: &std::path::Path) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[test]
    fn edge_bind_defaults_and_canonicalizes() {
        let _g = LOCK.lock().unwrap();
        // Unset means the default bind, byte-identical to the constant.
        assert_eq!(parse_edge_bind(None).unwrap().authority(), TUNNEL_EDGE_BIND);
        assert_eq!(
            parse_edge_bind(Some("")).unwrap().authority(),
            TUNNEL_EDGE_BIND
        );
        // `localhost` canonicalizes so the Caddy bind, the `servers` block
        // and the cloudflared target compare equal without a DNS lookup.
        for raw in [
            "127.0.0.1:8091",
            "localhost:8091",
            "http://127.0.0.1:8091",
            "http://localhost:8091/",
            "http://127.0.0.1:8091/ingress",
        ] {
            assert_eq!(
                parse_edge_bind(Some(raw)).unwrap(),
                EdgeBind {
                    host: "127.0.0.1".into(),
                    port: 8091
                },
                "{raw}"
            );
        }
        // A custom loopback port survives end to end as one value.
        let bind = parse_edge_bind(Some("127.0.0.1:18091")).unwrap();
        assert_eq!(bind.authority(), "127.0.0.1:18091");
        assert_eq!(bind.url(), "http://127.0.0.1:18091");
        // IPv6 loopback keeps its brackets in the authority form.
        let bind = parse_edge_bind(Some("[::1]:18091")).unwrap();
        assert_eq!(bind.host, "::1");
        assert_eq!(bind.port, 18091);
        assert_eq!(bind.authority(), "[::1]:18091");
        assert_eq!(bind.url(), "http://[::1]:18091");
    }

    #[test]
    fn edge_bind_refuses_non_loopback_or_portless_values() {
        let _g = LOCK.lock().unwrap();
        // Off-box and port-less values fail naming the var: the tunnel
        // target must be exactly what the Caddy render binds.
        for raw in [
            "10.0.0.8:8091",
            "192.168.1.2:8091",
            "0.0.0.0:8091",
            "example.com:8091",
            "127.0.0.1",
            "localhost",
            "127.0.0.1:http",
            "127.0.0.1:0",
            "127.0.0.1:99999",
            "::1",
        ] {
            let err = parse_edge_bind(Some(raw)).unwrap_err();
            assert!(err.contains("NOITE_TUNNEL_EDGE_UPSTREAM"), "{raw}: {err}");
        }
    }

    #[test]
    fn edge_upstream_and_caddy_bind_share_one_parse() {
        let _g = LOCK.lock().unwrap();
        // The cloudflared target and the Caddy listener derive from the
        // same env var through the same parse: assert the equality the
        // render depends on, at a non-default port.
        let dir = std::env::temp_dir().join(format!("noite-tunnel-bind-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let token = token_file(&dir, "tok");
        let cfg = TunnelConfig::from_map(&env(&[
            ("NOITE_INGRESS", "tunnel"),
            ("NOITE_TUNNEL_TOKEN_FILE", token.to_str().unwrap()),
            ("NOITE_TUNNEL_EDGE_UPSTREAM", "localhost:18091"),
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(cfg.edge_upstream, "127.0.0.1:18091");
        assert_eq!(
            cfg.edge_upstream,
            parse_edge_bind(Some("localhost:18091"))
                .unwrap()
                .authority()
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn tunnel_off_by_default() {
        let _g = LOCK.lock().unwrap();
        // Unset and non-tunnel modes all leave direct mode alone.
        for pairs in [
            vec![],
            vec![("NOITE_INGRESS", "direct")],
            vec![("NOITE_INGRESS", "off")],
            vec![("NOITE_INGRESS", "")],
        ] {
            assert_eq!(
                TunnelConfig::from_map(&env(&pairs)).unwrap(),
                None,
                "pairs: {pairs:?}"
            );
        }
    }

    #[test]
    fn unknown_ingress_fails_closed() {
        let _g = LOCK.lock().unwrap();
        let err = TunnelConfig::from_map(&env(&[("NOITE_INGRESS", "magic-mesh")])).unwrap_err();
        assert!(err.contains("NOITE_INGRESS"), "{err}");
    }

    #[test]
    fn enabled_without_credentials_is_a_boot_error() {
        let _g = LOCK.lock().unwrap();
        let err = TunnelConfig::from_map(&env(&[("NOITE_INGRESS", "tunnel")])).unwrap_err();
        assert!(err.contains("credentials"), "{err}");
    }

    #[test]
    fn credential_shapes_are_exclusive() {
        let _g = LOCK.lock().unwrap();
        let err = TunnelConfig::from_map(&env(&[
            ("NOITE_INGRESS", "tunnel"),
            ("NOITE_TUNNEL_TOKEN_FILE", "/data/run/token"),
            ("NOITE_TUNNEL_ID", "abc"),
            ("NOITE_TUNNEL_CREDENTIALS_FILE", "/data/run/abc.json"),
        ]))
        .unwrap_err();
        assert!(err.contains("exclusive"), "{err}");
    }

    #[test]
    fn public_api_defaults_to_tailscale_only_and_unknown_fails_closed() {
        let _g = LOCK.lock().unwrap();
        let dir = std::env::temp_dir().join(format!("noite-tunnel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let token = token_file(&dir, "tok");
        let cfg = TunnelConfig::from_map(&env(&[
            ("NOITE_INGRESS", "tunnel"),
            ("NOITE_TUNNEL_TOKEN_FILE", token.to_str().unwrap()),
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(cfg.public_api, PublicApiMode::TailscaleOnly);

        let err = TunnelConfig::from_map(&env(&[
            ("NOITE_INGRESS", "tunnel"),
            ("NOITE_TUNNEL_TOKEN_FILE", token.to_str().unwrap()),
            ("NOITE_TUNNEL_PUBLIC_API", "world-readable"),
        ]))
        .unwrap_err();
        assert!(err.contains("NOITE_TUNNEL_PUBLIC_API"), "{err}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn token_never_reaches_argv_and_debug_redacts() {
        let _g = LOCK.lock().unwrap();
        let dir = std::env::temp_dir().join(format!("noite-tunnel-argv-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let secret = "cf-token-SUPER-SECRET-xyz";
        let token = token_file(&dir, secret);
        let cfg = TunnelConfig::from_map(&env(&[
            ("NOITE_INGRESS", "tunnel"),
            ("NOITE_TUNNEL_TOKEN_FILE", token.to_str().unwrap()),
        ]))
        .unwrap()
        .unwrap();
        let cmd = build_command(&cfg, None).unwrap();
        let std_cmd = cmd.as_std();
        let argv: Vec<String> = std_cmd
            .get_args()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        assert!(
            !argv.iter().any(|a| a.contains(secret)),
            "token in argv: {argv:?}"
        );
        // …but the child does receive it, via env only.
        let envs: HashMap<String, String> = std_cmd
            .get_envs()
            .filter_map(|(k, v)| {
                Some((
                    k.to_string_lossy().to_string(),
                    v?.to_string_lossy().to_string(),
                ))
            })
            .collect();
        assert_eq!(envs.get("TUNNEL_TOKEN").map(String::as_str), Some(secret));
        if std::env::var_os("GOMEMLIMIT").is_none() {
            assert_eq!(
                envs.get("GOMEMLIMIT").map(String::as_str),
                Some(TUNNEL_GOMEMLIMIT)
            );
        }

        let debug = format!("{cfg:?}");
        let describe = cfg.describe();
        assert!(!debug.contains(secret), "token in Debug: {debug}");
        assert!(!describe.contains(secret), "token in describe: {describe}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn credentials_file_mode_argv_carries_paths_not_secrets() {
        let _g = LOCK.lock().unwrap();
        let cfg = TunnelConfig {
            edge_upstream: TUNNEL_EDGE_BIND.to_string(),
            credentials: TunnelCredentials::CredentialsFile {
                tunnel_id: "11111111-2222-3333-4444-555555555555".to_string(),
                credentials_file: {
                    let dir = std::env::temp_dir()
                        .join(format!("noite-tunnel-creds-{}", std::process::id()));
                    std::fs::create_dir_all(&dir).unwrap();
                    credential_file(&dir)
                },
            },
            cloudflared_bin: TUNNEL_BIN_DEFAULT.to_string(),
            config_dir: PathBuf::from("/tmp/noite-tunnel-test"),
            metrics_bind: TUNNEL_METRICS_DEFAULT.to_string(),
            public_api: PublicApiMode::TailscaleOnly,
        };
        let ingress = PathBuf::from("/tmp/noite-tunnel-test/noite-tunnel.yaml");
        let cmd = build_command(&cfg, Some(&ingress)).unwrap();
        let argv: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        assert!(argv.contains(&"run".to_string()), "{argv:?}");
        assert!(
            argv.iter()
                .any(|a| a.contains("11111111-2222-3333-4444-555555555555")),
            "{argv:?}"
        );
        assert!(!argv.iter().any(|a| a == "--token"), "{argv:?}");
        // Credentials-file mode without a generated ingress file is a loud
        // error, not a tunnel with cloudflared's default route.
        build_command(&cfg, None).unwrap_err();
    }

    #[test]
    fn management_binds_cannot_leave_loopback() {
        let _g = LOCK.lock().unwrap();
        let dir = std::env::temp_dir().join(format!("noite-tunnel-mgmt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let token = token_file(&dir, "tok");
        let token = token.to_str().unwrap().to_string();
        for bad in ["0.0.0.0:20241", "10.0.0.8:20241", "192.168.1.2:20241"] {
            let err = TunnelConfig::from_map(&env(&[
                ("NOITE_INGRESS", "tunnel"),
                ("NOITE_TUNNEL_TOKEN_FILE", token.as_str()),
                ("NOITE_TUNNEL_METRICS", bad),
            ]))
            .unwrap_err();
            assert!(err.contains("NOITE_TUNNEL_METRICS"), "{bad}: {err}");
        }
        let err = TunnelConfig::from_map(&env(&[
            ("NOITE_INGRESS", "tunnel"),
            ("NOITE_TUNNEL_TOKEN_FILE", token.as_str()),
            ("NOITE_TUNNEL_EDGE_UPSTREAM", "10.0.0.8:8091"),
        ]))
        .unwrap_err();
        assert!(err.contains("NOITE_TUNNEL_EDGE_UPSTREAM"), "{err}");
        // Loopback stays allowed (v4, v6, localhost, URL form) outside
        // the fleet range; unset defaults to the ephemeral loopback bind.
        for good in [
            "127.0.0.1:8091",
            "127.0.0.1:0",
            "[::1]:18091",
            "localhost:18091",
            "http://127.0.0.1:8091",
        ] {
            let cfg = TunnelConfig::from_map(&env(&[
                ("NOITE_INGRESS", "tunnel"),
                ("NOITE_TUNNEL_TOKEN_FILE", token.as_str()),
                ("NOITE_TUNNEL_METRICS", good),
            ]))
            .unwrap()
            .unwrap();
            assert_eq!(cfg.metrics_bind, good, "{good}");
        }
        let cfg = TunnelConfig::from_map(&env(&[
            ("NOITE_INGRESS", "tunnel"),
            ("NOITE_TUNNEL_TOKEN_FILE", token.as_str()),
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(cfg.metrics_bind, TUNNEL_METRICS_DEFAULT, "metrics default");
        // A bind inside the fleet range refuses the boot naming both vars;
        // a custom fleet range moves the exclusion with it.
        for (fleet, bad) in [
            ("", "127.0.0.1:20241"),
            ("20000-29999", "127.0.0.1:29999"),
            ("21000-21999", "127.0.0.1:21500"),
        ] {
            let mut pairs = vec![
                ("NOITE_INGRESS", "tunnel"),
                ("NOITE_TUNNEL_TOKEN_FILE", token.as_str()),
                ("NOITE_TUNNEL_METRICS", bad),
            ];
            if !fleet.is_empty() {
                pairs.push(("NOITE_FLEET_PORTS", fleet));
            }
            let err = TunnelConfig::from_map(&env(&pairs)).unwrap_err();
            assert!(
                err.contains("NOITE_FLEET_PORTS") && err.contains("NOITE_TUNNEL_METRICS"),
                "{bad} (fleet {fleet:?}): {err}"
            );
        }
        // …while the same port is fine when the fleet range does not cover it.
        let cfg = TunnelConfig::from_map(&env(&[
            ("NOITE_INGRESS", "tunnel"),
            ("NOITE_TUNNEL_TOKEN_FILE", token.as_str()),
            ("NOITE_TUNNEL_METRICS", "127.0.0.1:21500"),
            ("NOITE_FLEET_PORTS", "22000-22999"),
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(cfg.metrics_bind, "127.0.0.1:21500");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn empty_token_file_fails_loudly() {
        let _g = LOCK.lock().unwrap();
        let dir = std::env::temp_dir().join(format!("noite-tunnel-empty-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let token = token_file(&dir, "   \n");
        let cfg = TunnelConfig {
            edge_upstream: TUNNEL_EDGE_BIND.to_string(),
            credentials: TunnelCredentials::TokenFile(token),
            cloudflared_bin: TUNNEL_BIN_DEFAULT.to_string(),
            config_dir: dir.clone(),
            metrics_bind: TUNNEL_METRICS_DEFAULT.to_string(),
            public_api: PublicApiMode::TailscaleOnly,
        };
        build_command(&cfg, None).unwrap_err();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn ingress_file_only_targets_the_loopback_edge() {
        // No LOCK: the ingress dir below is unique to this test, and nothing
        // here touches the shared fake-env maps the lock serializes.
        let dir = std::env::temp_dir().join(format!("noite-tunnel-ingress-{}", std::process::id()));
        let path = write_ingress_file(&dir, TUNNEL_EDGE_BIND).await.unwrap();
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(
            body.contains(&parse_edge_bind(None).unwrap().url()),
            "{body}"
        );
        // Exactly one catch-all rule: `cloudflared` rejects a second
        // catch-all after the first (ingress.go
        // `ruleShouldNotBeCatchAllError`), so there is no trailing
        // `http_status:404` rule.
        let rules: Vec<&str> = body
            .lines()
            .map(str::trim)
            .filter(|line| line.starts_with("- service:"))
            .collect();
        assert_eq!(
            rules,
            [format!(
                "- service: {}",
                parse_edge_bind(None).unwrap().url()
            )],
            "{body}"
        );
        assert!(!body.contains("http_status"), "{body}");
        for forbidden in [
            "2019",
            "8080",
            "8090",
            "admin.sock",
            "rustfs",
            "docker.sock",
        ] {
            assert!(!body.contains(forbidden), "{forbidden} in {body}");
        }
        // Second write is a no-op for mtime-sensitive watchers.
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();
        let again = write_ingress_file(&dir, TUNNEL_EDGE_BIND).await.unwrap();
        assert_eq!(again, path);
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            before
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn child_env_never_sets_tunnel_edge() {
        let _g = LOCK.lock().unwrap();
        // `TUNNEL_EDGE` is cloudflared's hidden `--edge` flag (the address
        // of Cloudflare's own tunnel server), not the forward target: a
        // child that inherits it dials the loopback edge instead of
        // Cloudflare. Both credential shapes must leave it unset; the
        // forward target comes only from the ingress file / remote config.
        let dir = std::env::temp_dir().join(format!("noite-tunnel-noedge-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let token = token_file(&dir, "tok");
        let token_cfg = TunnelConfig::from_map(&env(&[
            ("NOITE_INGRESS", "tunnel"),
            ("NOITE_TUNNEL_TOKEN_FILE", token.to_str().unwrap()),
        ]))
        .unwrap()
        .unwrap();
        let file_cfg = TunnelConfig {
            edge_upstream: TUNNEL_EDGE_BIND.to_string(),
            credentials: TunnelCredentials::CredentialsFile {
                tunnel_id: "11111111-2222-3333-4444-555555555555".to_string(),
                credentials_file: credential_file(&dir),
            },
            cloudflared_bin: TUNNEL_BIN_DEFAULT.to_string(),
            config_dir: dir.clone(),
            metrics_bind: TUNNEL_METRICS_DEFAULT.to_string(),
            public_api: PublicApiMode::TailscaleOnly,
        };
        for cfg in [&token_cfg, &file_cfg] {
            let ingress = dir.join("noite-tunnel.yaml");
            let ingress = match cfg.credentials {
                TunnelCredentials::TokenFile(_) => None,
                TunnelCredentials::CredentialsFile { .. } => Some(ingress),
            };
            let cmd = build_command(cfg, ingress.as_deref()).unwrap();
            let std_cmd = cmd.as_std();
            assert!(
                std_cmd.get_envs().all(|(k, _)| k != "TUNNEL_EDGE"),
                "TUNNEL_EDGE in child env: {:?}",
                std_cmd.get_envs().collect::<Vec<_>>()
            );
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn group_or_other_readable_credentials_refuse_the_boot() {
        let _g = LOCK.lock().unwrap();
        // Tenant builds share the container filesystem, isolated only by
        // Unix permissions: a token or credentials file anyone else can
        // read hands the tunnel to any tenant install script.
        let dir = std::env::temp_dir().join(format!("noite-tunnel-perm-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let token = token_file(&dir, "tok");
        let creds = credential_file(&dir);
        use std::os::unix::fs::PermissionsExt;
        for path in [&token, &creds] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o640)).unwrap();
            // Direct spawn-plan refusal …
            let cfg = TunnelConfig {
                edge_upstream: TUNNEL_EDGE_BIND.to_string(),
                credentials: if path == &token {
                    TunnelCredentials::TokenFile(path.clone())
                } else {
                    TunnelCredentials::CredentialsFile {
                        tunnel_id: "tunnel-id".to_string(),
                        credentials_file: path.clone(),
                    }
                },
                cloudflared_bin: TUNNEL_BIN_DEFAULT.to_string(),
                config_dir: dir.clone(),
                metrics_bind: TUNNEL_METRICS_DEFAULT.to_string(),
                public_api: PublicApiMode::TailscaleOnly,
            };
            let err = build_command(&cfg, Some(&dir.join("noite-tunnel.yaml"))).unwrap_err();
            assert!(err.to_string().contains("0600"), "{path:?}: {err:#}");
            // …and the env path fails closed too.
            let key = if path == &token {
                "NOITE_TUNNEL_TOKEN_FILE"
            } else {
                "NOITE_TUNNEL_CREDENTIALS_FILE"
            };
            let mut pairs = vec![("NOITE_INGRESS", "tunnel"), (key, path.to_str().unwrap())];
            if path == &creds {
                pairs.push(("NOITE_TUNNEL_ID", "tunnel-id"));
            }
            let cfg = TunnelConfig::from_map(&env(&pairs)).unwrap().unwrap();
            let err = build_command(&cfg, Some(&dir.join("noite-tunnel.yaml"))).unwrap_err();
            assert!(err.to_string().contains("0600"), "{path:?}: {err:#}");
            chmod_0600(path);
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn cloudflared_accepts_the_generated_ingress() {
        // Live check against the real `cloudflared`, skipped when no binary
        // is available (unit CI): the generated file must pass
        // `ingress validate`, and an arbitrary public hostname must route to
        // the loopback edge.
        let bin = std::env::var("NOITE_TUNNEL_BIN").unwrap_or_else(|_| "cloudflared".to_string());
        if std::process::Command::new(&bin)
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let dir = std::env::temp_dir().join(format!("noite-tunnel-live-{}", std::process::id()));
        let path = write_ingress_file(&dir, TUNNEL_EDGE_BIND).await.unwrap();
        let validate = std::process::Command::new(&bin)
            .args(["tunnel", "--config"])
            .arg(&path)
            .args(["ingress", "validate"])
            .output()
            .expect("cloudflared ingress validate runs");
        assert!(
            validate.status.success(),
            "ingress validate failed: {}",
            String::from_utf8_lossy(&validate.stderr)
        );
        let rule = std::process::Command::new(&bin)
            .args(["tunnel", "--config"])
            .arg(&path)
            .args(["ingress", "rule", "https://app.noite.now"])
            .output()
            .expect("cloudflared ingress rule runs");
        assert!(rule.status.success(), "ingress rule failed");
        let stdout = String::from_utf8_lossy(&rule.stdout);
        assert!(
            stdout.contains(&parse_edge_bind(None).unwrap().url()),
            "{stdout}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
