//! Runner configuration: one `Config` built from `NOITE_*`/`RUNNER_*` env.
//!
//! The struct and its `from_env` entry live here; cohesive sections moved to
//! submodules with the parsing functions they own (`load` assembles them).

mod common;
mod edge;
mod email;
mod fleet;
mod load;
mod sandbox;
pub(crate) mod source;
mod storage;
pub(crate) mod telemetry;
mod tenancy;
mod void_proxy;

pub use common::{is_local_domain, is_localhost_domain};
pub use edge::{EdgeAuthConfig, EdgeLimits, PublishGateOnError};
pub use email::{EmailRecipientsPolicy, SmtpSecurity};
pub use fleet::{APP_UID_MAX_END, APP_UID_MIN};
pub use sandbox::{ContainerEngine, SandboxPolicy};
pub use storage::{TransferDestination, TransferImportLimits, TransferScratch, TransferSourceHost};
pub use tenancy::Tenancy;
pub use void_proxy::VoidProxyConfig;

/// Re-exports used only by tests elsewhere in the crate (kept working, but
/// out of non-test builds so `pub use` never warns there).
#[cfg(test)]
pub use common::strip_endpoint_userinfo;
#[cfg(test)]
pub use edge::{TrustedProxies, CLOUDFLARE_RANGES};
#[cfg(test)]
pub use fleet::APP_UID_BASE;
#[cfg(test)]
pub use tenancy::DEFAULT_ACCEPTED_CONFIG_KEYS;

pub(crate) use common::normalize_host;
#[cfg(test)]
pub(crate) use common::ENV_LOCK;
pub(crate) use fleet::MAX_SLEEP_AFTER_S;
pub(crate) use storage::{
    canonical_transfer_endpoint, endpoint_host_port, transfer_source_host_allowed,
    transfer_source_is_configured,
};

use crate::credentials::master_key::MasterKey;
use crate::credentials::Credentials;
use common::is_loopback_host;
use fleet::cpu_max_parts;
#[cfg(test)]
use fleet::{API_UPSTREAM, APP_UID_RANGE, BUILD_UID_RANGE, FLEET_CPU_MAX_DEFAULT};
use telemetry::OtelHeaders;
#[derive(Clone, Debug)]
pub struct Config {
    pub bind: String,
    pub runner_token: String,
    pub(crate) dashboard_origins: crate::api::v1::DashboardOrigins,
    /// Instance KEK root for sealed rows (stack spec §2, §4.2). `None` until
    /// boot loads it (`master_key::load_or_init`, then set here before any
    /// bucket mutation). [`MasterKey`]'s `Debug` redacts, so this field never
    /// leaks key material through the derived `Debug`.
    pub master_key: Option<MasterKey>,
    /// GitHub REST API base for the reconcile loop (stack spec §6.1). Tests
    /// point it at a fake; production is `https://api.github.com`.
    pub github_api_base: String,
    pub database_url: String,
    pub s3_endpoint: String,
    /// `S3_ENDPOINT` exactly as configured, userinfo included. Only the
    /// store identity reads it (the scoped-credential install tag and store
    /// id), so stripping userinfo for use never re-tags an install or
    /// strands its keys; it never reaches a process or a request.
    pub s3_endpoint_as_configured: String,
    pub s3_public_endpoint: String,
    /// Single rustfs bucket; git + fleets are prefixes under it.
    pub s3_bucket: String,
    /// Operator transfer destination credentials (stack spec §7). `None`
    /// means the transfer export API refuses with a configuration error;
    /// nothing falls back to the source store.
    pub transfer_destination: Option<TransferDestination>,
    /// Dedicated D1 verification scratch store (`NOITE_TRANSFER_SCRATCH_*`).
    /// `None` refuses an import whose artifact has a materialized D1
    /// database; a never-materialized declaration needs no scratch store.
    pub transfer_scratch: Option<TransferScratch>,
    /// Extra hosts an operator transfer import may read its artifact from
    /// (`NOITE_TRANSFER_SOURCE_HOSTS`). The runner's own configured store
    /// endpoints are always allowed; an empty list adds no others.
    pub transfer_source_hosts: Vec<TransferSourceHost>,
    /// Bounds for one operator transfer import (`NOITE_TRANSFER_IMPORT_*`).
    pub transfer_import: TransferImportLimits,
    pub aws_region: String,
    pub aws_access_key_id: String,
    pub aws_secret_access_key: String,
    pub base_domain: String,
    /// Extra DNS bases tenant sites serve under (comma-separated
    /// `CONTROL_EXTRA_HOSTS`) — e.g. a LAN name or Coolify's generated
    /// domain. Every DNS entry joins `tenant_bases`; bare IPs never parent
    /// subdomains, so they stay unroutable for tenants.
    pub control_extra_hosts: Vec<String>,
    pub work_dir: String,
    pub caddyfile_path: String,
    /// Pushed route-table file the edge module loads in Provision and the
    /// runner re-pushes live on every lifecycle event (`CADDY_ROUTES_PATH`).
    pub routes_path: String,
    pub cello_bin: String,
    /// Largest R2 object the data upload route spools to disk before
    /// `cello r2 put` (`RUNNER_FAROL_R2_UPLOAD_CAP`, 100 MiB). The body
    /// streams chunk by chunk into a spool file, so the runner never holds
    /// the whole object in memory; past the cap the upload is refused with
    /// 413 and the partial spool deleted.
    pub r2_upload_cap: usize,
    /// Fleet port range (SPEC, Ports): two ports per app.
    pub fleet_port_min: u16,
    pub fleet_port_max: u16,
    pub poll_ms: u64,
    /// Fallback S3 tip sweep interval (T2.2): pushes notify the reconcile
    /// loop over an in-process channel, and this only covers bundles written
    /// behind the runner's back (another runner, a manual bucket write).
    pub tip_sweep_s: u64,
    pub caddy_upstream_host: String,
    /// Host HTTP port the edge is published on (`HTTP_PORT`, 9080; 80 in
    /// prod): what a plaintext tenant URL carries after the host.
    pub http_port: u16,
    /// Host HTTPS port the edge is published on (`HTTPS_PORT`, 9443; 443 in
    /// prod): carried only when non-default, like a browser would show.
    pub https_port: u16,
    /// Caddy `auto_https`: unset = on except `localhost`; explicit
    /// `off` for behind-proxy deployments (our Caddy still terminates
    /// per-host TLS itself via on-demand certs).
    pub auto_https: bool,
    pub caddy_api_upstream: String,
    /// Caddy admin endpoint (the child's 127.0.0.1:2019). The generator
    /// stays; the writer POSTs to /load instead of the shared volume.
    pub caddy_admin_url: String,
    /// Public base for Git smart-HTTP remotes (no trailing slash).
    pub git_public_base: String,
    /// The platform source node is supervised (always-on) instead of
    /// emulated. `false` in tests, where no Cello node runs.
    pub source_enabled: bool,
    /// Loopback port of the platform node's public listener (smart-HTTP).
    pub source_listen_port: u16,
    /// Loopback port of the platform node's internal listener (host API).
    pub source_internal_port: u16,
    /// Push cap the platform node enforces
    /// (`CELLO_ARTIFACTS_MAX_PUSH_BYTES` passthrough).
    pub source_max_push_bytes: u64,
    /// Per-account app quota. Every app is its own Cello fleet, so this is the
    /// knob that bounds how much of the host one account can claim.
    pub max_apps_per_user: u32,
    /// Preview environments one app may have at once
    /// (`RUNNER_MAX_ENVIRONMENTS_PER_APP`, 5 — ROADMAP). Each environment is
    /// its own Cello process against the container-wide memory budget.
    pub max_environments_per_app: u32,
    /// Preview environments the whole install may have at once
    /// (`RUNNER_MAX_ENVIRONMENTS`, 25). The per-app cap bounds one busy app;
    /// this bounds the host, which is what keeps a crowd of previews from
    /// shedding production (SPEC, Limits).
    pub max_environments: u32,
    /// Cello's shedding threshold in MiB (`CELLO_MAX_RSS_MB`); 0 leaves
    /// Cello's default. Fleets in their own cgroup leaf measure the leaf
    /// (`CELLO_MEMORY_SCOPE=self`), so the default is 80% of the fleet's own
    /// `memory.max` and an explicit value is a per-fleet-leaf threshold
    /// (SPEC, Tenant isolation). Without a leaf (no cgroup grant) the knob
    /// keeps its container-wide meaning: Cello compares it with the greater
    /// of its own RSS and the container working set.
    pub fleet_max_rss_mb: u32,
    /// Per-fleet memory cap in MiB (`RUNNER_FLEET_MEMORY_MB`, 512): each
    /// tenant fleet runs in its own cgroup v2 child with this `memory.max`,
    /// so one fleet's growth is OOM-killed inside its own group — contained,
    /// and the supervisor restarts it — instead of pushing every fleet toward
    /// the shared shed threshold (SPEC, Tenant isolation). An app's
    /// `app_limit.memory_mb` overrides it. The shed threshold measures this
    /// leaf too (`CELLO_MEMORY_SCOPE=self`), so an unset threshold sheds
    /// gracefully at 80% of it before the kernel OOM-kills the fleet.
    pub fleet_memory_mb: u32,
    /// Per-fleet CPU ceiling as cgroup v2 `"quota period"`
    /// (`RUNNER_FLEET_CPU_MAX`, `50000 100000` = half a core: the Outer
    /// `OUTER_FLEET_CPU_MAX` default): every fleet leaf carries it as
    /// `cpu.max`, so a spinner burns its own quota instead of starving its
    /// neighbours (SPEC, Cloud tenancy). Platform-wide — the per-project
    /// `PUT …/limits` knob is memory; CPU needs no per-app override because
    /// the quota already shares the box fairly.
    pub fleet_cpu_max: String,
    /// Ceiling for a tenant's per-app memory override in MiB
    /// (`RUNNER_FLEET_MEMORY_MAX_MB`, default = the effective default cap):
    /// in `multi` a tenant can only lower its cap, never raise it past this.
    /// Single-tenant installs ignore it (the operator is the only admin).
    pub fleet_memory_max_mb: u32,
    /// Cgroup v2 mount the runner manages fleet groups under
    /// (`RUNNER_CGROUP_ROOT`, `/sys/fs/cgroup`). Tests point it at a tempdir
    /// fake; operators leave it alone unless the container mounts cgroupfs
    /// elsewhere.
    pub cgroup_root: std::path::PathBuf,
    /// Cello's own log filter for tenant fleets (`RUNNER_FLEET_LOG`). The
    /// runner's RUST_LOG describes the runner's modules, so inheriting it left
    /// a fleet's runtime logs out of the per-app log view entirely.
    pub fleet_log: String,
    /// Idle seconds after which a fleet's cells hibernate
    /// (`CELLO_IDLE_EVICT_S`). The docs' default evicts only under memory
    /// pressure, which keeps idle fleets resident forever.
    pub fleet_idle_evict_s: u32,
    /// Node lease lifetime for every Cello node this runner starts, control
    /// included (`CELLO_TTL_MS`). Cello renews at a third of it and halts
    /// (exit 3, "SELF-FENCE") once it passes, so a store or disk stall longer
    /// than two thirds of it restarts every fleet at once and Cello reaps
    /// each fleet's Sandbox containers on start. Cello's 10 s default suits
    /// a multi-node fleet that hands cells over fast; Noite runs one node
    /// per app, so there is no peer to hand to, and 60 s rides out the
    /// stalls a small host shows when a container starts. The cost: a fleet
    /// that dies without a clean handoff (SIGKILL, OOM) may wait up to this
    /// long to own its cells again.
    pub fleet_lease_ttl_ms: u64,
    /// Seconds between a fleet's own polls for new deployments
    /// (`CELLO_DEPLOY_POLL_S`). The runner POSTs /reload after every deploy,
    pub fleet_deploy_poll_s: u64,
    /// Scale to zero: park an app after this many seconds without a request
    /// (`RUNNER_SLEEP_AFTER_MIN` minutes or `RUNNER_SLEEP_AFTER_H` hours;
    /// `0` disables). Unset derives from detected memory (<= 2 GiB: 15 min,
    /// <= 4 GiB: 6 h, else 24 h); minutes win over hours. SPEC, Scale to zero.
    pub sleep_after_s: u64,
    /// How often the sleep sweep runs (`RUNNER_SLEEP_SWEEP_S`). Derived when
    /// unset: a quarter of the idle threshold, clamped 300..3600 s.
    pub sleep_sweep_s: u64,
    /// Upper bound a woken request waits for the fleet's health gate
    /// (`RUNNER_WAKE_TIMEOUT_S`, 120: covers Cello's ready gate).
    pub wake_timeout_s: u64,
    /// Per-fleet on-disk asset cache in MiB (`CELLO_ASSET_CACHE_BYTES`),
    /// bounding the 512 MiB Cello default per idle app.
    pub fleet_asset_cache_mb: u64,
    /// Per-fleet Cello hibernated-DB/SQLite cache in MiB
    /// (`CELLO_LOCAL_CACHE_MAX_BYTES`). Derived when unset: a sixteenth of
    /// the detected memory, clamped 64..512; Cello's own default is 2 GiB per
    /// node, which four nodes on a 2 GB box can never hold.
    pub fleet_local_cache_mb: u64,
    /// Container-wide Cello shed threshold in MiB for fleets without their
    /// own cgroup leaf, applied as `CELLO_MAX_RSS_MB` when the operator has
    /// not set `RUNNER_FLEET_MAX_RSS_MB`: 75% of the detected memory, clamped
    /// 256..8192; 0 leaves Cello's own default. Internal, no env var.
    pub container_shed_mb: u64,
    /// Tenant fleets started per reconcile pass (`RUNNER_FLEET_SPAWN_BATCH`).
    /// Derived when unset: 1 on a box of two cores or fewer, else 2, so a
    /// cold boot spreads its starts across ticks instead of stacking every
    /// Cello node at once.
    pub fleet_spawn_batch: u32,
    /// Concurrent tenant deploys (`RUNNER_BUILD_CONCURRENCY`). Derived when
    /// unset: 1 on two cores or fewer, else 2. Install, build and release
    /// steps are the largest unbounded memory use left after the fleets.
    pub build_concurrency: u32,
    /// Tenant build/release memory cap in MiB (`RUNNER_BUILD_MEMORY_MB`),
    /// enforced by a dedicated cgroup leaf so a build that outgrows the box
    /// dies alone instead of pushing fleets into the kernel OOM-killer.
    /// Derived when unset: the detected memory minus a 1.5 GiB resident
    /// floor (a quarter of bigger boxes), split across the build slots,
    /// clamped 512..4096. `0` leaves builds uncapped (old behavior).
    pub build_memory_mb: u64,
    /// Swap a build leaf may use past its memory cap, in MiB
    /// (`RUNNER_BUILD_SWAP_MB`). The host's swap split across the build
    /// slots, `0` when the box has none. A Vite/Rolldown build of a Void app
    /// peaks around 1.3-1.5 GiB; on a box that cannot spare that in RAM the
    /// leaf keeps its RAM cap and the overflow swaps (bounded) instead of
    /// thrashing at the cap until the step timeout. Fleets keep zero swap.
    pub build_swap_mb: u64,
    /// Container memory percentage at which the pressure sweep parks idle
    /// apps (`RUNNER_PRESSURE_PCT`, 85; 0 disables). The sweep is the last
    /// line before the kernel OOM-killer: it parks a fleet rather than
    /// letting the box die.
    pub pressure_pct: u32,
    /// An app must have been idle this long before pressure may park it
    /// (`RUNNER_PRESSURE_IDLE_S`, 300), so a busy app is never the victim.
    pub pressure_idle_s: u64,
    /// How often the pressure check runs (`RUNNER_PRESSURE_SWEEP_S`, 30).
    pub pressure_sweep_s: u64,
    /// How often the Void CAS garbage-collection pass runs
    /// (`RUNNER_VOID_CAS_GC_S`, 3600; 0 disables). Each pass is bounded
    /// (listing pages and deletions per tick) so a large backlog makes
    /// progress without stalling the runner.
    pub void_cas_gc_s: u64,
    /// Unreferenced Void CAS blobs must be at least this old before the GC
    /// may delete them (`RUNNER_VOID_CAS_RETENTION_S`, 7 days). Rollback
    /// candidates stay referenced by `target_deployment` rows regardless of
    /// age; this margin covers staged-upload TTLs (30 min), clock skew and
    /// upload/deploy races.
    pub void_cas_retention_s: u64,
    /// Maximum Void CAS blobs deleted in one GC tick
    /// (`RUNNER_VOID_CAS_GC_BATCH`, 250). Listing is bounded separately by
    /// the GC's per-tick LIST page cap.
    pub void_cas_gc_batch: usize,
    /// How many previous deployments of a target may serve old hashed
    /// assets after a cutover (`RUNNER_VOID_ASSET_FALLBACK_DEPLOYS`, 3;
    /// 0 disables the fallback).
    pub void_asset_fallback_deploys: usize,
    /// How long after a previous deployment stopped serving its hashed
    /// assets stay eligible for fallback
    /// (`RUNNER_VOID_ASSET_FALLBACK_WINDOW_S`, 7 days).
    pub void_asset_fallback_window_s: u64,
    /// Caddy JSON access log the device/path/ref tick tails. The Caddy `log`
    /// block is path-fixed at the volume root; the Caddyfile itself may live
    /// in a subpath (dev `dynamic/`).
    pub caddy_access_log: String,
    /// Tenancy mode (SPEC). Default multi off localhost.
    pub tenancy: Tenancy,
    /// Where tenant fleet keys come from (SPEC, Scoped credentials):
    /// `NOITE_CREDENTIAL_PROVIDER` resolved at boot (`auto` probes an
    /// unknown store once the bucket answers). `Detect` before that.
    pub credentials: Credentials,
    /// Graceful-stop budget in ms (SPEC, Shutdown). Fleets get
    /// budget - 3000 as CELLO_SHUTDOWN_TOTAL_MS.
    pub stop_budget_ms: u64,
    /// Max worktree bytes before a build is refused (RUNNER_BUILD_MAX_MB).
    pub build_max_mb: u64,
    /// Cap per app on the persistent bun cache (RUNNER_BUILD_CACHE_MB).
    /// Pruned oldest-first after each deploy; 0 disables persistence. 1 GiB
    /// covers the ~872 MB a cold `bun install` of the Void/Ilha template
    /// writes, so a deploy no longer prunes the cache it just used and the
    /// next one re-downloads it.
    pub build_cache_mb: u64,
    /// Bound on each tenant install and build step (RUNNER_BUILD_TIMEOUT_S).
    pub build_timeout_s: u64,
    /// Run a repo's `noite.ci.yaml` in containers instead of the built-in
    /// install/build (`RUNNER_CI`; unset = on, explicit 0/false/off disables).
    pub ci_enabled: bool,
    /// Image for a CI job that names none (`RUNNER_CI_IMAGE`).
    pub ci_default_image: String,
    /// Exact images a CI job may name (`RUNNER_CI_IMAGES`, comma-separated);
    /// the default image is always allowed.
    pub ci_allowed_images: Vec<String>,
    /// Docker network for CI containers (`RUNNER_CI_NETWORK`: `bridge` for
    /// installs/tests, `none` for offline jobs).
    pub ci_network: String,
    /// Docker CLI binary (`RUNNER_CI_DOCKER_BIN`, default `docker`); a test
    /// seam and a podman escape hatch.
    pub ci_docker_bin: String,
    /// Days of telemetry kept everywhere (RUNNER_TELEMETRY_RETENTION_DAYS):
    /// Cello's bucket prune, the metric table prune and the glob floor.
    pub telemetry_retention_days: i64,
    /// Largest D1 snapshot dump kept or restored, in bytes
    /// (`NOITE_SNAPSHOT_MAX_BYTES`, default 32 MiB like Outer's `MAX_DUMP_BYTES`):
    /// dumps are files on disk (never buffered whole in memory), and past this
    /// cap create refuses instead of storing a dump the restore could not replay.
    pub snapshot_max_bytes: u64,
    /// Cello OTel bucket-flush interval in ms (`CELLO_OTEL_FLUSH_MS`), and the
    /// ingest tick cadence (spec T3.4). 30 s means ~6x fewer Parquet PUTs and
    /// files than the old 5 s; dashboards lag live traffic by up to ~40 s.
    pub otel_flush_ms: u64,
    /// Opt-in OTLP collector base URL (`RUNNER_OTEL_COLLECTOR`). `None` keeps
    /// the bucket sink only; `Some` points every fleet's Cello traces at the
    /// operator's collector while the bucket logs stay primary.
    pub otel_collector: Option<String>,
    /// Opt-in exporter auth headers (`RUNNER_OTEL_HEADERS`, secret-bearing).
    /// [`OtelHeaders`]'s `Debug` redacts, so this field never leaks through
    /// the derived `Debug`.
    pub otel_headers: OtelHeaders,
    /// The per-app build uid range: `[base, base + range)`, allocated
    /// one-to-one to apps (`db::ensure_app_build_uid`). Every app's builds
    /// and release commands run as their own uid in this range, so two
    /// concurrent builds cannot read each other's worktree or cache.
    /// `base: None` = no uid drop (dev only, single-tenant).
    pub build_uid_base: Option<u32>,
    pub build_uid_range: u32,
    /// The per-project uid range for cloud tenancy: `[base, base + range)`,
    /// allocated one-to-one to projects (`db::alloc::ensure_app_uid`). A
    /// cloud project's fleets AND builds share its uid, and no two projects
    /// share one (stack spec §4.4). `base: None` disables the range; cloud
    /// refuses to boot without it.
    pub app_uid_base: Option<u32>,
    pub app_uid_range: u32,
    /// Tenant fleet uid (10020). None = current user (dev only, single-tenant).
    pub fleet_uid: Option<u32>,
    pub fleet_gid: Option<u32>,
    /// Cloudflare Tunnel ingress (`NOITE_INGRESS=tunnel`): `cloudflared`
    /// reaches the loopback edge from 127/8 or ::1 carrying Cloudflare's
    /// `CF-Connecting-IP`. The Caddy render trusts that hop and reads the
    /// header even with no `NOITE_TRUSTED_PROXIES`, and the edge counts as
    /// seeing clients.
    pub tunnel_ingress: bool,
    /// Loopback edge Caddy binds for the tunnel (and any loopback sidecar),
    /// from `NOITE_TUNNEL_EDGE_UPSTREAM` (default `127.0.0.1:8091`). The one
    /// value the Caddy listener (`servers` block, site `bind`) and the
    /// cloudflared target (`TunnelConfig::edge_upstream`) share: the render
    /// cannot bind one address while the tunnel forwards to another. Checked
    /// even when the tunnel is off (a typo'd value must fail loudly, never
    /// arm a wider bind on a later enable).
    pub tunnel_edge_bind: String,
    /// How much runner API the public-facing loopback edge may carry, from
    /// `NOITE_TUNNEL_PUBLIC_API` (`tailscale-only` default, `grants`).
    /// Rendered for both `tunnel` and `external` ingress: `tailscale-only`
    /// 404s the `api`/`git`/`id` routes there, `grants` serves them too
    /// (every route still enforces its own grant).
    pub tunnel_public_api: crate::edge::tunnel::PublicApiMode,
    /// External ingress (stack spec §4.1, `NOITE_INGRESS=external`): the edge
    /// serves the loopback bind only, no `cloudflared` is supervised, and no
    /// public site is rendered — the co-located product reaches the edge on
    /// loopback, and `tunnel_public_api=grants` exposes the platform hosts
    /// through that same loopback edge.
    pub external_ingress: bool,
    /// The uids allowed to dial the external-ingress loopback edge
    /// (`NOITE_EXTERNAL_INGRESS_UID`, comma-separated, order preserved —
    /// the first is the primary): the co-located authorities' uids. The
    /// nft OUTPUT allowlist rejects every other local uid on the edge
    /// ip:port, so a tenant/build/fleet uid cannot set forwarding headers.
    /// Required with `external_ingress`; every entry validated outside
    /// every tenant range.
    pub external_ingress_uids: Vec<u32>,
    /// Reserved path prefix the edge itself answers (stack spec §4.5,
    /// `NOITE_STATE_PATH_PREFIX`, default `/.noite`): state pages live
    /// under it and an app can never serve it. Must start with `/` and
    /// carry more than the slash, so `/` itself can never reserve the
    /// whole site.
    pub state_path_prefix: String,
    /// External edge-authorization hook (stack spec §4.5): when configured,
    /// the edge consults this Unix socket before any wake or fleet
    /// forwarding and fails closed on any non-allow decision. Absent (the
    /// default) leaves native Noite routing untouched.
    pub edge_auth: Option<EdgeAuthConfig>,
    /// Boot-random shared secret for edge-to-runner control calls
    /// (`/v1/edge/asset-fallback`, `/v1/edge/beacon`). Carried in the edge
    /// table and sent by the edge; never accepted from a client.
    pub edge_internal_secret: String,
    /// Cookie isolation on shared base domains (stack spec §4.5,
    /// `NOITE_COOKIE_ISOLATION=1`): app cookies are rewritten to
    /// [`cookie_prefix`] `__Host-` names on the way out and mapped back on
    /// the way in, with the `document.cookie` shim. Never applies to
    /// custom domains. On by default in every multi-tenant mode (`multi`
    /// and `cloud`; explicit opt-out warns at boot and reads on `/ready`);
    /// opt-in in single.
    pub cookie_isolation: bool,
    /// Isolation cookie prefix (`NOITE_COOKIE_PREFIX`, default `__Host-n.`):
    /// an app cookie `foo` travels as `__Host-n.foo`. Must start with
    /// `__Host-`, so a tossed `Domain=` cookie can never forge one.
    pub cookie_prefix: String,
    /// Cloudflare cache-purge credentials (stack spec §4.5): when both are
    /// set, a project state change purges the project's hosts by hostname.
    /// Absent (the default) means no purge is attempted.
    pub cf_api_token: Option<String>,
    pub cf_zone_id: Option<String>,
    /// Cloudflare API base (`NOITE_CF_API_BASE`, default
    /// `https://api.cloudflare.com`): a test seam, never operator config.
    pub cf_api_base: String,
    /// Cloudflare for SaaS fallback origin hostname
    /// (`NOITE_CF_FALLBACK_HOST`, absent = unset): the DNS name custom
    /// hostnames CNAME to. Served on domain rows as `cnameTarget` only
    /// when configured — never fabricated from another setting.
    pub cf_fallback_host: Option<String>,
    /// Instance accepted wrangler config keys (stack spec §4.6,
    /// `NOITE_ACCEPTED_CONFIG_KEYS`, comma-separated): a deploy whose
    /// wrangler config uses a key outside this list fails before staging.
    /// Defaults to the ported Outer `ACCEPTED_CONFIG_KEYS` vocabulary.
    /// Empty after parsing refuses the boot (fail closed: an allowlist that
    /// admits nothing admits nothing loudly, not silently).
    pub accepted_config_keys: Vec<String>,
    /// Publish-gate hook (stack spec §4.6, `NOITE_PUBLISH_GATE_URL`): the
    /// instance-configured HTTP callback consulted synchronously after a
    /// build and before activation. Absent (the default) disables the gate.
    pub publish_gate_url: Option<String>,
    /// HMAC-SHA256 secret signing gate requests (`NOITE_PUBLISH_GATE_SECRET`,
    /// required with the URL; a URL without it refuses the boot).
    pub publish_gate_secret: Option<String>,
    /// Gate HTTP timeout in seconds (`NOITE_PUBLISH_GATE_TIMEOUT_SECS`, 10).
    pub publish_gate_timeout_secs: u64,
    /// What a gate transport/parse failure does
    /// (`NOITE_PUBLISH_GATE_ON_ERROR`, `deny` or `allow`, default `deny`).
    pub publish_gate_on_error: PublishGateOnError,
    /// Edge rate limits, request bounds and trusted proxies.
    pub edge: EdgeLimits,
    /// Operator config for Noite's Void platform proxy: email relay and AI
    /// endpoint rendered into every Void fleet's `noite-void-proxy`.
    pub void_proxy: VoidProxyConfig,
    /// Max concurrent live sandboxes per fleet
    /// (`NOITE_VOID_SANDBOX_MAX_CONCURRENT`, default 4): rendered into
    /// every sandbox controller as `__VOID_SANDBOX_MAX_CONCURRENT` and as
    /// the moved entry's `max_instances` backstop. `0` admits nothing.
    pub void_sandbox_max_concurrent: u32,
    /// Fixed sandbox controller bundle (`worker.js` + `meta.json`)
    /// deployed as `noite-void-sandbox`. The image ships it; the dev stack
    /// (`docker/dev-sandbox.sh`) compiles it into this same path at container
    /// start and after every `apps/void-sandbox` change.
    pub void_sandbox_bundle_dir: String,
    /// Opt-out instance heartbeat (SPEC, telemetry): `NOITE_TELEMETRY`
    /// (`0`/`false`/`off`) locks it off.
    pub telemetry_disabled: bool,
    /// `DO_NOT_TRACK` set to anything but `0`/empty locks it off.
    pub do_not_track: bool,
    /// Opt-out update check (SPEC, update check): `NOITE_UPDATE_CHECK`
    /// (`0`/`false`/`off`) locks it off.
    pub update_check_disabled: bool,
    /// Sandbox containers off for the install (`NOITE_SANDBOX=off`): see
    /// `parse_sandbox_disabled` and `crate::sandbox::sandbox`.
    pub sandbox_disabled: bool,
    /// Container engine for the sandbox plane (`NOITE_ENGINE`, `docker` by
    /// default): which socket the installer mounted and what `/ready`
    /// reports. See `ContainerEngine::parse`.
    pub sandbox_engine: ContainerEngine,
    /// Farol project sandboxes (stack spec §8.2): instance policy for the
    /// opt-in container workspaces in `crate::sandbox::sandbox_mgr`. Disabled by
    /// default; opening one additionally needs the project's opt-in row and
    /// an explicit `project:sandbox` grant. This is unrelated to the Void
    /// in-fleet `getSandbox()` plane (`void_sandbox_*` above).
    pub sandbox_policy: SandboxPolicy,
    /// Pre-activation canary probe path (`RUNNER_DEPLOY_PROBE_PATH`, `/`):
    /// after staging, the deploy asks the staged generation for
    /// `HEAD <path>` through `cello invoke` before the one activate serves
    /// it. Empty disables the probe.
    pub deploy_probe_path: String,
    /// Pre-activation canary probe timeout in seconds
    /// (`RUNNER_DEPLOY_PROBE_TIMEOUT_S`, 30).
    pub deploy_probe_timeout_s: u64,
    /// How long a queued deploy or resume waits for its tip bundle before
    /// the driver closes it as failed (`RUNNER_MISSING_BUNDLE_GRACE_S`,
    /// 900): reconcile and trigger paths queue the row before the mirror
    /// push lays the bundle, so a missing bundle on a healthy listing only
    /// fails the attempt once the row is older than this grace. An unreadable
    /// listing is a store outage: the row stays queued until the listing
    /// succeeds again, but wall-clock age keeps accruing, so a row older
    /// than the grace closes on the first healthy tick. Rollbacks skip the
    /// grace (their SHA is historical and the bundle can never land). Zero
    /// closes on the first tick past queueing.
    pub missing_bundle_grace_s: u64,
    /// Per-key per-minute budget on `/auth/*` ceremony endpoints
    /// (`NOITE_AUTH_RATE_PER_MIN`, 60): per-IP on options endpoints, per-IP
    /// plus per-principal on complete endpoints.
    pub auth_rate_per_min: u32,
    /// Malformed numeric env values seen by `from_env` (var, value and
    /// expected form per entry). `validate` refuses the boot with all of
    /// them at once; empty for configs built any other way.
    pub env_problems: Vec<String>,
}

impl Config {
    /// Build a `Config` from the process environment (assembly in `load`).
    pub fn from_env() -> anyhow::Result<Self> {
        Self::from_env_inner()
    }
    /// Why the instance heartbeat is locked off, if it is: the env kill
    /// switches first (`NOITE_TELEMETRY` wins over `DO_NOT_TRACK`), then a
    /// local base domain. `None` means the stored preference decides.
    pub fn telemetry_lock_reason(&self) -> Option<&'static str> {
        if self.telemetry_disabled {
            return Some("NOITE_TELEMETRY=0");
        }
        if self.do_not_track {
            return Some("DO_NOT_TRACK");
        }
        if is_local_domain(&self.base_domain) {
            return Some("local domain");
        }
        None
    }
    /// Why the update check is locked off, if it is: only the
    /// `NOITE_UPDATE_CHECK=0` force-off locks it. Unlike the heartbeat, a
    /// local domain does not lock it — the e2e lane runs on `localhost` and
    /// still exercises the toggle. `None` means the stored preference (off
    /// unless the admin disables it) decides.
    pub fn update_check_lock_reason(&self) -> Option<&'static str> {
        if self.update_check_disabled {
            return Some("NOITE_UPDATE_CHECK=off");
        }
        None
    }

    /// Whether the edge can tell visitors apart, which per-client limits need.
    /// Behind a terminating proxy (`CADDY_AUTO_HTTPS=off` on a real domain:
    /// Coolify, Railway) every request arrives from the proxy, and without
    /// `NOITE_TRUSTED_PROXIES` a per-client limit would throttle the whole
    /// install as one client. A tunnel install sees clients: the render
    /// trusts the loopback `cloudflared` hop and reads `CF-Connecting-IP`,
    /// so no `NOITE_TRUSTED_PROXIES` is needed for the tunnel path. An
    /// external-ingress install (stack spec §4.1) sees clients the same
    /// way: the edge binds loopback only and trusts the co-located
    /// product's forwarded headers on that bind — no other peer can reach
    /// it, so a spoofed header from off-loopback is impossible.
    pub fn edge_sees_clients(&self) -> bool {
        is_localhost_domain(&self.base_domain)
            || self.auto_https
            || self.tunnel_ingress
            || self.external_ingress
            || !self.edge.trusted_proxies.is_empty()
    }

    /// The install's fleet CPU ceiling as `(quota, period)` from
    /// `RUNNER_FLEET_CPU_MAX`; `None` quota means uncapped (`max <period>`).
    /// The parser only ever stores a valid pair, so a malformed boot value
    /// is already replaced by the default.
    pub fn fleet_cpu_quota(&self) -> Option<(Option<u64>, u64)> {
        cpu_max_parts(&self.fleet_cpu_max)
    }

    /// The install CPU ceiling in percent of one core (the default a
    /// project overrides). `None` when the install is uncapped.
    pub fn fleet_cpu_percent(&self) -> Option<u32> {
        let (quota, period) = self.fleet_cpu_quota()?;
        let quota = quota?;
        u32::try_from((u128::from(quota) * 100 / u128::from(period)).min(u128::from(u32::MAX))).ok()
    }

    /// Render a project's CPU percent into a cgroup v2 `"quota period"`
    /// string on the install's period. The quota floors at the kernel's
    /// 1000 us minimum and never exceeds the install quota: a floor that
    /// would cross the install ceiling falls back to the install string.
    pub fn fleet_cpu_max_for_percent(&self, percent: u32) -> String {
        let period = self.fleet_cpu_quota().map(|(_, p)| p).unwrap_or(100_000);
        let mut quota = (u128::from(percent) * u128::from(period) / 100)
            .max(1_000)
            .min(u128::from(u64::MAX));
        if let Some((Some(install_quota), install_period)) = self.fleet_cpu_quota() {
            if install_period == period {
                if u128::from(install_quota) < 1_000 {
                    return self.fleet_cpu_max.clone();
                }
                quota = quota.min(u128::from(install_quota));
            }
        }
        format!("{quota} {period}")
    }

    /// Fleet shutdown bound for one Cello node (budget minus drain margin).
    pub fn fleet_shutdown_ms(&self) -> u64 {
        self.stop_budget_ms.saturating_sub(3000)
    }

    /// Object-key prefix for tip bundles: `git/{slug}/`.
    pub fn git_prefix(slug: &str) -> String {
        format!("git/{slug}/")
    }

    /// Internal S3 layout URL (debug / tip poll); clients use `git_http_url`.
    pub fn s3_git_remote(&self, slug: &str) -> String {
        format!("s3://{}/git/{slug}", self.s3_bucket)
    }

    /// Stock Git remote URL (no embedded credentials — use Profile API key).
    pub fn git_http_url(&self, slug: &str) -> String {
        format!("{}/{slug}", self.git_public_base.trim_end_matches('/'))
    }

    /// Browser URL of an app from its stored subdomain (`{slug}.{base}`).
    /// The edge serves tenants there, so the scheme and port follow the edge
    /// — never the git remote (the runner API's raw port is not reachable
    /// from a browser). Mirrors the control UI's `appUrl` and the CLI's
    /// `deployUrlOf`: dev carries the public HTTP port over http, prod links
    /// plain https (a non-default HTTPS port is carried), and
    /// `CADDY_AUTO_HTTPS=off` answers plaintext http behind the proxy.
    pub fn public_app_url(&self, subdomain: &str) -> String {
        let host = subdomain.trim().trim_end_matches('.');
        if is_localhost_domain(&self.base_domain) || !self.auto_https {
            if self.http_port == 80 {
                format!("http://{}", host)
            } else {
                format!("http://{}:{}", host, self.http_port)
            }
        } else if self.https_port == 443 {
            format!("https://{}", host)
        } else {
            format!("https://{}:{}", host, self.https_port)
        }
    }

    /// The origin that serves the API under every tenant base
    /// (`api.<base>`, routed by [`crate::edge::edge_table::platform_routes`]):
    /// what discovery advertises as `apiUrl`/`proxyUrl` and what upload-URL
    /// minting and the login page build on. The API never serves on the bare
    /// base or an extra host (those fall through to the fallback page), so
    /// the origin names `api.<base>` explicitly instead of echoing the request.
    /// Plain `http` only for a localhost base (dev talks straight at the
    /// runner's own port); otherwise always `https` — the edge terminates
    /// TLS itself or sits behind a proxy that does.
    pub fn public_api_origin(&self) -> String {
        let base = self
            .tenant_bases()
            .into_iter()
            .next()
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| self.base_domain.clone());
        let host = format!("api.{base}").to_lowercase();
        if is_localhost_domain(&self.base_domain) {
            if self.http_port == 80 {
                format!("http://{host}")
            } else {
                format!("http://{host}:{}", self.http_port)
            }
        } else if self.https_port == 443 {
            format!("https://{host}")
        } else {
            format!("https://{host}:{}", self.https_port)
        }
    }

    /// The origin Noite ID is served on (`https://id.<base>`, or plain http
    /// for a localhost base with the dev port): OIDC issuer, passkey origin,
    /// and the identity host routed by the edge table.
    pub fn public_identity_origin(&self) -> String {
        let base = self
            .tenant_bases()
            .into_iter()
            .next()
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| self.base_domain.clone());
        let host = format!("id.{base}").to_lowercase();
        if is_localhost_domain(&self.base_domain) {
            if self.http_port == 80 {
                format!("http://{host}")
            } else {
                format!("http://{host}:{}", self.http_port)
            }
        } else if self.https_port == 443 {
            format!("https://{host}")
        } else {
            format!("https://{host}:{}", self.https_port)
        }
    }

    /// Every hostname Noite ID is served on (one `id.<base>` per tenant
    /// base, lowercase, no port).
    pub fn identity_hosts(&self) -> Vec<String> {
        self.tenant_bases()
            .into_iter()
            .filter(|b| !b.is_empty())
            .map(|b| format!("id.{b}").to_lowercase())
            .collect()
    }

    /// Whether the runner's public API origin is loopback: the local dev
    /// stack on the `localhost` family. Dev-only credentials (the pre-known
    /// `http://localhost` OAuth client's refresh tokens) gate on this.
    pub fn public_api_origin_is_loopback(&self) -> bool {
        reqwest::Url::parse(&self.public_api_origin())
            .ok()
            .and_then(|url| url.host_str().map(is_loopback_host))
            .unwrap_or(false)
    }

    /// Cello fleet bucket URI: `s3://{bucket}/fleets/{slug}`.
    pub fn fleets_uri(&self, slug: &str) -> String {
        format!("s3://{}/fleets/{slug}", self.s3_bucket)
    }

    /// Cello bucket URI of one preview environment:
    /// `s3://{bucket}/envs/{slug}/{label}` (ROADMAP: a sibling prefix, never
    /// `fleets/{slug}--{label}` — a slug may itself contain `--`).
    pub fn envs_uri(&self, slug: &str, label: &str) -> String {
        format!("s3://{}/envs/{slug}/{label}", self.s3_bucket)
    }

    /// Every environment of one app, as an S3 prefix (`envs/{slug}/`): what
    /// delete, purge and rename walk.
    pub fn envs_prefix(&self, slug: &str) -> String {
        format!("envs/{slug}/")
    }

    /// DNS bases tenants are served under: the configured domain first, then
    /// every extra control hostname that is a DNS name (dev-host LAN name,
    /// Coolify domain). Bare IPs can't parent subdomains (`*.1.2.3.4` never
    /// matches) so they're control-only; entries with ports/paths are
    /// operator error — skipped rather than rendered half-working.
    pub fn tenant_bases(&self) -> Vec<String> {
        let base = normalize_host(&self.base_domain);
        let mut bases = if base.is_empty() {
            Vec::new()
        } else {
            vec![base]
        };
        for raw in &self.control_extra_hosts {
            let host = normalize_host(raw);
            if host.is_empty()
                || host.parse::<std::net::IpAddr>().is_ok()
                || host.contains(':')
                || host.contains('/')
            {
                continue;
            }
            if !bases.iter().any(|b| b == &host) {
                bases.push(host);
            }
        }
        bases
    }

    /// S3 URI for a key already under the shared bucket (e.g. tip bundle key).
    pub fn s3_uri(&self, key: &str) -> String {
        let key = key.trim_start_matches('/');
        format!("s3://{}/{key}", self.s3_bucket)
    }
}

/// Minimal literal `Config` for tests outside this module (no env, no S3, no
/// control hosts): callers clone it and mutate the few fields they exercise.
#[cfg(test)]
pub(crate) fn config_for_tests() -> Config {
    Config {
        bind: "127.0.0.1:0".into(),
        runner_token: "test-token".into(),
        dashboard_origins: crate::api::v1::DashboardOrigins::default(),
        master_key: Some(crate::credentials::master_key::test_key()),
        github_api_base: "https://api.github.com".into(),
        database_url: "sqlite::memory:".into(),
        s3_endpoint: "http://rustfs:9000".into(),
        s3_endpoint_as_configured: "http://rustfs:9000".into(),
        s3_public_endpoint: "http://rustfs:9000".into(),
        s3_bucket: "noite".into(),
        transfer_destination: None,
        transfer_scratch: None,
        transfer_source_hosts: Vec::new(),
        transfer_import: TransferImportLimits::default(),
        aws_region: "us-east-1".into(),
        aws_access_key_id: "key".into(),
        aws_secret_access_key: "secret".into(),
        base_domain: "localhost".into(),
        control_extra_hosts: Vec::new(),
        work_dir: "/tmp/noite-test".into(),
        caddyfile_path: "/tmp/noite-test-bases".into(),
        routes_path: "/tmp/noite-test-routes.json".into(),
        cello_bin: "cello".into(),
        r2_upload_cap: 104_857_600,
        fleet_port_min: 20000,
        fleet_port_max: 29999,
        poll_ms: 5000,
        tip_sweep_s: 60,
        caddy_upstream_host: "127.0.0.1".into(),
        http_port: 9080,
        https_port: 9443,
        auto_https: false,
        fleet_log: "error,cello=warn".into(),
        max_apps_per_user: 10,
        max_environments_per_app: 5,
        max_environments: 25,
        fleet_max_rss_mb: 0,
        fleet_memory_mb: 512,
        fleet_cpu_max: FLEET_CPU_MAX_DEFAULT.to_string(),
        fleet_memory_max_mb: 512,
        cgroup_root: std::path::PathBuf::from("/sys/fs/cgroup"),
        fleet_idle_evict_s: 120,
        fleet_lease_ttl_ms: 60_000,
        fleet_deploy_poll_s: 300,
        sleep_after_s: 24 * 3600,
        sleep_sweep_s: 3600,
        wake_timeout_s: 120,
        fleet_asset_cache_mb: 64,
        fleet_local_cache_mb: 128,
        container_shed_mb: 0,
        fleet_spawn_batch: 1,
        build_concurrency: 1,
        build_memory_mb: 1024,
        build_swap_mb: 0,
        pressure_pct: 85,
        pressure_idle_s: 300,
        pressure_sweep_s: 30,
        void_cas_gc_s: 3600,
        void_cas_retention_s: 7 * 24 * 3600,
        void_cas_gc_batch: 250,
        void_asset_fallback_deploys: 3,
        void_asset_fallback_window_s: 7 * 24 * 3600,
        caddy_api_upstream: API_UPSTREAM.into(),
        caddy_admin_url: "http://127.0.0.1:2019".into(),
        git_public_base: "https://git.localhost".into(),
        source_enabled: false,
        source_listen_port: crate::config::source::DEFAULT_LISTEN_PORT,
        source_internal_port: crate::config::source::DEFAULT_INTERNAL_PORT,
        source_max_push_bytes: crate::config::source::DEFAULT_MAX_PUSH_BYTES,
        caddy_access_log: "/caddy/access.log".into(),
        tenancy: Tenancy::Single,
        credentials: Credentials::Detect,
        stop_budget_ms: 25000,
        build_max_mb: 2048,
        build_cache_mb: 512,
        build_timeout_s: 1800,
        ci_enabled: true,
        ci_default_image: "oven/bun:1.4.4".into(),
        ci_allowed_images: vec!["oven/bun:1.4.4".into()],
        ci_network: "bridge".into(),
        // A delete's wipe removes the CI cache volumes through this binary;
        // tests must not reach a real daemon (the removal is a no-op when the
        // binary is absent, like an install that never enabled CI).
        ci_docker_bin: "noite-test-no-container-cli".into(),
        telemetry_retention_days: 30,
        otel_flush_ms: 30000,
        otel_collector: None,
        otel_headers: OtelHeaders::default(),
        snapshot_max_bytes: 32 * 1024 * 1024,
        build_uid_base: None,
        build_uid_range: BUILD_UID_RANGE,
        app_uid_base: None,
        app_uid_range: APP_UID_RANGE,
        fleet_uid: None,
        fleet_gid: None,
        tunnel_ingress: false,
        tunnel_edge_bind: crate::edge::tunnel::TUNNEL_EDGE_BIND.to_string(),
        tunnel_public_api: crate::edge::tunnel::PublicApiMode::TailscaleOnly,
        external_ingress: false,
        external_ingress_uids: Vec::new(),
        state_path_prefix: "/.noite".into(),
        edge_auth: None,
        edge_internal_secret: "test-edge-internal-secret".into(),
        cookie_isolation: false,
        cookie_prefix: "__Host-n.".into(),
        cf_api_token: None,
        cf_zone_id: None,
        cf_api_base: "https://api.cloudflare.com".into(),
        cf_fallback_host: None,
        accepted_config_keys: DEFAULT_ACCEPTED_CONFIG_KEYS
            .iter()
            .map(|k| k.to_string())
            .collect(),
        publish_gate_url: None,
        publish_gate_secret: None,
        publish_gate_timeout_secs: 10,
        publish_gate_on_error: PublishGateOnError::Deny,
        edge: EdgeLimits::default(),
        void_proxy: VoidProxyConfig::default(),
        void_sandbox_max_concurrent: 4,
        void_sandbox_bundle_dir: "/opt/noite/void-sandbox".into(),
        telemetry_disabled: false,
        do_not_track: false,
        update_check_disabled: false,
        sandbox_disabled: false,
        sandbox_engine: ContainerEngine::Docker,
        sandbox_policy: SandboxPolicy::default(),
        deploy_probe_path: "/".into(),
        deploy_probe_timeout_s: 30,
        missing_bundle_grace_s: 900,
        auth_rate_per_min: 10_000,
        env_problems: Vec::new(),
    }
}
