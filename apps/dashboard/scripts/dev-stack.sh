#!/usr/bin/env bash
# Isolated local stack for developing and verifying the Noite Console.
#
#   dev-stack.sh up      start a private Noite runner (compose project
#                        noite-console-dev, tenancy=multi) and the Console
#                        `vp dev` server on http://127.0.0.1:5199
#   dev-stack.sh seed    create 3 realistic projects on the runner, traffic,
#                        env/secrets, a pending custom domain, a failed build,
#                        a preview, and a dev-seeded console session + instance
#   dev-stack.sh status  print URLs and the dev session cookie / login method
#   dev-stack.sh down    remove the console process, containers, volumes and
#                        all state under ~/.cache/noite-console-dev
#
# Everything lives in ~/.cache/noite-console-dev. The script never touches
# another compose project, the real ~/.void, or the developer's D1 state in
# the worktree (apps/dashboard/.void is a symlink into that cache directory).
#
# The headless seed path is dev-only by construction: it is implemented here
# (never in pages/ or routes/), refuses to run unless the console origin is
# loopback and CONSOLE_DEV_SEED=1 (set by `up` in the dev environment), and
# writes the seeded console user/session straight into the local D1 database.
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
DASH_DIR="$(cd -- "$SCRIPT_DIR/.." && pwd)"
REPO_ROOT="$(cd -- "$DASH_DIR/../.." && pwd)"
STATE_DIR="${NOITE_CONSOLE_DEV_STATE_DIR:-$HOME/.cache/noite-console-dev}"
ENV_FILE="$STATE_DIR/env.sh"
COOKIE_FILE="$STATE_DIR/console-cookie.txt"
INSTANCE_FILE="$STATE_DIR/instance-id"
VOID_BIN="$DASH_DIR/node_modules/.bin/void"
VP_BIN="$DASH_DIR/node_modules/.bin/vp"

PROJECT="noite-console-dev"
BASE_DOMAIN="console-harness.localhost"
HTTP_PORT="21080"
HTTPS_PORT="21443"
RUNNER_PORT="21173"
RUSTFS_API_PORT="21000"
CONSOLE_HOST="127.0.0.1"
CONSOLE_PORT="5199"
CONSOLE_ORIGIN="http://127.0.0.1:5199"
API_ORIGIN="http://api.console-harness.localhost:21080"
DIRECT_RUNNER="http://127.0.0.1:21173"
GIT_REMOTE_BASE="http://127.0.0.1:21173/v1/git"
RUNNER_DB_IN_CONTAINER="/data/noite.sqlite"

SEED_PROJECTS=("acme-web" "acme-api" "acme-docs")

log() { printf '[dev-stack] %s\n' "$*"; }
warn() { printf '[dev-stack] warning: %s\n' "$*" >&2; }
die() { printf '[dev-stack] error: %s\n' "$*" >&2; exit 1; }
require_command() {
  command -v "$1" >/dev/null 2>&1 || die "$1 is required"
}

compose_dev() {
  docker compose -p "$PROJECT" \
    -f "$REPO_ROOT/docker/compose.yaml" \
    -f "$REPO_ROOT/docker/compose.multi.yaml" \
    -f "$REPO_ROOT/docker/compose.dev.yaml" "$@"
}

listener_pid() {
  local port="$1"
  command -v lsof >/dev/null 2>&1 || return 0
  lsof -nP -iTCP:"$port" -sTCP:LISTEN -t 2>/dev/null | head -n1 || true
}

ensure_env() {
  mkdir -p "$STATE_DIR"
  chmod 700 "$STATE_DIR"
  if [ -f "$ENV_FILE" ]; then
    return 0
  fi
  command -v openssl >/dev/null 2>&1 || die "openssl is required to generate dev secrets"
  local vault_key setup_token auth_secret runner_token admin_email
  admin_email="dev@console.local"
  vault_key="$(openssl rand -base64 32)"
  setup_token="$(openssl rand -hex 24)"
  auth_secret="$(openssl rand -hex 32)"
  runner_token="$(openssl rand -hex 24)"
  umask 077
  cat > "$ENV_FILE" <<EOF
export PROJECT='$PROJECT'
export BASE_DOMAIN='$BASE_DOMAIN'
export HTTP_PORT='$HTTP_PORT'
export HTTPS_PORT='$HTTPS_PORT'
export RUNNER_PORT='$RUNNER_PORT'
export RUSTFS_API_PORT='$RUSTFS_API_PORT'
export CONSOLE_ORIGIN='$CONSOLE_ORIGIN'
export API_ORIGIN='$API_ORIGIN'
export DIRECT_RUNNER='$DIRECT_RUNNER'
export GIT_REMOTE_BASE='$GIT_REMOTE_BASE'
export NOITE_ADMIN_EMAIL='$admin_email'
export CONSOLE_SETUP_TOKEN='$setup_token'
export CONSOLE_VAULT_KEY='$vault_key'
export BETTER_AUTH_SECRET='$auth_secret'
export RUNNER_TOKEN='$runner_token'
export CONSOLE_DEV_SEED='1'
EOF
  chmod 600 "$ENV_FILE"
}

load_env() {
  [ -f "$ENV_FILE" ] || die "no local state in $STATE_DIR; run '$0 up' first"
  # shellcheck disable=SC1090
  . "$ENV_FILE"
  PROJECT="${PROJECT:-$PROJECT}"
  CONSOLE_DEV_SEED="${CONSOLE_DEV_SEED:-}"
}

track_path() {
  local path="$1"
  if [ ! -e "$path" ] && [ ! -L "$path" ]; then
    printf '%s\n' "$path" >> "$STATE_DIR/created-paths"
  fi
}

resolve_admin_bin() {
  if [ -s "$STATE_DIR/admin-bin" ]; then
    cat "$STATE_DIR/admin-bin"
    return 0
  fi
  local candidate
  for candidate in /src/target/debug/noite-runner /src/target/release/noite-runner; do
    if compose_dev exec -T noite sh -c "test -x '$candidate'" >/dev/null 2>&1; then
      printf '%s\n' "$candidate" | tee "$STATE_DIR/admin-bin"
      return 0
    fi
  done
  candidate="$(compose_dev exec -T noite sh -c 'find /src/target -maxdepth 3 -type f -name noite-runner 2>/dev/null | head -n1' | tr -d '\r' || true)"
  [ -n "$candidate" ] || die "could not find the noite-runner binary inside the dev container"
  printf '%s\n' "$candidate" | tee "$STATE_DIR/admin-bin"
}

runner_admin() {
  local admin_bin
  admin_bin="$(resolve_admin_bin)"
  compose_dev exec -T -e NOITE_ADMIN_DIR=/data/run noite "$admin_bin" admin "$@"
}

wait_for_runner() {
  local timeout="${NOITE_CONSOLE_DEV_READY_TIMEOUT:-1200}"
  local deadline=$(( $(date +%s) + timeout ))
  local last_note=0 now
  while :; do
    if curl -fsS --max-time 3 "$DIRECT_RUNNER/ready" >/dev/null 2>&1 \
      && curl -fsS --max-time 3 "$API_ORIGIN/ready" >/dev/null 2>&1; then
      log "runner ready at $API_ORIGIN"
      return 0
    fi
    now="$(date +%s)"
    if [ "$now" -ge "$deadline" ]; then
      compose_dev logs --tail=80 noite >&2 || true
      die "runner did not become ready within ${timeout}s"
    fi
    if [ $((now - last_note)) -ge 15 ]; then
      log "waiting for runner readiness (first boot compiles cargo; log: $STATE_DIR/runner-up.log)"
      last_note="$now"
    fi
    sleep 3
  done
}

ensure_dashboard_deps() {
  if [ ! -x "$VP_BIN" ] || [ ! -x "$VOID_BIN" ]; then
    log "installing dashboard dependencies"
    ( cd "$REPO_ROOT" && sh .github/scripts/bun-install.sh --cwd apps/dashboard )
  fi
}

ensure_void_symlink() {
  local target="$STATE_DIR/console-state"
  mkdir -p "$target"
  # Void generates modules (e.g. better-auth-db.ts) in the real .void state
  # directory that import bare `void/*` packages. With .void symlinked out of
  # the app tree, Node resolves those from the state directory's ancestors, so
  # expose the app's node_modules beside the generated files.
  if [ ! -e "$target/node_modules" ] && [ ! -L "$target/node_modules" ]; then
    ln -s "$DASH_DIR/node_modules" "$target/node_modules"
  fi
  if [ -L "$DASH_DIR/.void" ]; then
    local current
    current="$(readlink "$DASH_DIR/.void")"
    if [ "$current" != "$target" ]; then
      ln -sfn "$target" "$DASH_DIR/.void"
    fi
  elif [ -e "$DASH_DIR/.void" ]; then
    die "$DASH_DIR/.void exists and is not a symlink; refusing to replace it (move it away first)"
  else
    ln -s "$target" "$DASH_DIR/.void"
    printf '%s\n' "$DASH_DIR/.void" >> "$STATE_DIR/created-paths"
  fi
}

wait_for_console() {
  local timeout="${NOITE_CONSOLE_DEV_CONSOLE_TIMEOUT:-180}"
  local deadline=$(( $(date +%s) + timeout ))
  local last_note=0 now
  while :; do
    if curl -fsS --max-time 3 "$CONSOLE_ORIGIN/login" >/dev/null 2>&1; then
      log "console ready at $CONSOLE_ORIGIN"
      return 0
    fi
    if [ -f "$STATE_DIR/console.pid" ]; then
      local pid
      pid="$(cat "$STATE_DIR/console.pid" 2>/dev/null || true)"
      if [ -n "$pid" ] && ! kill -0 "$pid" 2>/dev/null; then
        tail -80 "$STATE_DIR/console.log" >&2 || true
        die "console dev server exited before becoming ready"
      fi
    fi
    now="$(date +%s)"
    if [ "$now" -ge "$deadline" ]; then
      tail -80 "$STATE_DIR/console.log" >&2 || true
      die "console did not become ready within ${timeout}s"
    fi
    if [ $((now - last_note)) -ge 10 ]; then
      log "waiting for console dev server (log: $STATE_DIR/console.log)"
      last_note="$now"
    fi
    sleep 1
  done
}

find_console_db() {
  local dir="$STATE_DIR/console-state/v3/d1/miniflare-D1DatabaseObject"
  [ -d "$dir" ] || return 1
  local f
  shopt -s nullglob
  for f in "$dir"/*.sqlite; do
    case "$(basename "$f")" in
      metadata.sqlite) continue ;;
    esac
    if sqlite3 -cmd ".timeout 3000" "$f" \
      "SELECT 1 FROM sqlite_master WHERE type='table' AND name='user' LIMIT 1;" 2>/dev/null | grep -qx 1; then
      printf '%s\n' "$f"
      shopt -u nullglob
      return 0
    fi
  done
  shopt -u nullglob
  return 1
}

start_console() {
  local pid existing unit mode="process"
  if [ -f "$STATE_DIR/console.pid" ]; then
    pid="$(cat "$STATE_DIR/console.pid" 2>/dev/null || true)"
    if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null \
      && curl -fsS --max-time 3 "$CONSOLE_ORIGIN/login" >/dev/null 2>&1; then
      log "console already running (pid $pid)"
      return 0
    fi
  fi
  existing="$(listener_pid "$CONSOLE_PORT")"
  if [ -n "$existing" ]; then
    die "port $CONSOLE_PORT is already in use by pid $existing (refusing to kill an unrelated process)"
  fi
  track_path "$DASH_DIR/public/favicon.svg"
  track_path "$DASH_DIR/public"
  track_path "$DASH_DIR/.void-wrangler.jsonc"
  track_path "$DASH_DIR/.cloudflare"
  track_path "$DASH_DIR/dist"
  log "starting console dev server at $CONSOLE_ORIGIN"
  unit="${PROJECT}-console.service"
  if command -v systemd-run >/dev/null 2>&1 && systemctl --user show-environment >/dev/null 2>&1; then
    systemctl --user stop "$unit" >/dev/null 2>&1 || true
    systemctl --user reset-failed "$unit" >/dev/null 2>&1 || true
    if systemd-run --user --unit="${unit%.service}" --collect \
      --description="Noite Console dev server ($PROJECT)" \
      --property=WorkingDirectory="$DASH_DIR" \
      --setenv=HOME="$HOME" \
      --setenv=PATH="$PATH" \
      --setenv=NOITE_ADMIN_EMAIL="$NOITE_ADMIN_EMAIL" \
      --setenv=CONSOLE_SETUP_TOKEN="$CONSOLE_SETUP_TOKEN" \
      --setenv=CONSOLE_VAULT_KEY="$CONSOLE_VAULT_KEY" \
      --setenv=BETTER_AUTH_SECRET="$BETTER_AUTH_SECRET" \
      --setenv=CONSOLE_DEV_SEED=1 --setenv=CONSOLE_DEV=1 \
      /bin/sh -c 'exec "$1" dev --host "$2" --port "$3" --strictPort >> "$4" 2>&1' \
      noite-console "$VP_BIN" "$CONSOLE_HOST" "$CONSOLE_PORT" "$STATE_DIR/console.log" \
      >/dev/null 2>&1; then
      mode="systemd"
      printf '%s\n' "$unit" > "$STATE_DIR/console.unit"
      local attempt
      for attempt in 1 2 3 4 5 6 7 8 9 10; do
        pid="$(systemctl --user show --property=MainPID --value "$unit" 2>/dev/null | tr -d '[:space:]' || true)"
        if [ -n "$pid" ] && [ "$pid" != "0" ]; then
          break
        fi
        sleep 0.2
      done
      printf '%s\n' "$pid" > "$STATE_DIR/console.pid"
    else
      warn "systemd-run --user failed; falling back to a background process"
    fi
  fi
  if [ "$mode" != "systemd" ]; then
    (
      cd "$DASH_DIR"
      NOITE_ADMIN_EMAIL="$NOITE_ADMIN_EMAIL" \
      CONSOLE_SETUP_TOKEN="$CONSOLE_SETUP_TOKEN" \
      CONSOLE_VAULT_KEY="$CONSOLE_VAULT_KEY" \
      BETTER_AUTH_SECRET="$BETTER_AUTH_SECRET" \
      CONSOLE_DEV_SEED=1 CONSOLE_DEV=1 \
        nohup setsid "$VP_BIN" dev --host "$CONSOLE_HOST" --port "$CONSOLE_PORT" --strictPort \
          > "$STATE_DIR/console.log" 2>&1 < /dev/null &
      echo $! > "$STATE_DIR/console.pid"
    )
  fi
  wait_for_console
}

cmd_up() {
  require_command docker
  require_command curl
  require_command make
  require_command node
  require_command openssl
  ensure_env
  load_env
  ensure_dashboard_deps

  if ! compose_dev ps --services --status running 2>/dev/null | grep -qx noite; then
    local p
    for p in "$HTTP_PORT" "$HTTPS_PORT" "$RUNNER_PORT" "$RUSTFS_API_PORT"; do
      if [ -n "$(listener_pid "$p")" ]; then
        die "port $p is already in use (not by compose project $PROJECT)"
      fi
    done
    log "starting isolated Noite runner (compose project $PROJECT, tenancy=multi)"
    if docker image inspect noite-dev:local >/dev/null 2>&1; then
      # The dev image bind-mounts the runner sources (/src, /void-proxy), so an
      # existing local image is current for dev work; `--build` would also
      # fail on hosts without Docker's buildx CLI plugin (classic builder does
      # not provide BUILDPLATFORM/TARGETARCH build args).
      log "using existing noite-dev:local image (skip --build; source is bind-mounted)"
      (
        cd "$REPO_ROOT"
        export NOITE_TENANCY=multi \
          NOITE_SANDBOX=0 \
          NOITE_TELEMETRY=0 \
          NOITE_UPDATE_CHECK=0 \
          NOITE_DASHBOARD_ORIGINS="$CONSOLE_ORIGIN,http://localhost:$CONSOLE_PORT" \
          RUST_LOG="${RUST_LOG:-noite_runner=info,tower_http=warn}"
        docker compose -p "$PROJECT" \
          -f docker/compose.yaml \
          -f docker/compose.multi.yaml \
          -f docker/compose.dev.yaml \
          up -d --force-recreate
      ) 2>&1 | tee "$STATE_DIR/runner-up.log"
    else
      (
        cd "$REPO_ROOT"
        make dev \
          PROJECT="$PROJECT" \
          BASE_DOMAIN="$BASE_DOMAIN" \
          HTTP_PORT="$HTTP_PORT" \
          HTTPS_PORT="$HTTPS_PORT" \
          RUNNER_PORT="$RUNNER_PORT" \
          RUSTFS_API_PORT="$RUSTFS_API_PORT" \
          RUNNER_TOKEN="$RUNNER_TOKEN" \
          NOITE_TENANCY=multi \
          NOITE_SANDBOX=0 \
          NOITE_TELEMETRY=0 \
          NOITE_UPDATE_CHECK=0 \
          NOITE_DASHBOARD_ORIGINS="$CONSOLE_ORIGIN,http://localhost:$CONSOLE_PORT" \
          RUST_LOG="${RUST_LOG:-noite_runner=info,tower_http=warn}" 2>&1 \
          | tee "$STATE_DIR/runner-up.log"
      )
    fi
  fi
  wait_for_runner
  ensure_void_symlink
  start_console
  cmd_status
}

mint_console_cookie() {
  local db="$1" email="$2"
  local now_ms user_id session_id session_token expires_ms token_encoded
  now_ms="$(node -e 'process.stdout.write(String(Date.now()))')"
  user_id="$(sqlite3 -cmd ".timeout 5000" "$db" "SELECT id FROM user WHERE email = '$email' LIMIT 1;")"
  if [ -z "$user_id" ]; then
    user_id="$(node -e 'process.stdout.write(crypto.randomUUID())')"
    sqlite3 -cmd ".timeout 5000" "$db" <<SQL
INSERT INTO user (id, name, email, emailVerified, role, image, createdAt, updatedAt)
VALUES ('$user_id', 'Console Dev', '$email', 1, 'admin', NULL, $now_ms, $now_ms);
SQL
  fi
  sqlite3 -cmd ".timeout 5000" "$db" <<SQL
INSERT INTO console_meta (key, value) VALUES ('bootstrap_owner', '$email')
  ON CONFLICT(key) DO NOTHING;
DELETE FROM session WHERE userId = '$user_id';
SQL
  session_id="$(node -e 'process.stdout.write(crypto.randomUUID())')"
  session_token="$(openssl rand -hex 32)"
  expires_ms=$(( now_ms + 7 * 24 * 3600 * 1000 ))
  sqlite3 -cmd ".timeout 5000" "$db" <<SQL
INSERT INTO session (id, expiresAt, token, createdAt, updatedAt, ipAddress, userAgent, userId)
VALUES ('$session_id', $expires_ms, '$session_token', $now_ms, $now_ms, NULL, 'noite-console-dev', '$user_id');
SQL
  token_encoded="$(node -e '
const crypto = require("node:crypto");
const token = process.argv[1];
const secret = process.argv[2];
const signature = crypto.createHmac("sha256", secret).update(token).digest("base64");
process.stdout.write(encodeURIComponent(`${token}.${signature}`));
' "$session_token" "$BETTER_AUTH_SECRET")"
  printf 'better-auth.session_token=%s\n' "$token_encoded" > "$COOKIE_FILE"
  chmod 600 "$COOKIE_FILE"
}

runner_session_insert() {
  local principal="$1" token="$2"
  compose_dev exec -T \
    -e CONSOLE_DEV_PRINCIPAL="$principal" \
    -e CONSOLE_DEV_SESSION="$token" \
    noite bun -e '
import { Database } from "bun:sqlite";
import { createHash, randomUUID } from "node:crypto";
const token = process.env.CONSOLE_DEV_SESSION;
const principal = process.env.CONSOLE_DEV_PRINCIPAL;
const db = new Database("/data/noite.sqlite");
db.exec("PRAGMA busy_timeout = 5000");
const now = new Date().toISOString();
db.prepare("INSERT INTO auth_session (id, principal_id, token_digest, created_at, last_seen_at) VALUES (?, ?, ?, ?, ?)").run(
  randomUUID(),
  principal,
  createHash("sha256").update(token).digest("hex"),
  now,
  now,
);
db.close();
'
}

extract_header() {
  local file="$1" name="$2"
  awk -v name="$name" '
    {
      line = $0;
      sub(/\r$/, "", line);
      prefix = tolower(name) ":";
      if (substr(tolower(line), 1, length(prefix)) == prefix) {
        sub(/^[^:]*:[[:space:]]*/, "", line);
        print line;
        exit;
      }
    }
  ' "$file"
}

consent_form_body() {
  local authorize_url="$1"
  node -e '
const u = new URL(process.argv[1]);
const p = new URLSearchParams();
p.set("client_id", u.searchParams.get("client_id") || "");
p.set("redirect_uri", u.searchParams.get("redirect_uri") || "");
for (const s of (u.searchParams.get("scope") || "").split(/\s+/).filter(Boolean)) p.append("scope", s);
p.set("state", u.searchParams.get("state") || "");
p.set("code_challenge", u.searchParams.get("code_challenge") || "");
p.set("code_challenge_method", u.searchParams.get("code_challenge_method") || "S256");
p.set("resource", u.searchParams.get("resource") || "noite:instance");
p.set("decision", "allow");
process.stdout.write(p.toString());
' "$authorize_url"
}

connect_console_instance() {
  local cookie principal runner_session_token headers body authorize_url nonce authorize_status consent_headers location callback_headers callback_location
  cookie="$(cat "$COOKIE_FILE")"
  local existing
  existing="$(curl -fsS "$CONSOLE_ORIGIN/api/instances" -H "Cookie: $cookie" -H "x-noite-console: 1")"
  local instance_id
  instance_id="$(printf '%s' "$existing" | jq -r --arg origin "$API_ORIGIN" \
    '.instances[]? | select(.apiOrigin == $origin and .status == "ok") | .id' | head -n1 || true)"
  if [ -n "$instance_id" ]; then
    printf '%s\n' "$instance_id" > "$INSTANCE_FILE"
    log "instance already connected: $instance_id"
    return 0
  fi

  headers="$STATE_DIR/connect.headers"
  body="$STATE_DIR/connect.json"
  curl -fsS -D "$headers" -o "$body" -X POST "$CONSOLE_ORIGIN/api/instances" \
    -H "Cookie: $cookie" \
    -H "Origin: $CONSOLE_ORIGIN" \
    -H "x-noite-console: 1" \
    -H 'content-type: application/json' \
    --data "{\"url\":\"$API_ORIGIN\",\"name\":\"Local Noite (dev)\"}"
  authorize_url="$(jq -r '.authorizeUrl // empty' "$body")"
  [ -n "$authorize_url" ] || { cat "$body" >&2; die "console did not return an authorize URL"; }
  nonce="$(tr -d '\r' < "$headers" \
    | grep -i '^set-cookie:.*noite_oauth_nonce=' \
    | head -n1 \
    | sed -E 's/^.*noite_oauth_nonce=([^;]*).*$/\1/' || true)"
  [ -n "$nonce" ] || die "console did not set the OAuth nonce cookie"

  principal="$(cat "$STATE_DIR/runner-principal-id")"
  runner_session_token="ns_$(openssl rand -hex 32)"
  runner_session_insert "$principal" "$runner_session_token"

  authorize_status="$(curl -sS -o "$STATE_DIR/authorize.html" -D "$STATE_DIR/authorize.headers" \
    -w '%{http_code}' -H "Cookie: __Host-noite_session=$runner_session_token" "$authorize_url")"
  if [ "$authorize_status" = "302" ]; then
    location="$(extract_header "$STATE_DIR/authorize.headers" "location")"
  elif [ "$authorize_status" = "200" ]; then
    consent_headers="$STATE_DIR/consent.headers"
    local form
    form="$(consent_form_body "$authorize_url")"
    curl -sS -o /dev/null -D "$consent_headers" -X POST "$API_ORIGIN/oauth/consent" \
      -H "Cookie: __Host-noite_session=$runner_session_token" \
      -H "Origin: $API_ORIGIN" \
      -H 'content-type: application/x-www-form-urlencoded' \
      --data "$form"
    location="$(extract_header "$consent_headers" "location")"
    [ -n "$location" ] || { cat "$consent_headers" >&2; die "runner consent returned no redirect"; }
  else
    cat "$STATE_DIR/authorize.headers" >&2
    die "runner authorize page answered HTTP $authorize_status"
  fi

  case "$location" in
    "$CONSOLE_ORIGIN"/oauth/callback*) ;;
    *) die "runner redirected to an unexpected origin: $location" ;;
  esac

  callback_headers="$STATE_DIR/callback.headers"
  curl -sS -o /dev/null -D "$callback_headers" \
    -H "Cookie: $cookie; noite_oauth_nonce=$nonce" "$location"
  callback_location="$(extract_header "$callback_headers" "location")"
  case "$callback_location" in
    /instances\?connected=1*|"$CONSOLE_ORIGIN"/instances\?connected=1*) ;;
    *)
      cat "$callback_headers" >&2
      die "console connect callback failed: $callback_location"
      ;;
  esac

  local me
  me="$(curl -fsS "$CONSOLE_ORIGIN/api/me" -H "Cookie: $cookie" -H "x-noite-console: 1")"
  instance_id="$(printf '%s' "$me" | jq -r --arg origin "$API_ORIGIN" \
    '.instances[]? | select(.apiOrigin == $origin) | .id' | head -n1 || true)"
  [ -n "$instance_id" ] || { printf '%s\n' "$me" >&2; die "connected instance not listed by /api/me"; }
  printf '%s\n' "$instance_id" > "$INSTANCE_FILE"
  log "connected console instance $instance_id -> $API_ORIGIN"
}

ensure_runner_identity() {
  local principal_id grant_bearer pjson gjson
  if [ -s "$STATE_DIR/runner-principal-id" ] && [ -s "$STATE_DIR/runner-grant" ]; then
    return 0
  fi
  pjson="$(runner_admin principal create --kind operator --display "Noite Console Dev")"
  principal_id="$(printf '%s' "$pjson" | jq -r '.principal_id // empty')"
  [ -n "$principal_id" ] || { printf '%s\n' "$pjson" >&2; die "could not create runner principal"; }
  gjson="$(runner_admin grant create \
    --principal "$principal_id" \
    --scope project:read \
    --scope project:preview \
    --scope project:replay \
    --scope project:deploy \
    --scope project:data:read \
    --scope project:data:write \
    --scope project:sandbox \
    --scope instance:admin \
    --scope instance:domains \
    --instance \
    --label noite-console-dev)"
  grant_bearer="$(printf '%s' "$gjson" | jq -r '.bearer // empty')"
  [ -n "$grant_bearer" ] || { printf '%s\n' "$gjson" >&2; die "could not mint runner grant"; }
  printf '%s\n' "$principal_id" > "$STATE_DIR/runner-principal-id"
  printf '%s\n' "$grant_bearer" > "$STATE_DIR/runner-grant"
  chmod 600 "$STATE_DIR/runner-principal-id" "$STATE_DIR/runner-grant"
}

api_get() {
  local grant
  grant="$(cat "$STATE_DIR/runner-grant")"
  curl -fsS "$API_ORIGIN$1" -H "Authorization: Bearer $grant"
}

api_post_json() {
  local path="$1" body="$2" grant
  grant="$(cat "$STATE_DIR/runner-grant")"
  curl -fsS -X POST "$API_ORIGIN$path" \
    -H "Authorization: Bearer $grant" \
    -H 'content-type: application/json' \
    --data "$body"
}

project_id_by_slug() {
  local slug="$1" id
  id="$(api_get "/api/v1/projects?limit=100" | jq -r --arg slug "$slug" \
    '.projects[]? | select(.slug == $slug) | .id' | head -n1 || true)"
  [ -n "$id" ] && printf '%s\n' "$id"
}

project_id_required() {
  local slug="$1" id
  id="$(project_id_by_slug "$slug")"
  [ -n "$id" ] || die "project $slug not found on the runner"
  printf '%s\n' "$id"
}

render_seed_app() {
  local slug="$1" dir="$2"
  rm -rf "$dir"
  mkdir -p "$dir"
  cp -a "$DASH_DIR/scripts/seed-app/." "$dir/"
  local f
  for f in package.json void.config.ts routes/api/health.ts public/index.html; do
    sed -i "s/__APP_SLUG__/$slug/g; s/__DB_NAME__/${slug}-db/g; s/__BUCKET_NAME__/${slug}-files/g" "$dir/$f"
  done
  ln -s "$DASH_DIR/node_modules" "$dir/node_modules"
}

void_cli() {
  local cli_home="$STATE_DIR/cli-home"
  local registry="$STATE_DIR/cli-platforms"
  mkdir -p "$cli_home" "$registry"
  (
    cd "$1"
    shift
    env \
      HOME="$cli_home" \
      XDG_CONFIG_HOME="$cli_home/.config" \
      VOID_PLATFORM_REGISTRY_DIR="$registry" \
      VOID_API_URL="$DIRECT_RUNNER" \
      VOID_TOKEN="$(cat "$STATE_DIR/runner-grant")" \
      "$VOID_BIN" "$@"
  )
}

deploy_void_app() {
  local slug="$1" dir="$2" logfile="$STATE_DIR/deploy-$slug.log"
  log "deploying Void project $slug (log: $logfile)"
  if ! void_cli "$dir" deploy --platform void --project "$slug" < /dev/null > "$logfile" 2>&1; then
    tail -80 "$logfile" >&2 || true
    die "void deploy failed for $slug"
  fi
  tail -12 "$logfile"
}

set_project_env() {
  local project_id="$1" name="$2" value="$3" secret="$4" body
  body="$(node -e '
const [name, value, secret] = process.argv.slice(1);
process.stdout.write(JSON.stringify({ name, value, secret: secret === "true" }));
' "$name" "$value" "$secret")"
  api_post_json "/api/v1/projects/$project_id/env" "$body" >/dev/null
}

seed_void_project() {
  local slug="$1" dir="$STATE_DIR/seed/apps/$slug" project_id deployments_count
  project_id="$(project_id_by_slug "$slug" || true)"
  if [ -n "$project_id" ]; then
    deployments_count="$(api_get "/api/v1/projects/$project_id/deployments?limit=1" | jq '.deployments | length')"
    if [ "$deployments_count" -ge 1 ]; then
      log "reusing existing Void project $slug ($project_id)"
    else
      render_seed_app "$slug" "$dir"
      deploy_void_app "$slug" "$dir"
    fi
  else
    render_seed_app "$slug" "$dir"
    deploy_void_app "$slug" "$dir"
    project_id="$(project_id_required "$slug")"
  fi
  set_project_env "$project_id" "SERVICE_NAME" "$slug" "false"
  set_project_env "$project_id" "FLAG_NEW_CHECKOUT" "1" "false"
  set_project_env "$project_id" "PAYMENT_API_KEY" "sk_seed_${slug}_not_a_real_key" "true"
  log "seeded env + secret for $slug ($project_id)"
}

wait_for_attempt() {
  local project_id="$1" sha="$2" want="$3" timeout="${4:-180}"
  local deadline=$(( $(date +%s) + timeout ))
  local deployments status
  while :; do
    deployments="$(api_get "/api/v1/projects/$project_id/deployments?limit=30")"
    status="$(printf '%s' "$deployments" | jq -r --arg sha "$sha" \
      '[.deployments[]? | select(.sha == $sha)][0].status // empty')"
    case "$status" in
      "$want") printf '%s\n' "$status"; return 0 ;;
      failed|cancelled)
        if [ "$want" != "failed" ]; then
          printf '%s\n' "$deployments" | jq --arg sha "$sha" \
            '[.deployments[]? | select(.sha == $sha)][0]' >&2 || true
          die "deployment $sha settled as $status (wanted $want)"
        fi
        printf '%s\n' "$status"; return 0
        ;;
    esac
    if [ "$(date +%s)" -ge "$deadline" ]; then
      printf '%s\n' "$deployments" >&2 || true
      die "deployment $sha did not become $want (last: ${status:-missing})"
    fi
    sleep 2
  done
}

seed_git_project() {
  local slug="$1" dir="$STATE_DIR/seed/git-$slug" project_id grant remote good_sha broken_sha preview_target preview_dep
  project_id="$(project_id_by_slug "$slug" || true)"
  if [ -n "$project_id" ]; then
    local existing
    existing="$(api_get "/api/v1/projects/$project_id/deployments?limit=50")"
    if printf '%s' "$existing" | jq -e '
      ([.deployments[]? | select(.status == "serving")] | length > 0)
      and ([.deployments[]? | select(.status == "failed")] | length > 0)
      and ([.deployments[]? | select(.sourceRef == "refs/heads/preview" and .status == "serving")] | length > 0)
    ' >/dev/null 2>&1; then
      log "reusing existing git project $slug ($project_id): production, failed build and preview present"
      return 0
    fi
  fi
  if [ -z "$project_id" ]; then
    log "creating git-sourced project $slug via runner API"
    project_id="$(api_post_json "/api/v1/projects" \
      "$(node -e 'const slug=process.argv[1];process.stdout.write(JSON.stringify({slug,name:"Acme Docs",idempotencyKey:"noite-console-dev-"+slug}))' "$slug")" \
      | jq -r '.id // empty')"
    [ -n "$project_id" ] || die "could not create project $slug"
  fi
  grant="$(cat "$STATE_DIR/runner-grant")"
  rm -rf "$dir"
  mkdir -p "$dir"
  cp "$DASH_DIR/scripts/seed-worker/index.js" "$dir/index.js"
  cp "$DASH_DIR/scripts/seed-worker/wrangler.json" "$dir/wrangler.json"
  sed -i "s/__APP_SLUG__/$slug/g" "$dir/index.js" "$dir/wrangler.json"
  (
    cd "$dir"
    git init -b main >/dev/null
    git config user.email "seed@console.local"
    git config user.name "Noite Console Dev"
    git add -A
    git commit -m "seed initial $slug worker" >/dev/null
  )
  remote="http://git:${grant}@${GIT_REMOTE_BASE#http://}/${slug}"
  (
    cd "$dir"
    git remote add origin "$remote"
    git push -u origin main >/dev/null
  )
  good_sha="$(git -C "$dir" rev-parse HEAD)"
  log "pushed $slug main ($good_sha); waiting for production deploy"
  wait_for_attempt "$project_id" "$good_sha" serving 180 >/dev/null

  # A failed build: push a commit whose wrangler build command exits non-zero.
  node -e '
const fs = require("node:fs");
const path = process.argv[1];
const cfg = JSON.parse(fs.readFileSync(path, "utf8"));
cfg.build = { command: "echo \"seed: intentional build failure\" >&2; exit 1" };
fs.writeFileSync(path, JSON.stringify(cfg, null, 2) + "\n");
' "$dir/wrangler.json"
  (
    cd "$dir"
    git add -A
    git commit -m "seed: break the build" >/dev/null
    git push origin main >/dev/null
  )
  broken_sha="$(git -C "$dir" rev-parse HEAD)"
  log "pushed broken $slug main ($broken_sha); waiting for failed build"
  wait_for_attempt "$project_id" "$broken_sha" failed 180 >/dev/null

  # A successful preview of the good commit on a branch.
  (
    cd "$dir"
    git push origin "$good_sha:refs/heads/preview" >/dev/null
  )
  sleep 1
  local attempt
  for attempt in 1 2 3 4 5; do
    preview_target="$(api_post_json "/api/v1/projects/$project_id/previews" '{"sourceRef":"preview"}' 2>/dev/null || true)"
    if [ -n "$preview_target" ]; then
      break
    fi
    sleep 2
  done
  [ -n "$preview_target" ] || die "could not create preview for $slug"
  preview_dep="$(printf '%s' "$preview_target" | jq -r '.deployment.id // empty')"
  [ -n "$preview_dep" ] || { printf '%s\n' "$preview_target" >&2; die "preview response had no deployment"; }
  log "queued preview deployment $preview_dep for $slug; waiting for serving"
  local deadline=$(( $(date +%s) + 180 )) status
  while :; do
    status="$(api_get "/api/v1/projects/$project_id/deployments/$preview_dep" | jq -r '.status // empty')"
    case "$status" in
      serving) break ;;
      failed|cancelled) die "preview deployment $preview_dep settled as $status" ;;
    esac
    if [ "$(date +%s)" -ge "$deadline" ]; then
      die "preview deployment $preview_dep did not become serving (last: ${status:-missing})"
    fi
    sleep 2
  done
  # Restore the good build configuration on main so production recovers while
  # the failed attempt stays in the deployment history.
  cp "$DASH_DIR/scripts/seed-worker/wrangler.json" "$dir/wrangler.json"
  sed -i "s/__APP_SLUG__/$slug/g" "$dir/wrangler.json"
  (
    cd "$dir"
    git add -A
    git commit -m "seed: restore build configuration" >/dev/null
    git push origin main >/dev/null
  )
  local fix_sha
  fix_sha="$(git -C "$dir" rev-parse HEAD)"
  log "pushed fixed $slug main ($fix_sha); waiting for production recovery"
  wait_for_attempt "$project_id" "$fix_sha" serving 180 >/dev/null
  log "seeded git project $slug ($project_id): production, failed build and preview present"
}

wait_for_url() {
  local url="$1"
  local timeout="${2:-60}"
  local deadline=$(( $(date +%s) + timeout ))
  while :; do
    if curl -fsS --max-time 5 -o /dev/null "$url" 2>/dev/null; then
      return 0
    fi
    if [ "$(date +%s)" -ge "$deadline" ]; then
      die "timed out waiting for $url"
    fi
    sleep 2
  done
}

seed_traffic() {
  local web="http://acme-web.console-harness.localhost:21080"
  local api="http://acme-api.console-harness.localhost:21080"
  local docs="http://acme-docs.console-harness.localhost:21080"
  wait_for_url "$web/api/health" 90
  wait_for_url "$api/api/health" 90
  wait_for_url "$docs/api/health" 90
  log "generating request traffic (including 500s and thrown errors)"
  local i amount
  for i in $(seq 1 12); do
    curl -fsS --max-time 10 -o /dev/null "$web/api/health" || true
    curl -fsS --max-time 10 -o /dev/null "$web/api/orders" || true
    amount=$(( 500 + i * 125 ))
    curl -sS --max-time 10 -o /dev/null -X POST "$web/api/orders" \
      -H 'content-type: application/json' \
      --data "{\"customer\":\"dev$i@example.com\",\"amount\":$amount}" || true
    curl -sS --max-time 10 -o /dev/null -X PUT "$web/api/files?key=seed-$i.txt" \
      -H 'content-type: text/plain' --data "order-$i payload" || true
    if [ $((i % 3)) -eq 0 ]; then
      curl -sS --max-time 10 -o /dev/null "$web/api/fail" || true
    fi
    if [ $((i % 4)) -eq 0 ]; then
      curl -sS --max-time 10 -o /dev/null "$web/api/boom" || true
    fi
  done
  for i in $(seq 1 8); do
    curl -fsS --max-time 10 -o /dev/null "$api/api/health" || true
    curl -sS --max-time 10 -o /dev/null "$api/api/orders" || true
    if [ $((i % 3)) -eq 0 ]; then
      curl -sS --max-time 10 -o /dev/null "$api/api/boom" || true
    fi
  done
  for i in $(seq 1 8); do
    curl -fsS --max-time 10 -o /dev/null "$docs/" || true
    curl -fsS --max-time 10 -o /dev/null "$docs/api/health" || true
    if [ $((i % 4)) -eq 0 ]; then
      curl -sS --max-time 10 -o /dev/null "$docs/api/boom" || true
    fi
  done
  log "traffic sent"
}

verify_console_proxy() {
  local cookie instance_id projects project_id deployments logs metrics
  cookie="$(cat "$COOKIE_FILE")"
  instance_id="$(cat "$INSTANCE_FILE")"
  projects="$(curl -fsS "$CONSOLE_ORIGIN/api/i/$instance_id/projects?limit=100" -H "Cookie: $cookie" -H "x-noite-console: 1")"
  local count
  count="$(printf '%s' "$projects" | jq '.projects | length')"
  [ "$count" -ge 3 ] || { printf '%s\n' "$projects" >&2; die "console proxy returned $count projects (expected 3)"; }
  log "console proxy: $count projects"
  project_id="$(printf '%s' "$projects" | jq -r '.projects[] | select(.slug=="acme-web") | .id' | head -n1)"
  deployments="$(curl -fsS "$CONSOLE_ORIGIN/api/i/$instance_id/projects/$project_id/deployments?limit=5" -H "Cookie: $cookie" -H "x-noite-console: 1")"
  [ "$(printf '%s' "$deployments" | jq '.deployments | length')" -ge 1 ] || die "console proxy returned no deployments"
  # Log, metric and error ingestion flushes asynchronously: poll until all
  # three seeded projects show request logs, metric buckets and open issues.
  local attempt slug pid all_ok
  for attempt in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25; do
    all_ok=1
    for slug in acme-web acme-api acme-docs; do
      pid="$(printf '%s' "$projects" | jq -r --arg slug "$slug" '.projects[] | select(.slug==$slug) | .id' | head -n1)"
      logs="$(curl -fsS "$CONSOLE_ORIGIN/api/i/$instance_id/projects/$pid/logs?hours=1" -H "Cookie: $cookie" -H "x-noite-console: 1" 2>/dev/null || true)"
      metrics="$(curl -fsS "$CONSOLE_ORIGIN/api/i/$instance_id/projects/$pid/metrics?hours=1" -H "Cookie: $cookie" -H "x-noite-console: 1" 2>/dev/null || true)"
      if ! printf '%s' "$logs" | jq -e 'type == "array" and length > 0 and ([.[] | select(type == "string" and (startswith("request ") or startswith("ERROR ")))] | length > 0)' >/dev/null 2>&1; then
        all_ok=0
      fi
      if ! printf '%s' "$metrics" | jq -e 'type == "array" and length > 0' >/dev/null 2>&1; then
        all_ok=0
      fi
      if ! curl -fsS "$CONSOLE_ORIGIN/api/i/$instance_id/projects/$pid/errors?status=open" -H "Cookie: $cookie" -H "x-noite-console: 1" 2>/dev/null \
        | jq -e '.counts.open > 0 and (.issues | length) > 0' >/dev/null 2>&1; then
        all_ok=0
      fi
    done
    if [ "$all_ok" = "1" ]; then
      break
    fi
    if [ "$attempt" -eq 25 ]; then
      die "logs/metrics/errors did not settle for all seeded projects within the verification window"
    fi
    sleep 3
  done
  log "console proxy: request logs, metrics buckets and open errors are populated for all projects"
  local docs_id docs_deployments domains web_env
  docs_id="$(printf '%s' "$projects" | jq -r '.projects[] | select(.slug=="acme-docs") | .id' | head -n1)"
  docs_deployments="$(curl -fsS "$CONSOLE_ORIGIN/api/i/$instance_id/projects/$docs_id/deployments?limit=50" -H "Cookie: $cookie" -H "x-noite-console: 1")"
  printf '%s' "$docs_deployments" | jq -e '
    ([.deployments[]? | select(.status == "failed")] | length > 0)
    and ([.deployments[]? | select(.sourceRef == "refs/heads/preview" and .status == "serving")] | length > 0)
    and ([.deployments[]? | select(.sourceRef == "production" and .status == "serving")] | length > 0)
  ' >/dev/null || { printf '%s\n' "$docs_deployments" >&2; die "acme-docs deployment history is missing failed/preview/production"; }
  domains="$(curl -fsS "$CONSOLE_ORIGIN/api/i/$instance_id/projects/$project_id/domains" -H "Cookie: $cookie" -H "x-noite-console: 1")"
  printf '%s' "$domains" | jq -e 'any(.[]; .hostname == "shop.acme-demo.example" and .status == "pending")' >/dev/null \
    || die "acme-web pending custom domain is missing"
  web_env="$(curl -fsS "$CONSOLE_ORIGIN/api/i/$instance_id/projects/$project_id/env" -H "Cookie: $cookie" -H "x-noite-console: 1")"
  printf '%s' "$web_env" | jq -e 'any(.[]; .name == "FLAG_NEW_CHECKOUT" and .value == "1" and .secret == false)' >/dev/null \
    || die "acme-web FLAG_NEW_CHECKOUT env var is missing"
  log "console proxy: deployment history (failed + preview + recovery), pending domain and env flag present"
}

cmd_seed() {
  load_env
  require_command curl
  require_command jq
  require_command node
  require_command openssl
  require_command sqlite3
  [ "${CONSOLE_DEV_SEED:-}" = "1" ] || die "dev seeding requires CONSOLE_DEV_SEED=1 (start the stack with '$0 up')"
  case "$CONSOLE_ORIGIN" in
    http://127.0.0.1:*|http://localhost:*) ;;
    *) die "dev seeding is only available for a loopback console origin (got $CONSOLE_ORIGIN)" ;;
  esac
  curl -fsS --max-time 5 "$DIRECT_RUNNER/ready" >/dev/null 2>&1 || die "runner is not ready; run '$0 up'"
  curl -fsS --max-time 5 "$CONSOLE_ORIGIN/login" >/dev/null 2>&1 || die "console is not running; run '$0 up'"
  ensure_void_symlink

  ensure_runner_identity
  local db
  db="$(find_console_db || true)"
  [ -n "$db" ] || die "console D1 database with the user table was not found under $STATE_DIR/console-state"
  log "seeding console session into local D1 ($db)"
  mint_console_cookie "$db" "dev@console.local"
  local cookie
  cookie="$(cat "$COOKIE_FILE")"
  curl -fsS "$CONSOLE_ORIGIN/api/me" -H "Cookie: $cookie" -H "x-noite-console: 1" >/dev/null \
    || die "minted console session cookie was not accepted by /api/me"
  log "console dev session accepted"

  # Isolate the stock Void CLI's registry and credential state.
  local cli_home="$STATE_DIR/cli-home" registry="$STATE_DIR/cli-platforms"
  mkdir -p "$cli_home" "$registry" "$STATE_DIR/seed/apps"
  log "connecting isolated Void CLI registry to $DIRECT_RUNNER"
  ( cd "$STATE_DIR/seed" && env HOME="$cli_home" XDG_CONFIG_HOME="$cli_home/.config" \
      VOID_PLATFORM_REGISTRY_DIR="$registry" "$VOID_BIN" connect --no-login "$DIRECT_RUNNER" < /dev/null >/dev/null )

  local slug
  for slug in acme-web acme-api; do
    seed_void_project "$slug" "$STATE_DIR/seed/apps/$slug"
  done
  # A second deployment on acme-api so the deployment list has history.
  local api_id api_deployments api_dir="$STATE_DIR/seed/apps/acme-api"
  api_id="$(project_id_required "acme-api")"
  api_deployments="$(api_get "/api/v1/projects/$api_id/deployments?limit=10" | jq '.deployments | length')"
  if [ "$api_deployments" -lt 2 ]; then
    printf '\n<!-- seeded redeploy -->\n' >> "$api_dir/public/index.html"
    deploy_void_app "acme-api" "$api_dir"
  fi

  local web_id
  web_id="$(project_id_required "acme-web")"
  log "claiming pending custom domain shop.acme-demo.example on acme-web"
  api_post_json "/api/v1/projects/$web_id/domains" '{"hostname":"shop.acme-demo.example"}' >/dev/null

  seed_git_project "acme-docs"

  connect_console_instance

  seed_traffic
  verify_console_proxy
  cmd_status
}

cmd_status() {
  if [ ! -f "$ENV_FILE" ]; then
    printf 'No local stack state at %s. Run %s up first.\n' "$STATE_DIR" "$0"
    return 0
  fi
  load_env
  printf 'Compose project:   %s\n' "$PROJECT"
  printf 'Console:           %s (login: %s/login, setup: %s/setup?token=%s)\n' \
    "$CONSOLE_ORIGIN" "$CONSOLE_ORIGIN" "$CONSOLE_ORIGIN" "$CONSOLE_SETUP_TOKEN"
  printf 'Runner API:        %s\n' "$API_ORIGIN"
  printf 'Runner direct:     %s\n' "$DIRECT_RUNNER"
  printf 'Git remote base:   http://git.%s:%s/<slug>\n' "$BASE_DOMAIN" "$HTTP_PORT"
  printf 'State directory:   %s\n' "$STATE_DIR"
  if [ -f "$COOKIE_FILE" ]; then
    local cookie value
    cookie="$(cat "$COOKIE_FILE")"
    value="${cookie#*=}"
    printf 'Login method:      dev-seeded console session (CONSOLE_DEV_SEED=1; no WebAuthn ceremony)\n'
    printf 'Cookie header:     Cookie: %s\n' "$cookie"
    printf 'Cookie for WebKit: name=better-auth.session_token value=%s domain=127.0.0.1 path=/ httpOnly=true sameSite=Lax\n' "$value"
    if [ -f "$INSTANCE_FILE" ]; then
      printf 'Console instance:  %s\n' "$(cat "$INSTANCE_FILE")"
    fi
    if curl -fsS --max-time 3 "$CONSOLE_ORIGIN/api/me" -H "Cookie: $cookie" -H "x-noite-console: 1" >/dev/null 2>&1; then
      printf 'Session check:     accepted by %s/api/me\n' "$CONSOLE_ORIGIN"
    else
      printf 'Session check:     console not answering (is the dev server up?)\n'
    fi
  else
    printf 'Login method:      not seeded yet; run %s seed\n' "$0"
  fi
  if [ -f "$STATE_DIR/runner-grant" ]; then
    printf 'Runner grant:      %s/runner-grant (mode 600, raw bearer; for API debugging)\n' "$STATE_DIR"
  fi
  if compose_dev ps --services --status running 2>/dev/null | grep -qx noite; then
    printf 'Runner status:     running\n'
  else
    printf 'Runner status:     not running\n'
  fi
}

stop_console() {
  local unit=""
  if [ -f "$STATE_DIR/console.unit" ]; then
    unit="$(cat "$STATE_DIR/console.unit" 2>/dev/null || true)"
    if [ -n "$unit" ]; then
      systemctl --user stop "$unit" >/dev/null 2>&1 || true
      systemctl --user reset-failed "$unit" >/dev/null 2>&1 || true
    fi
  fi
  if [ ! -f "$STATE_DIR/console.pid" ]; then
    rm -f "$STATE_DIR/console.unit"
    return 0
  fi
  local pid attempt
  pid="$(cat "$STATE_DIR/console.pid" 2>/dev/null || true)"
  if [ -n "$pid" ]; then
    kill -TERM -- "-$pid" 2>/dev/null || kill -TERM "$pid" 2>/dev/null || true
    for attempt in $(seq 1 50); do
      if ! kill -0 "$pid" 2>/dev/null; then
        break
      fi
      sleep 0.2
    done
    if kill -0 "$pid" 2>/dev/null; then
      kill -KILL -- "-$pid" 2>/dev/null || kill -KILL "$pid" 2>/dev/null || true
    fi
  fi
  rm -f "$STATE_DIR/console.pid" "$STATE_DIR/console.unit"
}

cmd_down() {
  if [ -f "$ENV_FILE" ]; then
    load_env
  fi
  stop_console

  # Remove only this compose project's containers, network and volumes.
  docker compose -p "$PROJECT" \
    -f "$REPO_ROOT/docker/compose.yaml" \
    -f "$REPO_ROOT/docker/compose.multi.yaml" \
    -f "$REPO_ROOT/docker/compose.dev.yaml" \
    down -v --remove-orphans >/dev/null 2>&1 || true
  # Best-effort sweep of anything compose left behind for this exact project.
  local ids vols v
  ids="$(docker ps -aq --filter "label=com.docker.compose.project=$PROJECT" 2>/dev/null || true)"
  if [ -n "$ids" ]; then
    # shellcheck disable=SC2086
    docker rm -f $ids >/dev/null 2>&1 || true
  fi
  vols="$(docker volume ls -q 2>/dev/null | grep "^${PROJECT}_" || true)"
  if [ -n "$vols" ]; then
    for v in $vols; do
      ids="$(docker ps -aq --filter "volume=$v" 2>/dev/null || true)"
      if [ -n "$ids" ]; then
        # shellcheck disable=SC2086
        docker rm -f $ids >/dev/null 2>&1 || true
      fi
    done
    # shellcheck disable=SC2086
    docker volume rm -f $vols >/dev/null 2>&1 || true
  fi

  # Remove generated files in the worktree that this script created.
  if [ -f "$STATE_DIR/created-paths" ]; then
    local path
    while IFS= read -r path; do
      [ -n "$path" ] || continue
      case "$path" in
        "$DASH_DIR"/*) rm -rf -- "$path" || true ;;
      esac
    done < "$STATE_DIR/created-paths"
  fi
  # A symlinked .void is ours even if the marker was lost; a real directory is
  # never touched.
  if [ -L "$DASH_DIR/.void" ]; then
    rm -f "$DASH_DIR/.void"
  fi
  rm -rf -- "$STATE_DIR"
  log "removed runner containers/volumes, console process and $STATE_DIR"
}

case "${1:-}" in
  up) shift; cmd_up "$@" ;;
  seed) shift; cmd_seed "$@" ;;
  down) shift; cmd_down "$@" ;;
  status) shift; cmd_status "$@" ;;
  *)
    printf 'usage: %s {up|seed|down|status}\n' "$0" >&2
    exit 2
    ;;
esac
