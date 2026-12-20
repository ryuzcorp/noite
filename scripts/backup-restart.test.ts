import { spawnSync } from "node:child_process";
import {
  copyFileSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";

import { afterEach, beforeEach, describe, expect, test } from "vite-plus/test";

//! `make backup` must always bring the stack back: the stop/tar/start cycle
//! runs `ce stop` and then tars the volumes, so any `set -e` abort after the
//! stop (a tar error, a full disk) or a failed `up -d` used to leave both
//! containers `Exited (0)` with a "backup complete" on stdout (beta.1
//! dogfood bug 3). The restart below therefore runs in an EXIT trap, a
//! failed restart exits nonzero without the success line, and the restart
//! converges the same compose files the Makefile drives (base plus the
//! multi overlay on multi installs).
//!
//! The engine is a stub `docker` on PATH: no daemon, no sleeps, no retries.
//! The script runs from a copy in a temp tree (it cd's to its repo root and
//! loads `./.env`), so an operator's `.env` never leaks into a run.
const SRC = path.resolve(import.meta.dirname, "..", "docker");

let dir: string;
let fakebin: string;

beforeEach(() => {
  dir = mkdtempSync(path.join(tmpdir(), "noite-backup-restart-"));
  fakebin = path.join(dir, "fakebin");
});

afterEach(() => {
  rmSync(dir, { force: true, recursive: true });
});

const DOCKER_STUB = String.raw`#!/bin/sh
# Fake engine for backup-restart tests. $BK_LOG records calls, $BK_STATE
# holds the stack state ("running" or "stopped").
log() { printf '%s :: %s\n' "$1" "$*" >> "$BK_LOG"; }
state() { cat "$BK_STATE"; }
case "$1" in
  compose)
    full="$*"
    shift
    sub=""
    for a in "$@"; do
      case "$a" in stop|up|ps) sub="$a" ;; esac
    done
    printf 'compose-%s :: %s\n' "$sub" "$full" >> "$BK_LOG"
    case "$sub" in
      stop) printf 'stopped' > "$BK_STATE" ;;
      up)
        if [ "$BK_UP_FAIL" = 1 ]; then exit 1; fi
        # A partial up: the stop removed every container and up died
        # after creating only the edge — no rustfs container exists.
        if [ "$BK_UP_PARTIAL" = 1 ]; then printf 'partial' > "$BK_STATE"; exit 1; fi
        printf 'running' > "$BK_STATE"
        # A wedged up: the containers come up, the command still fails.
        if [ "$BK_UP_WEDGE" = 1 ]; then exit 1; fi
        ;;
      ps)
        if [ "$(state)" = running ]; then printf 'running\nrunning\n'; else printf 'exited\nexited\n'; fi
        ;;
    esac
    ;;
  volume)
    log "engine-volume"
    # Pre-stop preflight: the script inspects both volumes and refuses a
    # partial backup when one is missing.
    case "$*" in
    *rustfs-data*) [ "$BK_NO_RUSTFS" = 1 ] && exit 1 ;;
    *noite-data*) [ "$BK_NO_DB" = 1 ] && exit 1 ;;
    esac
    ;;
  run)
    log "engine-run"
    if [ "$BK_TAR_FAIL" = 1 ]; then exit 1; fi
    # Ctrl-C or a CI timeout landing on the script mid-tar.
    if [ -n "$BK_TAR_SIGNAL" ]; then kill -s "$BK_TAR_SIGNAL" "$PPID"; sleep 1; fi
    # Materialize a real tar at the /out mount so the script's checksum,
    # listing, and SQLite-header checks run against bytes. The -c program
    # names /out/<volume>.tar; the last argv word is that program.
    outdir=""
    want=0
    prog=""
    for a in "$@"; do
      if [ "$want" = 1 ]; then
        want=0
        case "$a" in *:/out | *:/out:*) outdir="$(printf '%s' "$a" | cut -d: -f1)" ;; esac
      fi
      case "$a" in -v) want=1 ;; esac
      prog="$a"
    done
    tarname="$(printf '%s' "$prog" | sed -n 's#.*/out/\([^ /]*\.tar\).*#\1#p')"
    if [ -n "$outdir" ] && [ -n "$tarname" ]; then
      if [ "$BK_TAR_CORRUPT" = 1 ]; then
        printf 'not a tar archive\n' >"$outdir/$tarname"
      else
        tar -cf "$outdir/$tarname" -C "$BK_FIXTURE" .
      fi
      chmod 600 "$outdir/$tarname"
    fi
    ;;
  ps)
    # BK_EDGE_GONE: up removed the edge and failed to recreate it, so only
    # the dependency runs. BK_DEP_STATE: the dependency's state (podman
    # reports initialized / stopped for down containers). BK_STORE_STATE:
    # the rustfs service's own state, so a down store fails the restart
    # even when the project query above still lists every container
    # running. BK_STORE_GONE: a '--scale rustfs=0' install with no store
    # container at all.
    case "$*" in
      *com.docker.compose.service=noite*)
        if { [ "$(state)" = running ] || [ "$(state)" = partial ]; } && [ "$BK_EDGE_GONE" != 1 ]; then printf 'running\n'; fi
        ;;
      *com.docker.compose.service=rustfs*)
        if [ "$BK_STORE_GONE" != 1 ] && [ "$(state)" != partial ]; then
          if [ "$(state)" != running ]; then printf 'exited\n'
          else store="$BK_STORE_STATE"; [ -n "$store" ] || store=running; printf '%s\n' "$store"; fi
        fi
        ;;
      *com.docker.compose.project=*)
        if [ "$(state)" = partial ]; then printf 'running\n'
        elif [ "$(state)" != running ]; then printf 'exited\nexited\n'
        elif [ "$BK_EDGE_GONE" = 1 ]; then printf 'running\n'
        else dep="$BK_DEP_STATE"; [ -n "$dep" ] || dep=running; printf 'running\n%s\n' "$dep"; fi
        ;;
    esac
    ;;
  *) log "engine-$1" ;;
esac
exit 0
`;

const AGE_STUB = String.raw`#!/bin/sh
# Test double for age(1): passthrough copy honoring --output, so the
# scripts' encrypt/decrypt wiring, file layout, and checksums run against
# bytes. Mirrors the stable CLI surface the scripts use:
#   age --encrypt --recipient R --output OUT IN
#   age --decrypt --identity F --output OUT IN
# With no input file (the scripts' empty-stdin recipient probe) it exits 0.
# BK_AGE_FAIL=1 fails every invocation (broken/missing tool path).
out=""
in=""
while [ $# -gt 0 ]; do
  case "$1" in
  --output) out="$2"; shift 2 ;;
  -o) out="$2"; shift 2 ;;
  --recipient | --identity) shift 2 ;;
  --encrypt | --decrypt) shift ;;
  -*) shift ;;
  *) in="$1"; shift ;;
  esac
done
if [ "$BK_AGE_FAIL" = 1 ]; then exit 1; fi
if [ -z "$in" ]; then exit 0; fi
[ -n "$out" ] || exit 1
cp "$in" "$out"
`;

interface RunResult {
  status: number;
  stderr: string;
  stdout: string;
}

interface BackupOpts {
  baseDomain?: string | null;
  depState?: string;
  edgeGone?: boolean;
  envFile?: string;
  noAgeBinary?: boolean;
  noDb?: boolean;
  noRecipient?: boolean;
  noRustfs?: boolean;
  noSqlite?: boolean;
  recipientViaEnv?: boolean;
  tarCorrupt?: boolean;
  tarSignal?: "INT" | "TERM";
  storeGone?: boolean;
  storeState?: string;
  s3Endpoint?: string | null;
  tenancy?: string;
  tarFail?: boolean;
  upFail?: boolean;
  upWedge?: boolean;
  upPartial?: boolean;
}

const RECIPIENT = "age1qyqszqgpqyqszqgpqyqszqgpqyqszqgpqyqszqgpqyqszqg0zl8ns";

const backupSpawnEnv = (
  opts: BackupOpts,
  clean: Record<string, string | undefined>,
  paths: { bare: string; fixture: string; logFile: string; stateFile: string }
) => {
  const {
    baseDomain = "noite.localhost",
    depState,
    edgeGone,
    noAgeBinary,
    noDb,
    noRustfs,
    noSqlite,
    recipientViaEnv,
    s3Endpoint,
    storeGone,
    storeState,
    tarCorrupt,
    tarFail,
    tarSignal,
    tenancy,
    upFail,
    upPartial,
    upWedge,
  } = opts;

  return {
    ...clean,
    PATH: `${fakebin}:/usr/bin:/bin`,
    PROJECT: "bk-test",
    // null: no caller BASE_DOMAIN, so the tree's `.env` decides.
    BASE_DOMAIN: baseDomain ?? undefined,
    NOITE_BACKUP_IMAGE: "stub-image",
    // The recipient travels by flag by default; recipientViaEnv exercises
    // the NOITE_BACKUP_RECIPIENT path with no flag.
    NOITE_BACKUP_RECIPIENT: recipientViaEnv === true ? RECIPIENT : undefined,
    BK_AGE_FAIL: noAgeBinary === true ? "1" : undefined,
    BK_FIXTURE: noSqlite === true ? paths.bare : paths.fixture,
    BK_LOG: paths.logFile,
    BK_STATE: paths.stateFile,
    NOITE_TENANCY: tenancy,
    BK_TAR_CORRUPT: tarCorrupt === true ? "1" : undefined,
    BK_TAR_FAIL: tarFail === true ? "1" : undefined,
    BK_TAR_SIGNAL: tarSignal,
    BK_UP_FAIL: upFail === true ? "1" : undefined,
    BK_UP_WEDGE: upWedge === true ? "1" : undefined,
    BK_UP_PARTIAL: upPartial === true ? "1" : undefined,
    BK_DEP_STATE: depState,
    BK_EDGE_GONE: edgeGone === true ? "1" : undefined,
    BK_NO_DB: noDb === true ? "1" : undefined,
    BK_NO_RUSTFS: noRustfs === true ? "1" : undefined,
    BK_STORE_GONE: storeGone === true ? "1" : undefined,
    BK_STORE_STATE: storeState,
    // Unset by default so the scripts take the bundled-store path; an
    // ambient S3_ENDPOINT must never leak into a run. null means the same.
    S3_ENDPOINT: s3Endpoint ?? undefined,
  };
};

const backupArgs = (
  opts: Pick<BackupOpts, "noRecipient" | "recipientViaEnv">,
  script: string,
  dest: string
): string[] => {
  if (opts.noRecipient === true || opts.recipientViaEnv === true) {
    return ["sh", script, dest];
  }

  return ["sh", script, dest, "--recipient", RECIPIENT];
};

const runBackup = (
  opts: BackupOpts = {}
): RunResult & { ageStub: string; dest: string; log: string } => {
  const { envFile, noRecipient, recipientViaEnv } = opts;

  mkdirSync(fakebin, { recursive: true });
  writeFileSync(path.join(fakebin, "docker"), DOCKER_STUB, { mode: 0o755 });
  writeFileSync(path.join(fakebin, "age"), AGE_STUB, { mode: 0o755 });

  const tree = path.join(dir, "tree");
  mkdirSync(path.join(tree, "docker"), { recursive: true });

  for (const name of ["backup.sh", "lib.sh"]) {
    copyFileSync(path.join(SRC, name), path.join(tree, "docker", name));
  }

  if (envFile !== undefined) {
    writeFileSync(path.join(tree, ".env"), envFile);
  }

  // Volume fixtures the stub tars into the archive: a SQLite header the
  // script validates, plus an ordinary file. The bare fixture carries no
  // database file for the custom-NOITE_DB warning path.
  const fixture = path.join(dir, "fixture");
  mkdirSync(fixture, { recursive: true });
  writeFileSync(
    path.join(fixture, "noite.sqlite"),
    Buffer.concat([
      Buffer.from("SQLite format 3\0", "latin1"),
      Buffer.alloc(64, 0),
    ])
  );
  writeFileSync(path.join(fixture, "meta.json"), '{"v":1}\n');
  const bare = path.join(dir, "bare");
  mkdirSync(bare, { recursive: true });
  writeFileSync(path.join(bare, "meta.json"), '{"v":1}\n');

  const logFile = path.join(dir, "calls.log");
  const stateFile = path.join(dir, "state");
  writeFileSync(logFile, "");
  writeFileSync(stateFile, "running");
  const dest = path.join(dir, "backups", "STAMP");

  const clean: Record<string, string | undefined> = {};

  for (const [key, value] of Object.entries(process.env)) {
    if (
      !key.startsWith("NOITE_") &&
      key !== "PROJECT" &&
      key !== "COMPOSE" &&
      key !== "COMPOSE_FILES" &&
      key !== "COMPOSE_PROJECT_NAME"
    ) {
      clean[key] = value;
    }
  }

  const env = backupSpawnEnv(opts, clean, {
    bare,
    fixture,
    logFile,
    stateFile,
  });

  const args = backupArgs(
    { noRecipient, recipientViaEnv },
    path.join(tree, "docker", "backup.sh"),
    dest
  );

  const proc = spawnSync(args[0], args.slice(1), {
    env,
    input: "",
  });

  return {
    status: proc.status,
    stderr: proc.stderr.toString(),
    stdout: proc.stdout.toString(),
    ageStub: path.join(fakebin, "age"),
    dest,
    log: readFileSync(logFile, "utf-8"),
  };
};

const composeLines = (log: string, sub: string): string[] =>
  log.split("\n").filter((line) => line.startsWith(`compose-${sub} ::`));

describe("make backup restart", () => {
  test("a clean backup stops, tars, restarts, and reports success", () => {
    const r = runBackup();
    expect(r.status).toBe(0);
    expect(r.stdout).toContain("backup complete:");
    expect(composeLines(r.log, "stop")).toHaveLength(1);
    expect(composeLines(r.log, "up")).toHaveLength(1);
    expect(r.log.indexOf("compose-stop")).toBeLessThan(
      r.log.indexOf("compose-up")
    );
  });

  test("a mid-backup tar failure still restarts the stack and exits nonzero", () => {
    const r = runBackup({ tarFail: true });
    expect(r.status).not.toBe(0);
    expect(r.stdout).not.toContain("backup complete:");
    expect(r.stdout).toContain("start the stack again");
    expect(composeLines(r.log, "stop")).toHaveLength(1);
    expect(composeLines(r.log, "up")).toHaveLength(1);
  });

  test("a failed restart exits nonzero instead of printing success", () => {
    const r = runBackup({ upFail: true });
    expect(r.status).not.toBe(0);
    expect(r.stdout).not.toContain("backup complete:");
    expect(r.stderr).toContain("automatic restart failed");
  });

  test("a multi install restarts with the multi overlay", () => {
    const r = runBackup({ baseDomain: "example.com" });
    expect(r.status).toBe(0);
    const up = composeLines(r.log, "up");
    expect(up).toHaveLength(1);
    expect(up[0]).toContain("compose.multi.yaml");
    expect(composeLines(r.log, "stop")[0]).toContain("compose.multi.yaml");
  });

  test("a single install restarts with the base file only", () => {
    const r = runBackup({ baseDomain: "noite.localhost" });
    expect(r.status).toBe(0);
    expect(composeLines(r.log, "up")[0]).not.toContain("multi");
  });

  test("an explicit single tenancy wins over a remote base", () => {
    const r = runBackup({ baseDomain: "example.com", tenancy: "single" });
    expect(r.status).toBe(0);
    expect(composeLines(r.log, "up")[0]).not.toContain("multi");
  });

  test("a signal mid-backup still restarts the stack, with the signal's status", () => {
    for (const [signal, code] of [
      ["INT", 130],
      ["TERM", 143],
    ] as const) {
      const r = runBackup({ tarSignal: signal });
      expect(r.status).toBe(code);
      expect(r.stdout).not.toContain("backup complete:");
      expect(composeLines(r.log, "up")).toHaveLength(1);
    }
  });

  test("a refusal before the stop never touches the stack", () => {
    for (const r of [
      runBackup({ s3Endpoint: "https://s3.example.com" }),
      runBackup({ noRustfs: true }),
      runBackup({ noDb: true }),
    ]) {
      expect(r.status).not.toBe(0);
      expect(r.stdout).not.toContain("backup complete:");
      expect(composeLines(r.log, "stop")).toHaveLength(0);
      expect(composeLines(r.log, "up")).toHaveLength(0);
    }
  });

  test("an up that fails with every container running still succeeds, with a note", () => {
    const r = runBackup({ upWedge: true });
    expect(r.status).toBe(0);
    expect(r.stdout).toContain("every container is running");
    expect(r.stdout).toContain("backup complete:");
  });

  test("a failed up that leaves only a dependency running fails loudly", () => {
    const r = runBackup({ edgeGone: true, upWedge: true });
    expect(r.status).not.toBe(0);
    expect(r.stdout).not.toContain("backup complete:");
    expect(r.stderr).toContain("automatic restart failed");
  });

  test("a failed up with a container in podman's initialized state fails loudly", () => {
    const r = runBackup({ depState: "initialized", upWedge: true });
    expect(r.status).not.toBe(0);
    expect(r.stdout).not.toContain("backup complete:");
    expect(r.stderr).toContain("automatic restart failed");
  });

  test("a wedged up with the bundled store down fails loudly", () => {
    const r = runBackup({ storeState: "exited", upWedge: true });

    expect(r.status).not.toBe(0);
    expect(r.stdout).not.toContain("backup complete:");
    expect(r.stderr).toContain("automatic restart failed");
  });

  test("a missing bundled store container fails loudly", () => {
    const r = runBackup({ storeGone: true, upWedge: true });

    expect(r.status).not.toBe(0);
    expect(r.stdout).not.toContain("backup complete:");
    expect(r.stderr).toContain("automatic restart failed");
  });

  test("an up that creates only the edge fails loudly on a bundled install", () => {
    const r = runBackup({ upPartial: true });

    expect(r.status).not.toBe(0);
    expect(r.stdout).not.toContain("backup complete:");
    expect(r.stderr).toContain("automatic restart failed");
  });

  test("an external bucket refuses a partial backup before the stop", () => {
    const r = runBackup({ s3Endpoint: "https://s3.example.com" });

    expect(r.status).not.toBe(0);
    expect(r.stderr).toContain("external bucket");
    expect(r.stdout).not.toContain("backup complete:");
    expect(composeLines(r.log, "stop")).toHaveLength(0);
    expect(composeLines(r.log, "up")).toHaveLength(0);
  });

  test("a missing store volume refuses a partial backup before the stop", () => {
    const r = runBackup({ noRustfs: true });

    expect(r.status).not.toBe(0);
    expect(r.stderr).toContain("rustfs-data");
    expect(r.stdout).not.toContain("backup complete:");
    expect(composeLines(r.log, "stop")).toHaveLength(0);
    expect(composeLines(r.log, "up")).toHaveLength(0);
  });

  test("a corrupt volume tar fails verification after the stop and still restarts", () => {
    const r = runBackup({ tarCorrupt: true });

    expect(r.status).not.toBe(0);
    expect(r.stdout).not.toContain("backup complete:");
    expect(r.stdout).toContain("start the stack again");
    expect(composeLines(r.log, "stop")).toHaveLength(1);
    expect(composeLines(r.log, "up")).toHaveLength(1);
  });

  test("a clean backup publishes only encrypted archives plus checksums and a v3 manifest", () => {
    const r = runBackup();

    expect(r.status).toBe(0);
    const names = readdirSync(r.dest).toSorted();
    expect(names).toContain("noite-data.tar.age");
    expect(names).toContain("rustfs-data.tar.age");
    expect(names).toContain("MANIFEST");
    expect(names).toContain("SHA256SUMS");
    // Plaintext tars must never land in DEST — not even beside the .age files.
    expect(names.filter((name) => name.endsWith(".tar"))).toHaveLength(0);
    expect(names.filter((name) => name === "env")).toHaveLength(0);
    const manifest = readFileSync(path.join(r.dest, "MANIFEST"), "utf-8");
    expect(manifest).toContain("noite backup v3");
    expect(manifest).toContain("encrypted: age");
    expect(manifest).toContain("bucket: bundled");
    expect(manifest).toContain("master_key:");
    expect(manifest).toContain("plaintext-sha256 noite-data.tar=");

    const sums = spawnSync("sha256sum", ["-c", "SHA256SUMS"], {
      cwd: r.dest,
    });

    expect(sums.status).toBe(0);
    // The stub age passes bytes through, so decrypting an .age file must
    // yield the real volume tar the stub docker wrote.
    const decrypted = path.join(r.dest, "roundtrip.tar");

    const dec = spawnSync("sh", [
      r.ageStub,
      "--decrypt",
      "--identity",
      "test",
      "--output",
      decrypted,
      path.join(r.dest, "noite-data.tar.age"),
    ]);

    expect(dec.status).toBe(0);
    const listed = spawnSync("tar", ["-tf", decrypted]);
    expect(listed.status).toBe(0);
    expect(listed.stdout.toString()).toContain("./noite.sqlite");
  });

  test("a missing recipient refuses before the stop", () => {
    const r = runBackup({ noRecipient: true });

    expect(r.status).not.toBe(0);
    expect(r.stderr).toContain("no age recipient");
    expect(r.stdout).not.toContain("backup complete:");
    expect(composeLines(r.log, "stop")).toHaveLength(0);
    expect(composeLines(r.log, "up")).toHaveLength(0);
  });

  test("a broken age tool refuses before the stop", () => {
    const r = runBackup({ noAgeBinary: true });

    expect(r.status).not.toBe(0);
    expect(r.stderr).toContain("unrestorable archive");
    expect(r.stdout).not.toContain("backup complete:");
    expect(composeLines(r.log, "stop")).toHaveLength(0);
    expect(composeLines(r.log, "up")).toHaveLength(0);
  });

  test("the recipient may arrive via the environment instead of the flag", () => {
    const r = runBackup({ recipientViaEnv: true });

    expect(r.status).toBe(0);
    expect(r.stdout).toContain("encrypted backup complete:");
  });

  test("an install without the default database path warns but still backs up", () => {
    const r = runBackup({ noSqlite: true });

    expect(r.status).toBe(0);
    expect(r.stderr).toContain("SQLite header not validated");
    expect(r.stdout).toContain("encrypted backup complete:");
  });

  test("a direct run follows the .env base domain to the multi overlay", () => {
    const r = runBackup({
      baseDomain: null,
      envFile: "BASE_DOMAIN=example.com\n",
    });

    expect(r.status).toBe(0);
    expect(composeLines(r.log, "up")[0]).toContain("compose.multi.yaml");
  });

  test("the caller's tenancy wins over the .env one", () => {
    const r = runBackup({
      envFile: "NOITE_TENANCY=multi\n",
      tenancy: "single",
    });

    expect(r.status).toBe(0);
    expect(composeLines(r.log, "up")[0]).not.toContain("multi");
  });
});
