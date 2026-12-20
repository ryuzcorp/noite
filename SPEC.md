# Noite v0.3 Architecture Specification (Farol + Cloud Platform Profile)

## Overview

Noite (`v0.3`) is a single-container, self-hostable Workers-compatible PaaS and managed-cloud platform powered by **Cello** (`ghcr.io/ryuzcorp/cello`), a headless Rust PID 1 daemon (**`apps/runner`**), custom Go-plugin **Caddy** (`apps/edge/`), and S3-compatible object storage (bundled **RustFS** or external S3/R2).

### Core Runtime Topology

| Layer | Location | Role |
| --- | --- | --- |
| Headless runner (`noite-runner`) | `apps/runner/` | PID 1 supervisor, SQLite control store, `/api/v1`, `/v1`, and Void platform APIs (`apps/runner/src/api/`), scoped grants (`authority/`), generation-fenced deploys (`deployment_target/`), transfer/snapshot spools, and fleet orchestration (`fleet/`, `deploy/`, `edge/`, `git/`, `telemetry/`, `data/`, `transfer/`, `sandbox/`, `replay/`, `credentials/`, `void/`; `host/` keeps only OS/infra primitives). |
| Edge ingress | `apps/edge/` | Custom Caddy module enforcing host routing, TLS/ACME, and optional `edge-auth` / `publish-gate` checks. |
| Dashboard | `apps/dashboard/` | Browser-direct VICE web UI (`app.noite.now`) talking to the runner `/api/v1` API with scoped grants and pairing. |
| Operational host CLI | `apps/cli/` | Zero-dependency Rust `noite` binary for host lifecycle (`start`, `update`, `status`, `doctor`, `backup`, `restore`, etc.); app workflows stay in the Void CLI (`https://void.cloud/reference/cli`). |
| Container & ops scripts | `docker/` | `Dockerfile`, Compose overlays (`compose*.yaml`), `lib.sh`, `install.sh`, `uninstall.sh`, `doctor.sh`, `backup.sh`, `restore.sh`, `usage.sh`, and CI/e2e runners. |
| Docs & agent guides | `apps/website/`, `docs/agents/` | Self-hosting docs, CI/Replay/Sandbox specs, and agent instructions. |

### Tenancy Modes

1. **Single-team self-hosted (`single` / `multi`):** Single trusted team boundary with runner-owned principals, revocable scoped grants, `NOITE_MASTER_KEY` KEK derivation, optional per-fleet cgroup memory caps, and Replay network fencing.
2. **Full managed-cloud platform profile (`NOITE_TENANCY=cloud`):** Strict fail-closed execution substrate for hosted platforms (such as Outer): per-project fleets/builds uids, cgroup caps, egress fencing and required scoped bucket credentials, with every Noite platform surface enabled (MCP, Replay, sandboxes, GitHub App, OIDC trust — GitHub Actions and Cello workload identity — human sign-in/OAuth/console, pairing, invites) and tenant fleets bindable behind signed publish manifests (`publish-gate`) and `edge-auth` hooks; audit rows attribute to scoped service grants. The retired `hosted` profile name is rejected, not aliased.

### Cloud platform surfaces

`NOITE_TENANCY=cloud` serves the complete platform, not a reduced service-principal endpoint: all `/api/v1` routes mount, `/ready` reports `tenancy: "cloud"` without any `hosted` block, sandboxes follow `NOITE_SANDBOX` / `NOITE_FAROL_SANDBOX_ENABLE`, and the public platform hosts `api.<base>`, `git.<base>` and `id.<base>` serve through the edge when `NOITE_INGRESS` is `tunnel` or `external` with `NOITE_TUNNEL_PUBLIC_API=grants` (external ingress still renders only its loopback edge and nft OUTPUT allowlist; `tailscale-only` keeps the api/git/id guard). `https://app.noite.now` is already a default dashboard origin and can discover OAuth and connect over the public API; instance admins can list every project regardless of opaque labels such as `outer.owner`.

### Key Invariants

- **Clean break from `0.2.x`:** `apps/noite` (fleet #0 control UI) and native forge PRs are retired; the runner refuses pre-v2 database schemas at boot (`schema_version.rs`).
- **Generation-fenced activation:** `target.desired_sha` and `target.serving_sha` are distinct; stale async completions cannot overwrite a newer generation.
- **No silent credential or spool leaks:** Secrets are sealed with the instance KEK; orphaned transfer export spools are swept on boot and before each export.
- **Pinned supply chain:** Base images, Cello version/digest, Go/Node/Bun/RustFS versions, and engine manifest are checked in CI (`scripts/check-versions.ts`, `scripts/vendor-cello-manifest.ts`).

## Void ISR edge cache

The Go edge holds a platform ISR cache in front of each Void app fleet so a cached ISR page is answered without invoking the worker, including while the app is parked (scale to zero). Semantics are ported from Void's platform dispatch (`platform/packages/dispatch/src/isr.ts`, the ISR sections of `index.ts`, and `@void/isr` `core.ts`/`index.ts`, MIT, void 1.18.1).

- **Policy.** The runner's route table carries each serving Void deployment's ISR policy per host: deployment id, `ssr`, manifest `type`, `revalidate` (number or ordered path map), ordered `pages`, ordered `pathRevalidate`, and `revalidateQueryAllowlist`. A new activation carries a new deployment id in the policy, so keys scoped by deployment id start cold. Protected, gated, look-admitted, and recorder requests never read or fill the edge cache; protection changes purge the project's edge ISR entries and push the route table, rolling the DB change back if either edge step fails.
- **Store.** Process-wide, bounded by entry count and bytes, with LRU eviction and fair-share per-project entry/byte quotas; 1 MiB per entry and a capped number of query variants per path. Entries record status, filtered headers, body, creation time, TTL, and the full variant URL compared on read. Cache keys follow `@void/isr` (`<project>/isr/v3/<deployment>/<host>/<normalized path>`, optional `#rw=<fnv1a(originalUrl)>` variant token from the query allowlist), separately for HTML and Pages-protocol JSON; paths use the encoded `EscapedPath`. Purges are per-project epochs, checked on refresh and on miss-path storage.
- **Admission and bypass.** Client `X-Forwarded-Host` and `Forwarded` are stripped on app requests, and Host values that differ from the normalized form (port, case, trailing dot) bypass ISR. A shared capture-byte budget passes responses through when exhausted, and responses that already prove uncacheable (Set-Cookie, private/no-store/no-cache, CSP nonce, identity or mismatched policy marker, non-200) stream without buffering. Only policy-marked entries (shared-cache policy version `4`, Pages JSON `4.1`) without a CSP nonce are served. Requests with credentials (`Cookie`, `Authorization`, `Cf-Access-Jwt-Assertion`, `Void-Access-*`), `Range`, live-only media negotiation, `/api` paths, non-document framework requests, and dotted paths outside a non-catch-all page are bypassed. An unlisted query param never fills a cold entry; a response that opts out (`Cache-Control: private/no-store/no-cache`, `Set-Cookie`, non-allowlisted `Vary`, CSP nonce, `x-revalidate: 0`) is not stored and evicts an existing entry when the render is authoritative.
- **Serve and revalidate.** Fresh entries serve `x-isr-cache: HIT`; expired entries serve `x-isr-cache: STALE` while one background refresh per key re-reads the current route (aborting if protected/gated or moved), runs a Void access route through `/v1/edge/void-access`, wakes the app through the runner's `/v1/edge/wake` when asleep, and fetches the key's own URL with allowlisted negotiation headers plus edge-set `X-Forwarded-Host`/`Proto` and a fresh `traceparent`; 404/410 evicts only after 24 h of stale grace. Pages-protocol requests read JSON entries (and fall back to page data embedded in cached HTML) only when the `X-VoidPages-Build` value fits the request; a stale-build reload answer is returned untouched and never evicts the entry.
- **Purge.** `POST /projects/:id/revalidate` purges the matching edge entries through the loopback Caddy admin route `POST /edge/isr/purge`, alongside the existing ISR KV purge, so `void project purge-cache` clears the edge copies (`all` or the requested paths, across deployments and hosts).

### Void compatibility

Noite implements the Void 1.18.1 platform contract. The per-deploy edge dispatch wrapper embeds a selected slice of `@void/edge` 1.18.1 (`void-headers`, `pages-protocol`, `https`, `pattern`, `headers`, `routing-rules`; MIT, voidzero-dev/void) generated into `apps/runner/src/api/void_platform/void_edge.gen.js` by `scripts/generate-void-edge.ts`, with the Noite glue (config injection, `/__void/*` bypass, entry wrapping) kept in `edge_wrap.rs`. ISR cache keys are pinned to `@void/isr` 1.18.1 by generated vectors in `apps/void-proxy/isr-vectors.json`. CI regenerates both from the pinned npm tarballs and fails on drift.

Hashed-asset fallback across deployment cutovers ports the dispatch behavior of Void design doc 0096 (`serveRecentDeploymentAsset` in `platform/packages/dispatch/src/index.ts`, MIT License): the runner lookup lives in `apps/runner/src/api/void_platform/asset_fallback.rs`, the edge retry in `apps/edge/asset_skew.go`, and CAS GC pins in `apps/runner/src/api/void_platform/cas_gc.rs`.

A redeploy leaves the previous deployments' immutable hashed assets reachable from their exact content-addressed URLs until those deployments fall outside the recent window: up to `RUNNER_VOID_ASSET_FALLBACK_DEPLOYS` prior deployments of the same target (default `3`, maximum `50`) and `RUNNER_VOID_ASSET_FALLBACK_WINDOW_S` seconds since they stopped serving (default `604800`, 7 days). This is intentional cutover safety, not a revocation mechanism; operators who need a redeploy to pull a previously public chunk offline immediately should set `RUNNER_VOID_ASSET_FALLBACK_DEPLOYS=0` (which disables fallback and drops the old-asset pins). HTML/navigation requests never fall back, fallback responses carry `X-Noite-Asset-Fallback: <deployment id>`, and gated or non-public previews serve them with `private` caching and `X-Content-Type-Options: nosniff`.
