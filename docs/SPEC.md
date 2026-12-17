# Noite v0.3 Architecture Specification (Farol + Hosted Profile)

> Historical pre-Farol (`0.2.x`) specs and roadmaps live in [docs/archive/](archive/).

## Overview

Noite (`v0.3`) is a single-container, self-hostable Workers-compatible PaaS and hosted execution platform powered by **Cello** (`ghcr.io/ryuzcorp/cello`), a headless Rust PID 1 daemon (**`apps/runner`**), custom Go-plugin **Caddy** (`edge/`), and S3-compatible object storage (bundled **RustFS** or external S3/R2).

### Core Runtime Topology

| Layer | Location | Role |
| --- | --- | --- |
| Headless runner (`noite-runner`) | `apps/runner/` | PID 1 supervisor, SQLite control store, `/api/v1`, `/v1`, and Void platform APIs (`apps/runner/src/api/`), scoped grants (`authority/`), generation-fenced deploys (`deployment_target/`), transfer/snapshot spools, and fleet orchestration (`host/`). |
| Edge ingress | `edge/` | Custom Caddy module enforcing host routing, TLS/ACME, and optional `edge-auth` / `publish-gate` checks. |
| Dashboard | `apps/dashboard/` | Browser-direct VICE web UI (`app.noite.now`) talking to the runner `/api/v1` API with scoped grants and pairing. |
| Operational host CLI | `apps/cli/` | Zero-dependency Rust `noite` binary for host lifecycle (`start`, `update`, `status`, `doctor`, `backup`, `restore`, etc.); app workflows stay in the Void CLI (`https://void.cloud/reference/cli`). |
| Container & ops scripts | `docker/` | `Dockerfile`, Compose overlays (`compose*.yaml`), `lib.sh`, `install.sh`, `uninstall.sh`, `doctor.sh`, `backup.sh`, `restore.sh`, `usage.sh`, and CI/e2e runners. |
| Docs & agent guides | `apps/website/`, `docs/agents/` | Self-hosting docs, CI/Replay/Sandbox specs, and agent instructions. |

### Tenancy Modes

1. **Single-team self-hosted (`single` / `multi`):** Single trusted team boundary with runner-owned principals, revocable scoped grants, `NOITE_MASTER_KEY` KEK derivation, optional per-fleet cgroup memory caps, and Replay network fencing.
2. **Hosted multi-tenant profile (`NOITE_TENANCY=hosted`):** Strict fail-closed execution substrate for upstream control planes (such as Outer): refuses self-hosted pairing/MCP/sandbox/replay/GitHub trust surfaces, binds tenant fleets behind signed publish manifests (`publish-gate`) and `edge-auth` hooks, and attributes audit rows to scoped service grants.

### Key Invariants

- **Clean break from `0.2.x`:** `apps/noite` (fleet #0 control UI) and native forge PRs are retired; the runner refuses pre-v2 database schemas at boot (`schema_version.rs`).
- **Generation-fenced activation:** `target.desired_sha` and `target.serving_sha` are distinct; stale async completions cannot overwrite a newer generation.
- **No silent credential or spool leaks:** Secrets are sealed with the instance KEK; orphaned transfer export spools are swept on boot and before each export.
- **Pinned supply chain:** Base images, Cello version/digest, Go/Node/Bun/RustFS versions, and engine manifest are checked in CI (`docker/check-versions.ts`, `docker/vendor-cello-manifest.ts`).

### Void compatibility

Noite implements the Void 1.17.1 platform contract. The per-deploy edge dispatch wrapper embeds a selected slice of `@void/edge` 1.17.1 (`pages-protocol`, `https`, `pattern`, `headers`, `routing-rules`; MIT, voidzero-dev/void) generated into `apps/runner/src/api/void_platform/void_edge.gen.js` by `docker/generate-void-edge.ts`, with the Noite glue (config injection, `/__void/*` bypass, entry wrapping) kept in `edge_wrap.rs`. ISR cache keys are pinned to `@void/isr` 1.17.1 by generated vectors in `apps/void-proxy/isr-vectors.json`. CI regenerates both from the pinned npm tarballs and fails on drift.
