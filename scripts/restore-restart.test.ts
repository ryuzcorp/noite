import { spawnSync } from "node:child_process";
import {
  copyFileSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";

import { afterEach, beforeEach, describe, expect, test } from "vite-plus/test";

//! `make restore` must always bring the stack back: the stop/replace/start
//! cycle runs `ce down` and then unpacks every tar, so any `set -e` abort
//! after the stop (a bad archive, a tar error, a missing volume) or a failed
//! `up -d` used to leave the stack stopped with no word about it. The restart
//! below therefore runs in an EXIT trap, a failed restart exits nonzero
//! without the success line, and the restart converges the same compose files
//! the Makefile drives (base plus the multi overlay on multi installs).
//!
//! Restore-specifics: the volumes may already be half-overwritten when the
//! failure lands, and restarting is still right (a stopped stack plus a
//! half-restored one is worse than a running one the operator can restore
//! over again) — but the run must never print "restored" over the failure.
//!
//! The engine is a stub `docker` on PATH: no daemon, no sleeps, no retries.
//! The script runs from a copy in a temp tree (it cd's to its repo root and
//! loads `./.env`), so an operator's `.env` never leaks into a run.
const SRC = path.resolve(import.meta.dirname, "..", "docker");

let dir: string;
let fakebin: string;

beforeEach(() => {
  dir = mkdtempSync(path.join(tmpdir(), "noite-restore-restart-"));
  fakebin = path.join(dir, "fakebin");
});

afterEach(() => {
  rmSync(dir, { force: true, recursive: true });
});

const DOCKER_STUB = String.raw`#!/bin/sh
# Fake engine for restore-restart tests. $RS_LOG records calls, $RS_STATE
# holds the stack state ("running" or "stopped").
log() { printf '%s :: %s\n' "$1" "$*" >> "$RS_LOG"; }
state() { cat "$RS_STATE"; }
case "$1" in
  compose)
    full="$*"
    shift
    sub=""
    for a in "$@"; do
      case "$a" in down|stop|up|ps) sub="$a" ;; esac
    done
    printf 'compose-%s :: %s\n' "$sub" "$full" >> "$RS_LOG"
    case "$sub" in
      down|stop) printf 'stopped' > "$RS_STATE" ;;
      up)
        if [ "$RS_UP_FAIL" = 1 ]; then exit 1; fi
        # A partial up: down removed every container and up died after
        # creating only the edge — no rustfs container exists.
        if [ "$RS_UP_PARTIAL" = 1 ]; then printf 'partial' > "$RS_STATE"; exit 1; fi
        printf 'running' > "$RS_STATE"
        # A wedged up: the containers come up, the command still fails.
        if [ "$RS_UP_WEDGE" = 1 ]; then exit 1; fi
        ;;
      ps)
        if [ "$(state)" = running ]; then printf 'running\nrunning\n'; else printf 'exited\nexited\n'; fi
        ;;
    esac
    ;;
  image) log "engine-image" ;;
  volume) log "engine-volume" ;;
  run)
    log "engine-run"
    if [ "$RS_TAR_FAIL" = 1 ]; then exit 1; fi
    # Ctrl-C or a CI timeout landing on the script mid-untar.
    if [ -n "$RS_TAR_SIGNAL" ]; then kill -s "$RS_TAR_SIGNAL" "$PPID"; sleep 1; fi
    ;;
  ps)
    # project_running asks per engine's compose labels: every container's
    # state, then the edge's (service=noite), then the bundled store's
    # (service=rustfs). Only the docker labels answer.
    # RS_EDGE_GONE: up removed the edge and failed to recreate it, so only
    # the dependency runs. RS_DEP_STATE: the dependency's state (podman
    # reports initialized / stopped for down containers). RS_STORE_STATE:
    # the rustfs service's own state, so a down store fails the restart
    # even when the project query above still lists every container
    # running. RS_STORE_GONE: a '--scale rustfs=0' install with no store
    # container at all.
    case "$*" in
      *com.docker.compose.service=noite*)
        if { [ "$(state)" = running ] || [ "$(state)" = partial ]; } && [ "$RS_EDGE_GONE" != 1 ]; then printf 'running\n'; fi
        ;;
      *com.docker.compose.service=rustfs*)
        if [ "$RS_STORE_GONE" != 1 ] && [ "$(state)" != partial ]; then
          if [ "$(state)" != running ]; then printf 'exited\n'
          else store="$RS_STORE_STATE"; [ -n "$store" ] || store=running; printf '%s\n' "$store"; fi
        fi
        ;;
      *com.docker.compose.project=*)
        if [ "$(state)" = partial ]; then printf 'running\n'
        elif [ "$(state)" != running ]; then printf 'exited\nexited\n'
        elif [ "$RS_EDGE_GONE" = 1 ]; then printf 'running\n'
        else dep="$RS_DEP_STATE"; [ -n "$dep" ] || dep=running; printf 'running\n%s\n' "$dep"; fi
        ;;
    esac
    ;;
  *) log "engine-$1" ;;
esac
exit 0
`;

interface RunResult {
  status: number;
  stderr: string;
  stdout: string;
}

interface RestoreOpts {
  badSums?: boolean;
  baseDomain?: string | null;
  corruptAge?: boolean;
  depState?: string;
  edgeGone?: boolean;
  envFile?: string;
  from?: string | null;
  identityEquals?: boolean;
  identityViaEnv?: boolean;
  masterKey?: string;
  masterKeyEnv?: boolean;
  memberStyle?: "clean" | "traversal" | "abslink" | "rellink";
  noIdentity?: boolean;
  noManifest?: boolean;
  noSums?: boolean;
  noTars?: boolean;
  oldFormat?: boolean;
  onlyStore?: boolean;
  extraTars?: string[];
  tarSignal?: "INT" | "TERM";
  tenancy?: string;
  storeGone?: boolean;
  storeState?: string;
  s3Endpoint?: string | null;
  tarFail?: boolean;
  upFail?: boolean;
  upWedge?: boolean;
  upPartial?: boolean;
  withEnv?: boolean;
}

const scrubEnv = () => {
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

  return clean;
};

const RECIPIENT = "age1qyqszqgpqyqszqgpqyqszqgpqyqszqgpqyqszqgpqyqszqg0zl8ns";

const AGE_STUB = String.raw`#!/bin/sh
# Test double for age(1): passthrough copy honoring --output, so the
# scripts' encrypt/decrypt wiring, file layout, and checksums run against
# bytes. Mirrors the stable CLI surface the scripts use:
#   age --encrypt --recipient R --output OUT IN
#   age --decrypt --identity F --output OUT IN
out=""
in=""
while [ $# -gt 0 ]; do
  case "$1" in
  --output) out="$2"; shift 2 ;;
  --recipient | --identity) shift 2 ;;
  --encrypt | --decrypt) shift ;;
  -*) shift ;;
  *) in="$1"; shift ;;
  esac
done
if [ -z "$in" ]; then exit 0; fi
[ -n "$out" ] || exit 1
cp "$in" "$out"
`;

const sha256File = (target: string): string => {
  const summed = spawnSync("sha256sum", [target]);

  if (summed.status !== 0) {
    throw new Error(`fixture sha256 failed for ${target}`);
  }

  return summed.stdout.toString().split(/\s+/u, 1)[0] ?? "";
};

const prepareFromDir = (
  from: string | null,
  noManifest: boolean | undefined,
  noTars: boolean | undefined,
  extraTars: string[],
  ageStub: string,
  fixture: RestoreOpts = {}
): string | undefined => {
  if (from === null) {
    return undefined;
  }

  if (from !== "auto") {
    return from;
  }

  const bk = path.join(dir, "bk");
  rmSync(bk, { force: true, recursive: true });
  mkdirSync(bk, { recursive: true });

  // Plaintext fixtures; memberStyle crafts policy-violating archives.
  const fix = path.join(dir, "fix");
  rmSync(fix, { force: true, recursive: true });
  mkdirSync(fix, { recursive: true });
  writeFileSync(path.join(fix, "data.txt"), "fixture\n");

  if (fixture.memberStyle === "abslink") {
    symlinkSync("/etc/passwd", path.join(fix, "abs-link"));
  }

  if (fixture.memberStyle === "rellink") {
    symlinkSync("data.txt", path.join(fix, "rel-link"));
  }

  const pt = path.join(dir, "pt");
  rmSync(pt, { force: true, recursive: true });
  mkdirSync(pt, { recursive: true });

  const makePlainTar = (outPath: string, traversal: boolean): void => {
    const args =
      traversal === true
        ? ["tar", "-cf", outPath, "--transform=s,^./,../,", "-C", fix, "."]
        : ["tar", "-cf", outPath, "-C", fix, "."];

    const made = spawnSync(args[0], args.slice(1));

    if (made.status !== 0) {
      throw new Error(`fixture tar failed for ${outPath}`);
    }
  };

  const enc = (plain: string, ageName: string): void => {
    const done = spawnSync("sh", [
      ageStub,
      "--encrypt",
      "--recipient",
      RECIPIENT,
      "--output",
      path.join(bk, ageName),
      plain,
    ]);

    if (done.status !== 0) {
      throw new Error(`fixture encrypt failed for ${ageName}`);
    }
  };

  const sumFiles = (files: string[]): void => {
    if (files.length === 0) {
      return;
    }

    const summed = spawnSync(
      "sh",
      [
        "-c",
        'cd "$1" && shift && sha256sum -- "$@" | sort -k2 >SHA256SUMS',
        "sh",
        bk,
        ...files,
      ],
      { stderr: "pipe", stdout: "pipe" }
    );

    if (summed.status !== 0) {
      throw new Error("fixture SHA256SUMS failed");
    }
  };

  // The pre-encryption format: plaintext tars, refused outright by v3.
  if (fixture.oldFormat === true) {
    writeFileSync(path.join(bk, "MANIFEST"), "noite backup v2\n");
    makePlainTar(path.join(bk, "noite-data.tar"), false);
    sumFiles(["noite-data.tar", "MANIFEST"]);

    return bk;
  }

  const vols: string[] = [];

  if (noTars !== true && fixture.onlyStore !== true) {
    makePlainTar(
      path.join(pt, "noite-data.tar"),
      fixture.memberStyle === "traversal"
    );
    vols.push("noite-data");
  }

  if (noTars !== true) {
    makePlainTar(path.join(pt, "rustfs-data.tar"), false);
    vols.push("rustfs-data");
  }

  const published = vols.map((vol) => `${vol}.tar.age`);

  for (const vol of vols) {
    enc(path.join(pt, `${vol}.tar`), `${vol}.tar.age`);
  }

  for (const name of extraTars) {
    makePlainTar(path.join(pt, name), false);
    enc(path.join(pt, name), `${name}.age`);
    published.push(`${name}.age`);
  }

  if (fixture.withEnv === true) {
    writeFileSync(path.join(bk, "env"), "ARCHIVED_OPERATOR_CONFIG=1\n");
  }

  if (noManifest !== true) {
    const lines = [
      "noite backup v3",
      "created: 20261204T000000Z",
      "project: rs-test",
      "bucket: bundled",
      "encrypted: age",
      `recipient: ${RECIPIENT}`,
      `master_key: ${fixture.masterKeyEnv === true ? "env" : "file-in-volume"}`,
      "image: noite:local",
      `volumes: ${vols.join(" ")}`,
      "git: unknown",
    ];

    for (const vol of vols) {
      lines.push(
        `plaintext-sha256 ${vol}.tar=${sha256File(path.join(pt, `${vol}.tar`))}`
      );
    }

    lines.push(
      "restore: NOITE_BACKUP_IDENTITY=<age-key-file> make restore FROM=auto"
    );
    writeFileSync(path.join(bk, "MANIFEST"), `${lines.join("\n")}\n`);
    published.push("MANIFEST");
  }

  if (fixture.noSums !== true) {
    sumFiles(published);
  }

  if (fixture.corruptAge === true) {
    // Garbage that still checksums: sums pass, decryption yields bytes
    // tar cannot list, so the member gate refuses before the stop.
    writeFileSync(path.join(bk, "noite-data.tar.age"), "not a tar archive\n");
    sumFiles(published);
  }

  if (fixture.badSums === true) {
    const sumsPath = path.join(bk, "SHA256SUMS");
    const sums = readFileSync(sumsPath, "utf-8");
    writeFileSync(
      sumsPath,
      sums.replace(/[0-9a-f]/u, (c) => (c === "0" ? "1" : "0"))
    );
  }

  return bk;
};

const runRestore = (
  opts: RestoreOpts = {}
): RunResult & { log: string; tree: string } => {
  const {
    badSums,
    baseDomain = "noite.localhost",
    corruptAge,
    depState,
    edgeGone,
    envFile,
    from = "auto",
    identityEquals,
    identityViaEnv,
    masterKey,
    masterKeyEnv,
    memberStyle,
    noIdentity,
    noManifest,
    noSums,
    noTars,
    oldFormat,
    onlyStore,
    extraTars = [],
    tarSignal,
    tenancy,
    storeGone,
    storeState,
    s3Endpoint,
    tarFail,
    upFail,
    upWedge,
    upPartial,
    withEnv,
  } = opts;

  mkdirSync(fakebin, { recursive: true });
  writeFileSync(path.join(fakebin, "docker"), DOCKER_STUB, { mode: 0o755 });
  const ageStub = path.join(fakebin, "age");
  writeFileSync(ageStub, AGE_STUB, { mode: 0o755 });

  const tree = path.join(dir, "tree");
  mkdirSync(path.join(tree, "docker"), { recursive: true });

  for (const name of ["restore.sh", "lib.sh"]) {
    copyFileSync(path.join(SRC, name), path.join(tree, "docker", name));
  }

  if (envFile !== undefined) {
    writeFileSync(path.join(tree, ".env"), envFile);
  }

  const logFile = path.join(dir, "calls.log");
  const stateFile = path.join(dir, "state");
  writeFileSync(logFile, "");
  writeFileSync(stateFile, "running");
  // The stub age ignores key material; the file only proves the plumbing
  // carries a real path to --identity.
  const identityFile = path.join(dir, "backup-key.txt");
  writeFileSync(identityFile, "test-identity\n");

  const fromArg = prepareFromDir(from, noManifest, noTars, extraTars, ageStub, {
    badSums,
    corruptAge,
    masterKeyEnv,
    memberStyle,
    noSums,
    oldFormat,
    onlyStore,
    withEnv,
  });

  const clean = scrubEnv();

  const env = {
    ...clean,
    PATH: `${fakebin}:/usr/bin:/bin`,
    PROJECT: "rs-test",
    // null: no caller BASE_DOMAIN, so the tree's `.env` decides.
    BASE_DOMAIN: baseDomain ?? undefined,
    NOITE_BACKUP_IMAGE: "stub-image",
    // The master key is reissued from escrow, never from the archive:
    // the script refuses a master_key: env archive without it.
    NOITE_MASTER_KEY: masterKey,
    NOITE_BACKUP_IDENTITY: identityViaEnv === true ? identityFile : undefined,
    RS_LOG: logFile,
    RS_STATE: stateFile,
    NOITE_TENANCY: tenancy,
    RS_TAR_FAIL: tarFail === true ? "1" : undefined,
    RS_TAR_SIGNAL: tarSignal,
    RS_UP_FAIL: upFail === true ? "1" : undefined,
    RS_UP_WEDGE: upWedge === true ? "1" : undefined,
    RS_UP_PARTIAL: upPartial === true ? "1" : undefined,
    RS_DEP_STATE: depState,
    RS_EDGE_GONE: edgeGone === true ? "1" : undefined,
    RS_STORE_GONE: storeGone === true ? "1" : undefined,
    RS_STORE_STATE: storeState,
    // Unset by default so the scripts take the bundled-store path; an
    // ambient S3_ENDPOINT must never leak into a run. null means the same.
    S3_ENDPOINT: s3Endpoint ?? undefined,
  };

  const script = path.join(tree, "docker", "restore.sh");

  let identityArgs: string[];

  if (noIdentity === true || identityViaEnv === true) {
    identityArgs = [];
  } else if (identityEquals === true) {
    identityArgs = [`--identity=${identityFile}`];
  } else {
    identityArgs = ["--identity", identityFile];
  }

  const args =
    fromArg === undefined
      ? ["sh", script, ...identityArgs]
      : ["sh", script, fromArg, ...identityArgs];

  const proc = spawnSync(args[0], args.slice(1), {
    env,
    input: "",
  });

  return {
    status: proc.status,
    stderr: proc.stderr.toString(),
    stdout: proc.stdout.toString(),
    log: readFileSync(logFile, "utf-8"),
    tree,
  };
};

const composeLines = (log: string, sub: string): string[] =>
  log.split("\n").filter((line) => line.startsWith(`compose-${sub} ::`));

describe("make restore restart", () => {
  test("a clean restore stops, unpacks, restarts, and reports success", () => {
    const r = runRestore();

    expect(r.status).toBe(0);
    expect(r.stdout).toContain("restored.");
    expect(composeLines(r.log, "down")).toHaveLength(1);
    expect(composeLines(r.log, "up")).toHaveLength(1);
    expect(r.log.indexOf("compose-down")).toBeLessThan(
      r.log.indexOf("compose-up")
    );
  });

  test("a mid-restore untar failure still restarts the stack and exits nonzero", () => {
    const r = runRestore({ tarFail: true });

    expect(r.status).not.toBe(0);
    expect(r.stdout).not.toContain("restored.");
    expect(r.stdout).toContain("start the stack again");
    expect(composeLines(r.log, "down")).toHaveLength(1);
    expect(composeLines(r.log, "up")).toHaveLength(1);
  });

  test("a failed restart exits nonzero instead of printing success", () => {
    const r = runRestore({ upFail: true });

    expect(r.status).not.toBe(0);
    expect(r.stdout).not.toContain("restored.");
    expect(r.stderr).toContain("automatic restart failed");
  });

  test("a multi install restarts with the multi overlay", () => {
    const r = runRestore({ baseDomain: "example.com" });

    expect(r.status).toBe(0);
    const up = composeLines(r.log, "up");

    expect(up).toHaveLength(1);
    expect(up[0]).toContain("compose.multi.yaml");
    expect(composeLines(r.log, "down")[0]).toContain("compose.multi.yaml");
  });

  test("a single install restarts with the base file only", () => {
    const r = runRestore({ baseDomain: "noite.localhost" });

    expect(r.status).toBe(0);
    expect(composeLines(r.log, "up")[0]).not.toContain("multi");
  });

  test("an explicit single tenancy wins over a remote base", () => {
    const r = runRestore({ baseDomain: "example.com", tenancy: "single" });

    expect(r.status).toBe(0);
    expect(composeLines(r.log, "up")[0]).not.toContain("multi");
  });

  test("a signal mid-restore still restarts the stack, with the signal's status", () => {
    for (const [signal, code] of [
      ["INT", 130],
      ["TERM", 143],
    ] as const) {
      const r = runRestore({ tarSignal: signal });

      expect(r.status).toBe(code);
      expect(r.stdout).not.toContain("restored.");
      expect(composeLines(r.log, "up")).toHaveLength(1);
    }
  });

  test("a failure before the stop never touches the stack", () => {
    for (const r of [
      runRestore({ from: null }),
      runRestore({ from: path.join(dir, "does-not-exist") }),
      runRestore({ noManifest: true }),
    ]) {
      expect(r.status).not.toBe(0);
      expect(composeLines(r.log, "down")).toHaveLength(0);
      expect(composeLines(r.log, "up")).toHaveLength(0);
    }
  });

  test("a backup directory with no archives refuses a partial restore before the stop", () => {
    const r = runRestore({ noTars: true });

    expect(r.status).not.toBe(0);
    expect(r.stdout).not.toContain("restored.");
    expect(r.stderr).toContain("noite-data.tar.age");
    expect(composeLines(r.log, "down")).toHaveLength(0);
    expect(composeLines(r.log, "up")).toHaveLength(0);
  });

  test("an up that fails with every container running still succeeds, with a note", () => {
    const r = runRestore({ upWedge: true });

    expect(r.status).toBe(0);
    expect(r.stdout).toContain("every container is running");
    expect(r.stdout).toContain("restored.");
  });

  test("a failed up that leaves only a dependency running fails loudly", () => {
    const r = runRestore({ edgeGone: true, upWedge: true });

    expect(r.status).not.toBe(0);
    expect(r.stdout).not.toContain("restored.");
    expect(r.stderr).toContain("automatic restart failed");
  });

  test("a failed up with a container in podman's initialized state fails loudly", () => {
    const r = runRestore({ depState: "initialized", upWedge: true });

    expect(r.status).not.toBe(0);
    expect(r.stdout).not.toContain("restored.");
    expect(r.stderr).toContain("automatic restart failed");
  });

  test("a wedged up with the bundled store down fails loudly", () => {
    const r = runRestore({ storeState: "exited", upWedge: true });

    expect(r.status).not.toBe(0);
    expect(r.stdout).not.toContain("restored.");
    expect(r.stderr).toContain("automatic restart failed");
  });

  test("a missing bundled store container fails loudly", () => {
    const r = runRestore({ storeGone: true, upWedge: true });

    expect(r.status).not.toBe(0);
    expect(r.stdout).not.toContain("restored.");
    expect(r.stderr).toContain("automatic restart failed");
  });

  test("an up that creates only the edge fails loudly on a bundled install", () => {
    const r = runRestore({ upPartial: true });

    expect(r.status).not.toBe(0);
    expect(r.stdout).not.toContain("restored.");
    expect(r.stderr).toContain("automatic restart failed");
  });

  test("a direct run follows the .env base domain to the multi overlay", () => {
    const r = runRestore({
      baseDomain: null,
      envFile: "BASE_DOMAIN=example.com\n",
    });

    expect(r.status).toBe(0);
    expect(composeLines(r.log, "up")[0]).toContain("compose.multi.yaml");
  });

  test("the caller's tenancy wins over the .env one", () => {
    const r = runRestore({
      envFile: "NOITE_TENANCY=multi\n",
      tenancy: "single",
    });

    expect(r.status).toBe(0);
    expect(composeLines(r.log, "up")[0]).not.toContain("multi");
  });

  test("a tarball with an unsafe name fails loud before the stop", () => {
    const r = runRestore({ extraTars: ["evil;touch pwned.tar"] });

    expect(r.status).not.toBe(0);
    expect(r.stdout).not.toContain("restored.");
    expect(r.stderr).toContain("refusing to restore");
    expect(composeLines(r.log, "down")).toHaveLength(0);
    expect(composeLines(r.log, "up")).toHaveLength(0);
  });

  test("an archive without the database tar refuses a partial restore before the stop", () => {
    const r = runRestore({ onlyStore: true });

    expect(r.status).not.toBe(0);
    expect(r.stdout).not.toContain("restored.");
    expect(r.stderr).toContain("noite-data.tar.age");
    expect(composeLines(r.log, "down")).toHaveLength(0);
    expect(composeLines(r.log, "up")).toHaveLength(0);
  });

  test("a pre-encryption archive is refused outright, checksums or not", () => {
    const r = runRestore({ oldFormat: true });

    expect(r.status).not.toBe(0);
    expect(r.stdout).not.toContain("restored.");
    expect(r.stderr).toContain("not a v3 encrypted backup");
    expect(composeLines(r.log, "down")).toHaveLength(0);
    expect(composeLines(r.log, "up")).toHaveLength(0);
  });

  test("an archive without checksums is refused before the stop", () => {
    const r = runRestore({ noSums: true });

    expect(r.status).not.toBe(0);
    expect(r.stdout).not.toContain("restored.");
    expect(r.stderr).toContain("has no SHA256SUMS");
    expect(composeLines(r.log, "down")).toHaveLength(0);
    expect(composeLines(r.log, "up")).toHaveLength(0);
  });

  test("a checksum mismatch refuses before the stop", () => {
    const r = runRestore({ badSums: true });

    expect(r.status).not.toBe(0);
    expect(r.stdout).not.toContain("restored.");
    expect(composeLines(r.log, "down")).toHaveLength(0);
    expect(composeLines(r.log, "up")).toHaveLength(0);
  });

  test("an archive that decrypts to unreadable bytes refuses before the stop", () => {
    const r = runRestore({ corruptAge: true });

    expect(r.status).not.toBe(0);
    expect(r.stdout).not.toContain("restored.");
    expect(r.stderr).toContain("not a readable tar");
    expect(composeLines(r.log, "down")).toHaveLength(0);
    expect(composeLines(r.log, "up")).toHaveLength(0);
  });

  test("a dot-dot member refuses before the stop", () => {
    const r = runRestore({ memberStyle: "traversal" });

    expect(r.status).not.toBe(0);
    expect(r.stdout).not.toContain("restored.");
    expect(r.stderr).toContain("dot-dot paths cannot unpack");
    expect(composeLines(r.log, "down")).toHaveLength(0);
    expect(composeLines(r.log, "up")).toHaveLength(0);
  });

  test("a link escaping the volume refuses before the stop", () => {
    const r = runRestore({ memberStyle: "abslink" });

    expect(r.status).not.toBe(0);
    expect(r.stdout).not.toContain("restored.");
    expect(r.stderr).toContain("must stay inside the volume");
    expect(composeLines(r.log, "down")).toHaveLength(0);
    expect(composeLines(r.log, "up")).toHaveLength(0);
  });

  test("an in-volume relative link restores", () => {
    const r = runRestore({ memberStyle: "rellink" });

    expect(r.status).toBe(0);
    expect(r.stdout).toContain("restored.");
    expect(composeLines(r.log, "down")).toHaveLength(1);
    expect(composeLines(r.log, "up")).toHaveLength(1);
  });

  test("a stray operator env file refuses a mixed archive before the stop", () => {
    const r = runRestore({ withEnv: true });

    expect(r.status).not.toBe(0);
    expect(r.stdout).not.toContain("restored.");
    expect(r.stderr).toContain("not part of the v3 format");
    expect(composeLines(r.log, "down")).toHaveLength(0);
    expect(composeLines(r.log, "up")).toHaveLength(0);
  });

  test("a master_key: env archive refuses without the escrowed key", () => {
    const r = runRestore({ masterKeyEnv: true });

    expect(r.status).not.toBe(0);
    expect(r.stdout).not.toContain("restored.");
    expect(r.stderr).toContain("NOITE_MASTER_KEY");
    expect(composeLines(r.log, "down")).toHaveLength(0);
    expect(composeLines(r.log, "up")).toHaveLength(0);
  });

  test("a master_key: env archive restores once the key is reissued", () => {
    const r = runRestore({ masterKeyEnv: true, masterKey: "escrowed-value" });

    expect(r.status).toBe(0);
    expect(r.stdout).toContain("restored.");
    expect(composeLines(r.log, "down")).toHaveLength(1);
    expect(composeLines(r.log, "up")).toHaveLength(1);
  });

  test("a missing identity refuses before the stop", () => {
    const r = runRestore({ noIdentity: true });

    expect(r.status).not.toBe(0);
    expect(r.stdout).not.toContain("restored.");
    expect(r.stderr).toContain("no age identity");
    expect(composeLines(r.log, "down")).toHaveLength(0);
    expect(composeLines(r.log, "up")).toHaveLength(0);
  });

  test("the identity may arrive via the environment", () => {
    const r = runRestore({ identityViaEnv: true });

    expect(r.status).toBe(0);
    expect(r.stdout).toContain("restored.");
  });

  test("the identity may use the equals form", () => {
    const r = runRestore({ identityEquals: true });

    expect(r.status).toBe(0);
    expect(r.stdout).toContain("restored.");
  });

  test("a bundled archive refuses an external-bucket target before the stop", () => {
    const r = runRestore({ s3Endpoint: "https://s3.example.com" });

    expect(r.status).not.toBe(0);
    expect(r.stdout).not.toContain("restored.");
    expect(r.stderr).toContain("Refusing the mix");
    expect(composeLines(r.log, "down")).toHaveLength(0);
    expect(composeLines(r.log, "up")).toHaveLength(0);
  });

  test("the Makefile quotes its FROM argument", () => {
    const makefile = readFileSync(path.join(SRC, "..", "Makefile"), "utf-8");

    expect(makefile).toContain('sh docker/restore.sh "$(FROM)"');
  });
});
