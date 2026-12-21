#!/usr/bin/env bun
import { spawnSync } from "node:child_process";
/**
 * Read-only pre-commit gate: validate the exact staged candidate in temporary
 * isolation. No auto-fix, no re-staging, no writes to the worktree or index.
 *
 * Contract:
 * - Reads the staged index only (`git diff --cached`, `git show :<path>`,
 *   `git checkout-index`). Never `git add`, never a formatter write.
 * - Honors $GIT_INDEX_FILE, so the commit namespace's private index is
 *   validated as-is instead of the worktree's `.git/index`.
 * - Materializes the candidate into a fresh temp dir and verifies byte
 *   equality (plus staged-deletion absence) before running anything, so a
 *   partial staging or a concurrent worktree edit cannot leak in. The temp
 *   checkout itself stays exact: only cargo's own cache lives elsewhere.
 * - Gates run with GIT, cargo target-dir, service-pointer (RustFS/S3/AWS),
 *   compose-port, and token variables scrubbed, from
 *   outside any work tree, so nothing they spawn can act on the real index
 *   or worktree, point integration tests at a live store,
 *   or inherit the operator's ports.
 * - Every gate reuses the exact CI command (same script, same flags). The
 *   frozen root/UI installs go through `.github/scripts/bun-install.sh`
 *   itself, with CI's `--frozen-lockfile --prefer-offline` flags.
 * - Rust gates (`fmt`, `clippy`, `test`) run on
 *   runner changes with a hook-owned `CARGO_TARGET_DIR` under the per-repo
 *   XDG cache — never the worktree's `target/`, never another agent's
 *   build. The first run warms dependency artifacts; later commits reuse
 *   them. Service-gated Rust tests skip without their endpoint (same as
 *   CI without the service), so no Docker service is ever started: the only
 *   `docker` invocation is client-side `compose config`.
 * - The schema table allowlist is parsed from the shared CI source
 *   (`.github/workflows/check.yml`), never duplicated: the hook cannot
 *   drift from it.
 * - Missing tooling is a loud FAIL naming the tool, never a silent skip.
 *
 * Area mapping mirrors `scripts/pr-ready.ts` (runner/cli/e2e under their
 * prefixes, docker/ + .github/scripts/ + .husky/ + lockfiles as the script
 * area); the always-run whole-repo gates (lint, pins, changelog, hygiene,
 * worker rules, client split, shell syntax, schema idempotency + allowlist,
 * compose render) cover staged files regardless of area.
 *
 * Deferred to main CI — a push to `main` runs the full gate there, and the
 * list below is printed on every run: release images (amd64+arm64), the e2e
 * fast lane and upgrade refusal lane (need the built lane image),
 * container-store qualification (needs the RustFS service), online pins +
 * Cello provenance (need network + GH_TOKEN), and `.github/workflows/*`
 * validation (no local actionlint; exercised by main CI runs).
 */
import { createHash } from "node:crypto";
import {
  existsSync,
  lstatSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  readlinkSync,
  rmSync,
  statSync,
} from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";

export type GateArea =
  | "cli"
  | "dashboard"
  | "e2e"
  | "other"
  | "runner"
  | "scripts"
  | "workflows";

/**
 * Map a staged path to its gate area. Mirrors the AREA_PREFIXES taxonomy in
 * `scripts/pr-ready.ts`; `scripts/` + `docker/` + `.github/scripts/` +
 * `.husky/` + lockfiles are the script area that runs the repo-tooling unit
 * tests.
 * Exported for tests.
 */
export const areaOf = (file: string): GateArea => {
  if (file.startsWith("apps/runner/")) {
    return "runner";
  }

  if (file.startsWith("e2e/")) {
    return "e2e";
  }

  if (file.startsWith("apps/dashboard/")) {
    return "dashboard";
  }

  if (file.startsWith("apps/cli/")) {
    return "cli";
  }

  if (
    file.startsWith("scripts/") ||
    file.startsWith("docker/") ||
    file.startsWith(".github/scripts/") ||
    file.startsWith(".husky/")
  ) {
    return "scripts";
  }

  if (file.startsWith(".github/")) {
    return "workflows";
  }

  // Only the root lockfile lands here.
  if (file === "bun.lock" || file === "package.json") {
    return "scripts";
  }

  return "other";
};

/**
 * Whether a candidate needs Rust validation: the full job when the runner
 * changed, nothing otherwise. Exported for tests.
 */
export const rustPlan = (runnerStaged: boolean): "full" | "skip" => {
  if (runnerStaged) {
    return "full";
  }

  return "skip";
};

/** Prefix for every temp entry the gate owns under os.tmpdir(). Nothing
 * else may create it, so a sweep can treat stale entries as dead runs. */
const GATE_TMP_PREFIX = "noite-precommit-";

/** Entries older than this at gate start are dead: a run takes minutes, so
 * anything older was orphaned by a SIGKILL/timeout between mkdtemp and the
 * cleanup finally (which never runs on a kill). */
const STALE_GATE_TMP_MS = 2 * 60 * 60 * 1000;

/** Remove gate-owned temp entries older than `olderThanMs` (default: dead
 * runs only). Fresh entries belong to a concurrent run and are kept; other
 * prefixes are never touched; a missing dir is fine. Returns what was
 * removed. Exported for tests. */
export const sweepStaleGateTemps = (
  olderThanMs: number = STALE_GATE_TMP_MS,
  dir: string = tmpdir()
): string[] => {
  let names: string[];

  try {
    names = readdirSync(dir);
  } catch {
    return [];
  }

  const now = Date.now();
  const removed: string[] = [];

  for (const name of names) {
    if (!name.startsWith(GATE_TMP_PREFIX)) {
      continue;
    }

    const full = path.join(dir, name);
    let mtime: number;

    try {
      mtime = statSync(full).mtimeMs;
    } catch {
      continue;
    }

    if (now - mtime < olderThanMs) {
      continue;
    }

    try {
      rmSync(full, { force: true, recursive: true });
      removed.push(full);
    } catch {
      // A concurrent sweep won the race; nothing to do.
    }
  }

  return removed;
};

export interface StagedEntry {
  from?: string;
  path: string;
  status: string;
}

/**
 * Parse `git diff --cached --name-status -z` output (`STATUS path`, or
 * `R100 old new` for renames). Exported for tests.
 */
export const parseNameStatus = (raw: string): StagedEntry[] => {
  const parts = raw.split("\0");
  const entries: StagedEntry[] = [];
  let i = 0;

  while (i < parts.length) {
    const status = parts[i] ?? "";
    i += 1;

    if (status === "") {
      continue;
    }

    const code = status[0] ?? "";

    if (code === "R" || code === "C") {
      const from = parts[i] ?? "";
      i += 1;
      const target = parts[i] ?? "";
      i += 1;
      entries.push({ from, path: target, status: code });
    } else {
      const target = parts[i] ?? "";
      i += 1;
      entries.push({ path: target, status: code });
    }
  }

  return entries;
};

/**
 * Scrubbed environment passed to gates. A named contract (not an inline
 * open dictionary) so every spawn site shares one envelope.
 */
export interface GateEnv {
  [key: string]: string;
}

export interface ToolPaths {
  bash?: string;
  bun?: string;
  bunx?: string;
  cargo?: string;
  docker?: string;
  sh?: string;
  sqlite3?: string;
}

export interface GateOptions {
  /** Extra PATH prefix for gates (tests inject fake tooling here). */
  pathPrefix?: string;
  root: string;
  /** Override the hook-owned cargo target dir (tests point it at temp). */
  targetDir?: string;
  tools?: ToolPaths;
}

/**
 * Hook-owned cargo target dir: per-repo XDG cache, never the worktree's
 * `target/` and never another agent's build. The first run warms the
 * registry + dependency artifacts; later commits reuse them, so the full
 * `cargo clippy/test` chain amortizes instead of cold-building in the
 * disposable candidate. Cargo's own file locking serializes concurrent
 * hook runs sharing the dir. Exported for tests.
 */
export const resolveHookTargetDir = (
  root: string,
  override?: string
): string => {
  if (override) {
    return override;
  }

  const cache =
    process.env.XDG_CACHE_HOME ?? path.join(process.env.HOME ?? "~", ".cache");

  const slug = createHash("sha256").update(root).digest("hex").slice(0, 16);

  return path.join(
    cache,
    "noite",
    `precommit-${path.basename(root)}-${slug}`,
    "target"
  );
};

/**
 * Extract the schema table allowlist from the shared CI source
 * (`.github/workflows/check.yml`, the `diff /tmp/tables.txt - <<'EOF'`
 * heredoc) instead of duplicating a mutable local list. Parsing, never
 * editing: `check.yml` stays parent-owned. The heredoc body is indented in
 * the raw YAML (the block scalar strips it for the shell), so the marker's
 * own indentation is stripped from every body line. Throws when the markers
 * are missing. Exported for tests.
 */
export const extractSchemaAllowlist = (checkYml: string): string[] => {
  const lines = checkYml.split("\n");

  const start = lines.findIndex((line) =>
    line.includes("diff /tmp/tables.txt - <<'EOF'")
  );

  if (start === -1) {
    throw new Error(
      "cannot find the schema table allowlist in .github/workflows/check.yml (expected the `diff /tmp/tables.txt - <<'EOF'` heredoc)"
    );
  }

  const marker = lines[start] ?? "";
  const indent = marker.slice(0, Math.max(0, marker.indexOf("diff")));
  const tables: string[] = [];

  for (const raw of lines.slice(start + 1)) {
    const line = raw.startsWith(indent) ? raw.slice(indent.length) : raw;

    if (line === "EOF") {
      return tables;
    }

    tables.push(line);
  }

  throw new Error(
    "unterminated schema table allowlist in .github/workflows/check.yml (missing closing `EOF`)"
  );
};

export interface GateOutcome {
  detail: string;
  name: string;
  status: "fail" | "pass" | "skip";
}

export interface GateReport {
  code: number;
  outcomes: GateOutcome[];
}

/** Deferred legs: needs the built image, a live service, or CI-native
 * tooling, so they stay on main CI (a push to `main` runs the full gate
 * there). Printed always. */
const DEFERRED: [string, string][] = [
  [
    "release image (amd64+arm64)",
    "multi-arch image build; main CI image job on push to main",
  ],
  [
    "e2e fast lane",
    "needs the built lane image; main CI e2e job on push to main",
  ],
  [
    "upgrade refusal lane",
    "needs the built lane image; main CI upgrade job when schema paths change",
  ],
  [
    "container-store qualification",
    "needs the RustFS service; main CI rust job",
  ],
  [
    "online pins + cello provenance",
    "need network + GH_TOKEN; main CI check job",
  ],
  [
    ".github/workflows/* validation",
    "no local actionlint; exercised by main CI runs on push",
  ],
];

interface CmdResult {
  code: number;
  out: string;
  /** Raw stdout bytes: `out` is lossy for binary blobs, this is not. */
  raw: Buffer;
}

const runCmd = (command: string[], cwd: string, env?: GateEnv): CmdResult => {
  // Always pass an explicit env: Bun.spawnSync without one does not see
  // process.env assignments made after process start (e.g. a test or
  // wrapper pointing GIT_INDEX_FILE at a private index), while the
  // explicit object is read live.
  // SAFETY: process.env values are always strings at spawn time; the cast
  // only satisfies the spawn envelope type, it never fabricates a value.
  const spawnEnv: GateEnv = env ?? (process.env as GateEnv);

  try {
    const proc = spawnSync(command[0], command.slice(1), {
      cwd,
      env: spawnEnv,
      // The default 1 MiB cap turns a failing `cargo test` (whose output
      // outgrows it) into a spawn ENOBUFS that hides the real failure.
      maxBuffer: 256 * 1024 * 1024,
    });

    const stdout = Buffer.from(proc.stdout ?? new Uint8Array());
    const stderr = Buffer.from(proc.stderr ?? new Uint8Array());

    if (proc.error) {
      return {
        code: 127,
        out: `failed to spawn ${command.join(" ")}: ${proc.error.message}`,
        raw: stdout,
      };
    }

    return {
      code: proc.status ?? 1,
      out: `${stdout.toString("utf-8")}${stderr.toString("utf-8")}`,
      raw: stdout,
    };
  } catch (error) {
    // A missing binary (or cwd) fails the gate naming the command instead
    // of crashing the hook with a stack trace.
    return {
      code: 127,
      out: `failed to spawn ${command.join(" ")}: ${error instanceof Error ? error.message : String(error)}`,
      raw: Buffer.from([]),
    };
  }
};

const tail = (out: string): string => out.split("\n").slice(-20).join("\n");

/** Env for gates: the caller's env minus every variable that could point a
 * spawned `git` (or wrapper) at the real index/worktree, minus any operator
 * `CARGO_TARGET_DIR`/`CARGO_BUILD_TARGET_DIR` so cargo always lands in the
 * hook-owned cache below, minus every service pointer (the hook never
 * provisions a store: a user env must not redirect the runner integration
 * tests at production or a shared bucket — they skip without an endpoint,
 * exactly like CI without its service; hosted qualification keeps its own
 * isolated container), and minus the compose ports (the base render asserts the
 * defaults; the TLS/e2e legs pass explicit overrides per invocation).
 * The candidate dir sits outside any work tree, so a gate that shells out
 * to git anyway fails loudly instead of touching the repo. */
const gateEnv = (pathPrefix?: string): GateEnv => {
  const scrubbed = {
    CARGO_BUILD_TARGET_DIR: true,
    CARGO_TARGET_DIR: true,
    GIT_DIR: true,
    GIT_INDEX_FILE: true,
    GIT_NAMESPACE: true,
    GIT_WORK_TREE: true,
    NOITE_TEST_RUSTFS_ENDPOINT: true,
    NOITE_TEST_RUSTFS_KEYS: true,
    NOITE_LIVE_S3: true,
    S3_ENDPOINT: true,
    AWS_ACCESS_KEY_ID: true,
    AWS_SECRET_ACCESS_KEY: true,
    AWS_SESSION_TOKEN: true,
    HTTP_PORT: true,
    HTTPS_PORT: true,
    GH_TOKEN: true,
    GITHUB_TOKEN: true,
  } satisfies Record<string, true>;

  const out: GateEnv = {};

  for (const [key, value] of Object.entries(process.env)) {
    if (value !== undefined && !(key in scrubbed)) {
      out[key] = value;
    }
  }

  if (pathPrefix && out.PATH) {
    out.PATH = `${pathPrefix}:${out.PATH}`;
  }

  return out;
};

/**
 * Export the exact staged index (honoring $GIT_INDEX_FILE) into `tmp`.
 * `checkout-index` reads the index and writes only under the prefix: the
 * worktree and the index are untouched. Exported for tests.
 */
export const materializeCandidate = (root: string, tmp: string): void => {
  const result = runCmd(
    ["git", "checkout-index", `--prefix=${tmp}/`, "-a", "-f"],
    root
  );

  if (result.code !== 0) {
    throw new Error(`git checkout-index failed:\n${tail(result.out)}`);
  }
};

/**
 * Prove the materialized candidate is byte-identical to the staged index:
 * every added/copied/modified/renamed entry matches `git show :<path>`
 * byte for byte (raw stdout, never decoded text: binary blobs survive),
 * staged deletions (and rename sources) are absent. A symlink blob's
 * content is its target, so links compare against readlink. Throws naming
 * the first mismatch. Exported for tests.
 */
export const verifyCandidate = (
  root: string,
  tmp: string,
  entries: StagedEntry[]
): void => {
  for (const entry of entries) {
    if (entry.status === "D") {
      if (existsSync(path.join(tmp, entry.path))) {
        throw new Error(
          `candidate mismatch: ${entry.path} is staged deleted but present in the materialized candidate`
        );
      }

      continue;
    }

    if (entry.from && existsSync(path.join(tmp, entry.from))) {
      throw new Error(
        `candidate mismatch: rename source ${entry.from} is still present in the materialized candidate`
      );
    }

    const shown = runCmd(["git", "show", `:${entry.path}`], root);

    if (shown.code !== 0) {
      throw new Error(
        `candidate mismatch: cannot read staged blob :${entry.path}:\n${tail(shown.out)}`
      );
    }

    const full = path.join(tmp, entry.path);
    let actual: Buffer;

    try {
      actual = lstatSync(full).isSymbolicLink()
        ? Buffer.from(readlinkSync(full), "utf-8")
        : readFileSync(full);
    } catch {
      throw new Error(
        `candidate mismatch: ${entry.path} is staged but missing from the materialized candidate`
      );
    }

    if (!shown.raw.equals(actual)) {
      throw new Error(
        `candidate mismatch: ${entry.path} differs between the staged index and the materialized candidate (worktree edit leaked in?)`
      );
    }
  }
};

interface ResolvedTools {
  bash: string | undefined;
  bun: string;
  bunx: string | undefined;
  cargo: string | undefined;
  docker: string | undefined;
  sh: string | undefined;
  sqlite3: string | undefined;
}

const whichBinary = (name: string): string | undefined => {
  const result = spawnSync("which", [name], { encoding: "utf-8" });

  if (result.status === 0) {
    const found = result.stdout.trim();

    return found.length > 0 ? found : undefined;
  }

  return undefined;
};

const resolveTools = (override: ToolPaths = {}): ResolvedTools => {
  const cargoDefault = path.join(process.env.HOME ?? "~", ".cargo/bin/cargo");

  return {
    bash: override.bash ?? whichBinary("bash") ?? undefined,
    bun: override.bun ?? process.execPath,
    bunx: override.bunx ?? whichBinary("bunx") ?? undefined,
    cargo:
      override.cargo ??
      (existsSync(cargoDefault) ? cargoDefault : whichBinary("cargo")),
    docker: override.docker ?? whichBinary("docker") ?? undefined,
    sh: override.sh ?? whichBinary("sh") ?? undefined,
    sqlite3: override.sqlite3 ?? whichBinary("sqlite3") ?? undefined,
  };
};

type GateFn = (
  name: string,
  command: string[],
  cwd: string,
  extraEnv?: GateEnv
) => boolean;

type NoteFn = (name: string, detail: string) => void;

type AreaFn = (area: GateArea) => boolean;

type ExecFn = (command: string[], cwd: string, extraEnv?: GateEnv) => CmdResult;

interface SectionContext {
  exec: ExecFn;
  fail: NoteFn;
  gate: GateFn;
  has: AreaFn;
  installer: string;
  pass: NoteFn;
  root: string;
  sh: string;
  skip: NoteFn;
  targetDirOverride: string | undefined;
  tmp: string;
  tools: ResolvedTools;
}

/**
 * Commit the candidate into a scratch repo inside `tmp`: script tests
 * assume a checkout (`pr-ready.test.ts` lists tracked files with
 * `git ls-files`), and `tmp` sits outside any work tree. The repo lives
 * and dies with the candidate dir; the real repo is never touched.
 * Exported for tests.
 */
export const initScratchRepo = (
  tmp: string,
  run: (command: string[], cwd: string) => CmdResult
): string | undefined => {
  for (const args of [
    ["git", "init", "-q"],
    ["git", "add", "-A"],
    [
      "git",
      "-c",
      "user.name=noite-precommit",
      "-c",
      "user.email=noite-precommit@localhost",
      "commit",
      "-qm",
      "candidate",
    ],
  ]) {
    const done = run(args, tmp);

    if (done.code !== 0) {
      return `scratch repo setup failed (${args.join(" ")}):\n${tail(done.out)}`;
    }
  }

  return undefined;
};

const runScriptTestsGate = (ctx: SectionContext): void => {
  const { exec, fail, gate, has, skip, tmp, tools } = ctx;

  if (!has("scripts")) {
    skip(
      "script unit tests",
      "no scripts/**, docker/**, .github/scripts/**, .husky/**, or lockfile staged (main CI runs them)"
    );

    return;
  }

  const scratchFailed = initScratchRepo(tmp, (command, cwd) =>
    exec(command, cwd)
  );

  if (scratchFailed !== undefined) {
    fail("script unit tests", scratchFailed);

    return;
  }

  gate(
    "script unit tests",
    [tools.bun, "test", "scripts/", "./.github/scripts/"],
    tmp
  );
};

const runShellGate = (ctx: SectionContext): void => {
  const { exec, fail, pass, tmp, tools } = ctx;
  const candidates = [".husky/pre-commit"];

  for (const dir of ["docker", ".github/scripts"]) {
    let names: string[] = [];

    try {
      names = readdirSync(path.join(tmp, dir));
    } catch {
      names = [];
    }

    for (const name of names.toSorted()) {
      if (name.endsWith(".sh")) {
        candidates.push(`${dir}/${name}`);
      }
    }
  }

  const failures: string[] = [];

  for (const file of candidates) {
    const full = path.join(tmp, file);

    if (!existsSync(full)) {
      continue;
    }

    const first = readFileSync(full, "utf-8").split("\n", 1)[0] ?? "";

    const shell =
      first.startsWith("#!") && first.includes("bash") ? tools.bash : tools.sh;

    if (shell === undefined) {
      failures.push(
        `${file}: needs ${first.includes("bash") ? "bash" : "sh"}, not found`
      );

      continue;
    }

    const parsed = exec([shell, "-n", full], tmp);

    if (parsed.code !== 0) {
      failures.push(`${file}:\n${tail(parsed.out)}`);
    }
  }

  if (failures.length > 0) {
    fail("shell syntax", failures.join("\n"));
  } else {
    pass("shell syntax", `${candidates.length} file(s)`);
  }
};

const loadSchemaAllowlist = (
  checkYml: string,
  fail: NoteFn
): string[] | undefined => {
  try {
    return extractSchemaAllowlist(readFileSync(checkYml, "utf-8"));
  } catch (error) {
    fail(
      "schema allowlist",
      error instanceof Error ? error.message : String(error)
    );

    return undefined;
  }
};

const runSchemaGate = (ctx: SectionContext): void => {
  const { exec, fail, pass, tmp, tools } = ctx;
  const schema = path.join(tmp, "apps/runner/schema.sql");
  const checkYml = path.join(tmp, ".github/workflows/check.yml");
  // Inside the candidate dir, so the run's cleanup finally removes it on
  // every exit path (it used to sit beside the dir as `${tmp}.schema.db`
  // and leak one file per run).
  const db = path.join(tmp, "schema.check.db");

  const { sqlite3 } = tools;

  if (sqlite3 === undefined) {
    fail(
      "schema idempotency",
      "sqlite3 not found on PATH: refusing to skip the double-apply silently"
    );

    return;
  }

  if (!existsSync(schema)) {
    fail("schema idempotency", "candidate is missing apps/runner/schema.sql");

    return;
  }

  if (!existsSync(checkYml)) {
    fail(
      "schema allowlist",
      "candidate is missing .github/workflows/check.yml"
    );

    return;
  }

  const apply = exec([sqlite3, db, `.read ${schema}`], tmp);

  const first = apply.code === 0 ? exec([sqlite3, db, ".schema"], tmp) : apply;

  const reapply =
    first.code === 0 ? exec([sqlite3, db, `.read ${schema}`], tmp) : first;

  const second =
    reapply.code === 0 ? exec([sqlite3, db, ".schema"], tmp) : reapply;

  const tables =
    second.code === 0
      ? exec(
          [
            sqlite3,
            db,
            "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
          ],
          tmp
        )
      : second;

  const allowlist = loadSchemaAllowlist(checkYml, fail);

  if (second.code === 0) {
    if (first.out === second.out) {
      pass("schema idempotency");
    } else {
      fail(
        "schema idempotency",
        "applying schema.sql twice changes the schema: the second apply must be a no-op"
      );
    }
  } else {
    fail("schema idempotency", tail(second.out));
  }

  if (allowlist === undefined) {
    return;
  }

  if (tables.code === 0) {
    const actual = tables.out.split("\n").filter((line) => line !== "");

    const same =
      actual.length === allowlist.length &&
      actual.every((table, index) => table === allowlist[index]);

    if (same) {
      pass("schema allowlist", `${actual.length} table(s)`);
    } else {
      fail(
        "schema allowlist",
        `rendered tables differ from the check.yml allowlist (got [${actual.join(", ")}], want [${allowlist.join(", ")}])`
      );
    }
  } else {
    fail("schema allowlist", tail(tables.out));
  }
};

const runComposeGate = (ctx: SectionContext): void => {
  const { exec, fail, pass, tmp, tools } = ctx;
  const dockerBin = tools.docker;

  if (dockerBin === undefined) {
    fail(
      "compose render",
      "docker CLI not found on PATH: refusing to skip the compose render silently"
    );

    return;
  }

  const c = (...parts: string[]): string => path.join(tmp, ...parts);
  const base = c("docker/compose.yaml");

  const variants: string[][] = [
    [base],
    [base, c("docker/compose.build.yaml")],
    [base, c("docker/compose.dev.yaml")],
    [base, c("docker/compose.e2e.yaml")],
    [base, c("docker/compose.multi.yaml")],
  ];

  const failures: string[] = [];
  let rendered = "";

  for (const variant of variants) {
    const args = [dockerBin, "compose"];

    for (const file of variant) {
      args.push("-f", file);
    }

    args.push("config");
    const result = exec(args, tmp);

    if (result.code !== 0) {
      failures.push(`${variant.join(" + ")}:\n${tail(result.out)}`);
    } else if (variant.length === 1) {
      rendered = result.out;
    }
  }

  const checkPort = (output: string, pattern: RegExp, label: string): void => {
    if (!pattern.test(output)) {
      failures.push(`${label}: pattern ${pattern} not found`);
    }
  };

  if (failures.length === 0) {
    checkPort(rendered, /HTTP_PORT: ['"]?9080['"]?/u, "base HTTP_PORT");
    checkPort(rendered, /HTTPS_PORT: ['"]?9443['"]?/u, "base HTTPS_PORT");

    const tls = exec([dockerBin, "compose", "-f", base, "config"], tmp, {
      HTTPS_PORT: "443",
    });

    if (tls.code === 0) {
      checkPort(tls.out, /HTTPS_PORT: ['"]?443['"]?/u, "HTTPS_PORT=443");
    } else {
      failures.push(`HTTPS_PORT=443:\n${tail(tls.out)}`);
    }

    const e2e = exec(
      [
        dockerBin,
        "compose",
        "-f",
        base,
        "-f",
        c("docker/compose.e2e.yaml"),
        "config",
      ],
      tmp,
      { HTTP_PORT: "8090", HTTPS_PORT: "8443" }
    );

    if (e2e.code === 0) {
      checkPort(e2e.out, /HTTPS_PORT: ['"]?8443['"]?/u, "e2e HTTPS_PORT");
    } else {
      failures.push(`e2e overlay:\n${tail(e2e.out)}`);
    }
  }

  if (failures.length > 0) {
    fail("compose render", failures.join("\n"));
  } else {
    pass("compose render", "5 variants + ports");
  }
};

const runRustGates = (ctx: SectionContext): void => {
  const { fail, gate, has, root, skip, targetDirOverride, tmp, tools } = ctx;

  const plan = rustPlan(has("runner"));

  if (plan === "skip") {
    for (const name of ["cargo fmt", "cargo clippy", "cargo test"]) {
      skip(name, "no apps/runner/** staged (main CI covers the Rust job)");
    }

    return;
  }

  const { cargo } = tools;

  if (cargo === undefined) {
    fail(
      "cargo fmt",
      "~/.cargo/bin/cargo not found: refusing to skip the Rust gates silently"
    );

    return;
  }

  const runner = path.join(tmp, "apps/runner");
  const targetDir = resolveHookTargetDir(root, targetDirOverride);
  const cargoEnv = { CARGO_TARGET_DIR: targetDir };
  let targetReady = true;

  try {
    mkdirSync(targetDir, { recursive: true });
  } catch (error) {
    fail(
      "cargo fmt",
      `cannot create hook target dir ${targetDir}: ${error instanceof Error ? error.message : String(error)}`
    );
    targetReady = false;
  }

  if (!targetReady) {
    for (const name of ["cargo fmt", "cargo clippy", "cargo test"]) {
      skip(name, "hook target dir unavailable (see cargo fmt failure above)");
    }

    return;
  }

  // No bare `cargo check`: clippy type-checks everything check does (same
  // flags as main CI), and check's artifacts are not reusable by clippy.
  const formatted =
    gate("cargo fmt", [cargo, "fmt", "--check"], runner) &&
    gate(
      "cargo clippy",
      [cargo, "clippy", "--locked", "--all-targets", "--", "-D", "warnings"],
      runner,
      cargoEnv
    );

  if (!formatted) {
    return;
  }

  gate("cargo test", [cargo, "test", "--locked"], runner, cargoEnv);
};

const runE2eGates = (ctx: SectionContext): void => {
  const { fail, gate, has, skip, tmp, tools } = ctx;

  if (!has("e2e")) {
    skip("e2e gates", "no e2e/** staged (main CI covers typecheck/unit tests)");

    return;
  }

  const { bunx } = tools;

  if (bunx === undefined) {
    fail(
      "e2e gates",
      "bunx not found on PATH: refusing to skip the e2e typecheck silently"
    );

    return;
  }

  const steps: [string, string[], string][] = [
    ["e2e typecheck", [bunx, "tsc", "--noEmit", "-p", "e2e"], tmp],
    ["e2e unit tests", [tools.bun, "run", "--cwd", "e2e", "test"], tmp],
  ];

  for (const [name, command, cwd] of steps) {
    if (!gate(name, command, cwd)) {
      break;
    }
  }
};

const runCliGates = (ctx: SectionContext): void => {
  const { fail, gate, has, root, skip, targetDirOverride, tmp, tools } = ctx;

  if (!has("cli")) {
    skip(
      "cli gates",
      "no apps/cli/** staged (main CI covers the Rust CLI gates)"
    );

    return;
  }

  const { cargo } = tools;

  if (cargo === undefined) {
    fail(
      "cli gates",
      "cargo not found on PATH or ~/.cargo/bin/cargo: refusing to skip the CLI Rust gates silently"
    );

    return;
  }

  const cli = path.join(tmp, "apps/cli");
  const targetDir = resolveHookTargetDir(root, targetDirOverride);

  try {
    mkdirSync(targetDir, { recursive: true });
  } catch (error) {
    fail(
      "cli gates",
      `cannot create hook target dir ${targetDir}: ${error instanceof Error ? error.message : String(error)}`
    );

    return;
  }

  const cargoEnv = { CARGO_TARGET_DIR: targetDir };

  // No bare `cargo check` here either (see above): clippy subsumes it.
  const formatted =
    gate("cli cargo fmt --check", [cargo, "fmt", "--check"], cli) &&
    gate(
      "cli cargo clippy",
      [cargo, "clippy", "--locked", "--all-targets", "--", "-D", "warnings"],
      cli,
      cargoEnv
    );

  if (!formatted) {
    return;
  }

  gate("cli cargo test", [cargo, "test", "--locked"], cli, cargoEnv);
};

const runDashboardGates = (ctx: SectionContext): void => {
  const { fail, gate, has, installer, sh, skip, tmp, tools } = ctx;

  if (!has("dashboard")) {
    skip(
      "dashboard gates",
      "no apps/dashboard/** staged (main CI covers test/build/typecheck)"
    );

    return;
  }

  const { bunx } = tools;

  if (bunx === undefined) {
    fail(
      "dashboard gates",
      "bunx not found on PATH: refusing to skip the dashboard typecheck silently"
    );

    return;
  }

  const dashboard = path.join(tmp, "apps/dashboard");

  // The dashboard is a standalone VICE app (own lockfile, outside the
  // root workspace: its Void pulls a newer better-auth that would hoist
  // over the control UI's), so it installs frozen on its own first.
  const steps: [string, string[], string][] = [
    [
      "dashboard deps (frozen)",
      [sh, installer, "--cwd", "apps/dashboard"],
      tmp,
    ],
    // The candidate only holds tracked staged files: gitignored `.void/`
    // codegen (including the tsconfig `apps/dashboard/tsconfig.json`
    // extends) never materializes, so generate it the canonical Void way
    // before tests or the build read it. `vp build` can also emit it, but
    // relying on a side effect of the build is fragile.
    ["dashboard prepare", [bunx, "void", "prepare"], dashboard],
    ["dashboard build", [tools.bun, "run", "build"], dashboard],
    ["dashboard test", [tools.bun, "run", "test"], dashboard],
    ["dashboard typecheck", [bunx, "tsc", "--noEmit"], dashboard],
  ];

  for (const [name, command, cwd] of steps) {
    if (!gate(name, command, cwd)) {
      break;
    }
  }
};

/** A failed frozen install poisons every gate below (missing
 * node_modules): record the rest as explicit skips instead of piling
 * missing-dependency noise onto the real failure. */
const skipAbortedInstall = (
  ctx: Pick<SectionContext, "has" | "skip">
): void => {
  const { has, skip } = ctx;

  for (const name of [
    "lint + format (ultracite check)",
    "version pins (offline)",
    "changelog",
    "test hygiene",
    "worker rules",
    "client/server split",
    "shell syntax",
    "schema idempotency",
    "schema allowlist",
    "compose render",
  ]) {
    skip(name, "aborted: root install failed");
  }

  if (has("scripts")) {
    skip("script unit tests", "aborted: root install failed");
  }

  if (rustPlan(has("runner")) !== "skip") {
    for (const name of ["cargo fmt", "cargo clippy", "cargo test"]) {
      skip(name, "aborted: root install failed");
    }
  }

  if (has("e2e")) {
    skip("e2e gates", "aborted: root install failed");
  }

  if (has("cli")) {
    skip("cli gates", "aborted: root install failed");
  }

  if (has("dashboard")) {
    skip("dashboard gates", "aborted: root install failed");
  }
};

const reportSummary = (outcomes: GateOutcome[]): void => {
  const failed = outcomes.filter(({ status }) => status === "fail");
  const passed = outcomes.filter(({ status }) => status === "pass").length;
  const skipped = outcomes.filter(({ status }) => status === "skip").length;

  for (const outcome of outcomes) {
    if (outcome.status === "fail") {
      console.error(
        `precommit-gate: [FAIL] ${outcome.name}\n${outcome.detail}`
      );
    }
  }

  console.log(
    `precommit-gate: ${passed} pass, ${failed.length} fail, ${skipped} skip`
  );
};

export const runGate = (options: GateOptions): GateReport => {
  // Reap runs orphaned by a SIGKILL/timeout before owning a new entry: the
  // cleanup finally never runs on a kill, and a run takes minutes, so
  // anything older than the threshold is dead, never concurrent.
  sweepStaleGateTemps();
  const { pathPrefix, root, tools: toolOverride } = options;
  const outcomes: GateOutcome[] = [];

  const fail = (name: string, detail: string): void => {
    outcomes.push({ detail, name, status: "fail" });
  };

  const pass = (name: string, detail = "ok"): void => {
    outcomes.push({ detail, name, status: "pass" });
  };

  const skip = (name: string, detail: string): void => {
    outcomes.push({ detail, name, status: "skip" });
  };

  const finish = (): GateReport => ({
    code: outcomes.some(({ status }) => status === "fail") ? 1 : 0,
    outcomes,
  });

  if (runCmd(["git", "rev-parse", "--show-toplevel"], root).code !== 0) {
    fail("git worktree", `${root} is not inside a git work tree`);

    return finish();
  }

  if (runCmd(["git", "ls-files", "-u"], root).out.trim() !== "") {
    fail(
      "unmerged entries",
      "the index holds unmerged entries: resolve conflicts before committing"
    );

    return finish();
  }

  const diff = runCmd(
    ["git", "diff", "--cached", "--name-status", "-z", "--diff-filter=ACDMRT"],
    root
  );

  if (diff.code !== 0) {
    fail("staged list", `git diff --cached failed:\n${tail(diff.out)}`);

    return finish();
  }

  const entries = parseNameStatus(diff.out);

  if (entries.length === 0) {
    console.log("precommit-gate: nothing staged, nothing to validate");
    skip("staged candidate", "empty index");

    return finish();
  }

  const files = entries.map(({ path: file }) => file);
  const counts = new Map<GateArea, number>();

  for (const file of files) {
    const area = areaOf(file);
    counts.set(area, (counts.get(area) ?? 0) + 1);
  }

  const has = (area: GateArea): boolean => (counts.get(area) ?? 0) > 0;

  const areaSummary = [...counts.entries()]
    .map(([area, count]) => `${area}×${count}`)
    .join(" ");

  console.log(
    `precommit-gate: validating ${entries.length} staged file(s) [${areaSummary}]`
  );

  const tmp = mkdtempSync(path.join(tmpdir(), "noite-precommit-"));

  try {
    try {
      materializeCandidate(root, tmp);
      verifyCandidate(root, tmp, entries);
    } catch (error) {
      fail(
        "staged candidate",
        error instanceof Error ? error.message : String(error)
      );

      return finish();
    }

    console.log(
      "precommit-gate: candidate materialized and byte-verified against the staged index"
    );

    const tools = resolveTools(toolOverride);
    const env = gateEnv(pathPrefix);

    const exec = (
      command: string[],
      cwd: string,
      extraEnv?: GateEnv
    ): CmdResult =>
      runCmd(command, cwd, extraEnv ? { ...env, ...extraEnv } : env);

    const gate = (
      name: string,
      command: string[],
      cwd: string,
      extraEnv?: GateEnv
    ): boolean => {
      const result = exec(command, cwd, extraEnv);

      if (result.code !== 0) {
        fail(name, tail(result.out));

        return false;
      }

      pass(name);

      return true;
    };

    if (!tools.sh) {
      fail(
        "root deps (frozen)",
        "sh not found on PATH: refusing to skip the frozen install silently"
      );

      return finish();
    }

    const installer = path.join(tmp, ".github/scripts/bun-install.sh");

    if (!existsSync(installer)) {
      fail(
        "root deps (frozen)",
        "candidate is missing .github/scripts/bun-install.sh"
      );

      return finish();
    }

    const { sh } = tools;

    const ctx: SectionContext = {
      exec,
      fail,
      gate,
      has,
      installer,
      pass,
      root,
      sh,
      skip,
      targetDirOverride: options.targetDir,
      tmp,
      tools,
    };

    if (!gate("root deps (frozen)", [sh, installer], tmp)) {
      skipAbortedInstall({ has, skip });

      return finish();
    }

    gate("lint + format (ultracite check)", [tools.bun, "run", "check"], tmp);
    gate(
      "version pins (offline)",
      [tools.bun, "scripts/check-versions.ts"],
      tmp
    );
    gate("changelog", [tools.bun, "scripts/check-changelog.ts"], tmp);
    gate("test hygiene", [tools.bun, "scripts/check-tests.ts"], tmp);
    gate("compose env", [tools.bun, "scripts/check-compose-env.ts"], tmp);

    runScriptTestsGate(ctx);

    runShellGate(ctx);

    runSchemaGate(ctx);

    runComposeGate(ctx);

    runRustGates(ctx);

    runE2eGates(ctx);

    runCliGates(ctx);

    runDashboardGates(ctx);

    if (has("workflows")) {
      skip(
        ".github/workflows/* validation",
        "workflow files staged: no local actionlint, validated by main CI runs on push"
      );
    }

    for (const [name, reason] of DEFERRED) {
      skip(name, `deferred to main CI: ${reason}`);
    }

    return finish();
  } finally {
    rmSync(tmp, { force: true, recursive: true });
  }
};

if (import.meta.main) {
  const root = new URL("../", import.meta.url).pathname;
  const report = runGate({ root });

  // Every exit path, including the early returns, prints its outcomes: a
  // failed frozen install used to reject the commit with no detail at all.
  reportSummary(report.outcomes);

  if (report.code !== 0) {
    console.error(
      "precommit-gate: rejected — fix the failures above and re-stage (the hook never modifies your files)"
    );
  }

  process.exit(report.code);
}
