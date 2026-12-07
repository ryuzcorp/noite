#!/bin/sh
# Void platform conformance replay (SPEC-V2 §13): drives the STOCK `void`
# CLI against a runner and checks the whole contract end to end.
#
#   RUNNER=http://localhost:9173 APP=x APPROVE_TOKEN=<operator grant> RUNNER_TOKEN=<dev runner token>
#   [VICE_CREATE="bun ~/Developer/vice/packages/create-vice/dist/cli.js"]
#   PROJECT=voidspike sh docker/void-conformance.sh 2>&1 | tee /tmp/voidaccept.log
#
# Prerequisites: the dev stack is up (`PROJECT=voidspike make dev`), and
# APPROVE_TOKEN is a grant of an existing operator principal (mint over the
# admin socket: `noite-runner admin grant create`). The script never touches
# another PROJECT's stack. Every step runs non-interactively: stdin is closed
# for `void deploy`, so the project-creation prompt auto-answers (upstream
# `createProjectFromSlug` on non-TTY).
set -eu

RUNNER="${RUNNER:-http://localhost:9173}"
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
need curl; need python3; need "$VOID_BIN"
# The scaffold command's first word must resolve; the rest are its args.
set -- $VICE_CREATE
command -v "$1" >/dev/null 2>&1 || { echo "scaffold command not found: $1 (set VICE_CREATE)" >&2; exit 1; }

[ -n "${APPROVE_TOKEN:-}" ] || { echo "APPROVE_TOKEN is required" >&2; exit 1; }
# A leaked project token in the environment would shadow the human login for
# every CLI call below (and trip the human-grant checks): fail loudly.
[ -z "${VOID_TOKEN:-}" ] || { echo "VOID_TOKEN is set; unset it first" >&2; exit 1; }

mkdir -p "$WORK"
export VOID_HOME="$WORK/voidhome"
mkdir -p "$VOID_HOME"

# Fake browser: completes the operator approval instead of opening a window.
mkdir -p "$WORK/bin"
cat > "$WORK/bin/xdg-open" <<'FAKE'
#!/bin/sh
exec python3 - "$@" <<'PY'
import json, os, sys, urllib.parse, urllib.request
url = sys.argv[-1]
q = dict(urllib.parse.parse_qsl(urllib.parse.urlsplit(url).query))
redirect = q.get("redirect", "")
page = urllib.request.urlopen(url, timeout=30).read().decode()
import re
m = re.search(r'Request <code>(vlr_[0-9a-f]+)</code>', page)
request_id = m.group(1)
origin = "{u.scheme}://{u.netloc}".format(u=urllib.parse.urlsplit(url))
approve_token = os.environ.get("APPROVE_TOKEN", "")
body = json.dumps({"request_id": request_id}).encode()
req = urllib.request.Request(origin + "/auth/cli/approve", data=body,
                             headers={"Content-Type": "application/json",
                                      "Authorization": "Bearer " + approve_token})
print("approve:", urllib.request.urlopen(req, timeout=30).read().decode()[:120])
for _ in range(40):
    st = json.load(urllib.request.urlopen(origin + "/auth/cli/status?request_id=" + request_id, timeout=30))
    if st.get("approved") and st.get("code"):
        target = redirect + ("&" if "?" in redirect else "?") + "code=" + st["code"]
        print("callback:", urllib.request.urlopen(target, timeout=30).status)
        break
    __import__("time").sleep(1.5)
else:
    sys.exit("approval never completed")
PY
FAKE
chmod +x "$WORK/bin/xdg-open"
export PATH="$WORK/bin:$PATH"

# IDs and the app URL come from the API (the CLI status table is human-only).
proj_field() {
  curl -s "$RUNNER/projects" -H "Authorization: Bearer $APPROVE_TOKEN" | python3 -c "
import json,sys,os
slug, field = os.environ['APP'], sys.argv[1]
ps = json.load(sys.stdin)
print(next(p[field] for p in ps if p['slug'] == slug))" "$1"
}

cd "$WORK"
log "1. discovery"
curl -s "$RUNNER/.well-known/void-platform" | python3 -c "
import json,sys
d = json.load(sys.stdin)
assert d['authenticationProviders'] == ['noite'], d
assert d['directWorkerUpload'] is True, d
assert all(v is False for v in d['capabilities'].values()), d['capabilities']
print('displayName:', d['displayName'], '| version:', d['platformVersion'], '| domain:', d['applicationDomain'])
"

log "2. connect + browser login (fake browser completes approval)"
"$VOID_BIN" connect "$RUNNER" 2>&1 | tail -2

log "3. scaffold the stock VICE app template"
# shellcheck disable=SC2086: VICE_CREATE is a word-split command + args.
[ -d "$WORK/$APP" ] || $VICE_CREATE "$APP" --template app --yes >/dev/null 2>&1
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
cd "$WORK/$APP"

log "4. first deploy (stdin closed: project auto-creates)"
"$VOID_BIN" deploy --platform void --project "$APP" </dev/null 2>&1 | tail -8

log "5. link + status + serve check"
"$VOID_BIN" project link "$APP" 2>&1 | tail -1
"$VOID_BIN" project status "$APP" 2>&1 | tail -6
APP_ID=$(proj_field id)
PROJ_URL=$(proj_field url)
echo "project url: $PROJ_URL"
curl -s -o /dev/null -w "home: %{http_code}\n" "$PROJ_URL/"
curl -s "$PROJ_URL/d1check" | grep -q 'seed: d1-live' && echo "d1check serves real D1 rows: ok"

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
  -d '{"value":"s3cr3t-ok"}' | grep -q '"ok":true' && echo "put: ok"
"$VOID_BIN" secret list 2>&1 | grep -q "$SECRET_NAME" && echo "list: ok"
curl -s "$RUNNER/projects/$APP_ID/secrets" -H "Authorization: Bearer $APPROVE_TOKEN" \
  | grep -q s3cr3t && { echo "FAIL: value printed"; exit 1; } || echo "value never printed: ok"
curl -s -X DELETE "$RUNNER/projects/$APP_ID/secrets/$SECRET_NAME" \
  -H "Authorization: Bearer $APPROVE_TOKEN" | grep -q '"ok":true' && echo "delete: ok"

log "9. project token + CI path (fresh home, env credentials)"
# CI credentials live only inside this subshell: nothing persists in the
# environment past this step (a stale VOID_TOKEN would shadow the human
# login and trip the human-grant checks in later steps).
(
  TOK_JSON=$("$VOID_BIN" project token create --json 2>&1 | tail -1)
  export VOID_TOKEN="$(echo "$TOK_JSON" | python3 -c "import json,sys; print(json.load(sys.stdin)['token'])")"
  export VOID_API_URL="$(echo "$TOK_JSON" | python3 -c "import json,sys; print(json.load(sys.stdin)['apiUrl'])")"
  export VOID_HOME="$WORK/cihome" && mkdir -p "$VOID_HOME"
  (cd "$WORK/$APP" && env -u APPROVE_TOKEN "$VOID_BIN" connect --no-login "$VOID_API_URL" 2>&1 | tail -1)
  (cd "$WORK/$APP" && "$VOID_BIN" deploy --platform void --project "$APP" </dev/null 2>&1 | tail -2)
)

log "10. unsupported capability refused (direct API, stock CLI shapes)"
AI_CODE=$(curl -s -o "$WORK/ai-refusal.json" -w "%{http_code}" -X POST "$RUNNER/projects/$APP_ID/deploy" \
  -H "Authorization: Bearer ${APPROVE_TOKEN}" -H 'Content-Type: application/json' \
  -d '{"manifest":{"version":7,"bindings":{"ai":true}},"assetManifest":{}}')
[ "$AI_CODE" = 501 ] && grep -q '"capability":"ai"' "$WORK/ai-refusal.json" && echo "ai refused 501: ok"
EM_CODE=$(curl -s -o "$WORK/email-refusal.json" -w "%{http_code}" -X POST "$RUNNER/projects/$APP_ID/deploy" \
  -H "Authorization: Bearer ${APPROVE_TOKEN}" -H 'Content-Type: application/json' \
  -d '{"manifest":{"version":7,"emailProtocolVersion":1},"assetManifest":{}}')
[ "$EM_CODE" = 501 ] && grep -q '"capability":"email"' "$WORK/email-refusal.json" && echo "email refused 501: ok"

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
[ "$GIT_CODE" = 400 ] && grep -q "created from git" "$WORK/git-refusal.json" && echo "git refusal 400: ok"
 # Cleanup runs on the plane that created the probe: the Void delete path is
 # instance-admin-only and refuses non-Void apps (B2), so it can never take a
 # git-sourced probe.
 curl -s -o /dev/null -w "%{http_code}" -X DELETE "$RUNNER/v1/apps/$PROBE_ID" \
   -H "Authorization: Bearer $RUNNER_TOKEN" | grep -q "^20" && echo "probe deleted: ok"

log "DONE"
