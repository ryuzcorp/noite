<div align="center">

<a href="https://noite.now"><img src="apps/website/public/icon.svg" width="96" alt="Noite logo" /></a>

# Noite

**The app platform you own.**

A tiny, self-hostable PaaS for [Cello](https://cello.ryuz.eu) apps: `git push` deploys, with Durable Objects, SQL databases and object storage included.<br /> One command installs it, one image runs it, and your data lives in a bucket you own.

<a href="https://github.com/ryuzcorp/noite/actions/workflows/ci.yml"><img alt="CI" src="https://img.shields.io/github/actions/workflow/status/ryuzcorp/noite/ci.yml?branch=main&style=flat-square&label=ci" /></a> <a href="https://github.com/ryuzcorp/noite/tags"><img alt="Release" src="https://img.shields.io/github/v/tag/ryuzcorp/noite?include_prereleases&sort=semver&style=flat-square&label=release" /></a> <a href="https://github.com/ryuzcorp/noite/pkgs/container/noite"><img alt="Image" src="https://img.shields.io/badge/ghcr.io-ryuzcorp%2Fnoite-2496ED?style=flat-square&logo=docker&logoColor=white" /></a> <a href="LICENSE"><img alt="License" src="https://img.shields.io/github/license/ryuzcorp/noite?style=flat-square" /></a> <a href="https://discord.gg/WnVTMCTz74"><img alt="Discord" src="https://img.shields.io/badge/discord-join-5865F2?style=flat-square&logo=discord&logoColor=white" /></a>

**[Docs](https://noite.now/introduction/)** · **[Quickstart](https://noite.now/quickstart/)** · **[How it works](https://noite.now/how-it-works/)** · **[Changelog](CHANGELOG.md)** · **[Discord](https://discord.gg/WnVTMCTz74)**

<br />

<img src=".github/assets/dashboard.png" alt="The Noite dashboard: an app's overview with its 24-hour request metrics, its error list, and its D1, R2 and Durable Object storage" />

</div>

---

> [!IMPORTANT]
>
> Noite is in **beta**. It runs real apps, but read the [known limits](https://noite.now/self-hosting/known-limits/) before you invite people you would not give shell access to a shared server. Upgrades are announced in the [changelog](CHANGELOG.md), each with an "Operator action required" section.

```bash
curl -fsSL https://noite.now/run.sh | bash -s install
```

<sub>Ubuntu or Debian · amd64 or arm64 · 2 GB of RAM · no domain needed to try it</sub>

## Why Noite

- **Own the whole stack.** Your server, your bucket, your bill. Noite is open source (Apache-2.0); you pay for a VPS and storage, nothing else.
- **Bring your Workers app.** Many Cloudflare Workers apps move over as they are: deploy with the `wrangler.jsonc` you already have. Durable Objects, D1, R2, KV, Queues, Workflows, Cron and static assets run on Cello ([supported APIs](https://cello.ryuz.eu/cloudflare-compat)).
- **`git push` and it's live.** Every push to `main` installs, builds, runs your release command and deploys to `https://<slug>.<your-domain>`.
- **Scale to zero.** Apps idle for a day go to sleep and free their memory. The next request waits a few seconds while the app wakes, then is served normally: no splash page, no dropped request.
- **One bucket holds everything.** Git history, app storage and Noite's own state live in one S3 bucket. Lose the server and a fresh install restores itself from it.
- **Built to share.** Noite ID passkey sign-in, revocable scoped grants, and a sandbox for other people's code.

## Quickstart

### On a server

On a fresh Ubuntu or Debian server with ports 80 and 443 free:

```bash
curl -fsSL https://noite.now/run.sh | bash -s install
sudo noite up
```

`run.sh` installs only the `noite` CLI binary (Linux or macOS, amd64 or arm64). On the server, `noite up` installs Docker if missing, asks for a base domain (press Enter to use `<server-ip>.sslip.io`, which needs no DNS), writes `/opt/noite/.env` and `compose.yaml`, starts Noite and waits until it is ready. Re-run `noite update` to upgrade. Then mint the first operator on the server with `cd /opt/noite && sudo noite init` (which prints a one-time Noite ID signup link at `https://id.<domain>/signup#…`) and connect the console at `https://app.noite.now` to `https://api.<domain>` with that Noite ID passkey.

### On your machine

```bash
curl -fsSLO https://raw.githubusercontent.com/ryuzcorp/noite/main/docker/compose.yaml
docker compose up -d
```

The API is at `http://api.noite.localhost:9080` and apps are served at `http://<slug>.noite.localhost:9080`. Noite is headless: run `noite init` from the compose directory (or `noite-runner admin init` inside the container), then point a self-hosted console at that API origin with `CONSOLE_DEV=1` ([Console](https://noite.now/self-hosting/console/)).

### Deploy your first app

Create the project (for example `hello`) over the API with your operator grant ([Quickstart](https://noite.now/quickstart/)), then:

```bash
mkdir hello && cd hello
cat > wrangler.jsonc <<'EOF'
{ "name": "hello", "main": "index.js", "compatibility_date": "2026-09-01" }
EOF
echo 'export default { fetch: () => new Response("Hello from Noite") };' > index.js

git init -b main && git add -A && git commit -m "first deploy"
git remote add origin "https://git.<domain>/hello"
git push -u origin main
# → https://hello.<domain>
```

Git prompts for username `git` and a deploy token (a grant bearer with `project:deploy` on the app).

The full walkthrough is in the [Quickstart](https://noite.now/quickstart/).

## Features

|  |  |
| --- | --- |
| 🚀 **Deploys** | `git push` to `main`, Vite/Rsbuild/Wrangler builds with npm, pnpm, Yarn or Bun, release commands for migrations, and [one-click rollback](https://noite.now/apps/deploy/) to any earlier deploy. |
| 🤖 **CI deploys** | `noite deploy` ships a prebuilt `dist/` from GitHub Actions and comments the URL on your pull request ([CLI](https://noite.now/reference/cli/)). |
| 📈 **Observability** | Live logs, metrics over 24 h, 7 d or 30 d (requests, errors, latency, CPU), slow-request spans and error tracking for every app, with no collector to run ([Observe](https://noite.now/apps/observe/)). |
| 🗄️ **Data browser** | Browse each app's D1 tables, R2 objects and Durable Objects from the dashboard. |
| 🌐 **Domains & TLS** | Automatic `<slug>.<domain>` subdomains and custom domains, with certificates issued on demand. No wildcard certificate or DNS API needed. |
| 🔐 **Accounts** | Noite ID passkey sign-in for operators, invitations, and revocable scoped grants for teammates and headless clients. |
| 🛡️ **Tenant sandbox** | In multi-tenant mode, builds and apps run as unprivileged users behind an egress firewall, away from the platform's secrets and internal network. `cloud` is the full managed-cloud platform profile for mutually hostile tenants, with per-project uids and required scoped credentials ([Tenancy](https://noite.now/self-hosting/tenancy/)). |
| 🧱 **Edge protection** | Per-client, Git and per-app rate limits, with your own overrides and Cloudflare in front if you want it ([Protection](https://noite.now/self-hosting/protection/)). |
| 💾 **Operations** | Health checks (`/ready`, `make doctor`), backups and restore, release channels, and a Noite ID recovery link for a lost passkey ([Operations](https://noite.now/self-hosting/operations/)). |

## Install it your way

| Where | How |
| --- | --- |
| **Any VPS** | `curl -fsSL https://noite.now/run.sh \| bash -s install` then `sudo noite up` ([Install](https://noite.now/self-hosting/install/)) |
| **Docker Compose** | `docker compose -f docker/compose.yaml up -d`: every variable has a default |
| **Coolify** | A Docker Compose resource pointed at this repo ([Platforms](https://noite.now/self-hosting/platforms/)) |
| **Railway** | One service from the image, a volume at `/data`, and a bucket ([Platforms](https://noite.now/self-hosting/platforms/)) |

Installs follow a release channel: `ghcr.io/ryuzcorp/noite:alpha` by default (the newest promoted release, including betas). `stable` follows final releases only, and a version tag (`0.3.0-beta.15`) pins one release. For real installs, bring your own S3-compatible bucket (R2, S3, Tigris, GCS or Azure Blob); the bundled RustFS store is for getting started ([Storage](https://noite.now/self-hosting/storage/)).

Installs send one anonymous heartbeat a day — release, platform and counts, never domains, names, emails or IPs. It is opt-out: `NOITE_TELEMETRY=0` turns it off ([Telemetry](https://noite.now/self-hosting/telemetry/)).

## How it works

Noite ships as **one image**. The runner is PID 1 and supervises everything else:

```mermaid
flowchart LR
  user([Visitors]) --> caddy
  dev([git push]) --> caddy
  subgraph noite["noite container"]
    caddy["Caddy edge<br/>TLS · routing · compression · rate limits"]
    runner["noite-runner (Rust)<br/>API · Git · builds · telemetry"]
    fleets["Tenant apps<br/>one Cello fleet per app"]
    caddy --> runner
    caddy --> fleets
    runner -. supervises .-> caddy
    runner -. supervises .-> fleets
  end
  runner --> bucket[("S3 bucket<br/>git · app data · telemetry · state")]
  fleets --> bucket
```

- **Runner** ([`apps/runner`](apps/runner)): Git smart-HTTP, builds, deploys, the API, telemetry aggregation from the fleet's Parquet objects, and the edge configuration. Its SQLite state is snapshotted into the bucket.
- **Caddy**: TLS with on-demand certificates, host routing, compression and rate limits, configured by the runner through its admin API.
- **Tenant apps**: one Cello fleet per app, run as an unprivileged user, put to sleep when idle and woken by the next request.

More in [How it works](https://noite.now/how-it-works/) and [SPEC.md](SPEC.md).

## Development

You need Docker or Podman with Compose, and `make`.

```bash
cp .env.example .env
make up       # build the image from the tree and start
make dev      # cargo-watch runner, sources bind-mounted
make logs
make doctor   # codified health checks
make e2e      # image + doctor + Playwright; make e2e-isolation for multi-tenant (E2E_TENANCY=cloud make e2e for the cloud profile)
make help     # everything else: backup, restore, down, nuke
```

`make up PROJECT=other` runs the stack as the `other` compose project (its own containers, volumes and network) instead of `noite`; every compose target honours it. Ports still come from `.env`, so a second stack on the same host also needs `HTTP_PORT`/`HTTPS_PORT`/`RUSTFS_API_PORT`.

| URL                                  |               |
| ------------------------------------ | ------------- |
| http://noite.localhost:9080          | edge (Caddy)  |
| http://api.noite.localhost:9080      | runner API    |
| `http://<slug>.noite.localhost:9080` | deployed apps |

The dev base is `noite.localhost`, never bare `localhost`: every app and every preview environment then share one registrable domain, so cookies and sign-in are same-site across them. Browsers resolve every `*.localhost` host to loopback and treat it as a secure context.

| Path |  |
| --- | --- |
| [`apps/runner`](apps/runner) | Rust runner: deploys, fleets, edge config, telemetry, supervision |
| [`apps/dashboard`](apps/dashboard) | browser-direct console (VICE), hosted at app.noite.now |
| [`apps/website`](apps/website) | [noite.now](https://noite.now) and the docs |
| [`apps/cli`](apps/cli) | `noite` CLI: host ops, CI deploys, projects, sandboxes, Replay and CI workflows |
| [`apps/void-proxy`](apps/void-proxy) | Void platform proxy assets embedded in the runner |
| [`apps/void-sandbox`](apps/void-sandbox) | Void sandbox controller bundle baked into the image |
| [`apps/edge/`](apps/edge) | custom Caddy edge module: routing, TLS, edge cache |
| [`e2e/test`](e2e/test) | sample apps and the hostile-tenant isolation probe |
| [`docker/`](docker) | the Dockerfile, Compose files and the installer |

[AGENTS.md](AGENTS.md) holds the conventions every change must follow and indexes the task-specific pages under [docs/agents/](docs/agents); [SPEC.md](SPEC.md) is the design record. Run `bun x ultracite fix` before committing.

<details>
<summary><strong>Passkeys on a phone over the LAN</strong></summary>

Phones can't use passkeys over `http://<lan-ip>:9080` (not a secure context), and `*.localhost` resolves to the phone itself. Serve the dev stack as `https://noite.local` with [portless](https://github.com/vercel-labs/portless) LAN mode instead.

One-time setup (`:443` needs sudo):

```bash
npm install -g portless
portless alias noite 9080 # the route lives in ~/.portless and survives restarts
sudo firewall-cmd --permanent --add-service=https && sudo firewall-cmd --reload
```

Set `BETTER_AUTH_URL=https://noite.local` in `.env`. Passkeys bind to that origin, so the laptop and the phone share one credential namespace; with the stock default (`http://noite.localhost:9080`, derived from `BASE_DOMAIN`), a phone registering on `noite.local` fails with an rpID mismatch. In dev, `.env` is the only source needed.

Per boot:

```bash
make dev-host                       # serves the LAN IP and BETTER_AUTH_URL's host (noite.local)
portless proxy start --lan --https  # https://noite.local (accept sudo)
```

On the phone, install `~/.portless/ca.pem` as a trusted CA (iOS: open the file, install the profile, enable full trust; Android: Security → install CA certificate), open `https://noite.local`, and register a **fresh** passkey: `localhost` credentials never transfer. Android often can't resolve mDNS `.local` names; iOS works. `portless list` shows routes and `portless proxy stop` stops the proxy.

Tenant apps work the same way: with `noite.local` among the served hosts the runner also serves `<slug>.noite.local`, but each app needs its own alias before its name resolves (without one the browser says "Server Not Found"; Caddy is never reached):

```bash
portless alias test.noite 9080   # → https://test.noite.local
```

</details>

## Documentation

- [Introduction](https://noite.now/introduction/) and [Quickstart](https://noite.now/quickstart/)
- **Apps:** [deploy](https://noite.now/apps/deploy/), [build](https://noite.now/apps/build/), [configure](https://noite.now/apps/configure/), [observe](https://noite.now/apps/observe/)
- **Self-hosting:** [install](https://noite.now/self-hosting/install/), [storage](https://noite.now/self-hosting/storage/), [tenancy](https://noite.now/self-hosting/tenancy/), [platforms](https://noite.now/self-hosting/platforms/), [operations](https://noite.now/self-hosting/operations/), [known limits](https://noite.now/self-hosting/known-limits/)
- **Reference:** [API](https://noite.now/reference/api/), [CLI](https://noite.now/reference/cli/), [environment variables](https://noite.now/reference/environment-variables/), [limits](https://noite.now/reference/limits/)

## Community and support

- [Discord](https://discord.gg/WnVTMCTz74) for questions and help
- [GitHub Issues](https://github.com/ryuzcorp/noite/issues) for bugs and feature requests
- [SECURITY.md](SECURITY.md) to report a vulnerability privately

## License

[Apache-2.0](LICENSE). Noite runs apps on [Cello](https://cello.ryuz.eu), also Apache-2.0.
