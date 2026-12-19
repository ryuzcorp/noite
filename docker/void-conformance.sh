#!/bin/sh
# Void platform conformance replay (stack spec §13): drives the STOCK `void`
# CLI against a runner and checks the whole contract end to end.
#
#   RUNNER=http://localhost:9273 APP=vc APPROVE_TOKEN=<operator grant> RUNNER_TOKEN=<dev runner token>
#   [VICE_CREATE="bun ~/Developer/vice/packages/create-vice/dist/cli.js"]
#   PROJECT=voidsec sh docker/void-conformance.sh 2>&1 | tee /tmp/voidconform.log
#
# Prerequisites: a stack is up with the runner API on RUNNER (the CI lane
# boots the release image; `PROJECT=voidsec make dev` works too, with
# RUNNER_PORT/HTTP_PORT/HTTPS_PORT/RUSTFS_API_PORT offset when another stack
# holds the defaults), and APPROVE_TOKEN is an instance-scoped grant of an
# existing operator principal (mint over the admin socket, e.g.
# `docker compose -p <project> exec -T noite noite-runner admin grant create`).
# RUNNER defaults to http://localhost:$RUNNER_PORT; point it at the Caddy api
# host (e.g. http://api.noite.localhost:<caddy port>) when the runner API is
# only reachable through the edge. The script never touches another
# PROJECT's stack. Every step runs non-interactively: the browser login runs
# the real CLI callback flow under a pty, stdin is closed for `void deploy`,
# so the project-creation prompt auto-answers (upstream
# `createProjectFromSlug` on non-TTY).
#
# Hermetic on a clean machine: no stored `void` credential is needed (a fake
# `xdg-open` drives headless Chromium through the real Noite ID passkey
# sign-up, operator handoff and terminal approval), every CLI home/registry
# path is redirected into $WORK, the keychain entry is origin-scoped and
# deleted again in the last step, and the script asserts the real ~/.void is
# byte-identical afterwards.
set -eu

REPO_ROOT="$(CDPATH= cd -- "$(dirname "$0")/.." && pwd)"
PLAYWRIGHT_MODULE="$REPO_ROOT/e2e/node_modules/@playwright/test/index.mjs"
if [ ! -f "$PLAYWRIGHT_MODULE" ]; then
  echo "missing Playwright at $PLAYWRIGHT_MODULE; run \`bun install --frozen-lockfile\` first" >&2
  exit 1
fi

RUNNER="${RUNNER:-http://localhost:${RUNNER_PORT:-9173}}"
APP="${APP:-x}"
export RUNNER APP
VOID_BIN="${VOID_BIN:-void}"
# Scaffold command, word-split on use. Default is the published CLI; point at
# a local build to replay an unreleased template fix, e.g.
# VICE_CREATE="bun ~/Developer/vice/packages/create-vice/dist/cli.js".
VICE_CREATE="${VICE_CREATE:-bunx create-vice@latest}"
WORK="${WORK:-/tmp/voidaccept-$$}"

log() { printf '\n### %s\n' "$*"; }
need() { command -v "$1" >/dev/null 2>&1 || { echo "missing: $1" >&2; exit 1; }; }
need curl; need python3; need script; need git; need "$VOID_BIN"
# The scaffold command's first word must resolve; the rest are its args.
set -- $VICE_CREATE
command -v "$1" >/dev/null 2>&1 || { echo "scaffold command not found: $1 (set VICE_CREATE)" >&2; exit 1; }
# The pinned 1.17.1 CLI reads `/capabilities` for manifest v10 worker
# settings and `cloudflare.ai`; older CLIs in the matrix do not know them.
CLI_VERSION=$("$VOID_BIN" --version 2>&1 | grep -Eo '[0-9]+\.[0-9]+\.[0-9]+' | head -1 || true)
HAVE_V10=$(python3 - "$CLI_VERSION" <<'PYEOF'
import sys
parts = [int(p) for p in (sys.argv[1] or "0.0.0").split(".")][:3]
parts += [0] * (3 - len(parts))
print("1" if tuple(parts) >= (1, 17, 1) else "")
PYEOF
)

[ -n "${APPROVE_TOKEN:-}" ] || { echo "APPROVE_TOKEN is required" >&2; exit 1; }
# A leaked project token in the environment would shadow the human login for
# every CLI call below (and trip the human-grant checks): fail loudly.
[ -z "${VOID_TOKEN:-}" ] || { echo "VOID_TOKEN is set; unset it first" >&2; exit 1; }

mkdir -p "$WORK"

# Credential isolation: the stock CLI keeps its connection registry under
# $VOID_PLATFORM_REGISTRY_DIR (default ~/.void/platforms) and its tokens in
# the system keychain (origin-scoped account) with a ~/.void/config.json
# fallback. Redirect every file path into $WORK, so a clean machine stays
# clean and the real ~/.void is never read or written. The keychain entry
# cannot collide with another stack's (the account hashes the origin URL,
# so a port-offset RUNNER is a different account) and the last step deletes
# it again and proves the real registry is untouched. (The CLI reads no
# VOID_HOME; HOME is the isolation that matters.)
REAL_HOME="$HOME"
# Playwright installs into the real HOME's cache; keep that path while the
# CLI itself runs under the scratch HOME above.
export PLAYWRIGHT_BROWSERS_PATH="${PLAYWRIGHT_BROWSERS_PATH:-$REAL_HOME/.cache/ms-playwright}"
export HOME="$WORK/home" && mkdir -p "$HOME"
export VOID_PLATFORM_REGISTRY_DIR="$WORK/platforms" && mkdir -p "$VOID_PLATFORM_REGISTRY_DIR"
REAL_REG="$REAL_HOME/.void/platforms/registry.json"
REAL_CFG="$REAL_HOME/.void/config.json"
# The scaffolder commits the new app; a clean machine has no git identity,
# so seed the throwaway HOME (never the real ~/.gitconfig).
git config --global user.email "void-conformance@example.invalid"
git config --global user.name "void-conformance"
if [ -f "$REAL_REG" ]; then REAL_REG_SUM="$(sha256sum "$REAL_REG" | cut -d' ' -f1)"; else REAL_REG_SUM="absent"; fi
if [ -f "$REAL_CFG" ]; then REAL_CFG_SUM="$(sha256sum "$REAL_CFG" | cut -d' ' -f1)"; else REAL_CFG_SUM="absent"; fi

# Fake browser: performs the real operator sign-in instead of opening a
# visible window. The stock CLI opens /auth/login with xdg-open (it honors no
# BROWSER variable) and parks a localhost callback; this script mints a
# one-time operator invitation with the CI grant, drives headless Chromium
# through passkey sign-up on id.<base>, follows the handoff back to the API,
# approves the terminal login, and lets the page deliver the code to the
# CLI's localhost callback. Any failure is delivered to the callback as
# ?error=, so the CLI exits at once instead of waiting out its 5-minute login
# timeout.
mkdir -p "$WORK/bin"
cat > "$WORK/browser-login.mjs" <<'FAKE'
import { appendFileSync } from 'node:fs';
const { chromium } = await import('file://' + process.env.CONFORMANCE_PLAYWRIGHT_MODULE);

const logPath = process.env.CONFORMANCE_BROWSER_LOG;
const log = (...args) => {
  if (logPath) appendFileSync(logPath, args.map(String).join(' ') + '\n');
};
const loginUrl = process.argv[2];
let redirect = '';
try {
  redirect = new URL(loginUrl).searchParams.get('redirect') || '';
} catch {}
const failCallback = async () => {
  if (!redirect) return;
  const sep = redirect.includes('?') ? '&' : '?';
  try {
    await fetch(redirect + sep + 'error=harness_failed');
  } catch {}
};
let browser;
try {
  if (!loginUrl) throw new Error('missing login URL');
  const runner = process.env.RUNNER;
  const approveToken = process.env.APPROVE_TOKEN;
  if (!runner || !approveToken) throw new Error('RUNNER and APPROVE_TOKEN are required');
  const inviteRes = await fetch(`${runner}/api/v1/invites`, {
    method: 'POST',
    headers: {
      authorization: `Bearer ${approveToken}`,
      'content-type': 'application/json',
    },
    body: JSON.stringify({
      label: `void-conformance-browser-${Date.now()}`,
      resource: { type: 'instance' },
      scopes: ['instance:admin'],
    }),
  });
  const inviteText = await inviteRes.text();
  if (!inviteRes.ok) throw new Error(`invite create HTTP ${inviteRes.status}: ${inviteText.slice(0, 300)}`);
  const invite = JSON.parse(inviteText);
  if (!invite.invite_url) throw new Error(`invite create returned no invite_url: ${inviteText.slice(0, 300)}`);

  browser = await chromium.launch({ headless: true });
  const context = await browser.newContext();
  const page = await context.newPage();
  const cdp = await context.newCDPSession(page);
  await cdp.send('WebAuthn.enable', { enableUI: false });
  const { authenticatorId } = await cdp.send('WebAuthn.addVirtualAuthenticator', {
    options: {
      hasResidentKey: true,
      hasUserVerification: true,
      automaticPresenceSimulation: true,
      isUserVerified: true,
      protocol: 'ctap2',
      transport: 'internal',
    },
  });

  await page.goto(invite.invite_url);
  await page.locator('#invite').waitFor({ state: 'visible', timeout: 30000 });
  await page.locator('#signup').click();
  await page.waitForURL('**/auth/account', { timeout: 30000 });
  const apiOrigin = new URL(page.url()).origin;
  log('signed up through invite at', page.url());

  // The stock CLI is pointed at the raw loopback RUNNER and therefore opens
  // the login page on localhost; serve that page from the public API origin
  // so the browser's handoff cookie and session land on the same host.
  const publicLogin = new URL(loginUrl);
  const api = new URL(apiOrigin);
  publicLogin.protocol = api.protocol;
  publicLogin.host = api.host;
  await page.goto(publicLogin.toString());
  await page.locator('#approve').waitFor({ state: 'visible', timeout: 30000 });
  log('approval page at', page.url());
  await page.locator('#approve').click();
  await page.waitForURL(
    (url) => url.hostname === 'localhost' && url.pathname === '/callback',
    { timeout: 30000 }
  );
  await page.waitForLoadState('load').catch(() => {});
  log('delivered callback', page.url());
  await cdp.send('WebAuthn.removeVirtualAuthenticator', { authenticatorId }).catch(() => {});
} catch (error) {
  log('ERROR', error && error.stack ? error.stack : String(error));
  await failCallback();
  process.exitCode = 1;
} finally {
  if (browser) await browser.close().catch(() => {});
}
FAKE
cat > "$WORK/bin/xdg-open" <<'FAKE'
#!/bin/sh
export CONFORMANCE_PLAYWRIGHT_MODULE="$PLAYWRIGHT_MODULE"
export CONFORMANCE_BROWSER_LOG="$WORK/browser-login.log"
export PLAYWRIGHT_BROWSERS_PATH
exec node "$WORK/browser-login.mjs" "$@" >>"$WORK/browser-login.log" 2>&1
FAKE
chmod +x "$WORK/bin/xdg-open"
export PATH="$WORK/bin:$PATH" WORK PLAYWRIGHT_MODULE

# IDs and the app URL come from the API (the CLI status table is human-only).
proj_field() {
  curl -s "$RUNNER/projects" -H "Authorization: Bearer $APPROVE_TOKEN" | python3 -c "
import json,sys,os
slug, field = os.environ['APP'], sys.argv[1]
ps = json.load(sys.stdin)
print(next(p[field] for p in ps if p['slug'] == slug))" "$1"
}
# IDs for any slug (proj_field covers $APP).
proj_slug_field() {
  slug="$1"; field="$2"
  curl -s "$RUNNER/projects" -H "Authorization: Bearer $APPROVE_TOKEN" | python3 -c "
import json,sys
slug, field = sys.argv[1], sys.argv[2]
ps = json.load(sys.stdin)
print(next(p[field] for p in ps if p['slug'] == slug))" "$slug" "$field"
}
# Block until no deployment on the slug is driving (pending/uploading/
# migrating/prerendering). Steps that race a previous attempt (the CI
# deploy in step 9, the Slice D cancel/conflict probes) call this first
# instead of sleeping a fixed amount.
wait_settled() {
  slug="$1"
  id="$(proj_slug_field "$slug" id)"
  i=0
  while [ "$i" -lt 60 ]; do
    driving="$(curl -s "$RUNNER/projects/$id/deployments" -H "Authorization: Bearer $APPROVE_TOKEN" | python3 -c "
import json,sys
d = json.load(sys.stdin)
act = d.get('activeDeploymentId')
open_rows = [x for x in d['deployments'] if x['id'] != act and x.get('status') not in ('live', 'canceled', 'failed', 'stopped')]
print(' '.join(x['id'][:8] + ':' + str(x.get('status')) for x in open_rows))")"
    [ -z "$driving" ] && { echo "settled: $slug ok"; return 0; }
    echo "waiting on $slug: $driving"
    sleep 5
    i=$((i + 1))
  done
  echo "FAIL: $slug never settled: $driving"
  exit 1
}

cd "$WORK"
log "1. discovery"
curl -s "$RUNNER/.well-known/void-platform" | tee "$WORK/discovery.json" | python3 -c "
import json,sys
d = json.load(sys.stdin)
assert d['authenticationProviders'] == ['noite'], d
assert d['directWorkerUpload'] is True, d
assert d['workerModuleStore'] is True, d
# customDomains is backed by the domain service, sandbox follows the install's
# sandbox flag (stack spec §14 slice 2), ai and workersAi both follow the
# operator AI upstream (NOITE_AI_BASE_URL) and email follows SMTP; every other
# capability stays off.
caps = d['capabilities']
assert caps.get('customDomains') is True, caps
assert isinstance(caps.get('workersAi'), bool), caps
assert caps.get('ai') is caps.get('workersAi'), caps
assert isinstance(caps.get('email'), bool), caps
assert all(v is False for k, v in caps.items() if k not in ('sandbox', 'customDomains', 'workersAi', 'ai', 'email')), caps
assert isinstance(caps.get('sandbox'), bool), caps
print('displayName:', d['displayName'], '| version:', d['platformVersion'], '| domain:', d['applicationDomain'], '| sandbox plane:', caps['sandbox'], '| workersAi:', caps.get('workersAi'))
"
AI_ENABLED=$(python3 -c "import json; print('1' if json.load(open('$WORK/discovery.json'))['capabilities'].get('workersAi') else '')")
AI_BOOL=$(python3 -c "import json; print(json.load(open('$WORK/discovery.json'))['capabilities'].get('workersAi') is True)")
if [ "$HAVE_V10" = 1 ]; then
  curl -s "$RUNNER/capabilities" | python3 -c "
import json,sys
c = json.load(sys.stdin)
assert c.get('originalSources') is True, c
assert c.get('workersAi') is $AI_BOOL, c
assert c.get('workerSettings') is True, c
print('deploy capabilities: originalSources + workersAi + workerSettings ok')
"
else
  curl -s "$RUNNER/capabilities" | python3 -c "
import json,sys
c = json.load(sys.stdin)
assert c.get('originalSources') is True, c
print('deploy capabilities: originalSources ok')
"
fi
# Step 12c runs only where the plane is advertised; a genuinely planeless
# stack skips it with an explicit line instead of failing the gate.
SBX_PLANE=$(python3 -c "import json; print('1' if json.load(open('$WORK/discovery.json'))['capabilities']['sandbox'] else '')")

log "2. connect + browser login (headless Chromium passkey handoff)"
# The CLI only attempts the browser flow on a TTY (otherwise it bails with
# a --no-login hint), so this step runs under a pty; the fake xdg-open on
# PATH runs headless Chromium through the real Noite ID handoff and approval,
# exactly like an operator would.
script -qfec "$VOID_BIN connect $RUNNER" /dev/null >"$WORK/connect.log" 2>&1
tail -2 "$WORK/connect.log"
grep -q "Connected to" "$WORK/connect.log" || { echo "connect failed"; cat "$WORK/connect.log"; exit 1; }

log "3. scaffold the stock VICE app template"
# shellcheck disable=SC2086: VICE_CREATE is a word-split command + args.
[ -d "$WORK/$APP" ] || $VICE_CREATE "$APP" --template app --yes >"$WORK/scaffold.log" 2>&1 \
  || { echo "scaffold failed:"; tail -20 "$WORK/scaffold.log"; exit 1; }
# The stock CLI's deploy-time prerender boots Miniflare, which needs a
# database_id on every D1 binding (fixed in the template; fail loudly if it
# regresses — the ID never reaches our manifest, we read binding names only).
grep -q 'database_id' "$WORK/$APP/void.config.ts" \
  || { echo "template void.config.ts lost database_id; refusing to deploy"; exit 1; }
# D1-backed route: the stock template ships no D1 queries, so add a tiny
# page + migration that reads real rows through env.DB. The loader keeps a
# CREATE TABLE backstop (migrations run pre-activation, but a fresh local
# DB under `vite preview` would otherwise miss the table).
if ! grep -rq 'env\.DB\.' "$WORK/$APP/pages/" 2>/dev/null; then
  cat > "$WORK/$APP/db/migrations/0001_conformance.sql" <<'SQL'
CREATE TABLE IF NOT EXISTS conformance_kv (k TEXT PRIMARY KEY, v TEXT NOT NULL);
INSERT OR IGNORE INTO conformance_kv (k, v) VALUES ('seed', 'd1-live');
SQL
  cat > "$WORK/$APP/pages/d1check.server.ts" <<'TS'
import { env } from "cloudflare:workers";
import { defineHandler, defineHead } from "void";

export interface Props {
  rows: number;
  seed: string;
}

export const loader = defineHandler(async (): Promise<Props> => {
  await env.DB.prepare(
    "CREATE TABLE IF NOT EXISTS conformance_kv (k TEXT PRIMARY KEY, v TEXT NOT NULL)",
  ).run();
  await env.DB.prepare(
    "INSERT OR IGNORE INTO conformance_kv (k, v) VALUES ('seed', 'd1-live')",
  ).run();
  const count = await env.DB.prepare("SELECT COUNT(*) AS n FROM conformance_kv").first<{ n: number }>();
  const seed = await env.DB.prepare("SELECT v FROM conformance_kv WHERE k = 'seed'").first<{ v: string }>();
  return { rows: count?.n ?? 0, seed: seed?.v ?? "missing" };
});

export const head = defineHead(() => ({ title: "D1 check" }));
TS
  cat > "$WORK/$APP/pages/d1check.tsx" <<'TSX'
import type { Props } from "./d1check.server.ts";

export default function D1Check({ rows, seed }: Props) {
  return (
    <main>
      <h1>d1check</h1>
      <p data-testid="d1rows">rows: {rows}</p>
      <p data-testid="d1seed">seed: {seed}</p>
    </main>
  );
}
TSX
  echo "added d1check page + migration"
fi
# Pin the manifest's worker compatibility date and prove it reaches the
# deployed runtime: 2026-11-01 is before the Temporal gate (2026-12-01), so
# `Temporal` must stay absent even though the deploy day exposes it.
python3 - "$WORK/$APP/void.config.ts" <<'PYEOF'
import re, sys
path = sys.argv[1]
text = open(path).read()
patched, count = re.subn(
    r'(compatibility_date:\s*")[0-9]{4}-[0-9]{2}-[0-9]{2}(")',
    r'\g<1>2026-11-01\g<2>',
    text,
    count=1,
)
assert count == 1, "void.config.ts has no worker compatibility_date"
open(path, "w").write(patched)
print("compatibility_date pinned to 2026-11-01")
PYEOF
cat > "$WORK/$APP/pages/temporalcheck.server.ts" <<'TS'
import { defineHandler, defineHead } from "void";

export interface Props {
  temporal: string;
}

export const loader = defineHandler(async (): Promise<Props> => ({
  temporal: typeof (globalThis as { Temporal?: unknown }).Temporal,
}));

export const head = defineHead(() => ({ title: "Temporal check" }));
TS
cat > "$WORK/$APP/pages/temporalcheck.tsx" <<'TSX'
import type { Props } from "./temporalcheck.server.ts";

export default function TemporalCheck({ temporal }: Props) {
  return (
    <main>
      <h1>temporalcheck</h1>
      <p data-testid="temporal">temporal: {temporal}</p>
    </main>
  );
}
TSX
cd "$WORK/$APP"
# The pinned 1.17.1 CLI sends manifest v10 worker settings and the
# `cloudflare.ai` binding; older CLIs in the matrix do not understand those
# config fields, so only patch the fixture when the CLI supports them.
if [ "$HAVE_V10" = 1 ]; then
  V10_FIELDS='    version_metadata: { binding: "VERSION" },
    limits: { subrequests: 50 },
    placement: { mode: "smart" },
'
  if [ "$AI_ENABLED" = 1 ]; then
    V10_FIELDS="${V10_FIELDS}    ai: { binding: \"AI\" },
"
  fi
  python3 - "$WORK/$APP/void.config.ts" "$V10_FIELDS" <<'PYEOF'
import sys
path, fields = sys.argv[1], sys.argv[2]
text = open(path).read()
anchor = "  cloudflare: {\n"
assert anchor in text, "void.config.ts has no cloudflare block"
text = text.replace(anchor, anchor + fields, 1)
open(path, "w").write(text)
print("worker settings added to fixture config")
PYEOF
  cat > "$WORK/$APP/pages/metacheck.server.ts" <<'TS'
import { env } from "cloudflare:workers";
import { defineHandler, defineHead } from "void";

export interface Props {
  id: string;
  tag: string;
  timestamp: string;
}

export const loader = defineHandler(async (): Promise<Props> => {
  const metadata = (
    env as unknown as {
      VERSION?: { id?: string; tag?: string; timestamp?: string };
    }
  ).VERSION;
  return {
    id: metadata?.id ?? "",
    tag: metadata?.tag ?? "",
    timestamp: metadata?.timestamp ?? "",
  };
});

export const head = defineHead(() => ({ title: "Version check" }));
TS
  cat > "$WORK/$APP/pages/metacheck.tsx" <<'TSX'
import type { Props } from "./metacheck.server.ts";

export default function MetaCheck({ id, tag, timestamp }: Props) {
  return (
    <main>
      <h1>metacheck</h1>
      <p data-testid="versionid">version: {id}</p>
      <p data-testid="versiontag">tag: {tag}</p>
      <p data-testid="versiontimestamp">timestamp: {timestamp}</p>
    </main>
  );
}
TSX
  cat > "$WORK/$APP/pages/aicheck.server.ts" <<'TS'
import { env } from "cloudflare:workers";
import { defineHandler, defineHead } from "void";

export interface Props {
  response: string;
}

export const loader = defineHandler(async (): Promise<Props> => {
  const ai = (
    env as unknown as {
      AI?: { run: (model: string, inputs: unknown) => Promise<unknown> };
    }
  ).AI;
  if (!ai) return { response: "missing-ai-binding" };
  const result = await ai.run("@cf/meta/llama-3.3-70b-instruct-fp8-fast", {
    prompt: "ping",
  });
  const text =
    result &&
    typeof result === "object" &&
    "response" in result &&
    typeof (result as { response: unknown }).response === "string"
      ? (result as { response: string }).response
      : JSON.stringify(result);
  return { response: text };
});

export const head = defineHead(() => ({ title: "AI check" }));
TS
  cat > "$WORK/$APP/pages/aicheck.tsx" <<'TSX'
import type { Props } from "./aicheck.server.ts";

export default function AiCheck({ response }: Props) {
  return (
    <main>
      <h1>aicheck</h1>
      <p data-testid="airesponse">ai: {response}</p>
    </main>
  );
}
TSX
fi

log "4. first deploy (stdin closed: project auto-creates)"
"$VOID_BIN" deploy --platform void --project "$APP" </dev/null 2>&1 | tail -8

log "5. link + status + serve check"
"$VOID_BIN" project link "$APP" 2>&1 | tail -1
"$VOID_BIN" project status "$APP" 2>&1 | tail -6
APP_ID=$(proj_field id)
PROJ_URL=$(proj_field url)
echo "project url: $PROJ_URL"
curl -s -o /dev/null -w "home: %{http_code}\n" "$PROJ_URL/"
curl -s "$PROJ_URL/d1check" | grep -q 'seed: d1-live' && echo "d1check serves real D1 rows: ok" || { echo "FAIL: d1check D1 rows"; exit 1; }
TEMPORAL_HTML=$(curl -s "$PROJ_URL/temporalcheck")
printf '%s\n' "$TEMPORAL_HTML" | grep -qF 'temporal: undefined' \
  && echo "manifest compatibilityDate reaches the Worker runtime: ok" \
  || { echo "FAIL: compatibilityDate runtime (want Temporal undefined for 2026-11-01)"; printf '%s\n' "$TEMPORAL_HTML"; exit 1; }
if [ "$HAVE_V10" = 1 ]; then
  ACTIVE_ID=$(curl -s "$RUNNER/projects/$APP_ID/deployments" -H "Authorization: Bearer $APPROVE_TOKEN" | python3 -c "
import json,sys
print(json.load(sys.stdin)['activeDeploymentId'])")
  META_HTML=$(curl -s "$PROJ_URL/metacheck")
  printf '%s\n' "$META_HTML" | grep -qF "version: $ACTIVE_ID" \
    && echo "versionMetadata id matches the active deployment: ok" \
    || { echo "FAIL: versionMetadata id mismatch (want $ACTIVE_ID)"; printf '%s\n' "$META_HTML"; exit 1; }
  if [ "$AI_ENABLED" = 1 ]; then
    AI_HTML=$(curl -s "$PROJ_URL/aicheck")
    printf '%s\n' "$AI_HTML" | grep -qF "ai: pong" \
      && echo "AI binding works through Cello: ok" \
      || { echo "FAIL: AI binding response"; printf '%s\n' "$AI_HTML"; exit 1; }
  fi
fi

log "C. edge rules + revalidate (slice C)"
# Redirect + header rules ship in void.config.ts routing; the uploaded
# worker serves them (run_worker_first /** routes every request
# worker-first), assetConfig translates into the Cello assets block, and
# alwaysUseHttps stays refused (no TLS termination). Timed ISR
# (revalidate seconds) needs no endpoint: the app worker enforces it
# against the ISR KV namespace.
python3 - "$WORK/$APP/void.config.ts" <<'PYEOF'
import sys
path = sys.argv[1]
text = open(path).read()
anchor = "export default defineConfig({"
assert anchor in text, "void.config.ts has no defineConfig"
routing = """  routing: {
    redirects: { "/old-voidc": { to: "/d1check", status: 308 }, "/greet/:name": "/d1check" },
    rewrites: { "/r-check": "/d1check" },
    headers: { "/d1check": ["x-voidc-edge-ssr: slice-c"], "/favicon.svg": ["x-voidc-edge: slice-c"], "/*": ["x-voidc-edge-all: slice-e"] },
  },
"""
text = text.replace(anchor, anchor + "\n" + routing, 1)
open(path, "w").write(text)
print("routing appended")
PYEOF
"$VOID_BIN" deploy --platform void --project "$APP" </dev/null 2>&1 | tail -2
# 308 + Location (exact and :param-capture), the rewrite served at its own
# URL, headers on the SSR response (wrapper, worker-served) and on an
# asset response, plus the `/*` wildcard the WebSocket step asserts again.
curl -s -o /dev/null -D - "$PROJ_URL/old-voidc" | grep -qi 'location: /d1check' && echo "redirect 308: ok" || { echo "FAIL: redirect 308"; exit 1; }
curl -s -o /dev/null -D - "$PROJ_URL/greet/ada" | grep -qi 'location: /d1check' && echo "redirect param: ok" || { echo "FAIL: redirect param"; exit 1; }
curl -s "$PROJ_URL/r-check" | grep -q 'seed: d1-live' && echo "rewrite serves: ok" || { echo "FAIL: rewrite serves"; exit 1; }
curl -s -D - -o /dev/null "$PROJ_URL/d1check" | grep -qi 'x-voidc-edge-ssr: slice-c' && echo "header rule ssr: ok" || { echo "FAIL: header rule ssr"; exit 1; }
curl -s -D - -o /dev/null "$PROJ_URL/favicon.svg" | grep -qi 'x-voidc-edge: slice-c' && echo "header rule asset: ok" || { echo "FAIL: header rule asset"; exit 1; }
curl -s "$PROJ_URL/d1check" | grep -q 'seed: d1-live' && echo "redirect target serves: ok" || { echo "FAIL: redirect target serves"; exit 1; }
# alwaysUseHttps:true is refused loudly, never silently dropped.
HTTPS_CODE=$(curl -s -o "$WORK/https-refusal.json" -w "%{http_code}" -X POST "$RUNNER/projects/$APP_ID/deploy" \
  -H "Authorization: Bearer ${APPROVE_TOKEN}" -H 'Content-Type: application/json' \
  -d '{"manifest":{"version":7,"alwaysUseHttps":true},"assetManifest":{}}')
if [ "$HTTPS_CODE" = 400 ] && grep -q 'alwaysUseHttps is not supported' "$WORK/https-refusal.json"; then
  echo "alwaysUseHttps refused 400: ok"
else
  echo "FAIL: alwaysUseHttps refusal (http $HTTPS_CODE)"; cat "$WORK/https-refusal.json"; exit 1
fi
# Full purge through the stock CLI (exit code is the assertion: a clipped
# `| tail -2` would mask a CLI failure), then a path-scoped purge through
# the API (the CLI only ever sends {all:true}).
"$VOID_BIN" project purge-cache >"$WORK/purge.log" 2>&1 && tail -2 "$WORK/purge.log" \
  || { echo "FAIL: purge-cache"; cat "$WORK/purge.log"; exit 1; }
curl -s -X POST "$RUNNER/projects/$APP_ID/revalidate" \
  -H "Authorization: Bearer $APPROVE_TOKEN" -H 'Content-Type: application/json' \
  -d '{"paths":["/d1check"]}' | tee "$WORK/path-revalidate.json" | grep -q '"ok":true' \
  && echo "path revalidate: ok" || { echo "FAIL: path revalidate"; cat "$WORK/path-revalidate.json"; exit 1; }

log "6. logs"
"$VOID_BIN" project logs 2>&1 | tail -5

log "7. second deploy, then rollback to the first"
"$VOID_BIN" deploy --platform void --project "$APP" </dev/null 2>&1 | tail -2
FIRST=$(curl -s "$RUNNER/projects/$APP_ID/deployments" -H "Authorization: Bearer $APPROVE_TOKEN" | python3 -c "
import json,sys
d = json.load(sys.stdin)
win = [x for x in d['deployments'] if x['id'] != d['activeDeploymentId']]
print(win[-1]['id'] if win else '')")
echo "rolling back to: $FIRST"
[ -n "$FIRST" ] && "$VOID_BIN" project rollback "$FIRST" 2>&1 | tail -3
curl -s -o /dev/null -w "home after rollback: %{http_code}\n" "$PROJ_URL/"

log "8. secrets (CLI list; put/delete via API — the CLI requires an env.ts the template lacks)"
SECRET_NAME="VOID_CONFORMANCE_TEST"
curl -s -X PUT "$RUNNER/projects/$APP_ID/secrets/$SECRET_NAME" \
  -H "Authorization: Bearer $APPROVE_TOKEN" -H 'Content-Type: application/json' \
  -d '{"value":"s3cr3t-ok"}' | grep -q '"ok":true' && echo "put: ok" || { echo "FAIL: secret put"; exit 1; }
"$VOID_BIN" secret list 2>&1 | grep -q "$SECRET_NAME" && echo "list: ok" || { echo "FAIL: secret list"; exit 1; }
curl -s "$RUNNER/projects/$APP_ID/secrets" -H "Authorization: Bearer $APPROVE_TOKEN" >"$WORK/secrets-list.json"
[ -s "$WORK/secrets-list.json" ] || { echo "FAIL: secret list empty"; exit 1; }
grep -q s3cr3t "$WORK/secrets-list.json" && { echo "FAIL: value printed"; exit 1; } || echo "value never printed: ok"
curl -s -X DELETE "$RUNNER/projects/$APP_ID/secrets/$SECRET_NAME" \
  -H "Authorization: Bearer $APPROVE_TOKEN" | grep -q '"ok":true' && echo "delete: ok" || { echo "FAIL: secret delete"; exit 1; }

log "8b. remote data plane (slice B: db --remote, requests, logs --deployment)"
# Out-of-band D1 over the same apply path the deploy uses, plus the
# requests feed and per-attempt log attribution. All stock-CLI driven.
# The template's db/migrations holds the deploy-time files; the probe files
# below are self-contained (their own tables) and are verified end to end.
# `db status` never prints "up to date" (its outro is `N migration(s)[, N
# pending locally][, N pending remotely]`); those exact strings are asserted
# below, and every gate fails loudly — a silent `grep -q ... && echo ok`
# would pass a broken remote plane as green.
MIGDIR="$WORK/$APP/db/migrations"
[ -d "$MIGDIR" ] || { echo "FAIL: no db/migrations in template"; exit 1; }
# The deploy applied the template files remotely: nothing may read pending
# remotely (locally everything is pending — the local D1 is never migrated
# in a remote-only flow — so only the remote part is asserted).
STATUS_OUT=$("$VOID_BIN" db status 2>&1)
printf '%s\n' "$STATUS_OUT" | tail -4
printf '%s\n' "$STATUS_OUT" | grep -q "migration" \
  || { echo "FAIL: db status shows no migration count"; exit 1; }
if printf '%s\n' "$STATUS_OUT" | grep -q "pending remotely"; then
  echo "FAIL: deploy-time migrations still read pending remotely:"
  printf '%s\n' "$STATUS_OUT"
  exit 1
fi
echo "status after deploy: no remote-pending: ok"
NEXT=$(python3 -c "
import os, re
names = sorted(f for f in os.listdir('$MIGDIR') if re.match(r'^\d{4}_', f) and f.endswith('.sql'))
last = int(names[-1].split('_')[0]) if names else 0
print(f'{last+1:04d}_void_conformance.sql')")
printf 'CREATE TABLE IF NOT EXISTS void_conformance (id INTEGER PRIMARY KEY, note TEXT);\n' > "$MIGDIR/$NEXT"
echo "probe migration: $NEXT"
# The new file reads pending in both columns.
STATUS_OUT=$("$VOID_BIN" db status 2>&1)
printf '%s\n' "$STATUS_OUT" | tail -4
printf '%s\n' "$STATUS_OUT" | grep -q "1 pending remotely" \
  || { echo "FAIL: probe migration does not read pending remotely"; exit 1; }
echo "status shows probe pending remotely: ok"
MIGRATE_OUT=$("$VOID_BIN" db migrate --remote 2>&1)
printf '%s\n' "$MIGRATE_OUT" | tail -3
printf '%s\n' "$MIGRATE_OUT" | grep -q "Applied 1 migration to remote database" \
  || { echo "FAIL: migrate did not apply exactly the probe file"; exit 1; }
echo "migrate applied exactly the probe: ok"
# The probe now reads applied remotely (locally it stays pending).
STATUS_OUT=$("$VOID_BIN" db status 2>&1)
printf '%s\n' "$STATUS_OUT" | tail -4
if printf '%s\n' "$STATUS_OUT" | grep -q "pending remotely"; then
  echo "FAIL: applied probe still reads pending remotely:"
  printf '%s\n' "$STATUS_OUT"
  exit 1
fi
echo "status after migrate: no remote-pending: ok"
# A re-run applies nothing and says so in the CLI's own words.
REMIGRATE_OUT=$("$VOID_BIN" db migrate --remote 2>&1)
printf '%s\n' "$REMIGRATE_OUT" | tail -2
printf '%s\n' "$REMIGRATE_OUT" | grep -q "Remote database is up to date." \
  || { echo "FAIL: re-run migrate did not report up to date"; exit 1; }
echo "re-run migrate is a no-op: ok"
# One more file proves only the newcomer applies.
NEXT2=$(python3 -c "
import os, re
names = sorted(f for f in os.listdir('$MIGDIR') if re.match(r'^\d{4}_', f) and f.endswith('.sql'))
last = int(names[-1].split('_')[0]) if names else 0
print(f'{last+1:04d}_void_conformance2.sql')")
printf 'CREATE TABLE IF NOT EXISTS void_conformance2 (id INTEGER PRIMARY KEY, note TEXT);\n' > "$MIGDIR/$NEXT2"
echo "second probe migration: $NEXT2"
MIGRATE_OUT=$("$VOID_BIN" db migrate --remote 2>&1)
printf '%s\n' "$MIGRATE_OUT" | tail -3
printf '%s\n' "$MIGRATE_OUT" | grep -q "Applied 1 migration to remote database" \
  || { echo "FAIL: second migrate did not apply exactly the new file"; exit 1; }
STATUS_OUT=$("$VOID_BIN" db status 2>&1)
printf '%s\n' "$STATUS_OUT" | tail -4
if printf '%s\n' "$STATUS_OUT" | grep -q "pending remotely"; then
  echo "FAIL: second probe still reads pending remotely:"
  printf '%s\n' "$STATUS_OUT"
  exit 1
fi
echo "second migrate applied only the newcomer: ok"
# Requests: step 5 traffic must be visible; the 2xx filter must keep it; the
# 5xx filter exits 0 either way (edge-generated 5xx are included when any
# exist, an empty class is not an error).
"$VOID_BIN" project requests --range 1h >"$WORK/requests.log" 2>&1 && tail -4 "$WORK/requests.log" \
  || { echo "FAIL: project requests"; cat "$WORK/requests.log"; exit 1; }
grep -q "request" "$WORK/requests.log" && echo "requests visible: ok" || { echo "FAIL: requests empty"; exit 1; }
"$VOID_BIN" project requests --range 1h --status 2xx 2>&1 | grep -q "request" && echo "requests 2xx: ok" || { echo "FAIL: requests 2xx empty"; exit 1; }
"$VOID_BIN" project requests --range 1h --status 5xx 2>&1 | tail -2
# Logs scoped to one deployment: the active deployment's window holds the
# step-5 traffic, and an unknown id reads as empty (never an error).
ACTIVE=$(curl -s "$RUNNER/projects/$APP_ID/deployments" -H "Authorization: Bearer $APPROVE_TOKEN" | python3 -c "
import json,sys
print(json.load(sys.stdin)['activeDeploymentId'])")
"$VOID_BIN" project logs --deployment "$ACTIVE" >"$WORK/logs-dep.log" 2>&1 && tail -3 "$WORK/logs-dep.log" \
  || { echo "FAIL: logs --deployment"; cat "$WORK/logs-dep.log"; exit 1; }
"$VOID_BIN" project logs --deployment 00000000-0000-0000-0000-000000000000 2>&1 | grep -q "No logs found" \
  && echo "logs unknown deployment empty: ok" || { echo "FAIL: logs unknown deployment"; exit 1; }
rm -f "$MIGDIR/$NEXT" "$MIGDIR/$NEXT2"


 log "8b. Slice D: workflows deploy + HTTP trigger + cron run"
# A second app next to $APP: the same scaffold plus a workflow, a cron
# job, and two pages (one that starts an instance, one that reads the
# D1 marks both leave behind). The cron fires on the minute boundary, so
# this step takes just over a minute when aligned unluckily.
WFAPP="$APP-wf"
mkdir -p "$WORK/$WFAPP"
# POSIX bracket negation is `[!.]`: dash reads `[^.]` as "^ or .", which
# matches `..` (cp into itself) and skips real dotfiles.
for f in "$WORK/$APP"/* "$WORK/$APP"/.[!.]*; do
  [ -e "$f" ] || continue
  case "$f" in
    */node_modules|*/dist|*/.git|*/.void) continue;;
    *) cp -r "$f" "$WORK/$WFAPP/";;
  esac
done
ln -s "$WORK/$APP/node_modules" "$WORK/$WFAPP/node_modules"
mkdir -p "$WORK/$WFAPP/workflows" "$WORK/$WFAPP/crons"
cat > "$WORK/$WFAPP/workflows/hello.ts" <<'TS'
import { defineWorkflow } from "void/workflows";

export default defineWorkflow({
  async run(_event, step, { env }) {
    await step.do("mark", async () => {
      await env.DB.prepare(
        "CREATE TABLE IF NOT EXISTS conformance_wf (k TEXT PRIMARY KEY, v TEXT NOT NULL)",
      ).run();
      await env.DB.prepare(
        "INSERT OR REPLACE INTO conformance_wf (k, v) VALUES ('hello', 'wf-done')",
      ).run();
    });
  },
});
TS
cat > "$WORK/$WFAPP/crons/every-minute.ts" <<'TS'
import { defineScheduled } from "void";

export const cron = "* * * * *";

export default defineScheduled(async (_controller, env) => {
  await env.DB.prepare(
    "CREATE TABLE IF NOT EXISTS conformance_wf (k TEXT PRIMARY KEY, v TEXT NOT NULL)",
  ).run();
  await env.DB.prepare(
    "INSERT OR REPLACE INTO conformance_wf (k, v) VALUES ('cron', 'cron-done')",
  ).run();
});
TS
cat > "$WORK/$WFAPP/pages/wfrun.server.ts" <<'TS'
import { env } from "cloudflare:workers";
import { defineHandler, defineHead } from "void";

export interface Props {
  id: string;
}

export const loader = defineHandler(async (): Promise<Props> => {
  const instance = await env.WORKFLOW_HELLO.create();
  return { id: instance.id };
});

export const head = defineHead(() => ({ title: "WF run" }));
TS
cat > "$WORK/$WFAPP/pages/wfrun.tsx" <<'TSX'
import type { Props } from "./wfrun.server.ts";

export default function WfRun({ id }: Props) {
  return (
    <main>
      <h1>wfrun</h1>
      <p data-testid="wfid">id: {id}</p>
    </main>
  );
}
TSX
cat > "$WORK/$WFAPP/pages/wfcheck.server.ts" <<'TS'
import { env } from "cloudflare:workers";
import { defineHandler, defineHead } from "void";

export interface Props {
  hello: string;
  cron: string;
}

export const loader = defineHandler(async (): Promise<Props> => {
  await env.DB.prepare(
    "CREATE TABLE IF NOT EXISTS conformance_wf (k TEXT PRIMARY KEY, v TEXT NOT NULL)",
  ).run();
  const hello = await env.DB.prepare(
    "SELECT v FROM conformance_wf WHERE k = 'hello'",
  ).first<{ v: string }>();
  const cron = await env.DB.prepare(
    "SELECT v FROM conformance_wf WHERE k = 'cron'",
  ).first<{ v: string }>();
  return { hello: hello?.v ?? "missing", cron: cron?.v ?? "missing" };
});

export const head = defineHead(() => ({ title: "WF check" }));
TS
cat > "$WORK/$WFAPP/pages/wfcheck.tsx" <<'TSX'
import type { Props } from "./wfcheck.server.ts";

export default function WfCheck({ hello, cron }: Props) {
  return (
    <main>
      <h1>wfcheck</h1>
      <p data-testid="wfhello">hello: {hello}</p>
      <p data-testid="wfcron">cron: {cron}</p>
    </main>
  );
}
TSX
(cd "$WORK/$WFAPP" && "$VOID_BIN" deploy --platform void --project "$WFAPP" </dev/null >"$WORK/wfdeploy.log" 2>&1 | tail -6)
grep -Eiq "cron jobs?.*scheduled" "$WORK/wfdeploy.log" || { echo "FAIL: no cron job scheduled"; tail -6 "$WORK/wfdeploy.log"; exit 1; }
echo "cron job scheduled: ok"
WFAPP_ID="$(proj_slug_field "$WFAPP" id)"
WF_URL="$(proj_slug_field "$WFAPP" url)"
[ -n "$WFAPP_ID" ] || { echo "FAIL: wf project missing"; exit 1; }
echo "workflow project url: $WF_URL"
curl -s "$WF_URL/wfrun" | grep -q 'wfid' || { echo "FAIL: wfrun page missing"; exit 1; }
echo "workflow HTTP trigger accepted: ok"
i=0
while [ "$i" -lt 24 ]; do
  curl -s "$WF_URL/wfcheck" | grep -q 'hello: wf-done' && break
  sleep 5
  i=$((i + 1))
done
curl -s "$WF_URL/wfcheck" | grep -q 'hello: wf-done' || { echo "FAIL: workflow never wrote its D1 mark"; exit 1; }
echo "workflow ran to D1: ok"
i=0
while [ "$i" -lt 40 ]; do
  curl -s "$WF_URL/wfcheck" | grep -q 'cron: cron-done' && break
  sleep 5
  i=$((i + 1))
done
curl -s "$WF_URL/wfcheck" | grep -q 'cron: cron-done' || { echo "FAIL: cron never fired"; exit 1; }
echo "cron run fired: ok"

log "8c. Slice D: --dir static deploy + --spa fallback"
# Deterministic static roots (no build output to depend on). Void 1.18
# refuses the project root as a static site (it would publish the source tree
# and .void), so keep the site files in their own subdirectory.
mkdir -p "$WORK/staticroot/site"
cat > "$WORK/staticroot/site/index.html" <<'HTML'
<!doctype html><html><body><h1>static-root</h1></body></html>
HTML
STATICAPP="$APP-static"
SPAAPP="$APP-spa"
(cd "$WORK/staticroot" && "$VOID_BIN" deploy --dir site --platform void --project "$STATICAPP" </dev/null >"$WORK/staticdeploy.log" 2>&1 | tail -3)
STATICAPP_ID="$(proj_slug_field "$STATICAPP" id)"
STATIC_URL="$(proj_slug_field "$STATICAPP" url)"
curl -s "$STATIC_URL/" | grep -q 'static-root' || { echo "FAIL: static home wrong"; exit 1; }
echo "static home: ok"
[ "$(curl -s -o /dev/null -w "%{http_code}" "$STATIC_URL/no/such/page")" = 404 ] || { echo "FAIL: plain static dir serves deep paths"; exit 1; }
echo "plain static deep path 404: ok"
(cd "$WORK/staticroot" && "$VOID_BIN" deploy --dir site --spa --platform void --project "$SPAAPP" </dev/null >"$WORK/spadeploy.log" 2>&1 | tail -3)
SPA_URL="$(proj_slug_field "$SPAAPP" url)"
curl -s "$SPA_URL/no/such/page" | grep -q 'static-root' || { echo "FAIL: spa fallback missed"; exit 1; }
echo "spa fallback serves index: ok"

log "8d. Slice D: static->worker flip with D1 migration"
# The flip exercises first-deploy ordering: the live version is
# static/asset-only, so the staged migrate cannot run on it and the
# pipeline activates first, migrating after (D4).
(cd "$WORK/$APP" && "$VOID_BIN" deploy --platform void --project "$STATICAPP" </dev/null >"$WORK/flipdeploy.log" 2>&1 | tail -3)
curl -s "$STATIC_URL/d1check" | grep -q 'seed: d1-live' || { echo "FAIL: d1check missing after flip"; exit 1; }
echo "static->worker flip serves D1 rows: ok"

log "8d2. Worker source maps enabled (original sources retainable)"
# The VICE template opts the Worker out of source maps (top-level
# build.sourcemap: false). Turn them on for this project: the 1.15 build
# writes dist/ssr.original-sources.json beside the Worker, and a 1.17 CLI
# requires /capabilities.originalSources plus the store upload response.
MAPAPP="$APP-maps"
rm -rf "$WORK/$MAPAPP" && mkdir -p "$WORK/$MAPAPP"
for f in "$WORK/$APP"/* "$WORK/$APP"/.[!.]*; do
  [ -e "$f" ] || continue
  case "$f" in
    */node_modules|*/dist|*/.git|*/.void) continue;;
    *) cp -r "$f" "$WORK/$MAPAPP/";;
  esac
done
ln -s "$WORK/$APP/node_modules" "$WORK/$MAPAPP/node_modules"
python3 - "$WORK/$MAPAPP/vite.config.ts" <<'PYEOF'
import sys
path = sys.argv[1]
text = open(path).read()
anchor = "  build: {\n"
if anchor not in text:
    raise SystemExit("vite.config.ts has no top-level build block")
marker = "    sourcemap: false,"
idx = text.find(marker, text.index(anchor) + len(anchor))
if idx == -1:
    raise SystemExit("vite.config.ts has no top-level sourcemap: false")
text = text[:idx] + "    sourcemap: true," + text[idx + len(marker):]
open(path, "w").write(text)
print("worker source maps enabled")
PYEOF
(cd "$WORK/$MAPAPP" && "$VOID_BIN" deploy --platform void --project "$MAPAPP" </dev/null >"$WORK/mapdeploy.log" 2>&1) \
  || { echo "FAIL: source-map deploy"; tail -20 "$WORK/mapdeploy.log"; exit 1; }
tail -4 "$WORK/mapdeploy.log"
[ -s "$WORK/$MAPAPP/dist/ssr.original-sources.json" ] \
  || { echo "FAIL: sourcemap build did not write original sources"; tail -20 "$WORK/mapdeploy.log"; exit 1; }
MAP_URL="$(proj_slug_field "$MAPAPP" url)"
curl -s "$MAP_URL/d1check" | grep -q 'seed: d1-live' \
  && echo "source-map deploy serves D1 rows: ok" \
  || { echo "FAIL: source-map deploy did not serve"; exit 1; }

log "8e. Slice D: cancel an in-flight deploy (answer Yes on stdin)"
mkdir -p "$WORK/scratch"
# A fresh project keeps the pre-migration window open while its first fleet
# spawns, instead of racing a subsecond pipeline against a warm fleet.
CANCELAPP="$APP-cancel"
CANCELAPP_ID=$(curl -fsS -X POST "$RUNNER/projects" \
  -H "Authorization: Bearer $APPROVE_TOKEN" -H 'Content-Type: application/json' \
  -d "{\"slug\":\"$CANCELAPP\"}" | python3 -c "import json,sys; print(json.load(sys.stdin)['id'])")
(cd "$WORK/scratch" && "$VOID_BIN" project link "$CANCELAPP" >/dev/null 2>&1)
(cd "$WORK/$APP" && "$VOID_BIN" deploy --platform void --project "$CANCELAPP" </dev/null >"$WORK/canceldeploy.log" 2>&1 &)
CANCEL_ID=""
i=0
while [ "$i" -lt 300 ]; do
  CANDIDATES="$(curl -s "$RUNNER/projects/$CANCELAPP_ID/deployments" -H "Authorization: Bearer $APPROVE_TOKEN" | python3 -c "
import json,sys
d = json.load(sys.stdin)
act = d.get('activeDeploymentId')
open_rows = [x['id'] for x in d['deployments'] if x['id'] != act and x.get('status') not in ('live', 'canceled', 'failed', 'stopped')]
print(open_rows[-1] if open_rows else '')")"
  if [ -n "$CANDIDATES" ]; then CANCEL_ID="$CANDIDATES"; break; fi
  sleep 0.2
  i=$((i + 1))
done
[ -n "$CANCEL_ID" ] || { echo "FAIL: no in-flight deploy to cancel"; exit 1; }
(cd "$WORK/scratch" && printf 'Yes\n' | "$VOID_BIN" project cancel "$CANCEL_ID" 2>&1 | tail -2)
curl -s "$RUNNER/projects/$CANCELAPP_ID/deployments" -H "Authorization: Bearer $APPROVE_TOKEN" | python3 -c "
import json,sys
d = json.load(sys.stdin)
row = next(x for x in d['deployments'] if x['id'] == '$CANCEL_ID')
assert row.get('status') == 'canceled', row
print('canceled row: ok')"
# A completed deploy refuses with the stock 409 sentence.
wait_settled "$STATICAPP"
LIVE_ID="$(curl -s "$RUNNER/projects/$STATICAPP_ID/deployments" -H "Authorization: Bearer $APPROVE_TOKEN" | python3 -c "
import json,sys
d = json.load(sys.stdin)
print([x['id'] for x in d['deployments'] if x.get('status') == 'live'][0])")"
(cd "$WORK/scratch" && rm -rf .void && "$VOID_BIN" project link "$STATICAPP" >/dev/null 2>&1)
(cd "$WORK/scratch" && printf 'Yes\n' | "$VOID_BIN" project cancel "$LIVE_ID" 2>&1 | tail -1 | grep -q "already 'live'") \
  || { echo "FAIL: cancel of completed deploy missed the 409 wording"; exit 1; }
echo "cancel of completed deploy refused: ok"

log "8f. Slice D: concurrent deploy prints the conflict text"
CONFLICT_OK=""
for attempt in 1 2 3; do
  (cd "$WORK/$APP" && "$VOID_BIN" deploy --platform void --project "$STATICAPP" </dev/null >"$WORK/conflictA-$attempt.log" 2>&1 &)
  i=0
  FIRED=""
  while [ "$i" -lt 300 ] && [ -z "$FIRED" ]; do
    if curl -s "$RUNNER/projects/$STATICAPP_ID/deployments" -H "Authorization: Bearer $APPROVE_TOKEN" | python3 -c "
import json,sys
d = json.load(sys.stdin)
act = d.get('activeDeploymentId')
exit(0 if any(x['id'] != act and x.get('status') not in ('live', 'canceled', 'failed', 'stopped') for x in d['deployments']) else 1)"; then
      FIRED=1
    else
      sleep 0.2
      i=$((i + 1))
    fi
  done
  (cd "$WORK/staticroot" && "$VOID_BIN" deploy --dir site --platform void --project "$STATICAPP" </dev/null >"$WORK/conflictB-$attempt.log" 2>&1 || true)
  if grep -q "deploy in progress" "$WORK/conflictB-$attempt.log"; then CONFLICT_OK=1; break; fi
  if grep -q "Deploy refused: another deploy is running" "$WORK/conflictB-$attempt.log" \
    && grep -q "void project cancel" "$WORK/conflictB-$attempt.log"; then
    CONFLICT_OK=1; break
  fi
  wait_settled "$STATICAPP"
done
[ -n "$CONFLICT_OK" ] || { echo "FAIL: concurrent deploy never conflicted"; exit 1; }
grep -E "inspect with \`void project status\` before redeploying|Deploy refused: another deploy is running|void project cancel" "$WORK/conflictB-$attempt.log" | head -1 || true
echo "concurrent deploy conflict: ok"
wait_settled "$STATICAPP"
# The CI deploy below POSTs to $APP: anything still driving there (step
# 7's redeploy, the rollback) would 409, so settle it first.
wait_settled "$APP"

log "9. project token + CI path (fresh home, env credentials)"
# CI credentials live only inside this subshell: nothing persists in the
# environment past this step (a stale VOID_TOKEN would shadow the human
# login and trip the human-grant checks in later steps). The fresh HOME
# proves env-only auth: no login can be picked up from step 2.
(
  TOK_JSON=$("$VOID_BIN" project token create --json 2>&1 | tail -1)
  export VOID_TOKEN="$(echo "$TOK_JSON" | python3 -c "import json,sys; print(json.load(sys.stdin)['token'])")"
  export VOID_API_URL="$(echo "$TOK_JSON" | python3 -c "import json,sys; print(json.load(sys.stdin)['apiUrl'])")"
  export HOME="$WORK/cihome" && mkdir -p "$HOME"
  export VOID_PLATFORM_REGISTRY_DIR="$WORK/ciregistry" && mkdir -p "$VOID_PLATFORM_REGISTRY_DIR"
  (cd "$WORK/$APP" && env -u APPROVE_TOKEN "$VOID_BIN" connect --no-login "$VOID_API_URL" 2>&1 | tail -1)
  (cd "$WORK/$APP" && "$VOID_BIN" deploy --platform void --project "$APP" </dev/null 2>&1 | tail -2)
)

### slice A — refusal surface + small manifest fixes
# Every unsupported stock-CLI command must print a clean sentence, never a
# raw 404. Runs logged in with the project linked (steps 2/5), before logout.
log "9a. refusal surface (stock CLI, clean sentences)"
# The CLI wraps long lines mid-sentence, so join them before matching. Each
# assertion fails the script loudly: a bare `&&` chain would skip silently
# under `set -eu`.
flat() { (cd "$WORK/$APP" && "$VOID_BIN" "$@" 2>&1 | tr '\n' ' ' | tr -s ' '); }
flat domain list | grep -q "No custom domains configured" \
  && echo "domain list: ok" || { echo "FAIL: domain list"; exit 1; }
flat project team list | grep -q "project token" \
  && echo "team list: ok" || { echo "FAIL: team list"; exit 1; }
flat project zero-trust status | grep -q "Zero Trust status" \
  && echo "zero-trust status: ok" || { echo "FAIL: zero-trust status"; exit 1; }
# Email is optional: without NOITE_SMTP_HOST (this stack's default) it
# refuses as the `email` capability; when configured, usage works and
# `emailProtocolVersion` is accepted for sending.
EMAIL_USAGE_CODE=$(curl -s -o "$WORK/email-usage.json" -w "%{http_code}" "$RUNNER/projects/$APP_ID/email/usage" \
  -H "Authorization: Bearer $APPROVE_TOKEN")
if [ "$EMAIL_USAGE_CODE" = 501 ]; then
  flat email usage | grep -q "does not enable email" \
    && echo "email usage (disabled): ok" || { echo "FAIL: email usage disabled"; exit 1; }
elif [ "$EMAIL_USAGE_CODE" = 200 ]; then
  grep -q '"month"' "$WORK/email-usage.json" \
    && flat email usage | grep -q "Recipient attempts" \
    && echo "email usage: ok" || { echo "FAIL: email usage enabled"; exit 1; }
else
  echo "FAIL: email usage unexpected HTTP $EMAIL_USAGE_CODE"; exit 1
fi
flat github status | grep -q "GitHub connection (HTTP 501)" \
  && echo "github status: ok" || { echo "FAIL: github status"; exit 1; }
(cd "$WORK/$APP" && "$VOID_BIN" env check --remote 2>&1 | tr '\n' ' ' | tr -s ' ' | grep -q "nothing to validate") \
  && echo "env check --remote: ok" || { echo "FAIL: env check"; exit 1; }
# Token lifecycle over the CLI (create is covered by step 9's CI path).
# Renew rotates the bearer, so the revoked id is the renewed one. The temp
# token is revoked even if an assertion below fails first.
TMP_ID=""; NEW_ID=""
revoke_tmp() {
  [ -n "$NEW_ID" ] && (cd "$WORK/$APP" && "$VOID_BIN" project token revoke "$NEW_ID" >/dev/null 2>&1);
  [ -n "$TMP_ID" ] && [ "$TMP_ID" != "$NEW_ID" ] && (cd "$WORK/$APP" && "$VOID_BIN" project token revoke "$TMP_ID" >/dev/null 2>&1);
  true
}
trap revoke_tmp EXIT
(cd "$WORK/$APP" && "$VOID_BIN" project token list 2>&1 | tr '\n' ' ' | tr -s ' ' | grep -q " active ") \
  && echo "token list: ok" || { echo "FAIL: token list"; exit 1; }
TMP_JSON=$( (cd "$WORK/$APP" && "$VOID_BIN" project token create --name conformance-tmp --json 2>&1) | tail -1)
TMP_ID=$(echo "$TMP_JSON" | python3 -c "import json,sys; print(json.load(sys.stdin)['id'])")
(cd "$WORK/$APP" && "$VOID_BIN" project token list 2>&1 | grep -q "conformance-tmp") \
  && echo "token list shows tmp: ok" || { echo "FAIL: token list shows tmp"; exit 1; }
RENEW_JSON=$( (cd "$WORK/$APP" && "$VOID_BIN" project token renew "$TMP_ID" --json 2>&1) | tail -1)
echo "$RENEW_JSON" | grep -q '"token"' \
  && echo "token renew: ok" || { echo "FAIL: token renew"; exit 1; }
NEW_ID=$(echo "$RENEW_JSON" | python3 -c "import json,sys; print(json.load(sys.stdin)['id'])")
(cd "$WORK/$APP" && "$VOID_BIN" project token revoke "$NEW_ID" 2>&1 | grep -q "Revoked") \
  && echo "token revoke: ok" || { echo "FAIL: token revoke"; exit 1; }
TMP_ID=""; NEW_ID=""
trap - EXIT

log "10. unsupported capability refused (direct API, stock CLI shapes)"
if [ "$AI_ENABLED" = 1 ]; then
  echo "ai enabled: fixture deploy exercised the AI binding"
else
  AI_CODE=$(curl -s -o "$WORK/ai-refusal.json" -w "%{http_code}" -X POST "$RUNNER/projects/$APP_ID/deploy" \
    -H "Authorization: Bearer ${APPROVE_TOKEN}" -H 'Content-Type: application/json' \
    -d '{"manifest":{"version":7,"bindings":{"ai":true}},"assetManifest":{}}')
  [ "$AI_CODE" = 501 ] && grep -q '"capability":"ai"' "$WORK/ai-refusal.json" && echo "ai refused 501: ok" || { echo "FAIL: ai refusal"; exit 1; }
fi
EM_CODE=$(curl -s -o "$WORK/email-refusal.json" -w "%{http_code}" -X POST "$RUNNER/projects/$APP_ID/deploy" \
  -H "Authorization: Bearer ${APPROVE_TOKEN}" -H 'Content-Type: application/json' \
  -d '{"manifest":{"version":7,"emailProtocolVersion":1},"assetManifest":{}}')
if [ "$EMAIL_USAGE_CODE" = 501 ]; then
  [ "$EM_CODE" = 501 ] && grep -q '"capability":"email"' "$WORK/email-refusal.json" && echo "email refused 501: ok" || { echo "FAIL: email refusal"; exit 1; }
else
  if grep -q '"capability":"email"' "$WORK/email-refusal.json"; then
    echo "FAIL: emailProtocolVersion refused despite configured SMTP"; exit 1
  fi
  echo "email manifest accepted for sending: ok"
fi

log "11. git-sourced project refused (plain app, no Void marker, then cleaned up)"
# The probe app is born outside the Void contract (plain v1 create, which
# takes the runner's ambient bearer from `make dev` output — authority
# grants are not accepted there), so the Void deploy must refuse it.
[ -n "${RUNNER_TOKEN:-}" ] || { echo "RUNNER_TOKEN is required for step 11" >&2; exit 1; }
PROBE="$APP-git-probe"
PROBE_ID=$(curl -s -X POST "$RUNNER/v1/apps" \
  -H "Authorization: Bearer $RUNNER_TOKEN" -H 'Content-Type: application/json' \
  -d "{\"name\":\"$PROBE\",\"slug\":\"$PROBE\"}" | python3 -c "import json,sys; print(json.load(sys.stdin).get('id',''))")
[ -n "$PROBE_ID" ] || { echo "probe app create failed"; exit 1; }
GIT_CODE=$(curl -s -o "$WORK/git-refusal.json" -w "%{http_code}" -X POST "$RUNNER/projects/$PROBE_ID/deploy" \
  -H "Authorization: Bearer $APPROVE_TOKEN" -H 'Content-Type: application/json' \
  -d '{"manifest":{"version":7},"assetManifest":{}}')
[ "$GIT_CODE" = 400 ] && grep -q "created from git" "$WORK/git-refusal.json" && echo "git refusal 400: ok" || { echo "FAIL: git refusal"; exit 1; }
 # Cleanup runs on the plane that created the probe: the Void delete path is
 # instance-admin-only and refuses non-Void apps (B2), so it can never take a
 # git-sourced probe.
 curl -s -o /dev/null -w "%{http_code}" -X DELETE "$RUNNER/v1/apps/$PROBE_ID" \
   -H "Authorization: Bearer $RUNNER_TOKEN" | grep -q "^20" && echo "probe deleted: ok" || { echo "FAIL: probe delete"; exit 1; }

log "12. app coverage: KV, Durable Objects, cron, queues, R2 (slice E)"
# Slice E: one binding family per feature the platform translates
# (manifest.rs cello_config). `c.env.KV` / `c.env.STORAGE` uses infer the
# kv/r2 bindings, `crons/` + `queues/` + `durable-objects/` infer schedules,
# queues and DO bindings, and `routes/*.ws.ts` infers websocket routes. One
# deploy carries them all; every assertion below runs over plain HTTP
# against the live deployment. Cron and queue delivery are polled with a
# deadline, never slept blindly.
cd "$WORK/$APP"
mkdir -p crons queues durable-objects routes/api
# The stock template has no valibot: the .ws.ts route below needs it for
# its message schemas.
bun add valibot 2>&1 | tail -1
cat > crons/heartbeat.ts <<'TS'
import { defineScheduled } from 'void';

export const cron = '* * * * *';

export default defineScheduled(async (controller, env) => {
  await env.KV.put(
    'cron:last-run',
    JSON.stringify({ cron: controller.cron, at: controller.scheduledTime }),
  );
});
TS
cat > queues/notes.ts <<'TS'
import { defineQueue } from 'void';

interface Note {
  text: string;
}

export default defineQueue<Note>(async (batch, env) => {
  for (const msg of batch.messages) {
    try {
      await env.KV.put('queue:last', msg.body.text);
      msg.ack();
    } catch {
      msg.retry();
    }
  }
});
TS
cat > durable-objects/counter.ts <<'TS'
import { defineDurableState } from 'void/durable';

export const Counter = defineDurableState({
  initialState: { count: 0 },
  methods: {
    increment(context, amount: number) {
      context.state.count += amount;
      return context.state.count;
    },
    read(context) {
      return context.state.count;
    },
  },
});

export default Counter;
TS
cat > routes/api/kv.ts <<'TS'
import { defineHandler } from 'void';

export const PUT = defineHandler(async (c) => {
  const { key, value } = await c.req.json();
  await c.env.KV.put(key, value);
  return c.json({ ok: true });
});

export const GET = defineHandler(async (c) => {
  const key = c.req.query('key') ?? '';
  const value = await c.env.KV.get(key);
  return c.json({ key, value });
});
TS
cat > routes/api/r2.ts <<'TS'
import { defineHandler } from 'void';

export const PUT = defineHandler(async (c) => {
  const { key, body } = await c.req.json();
  await c.env.STORAGE.put(key, body);
  return c.json({ ok: true });
});

export const GET = defineHandler(async (c) => {
  const key = c.req.query('key') ?? '';
  const obj = await c.env.STORAGE.get(key);
  if (!obj) return c.notFound();
  return c.text(await obj.text());
});
TS
cat > routes/api/queue.ts <<'TS'
import { defineHandler } from 'void';
import { queues } from 'void/queues';

export const POST = defineHandler(async (c) => {
  const { text } = await c.req.json();
  await queues.notes.send({ text });
  return c.json({ ok: true });
});
TS
cat > routes/api/do.ts <<'TS'
import { defineHandler } from 'void';
import { Counter } from '../../durable-objects/counter';

export const POST = defineHandler(async () => {
  const count = await Counter.get('conformance').increment(1);
  return { count };
});

export const GET = defineHandler(async () => {
  const count = await Counter.get('conformance').read();
  return { count };
});
TS
cat > routes/notes.ws.ts <<'TS'
import * as v from 'valibot';
import { defineWebSocket } from 'void/ws';

export default defineWebSocket({
  messages: {
    client: v.object({ type: v.literal('notes.ping') }),
    server: v.object({ type: v.literal('notes.pong') }),
  },
  async onConnect(ctx) {
    await ctx.socket.send({ type: 'notes.pong' });
  },
});
TS
"$VOID_BIN" deploy --platform void --project "$APP" </dev/null 2>&1 | tail -8
# KV round-trips through the worker binding (run-unique value: the namespace
# survives across script runs on a reused project).
KV_VAL="kv-live-$$-$(date +%s)"
curl -s -X PUT "$PROJ_URL/api/kv" -H 'Content-Type: application/json' \
  -d "{\"key\":\"slice-e-kv\",\"value\":\"$KV_VAL\"}" | grep -q '"ok":true' && echo "kv put: ok" || { echo "FAIL: kv put"; exit 1; }
KV_GOT=$(curl -s "$PROJ_URL/api/kv?key=slice-e-kv" | python3 -c "import json,sys; print(json.load(sys.stdin).get('value') or '')" || true)
[ "$KV_GOT" = "$KV_VAL" ] && echo "kv get round-trips: ok" || { echo "FAIL: kv got [$KV_GOT] want [$KV_VAL]"; exit 1; }
# R2 round-trips through the worker binding.
R2_VAL="r2-live-$$-$(date +%s)"
curl -s -X PUT "$PROJ_URL/api/r2" -H 'Content-Type: application/json' \
  -d "{\"key\":\"slice-e/r2.txt\",\"body\":\"$R2_VAL\"}" | grep -q '"ok":true' && echo "r2 put: ok" || { echo "FAIL: r2 put"; exit 1; }
R2_GOT=$(curl -s "$PROJ_URL/api/r2?key=slice-e/r2.txt" || true)
[ "$R2_GOT" = "$R2_VAL" ] && echo "r2 get round-trips: ok" || { echo "FAIL: r2 got [$R2_GOT] want [$R2_VAL]"; exit 1; }
# Durable Object state survives across requests (the 'conformance' object
# persists across script runs, so assert +1 steps, not absolutes).
DO_FIRST=$(curl -s -X POST "$PROJ_URL/api/do" | python3 -c "import json,sys; print(json.load(sys.stdin)['count'])")
DO_SECOND=$(curl -s -X POST "$PROJ_URL/api/do" | python3 -c "import json,sys; print(json.load(sys.stdin)['count'])")
DO_READ=$(curl -s "$PROJ_URL/api/do" | python3 -c "import json,sys; print(json.load(sys.stdin)['count'])")
[ "$DO_SECOND" = "$((DO_FIRST + 1))" ] && [ "$DO_READ" = "$DO_SECOND" ] \
  && echo "do increments and persists ($DO_FIRST -> $DO_SECOND): ok" \
  || { echo "FAIL: do counts [$DO_FIRST $DO_SECOND $DO_READ]"; exit 1; }
# Queue: produce over HTTP, the consumer persists the body to KV; poll it.
Q_TEXT="queue-live-$$-$(date +%s)"
curl -s -X POST "$PROJ_URL/api/queue" -H 'Content-Type: application/json' \
  -d "{\"text\":\"$Q_TEXT\"}" | grep -q '"ok":true' && echo "queue send: ok" || { echo "FAIL: queue send"; exit 1; }
Q_END=$(($(date +%s) + 120)); Q_GOT=""
while [ "$(date +%s)" -lt "$Q_END" ]; do
  Q_GOT=$(curl -s "$PROJ_URL/api/kv?key=queue:last" | python3 -c "import json,sys; print(json.load(sys.stdin).get('value') or '')" || true)
  if [ "$Q_GOT" = "$Q_TEXT" ]; then break; fi
  sleep 5
done
[ "$Q_GOT" = "$Q_TEXT" ] && echo "queue consumed (via KV): ok" || { echo "FAIL: queue never delivered [$Q_GOT]"; exit 1; }
# Cron: the '* * * * *' job persists its run to KV; poll for a fresh value.
C_BEFORE=$(curl -s "$PROJ_URL/api/kv?key=cron:last-run" | python3 -c "import json,sys; print(json.load(sys.stdin).get('value') or '')" || true)
C_END=$(($(date +%s) + 180)); C_GOT=""
while [ "$(date +%s)" -lt "$C_END" ]; do
  C_GOT=$(curl -s "$PROJ_URL/api/kv?key=cron:last-run" | python3 -c "import json,sys; print(json.load(sys.stdin).get('value') or '')" || true)
  if [ -n "$C_GOT" ] && [ "$C_GOT" != "$C_BEFORE" ]; then break; fi
  sleep 5
done
if [ -n "$C_GOT" ] && [ "$C_GOT" != "$C_BEFORE" ]; then
  echo "cron fired: $C_GOT"
else
  echo "FAIL: cron never fired"; exit 1
fi
# The `/*` wildcard header rides every plain response, and the WebSocket
# route still upgrades 101 through the wrapper (upgrade responses pass
# headers untouched — they are live sockets, not rebuilt responses).
curl -s -D - -o /dev/null "$PROJ_URL/d1check" | grep -qi 'x-voidc-edge-all: slice-e' \
  && echo "wildcard header: ok" || { echo "FAIL: wildcard header missing"; exit 1; }
WS_HEAD=$(python3 - "$PROJ_URL" <<'PYEOF'
import socket, sys, urllib.parse
u = urllib.parse.urlsplit(sys.argv[1])
host, port = u.hostname, u.port or (443 if u.scheme == "https" else 80)
s = socket.create_connection((host, port), timeout=15)
s.sendall(("GET /notes HTTP/1.1\r\nHost: %s\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n" % u.netloc).encode())
data = b""
while b"\r\n\r\n" not in data:
    chunk = s.recv(4096)
    if not chunk:
        break
    data += chunk
print(data.split(b"\r\n\r\n", 1)[0].decode(errors="replace"))
PYEOF
)
printf '%s\n' "$WS_HEAD" | head -1 | grep -q " 101 " \
  && echo "ws upgrades 101 through wrapper: ok" || { echo "FAIL: ws upgrade: $WS_HEAD"; exit 1; }

if [ -n "$SBX_PLANE" ]; then
log "12c. sandbox (stack spec §14 slice 2: stock void deploy of a getSandbox app)"
# A second project carrying `void/sandbox`: the CLI sends
# manifest.sandbox, the runner validates it (F2), synthesizes the
# controller entry the CLI strips from the staged config (F3), builds the
# pinned default recipe instead of the CLI package's Dockerfile path (F4),
# and the live route proves exec + file roundtrip over HTTP. Runs once per
# CLI in the void-compat matrix (1.13.1, 1.17.1, 1.18.1/latest).
SBX="$APP-sbx"
rm -rf "$WORK/$SBX" && cp -r "$WORK/$APP" "$WORK/$SBX"
# Explicit platformImage passes the CLI's local-image gate
# (`sandbox.image` may not name a local Dockerfile for `void deploy`);
# the value is the CLI default, which the runner substitutes with its
# pinned default recipe instead of the package's Dockerfile path.
python3 - "$WORK/$SBX/void.config.ts" <<'PYEOF'
import sys
path = sys.argv[1]
text = open(path).read()
anchor = "export default defineConfig({"
assert anchor in text, "void.config.ts has no defineConfig"
sandbox = "  sandbox: { platformImage: 'cloudflare/debian-trixie' },\n"
assert "sandbox:" not in text, "template already declares sandbox"
text = text.replace(anchor, anchor + "\n" + sandbox, 1)
open(path, "w").write(text)
print("sandbox appended")
PYEOF
mkdir -p "$WORK/$SBX/routes/api"
cat > "$WORK/$SBX/routes/api/sbx.ts" <<'TS'
import { defineHandler } from 'void';
import { getSandbox } from 'void/sandbox';

export const GET = defineHandler(async () => {
  const sandbox = await getSandbox('conformance');
  const run = await sandbox.run(['node', '--version']);
  const node = new TextDecoder().decode(run.stdout).trim();
  await sandbox.files.writeFile('/workspace/sbx-live.txt', 'sandbox-live');
  const roundtrip = (await (await sandbox.files.readFile('/workspace/sbx-live.txt')).text()).trim();
  return { node, roundtrip };
});
TS
SBX_BINS="$VOID_BIN"
if command -v npm >/dev/null 2>&1; then
  if [ ! -x "$WORK/void-latest/node_modules/.bin/void" ]; then
    npm --prefix "$WORK/void-latest" install --no-audit --no-fund 'void@latest' >"$WORK/void-latest-install.log" 2>&1 \
      || { echo "FAIL: void@latest install"; tail -20 "$WORK/void-latest-install.log"; exit 1; }
  fi
  "$WORK/void-latest/node_modules/.bin/void" --version >"$WORK/void-latest-version.log" 2>&1
  cat "$WORK/void-latest-version.log"
  SBX_BINS="$SBX_BINS $WORK/void-latest/node_modules/.bin/void"
else
  echo "npm missing: sandbox matrix runs $VOID_BIN only"
fi
# shellcheck disable=SC2086: SBX_BINS is a word-split bin list.
for SBX_VOID in $SBX_BINS; do
  log "sandbox deploy with $($SBX_VOID --version 2>/dev/null || echo "$SBX_VOID")"
  # First iteration creates the project (stdin closed auto-creates, like
  # step 4); only settle a project that already exists.
  if curl -s "$RUNNER/projects" -H "Authorization: Bearer $APPROVE_TOKEN" | python3 -c "import json,sys; sys.exit(0 if any(p['slug'] == '$SBX' for p in json.load(sys.stdin)) else 1)"; then
    wait_settled "$SBX"
  fi
  script -qfec "$SBX_VOID connect $RUNNER" /dev/null >"$WORK/sbx-connect.log" 2>&1 || true
  (cd "$WORK/$SBX" && "$SBX_VOID" deploy --platform void --project "$SBX" </dev/null 2>&1 | tail -4)
  SBX_URL=$(proj_slug_field "$SBX" url)
  echo "sandbox url: $SBX_URL"
  # First boot builds the default image and starts the container: poll for
  # the roundtrip with a deadline instead of sleeping blind.
  SBX_OK=""
  i=0
  while [ "$i" -lt 120 ]; do
    if curl -s --max-time 25 "$SBX_URL/api/sbx" >"$WORK/sbx.json" 2>/dev/null \
      && python3 - "$WORK/sbx.json" <<'PYEOF2'
import json, sys
d = json.load(open(sys.argv[1]))
assert d["roundtrip"] == "sandbox-live", d
assert d["node"].startswith("v"), d
print("sandbox live:", d["node"], d["roundtrip"])
PYEOF2
    then SBX_OK=1; break; fi
    sleep 10
    i=$((i + 1))
  done
  [ -n "$SBX_OK" ] && echo "sandbox exec + file roundtrip ($SBX_VOID): ok" \
    || { echo "FAIL: sandbox roundtrip ($SBX_VOID)"; cat "$WORK/sbx.json"; exit 1; }
done

else
  echo "SKIP: sandbox case needs the sandbox plane (discovery sandbox:false on this stack)"
fi

log "13. logout + no-trace check (real ~/.void and keychain keep nothing)"
"$VOID_BIN" account logout 2>&1 | tail -1
if "$VOID_BIN" account whoami 2>&1 | grep -q "Not logged in"; then
  echo "logged out, no usable credential remains: ok"
else
  echo "FAIL: credential survived logout"; exit 1
fi
# The test connection lives only under $WORK; the real registry and legacy
# token file must be exactly as before (proves HOME/registry isolation).
if [ "$REAL_REG_SUM" = "absent" ]; then
  [ ! -e "$REAL_REG" ] || { echo "FAIL: real registry created"; exit 1; }
else
  [ "$(sha256sum "$REAL_REG" | cut -d' ' -f1)" = "$REAL_REG_SUM" ] || { echo "FAIL: real registry changed"; exit 1; }
fi
if [ "$REAL_CFG_SUM" = "absent" ]; then
  [ ! -e "$REAL_CFG" ] || { echo "FAIL: real legacy token file created"; exit 1; }
else
  [ "$(sha256sum "$REAL_CFG" | cut -d' ' -f1)" = "$REAL_CFG_SUM" ] || { echo "FAIL: real legacy token file changed"; exit 1; }
fi
echo "real ~/.void untouched: ok"

log "DONE"
