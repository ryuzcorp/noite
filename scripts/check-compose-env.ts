#!/usr/bin/env bun
/**
 * Compose env passthrough guard: every operator variable the runner reads
 * must reach the container through `docker/compose.yaml`, appear on the
 * short commented allowlist below, or sit on the BASELINE ratchet of
 * vars unpassed as of 2026-12-21 (which only shrinks: new reads must be
 * passed or allowlisted, never added to it).
 *
 * Incident history: beta.25 added `NOITE_INSTANCE_EMAIL_*` to the runner
 * config while compose passes env explicitly, so operators setting them in
 * `.env` got nothing. The same silent drop already bit `NOITE_AI_*` /
 * `NOITE_SMTP_*` on noite.now (2026-12-17). This check fails the gate
 * instead of shipping the next one.
 *
 * Runner reads: `env::var("NAME")` / `var_os` / `option_env!` and the
 * `env_or` / `env_num` / `env_flag` / `env_opt_uid` / `env_u64_bounded` /
 * `present` / `parse_port` helpers in apps/runner/src (test code excluded:
 * `tests/` dirs, `*_tests.rs`, `tests.rs`, `#[cfg(test)]` modules and the
 * files they gate). Pass-through: the `environment:` keys of the `noite`
 * service in docker/compose.yaml.
 */
import { readdirSync, readFileSync } from "node:fs";
import path from "node:path";

export const RUNNER_SRC = "apps/runner/src";
export const COMPOSE_FILE = "docker/compose.yaml";
export const COMPOSE_SERVICE = "noite";

/**
 * Vars the runner reads but compose must NOT pass. A var lands here only
 * when passing it through would be wrong (never merely "unused today"):
 * the comment on each entry states why.
 */
export const ALLOWLIST = {
  // Process environment inherited from the image: interpolating it from
  // the host at `compose config` time would leak the operator's host PATH
  // into the container.
  PATH: "process env owned by the image, never operator config",

  // CI-environment signal (GitHub Actions, `make doctor`): faking it from
  // `.env` would silently change edge/caddy and transfer behavior.
  CI: "CI-environment signal, not operator config",

  // Empty and unset differ: `var_os().is_none()` gates the derived heap
  // cap, so a passed-through empty value would switch the cap off.
  GOMEMLIMIT: "empty-vs-unset is meaningful; the runner derives the default",

  // Set by the Railway platform runtime around the container.
  RAILWAY_DEPLOYMENT_ID: "set by the Railway platform, not the operator",
  RAILWAY_DEPLOYMENT_DRAINING_SECONDS:
    "set by the Railway platform, not the operator",

  // Repo-dev codegen switch (`UPDATE_OPENAPI=1 cargo test` regenerates
  // `openapi/v1.json`): never production config.
  UPDATE_OPENAPI: "repo-dev codegen flag, never production config",

  // Live-store conformance harness: the e2e lane exports these around the
  // test invocation itself.
  NOITE_TEST_RUSTFS_ENDPOINT: "test-harness only, exported by the test lane",
  NOITE_TEST_RUSTFS_KEYS: "test-harness only, exported by the test lane",

  // Detached D1 verification harness: its tests `expect` these and print
  // SKIP without them; no production path reads them.
  D1_VERIFY_CELLO_BIN: "test-harness only, read inside #[cfg(test)]",
  D1_VERIFY_S3_ACCESS_KEY: "test-harness only, read inside #[cfg(test)]",
  D1_VERIFY_S3_BUCKET: "test-harness only, read inside #[cfg(test)]",
  D1_VERIFY_S3_ENDPOINT: "test-harness only, read inside #[cfg(test)]",
  D1_VERIFY_S3_REGION: "test-harness only, read inside #[cfg(test)]",
  D1_VERIFY_S3_SECRET_KEY: "test-harness only, read inside #[cfg(test)]",

  // Live-S3 store contract: opt-in inside a `#[tokio::test]` (unset skips).
  NOITE_LIVE_S3: "test-harness only, read inside #[cfg(test)]",

  // Binary overrides for local dev/test: the container runs the
  // image-built binaries found on its own PATH.
  CELLO_BIN: "dev/test binary override; the image PATH owns it",
  CELLO_ESBUILD: "test-harness only, read inside #[cfg(test)]",
  NOITE_CADDY_BIN: "dev/test binary override; the image PATH owns it",

  // Container-internal layout: the image and its volumes own these paths
  // (an operator `.env` value pointing at a host path would break boot).
  NOITE_DB: "container-internal sqlite path owned by the volume layout",
  NOITE_ADMIN_DIR: "container-internal admin socket dir owned by the image",
  NOITE_STATE_PATH_PREFIX: "reserved state-page prefix owned by the image",
  RUNNER_WORK_DIR: "container-internal work dir owned by the volume layout",
  RUNNER_BIND: "container-internal listen address owned by the image",
  VOID_SANDBOX_BUNDLE_DIR:
    "container-internal bundle dir owned by the image build",

  // Cgroup mount the fleet supervisor remounts writable (multi overlay):
  // the runtime owns this path, never the operator.
  RUNNER_CGROUP_ROOT: "container-internal cgroup mount owned by the runtime",

  // Generated-file locations under /data/caddy: the image layout owns them.
  CADDYFILE_PATH: "generated-file location owned by the image layout",
  CADDY_ACCESS_LOG: "generated-file location owned by the image layout",
  CADDY_ROUTES_PATH: "generated-file location owned by the image layout",
  CADDY_ADMIN_URL: "derived from the supervised child; not operator config",
} satisfies Record<string, string>;

/**
 * Ratchet: vars the runner reads but compose does not pass, as of
 * 2026-12-21. Passing one needs a per-var review of empty-vs-unset
 * semantics (`${VAR:-}` hands the runner an empty string where today it
 * sees the var unset, and many readers treat "" differently from absent),
 * so new reads must be passed or allowlisted with a reason instead of
 * landing here. The check fails when a baseline entry becomes passed or
 * stops being read, so the list only shrinks.
 */
export const BASELINE: string[] = [
  "CONTROL_EXTRA_HOSTS",
  "GITHUB_API_BASE",
  "NOITE_ACCEPTED_CONFIG_KEYS",
  "NOITE_AUTH_RATE_PER_MIN",
  "NOITE_CF_API_BASE",
  "NOITE_CF_API_TOKEN",
  "NOITE_CF_FALLBACK_HOST",
  "NOITE_CF_ZONE_ID",
  "NOITE_CHANNEL",
  "NOITE_COOKIE_ISOLATION",
  "NOITE_COOKIE_PREFIX",
  "NOITE_CREDENTIAL_PROVIDER",
  "NOITE_FAROL_SANDBOX_ENABLE",
  "NOITE_FAROL_SANDBOX_IDLE_S",
  "NOITE_FAROL_SANDBOX_IMAGES",
  "NOITE_FAROL_SANDBOX_MAX_LIFETIME_S",
  "NOITE_FAROL_SANDBOX_MAX_PER_PROJECT",
  "NOITE_FAROL_SANDBOX_MAX_TOTAL",
  "NOITE_FAROL_SANDBOX_TTL_S",
  "NOITE_FLEET_PORTS",
  "NOITE_PUBLISH_GATE_ON_ERROR",
  "NOITE_PUBLISH_GATE_SECRET",
  "NOITE_PUBLISH_GATE_TIMEOUT_SECS",
  "NOITE_PUBLISH_GATE_URL",
  "NOITE_R2_ACCOUNT_ID",
  "NOITE_R2_API_BASE",
  "NOITE_R2_API_TOKEN",
  "NOITE_R2_CREDENTIAL_TTL_S",
  "NOITE_R2_PARENT_ACCESS_KEY_ID",
  "NOITE_SNAPSHOT_MAX_BYTES",
  "NOITE_SOURCE_INTERNAL_PORT",
  "NOITE_SOURCE_LISTEN_PORT",
  "NOITE_SOURCE_MAX_PUSH_BYTES",
  "NOITE_STOP_BUDGET_MS",
  "RUNNER_APP_UID_BASE",
  "RUNNER_APP_UID_RANGE",
  "RUNNER_BUILD_UID_BASE",
  "RUNNER_BUILD_UID_RANGE",
  "RUNNER_FAROL_R2_UPLOAD_CAP",
  "RUNNER_FLEET_GID",
  "RUNNER_FLEET_MEMORY_MAX_MB",
  "RUNNER_FLEET_UID",
  "RUNNER_MAX_ENVIRONMENTS",
  "RUNNER_MAX_ENVIRONMENTS_PER_APP",
  "RUNNER_MISSING_BUNDLE_GRACE_S",
  "RUNNER_POLL_MS",
  "RUNNER_VOID_ASSET_FALLBACK_DEPLOYS",
  "RUNNER_VOID_ASSET_FALLBACK_WINDOW_S",
  "RUNNER_VOID_CAS_GC_BATCH",
  "RUNNER_VOID_CAS_GC_S",
  "RUNNER_VOID_CAS_RETENTION_S",
  "RUSTFS_ACCESS_KEY",
  "RUSTFS_SECRET_KEY",
];

const READ_CALL =
  /(?<direct>(?:std::)?env::var(?:_os)?|option_env!)\s*\(\s*"(?<directName>[A-Z][A-Z0-9_]*)"|(?<helper>env_or|env_num|env_flag|env_opt_uid|env_u64_bounded|present|parse_port)\s*\(\s*(?:&\[(?<bracket>[^\]]*)\]|"(?<helperName>[A-Z][A-Z0-9_]*)")/gu;

const BRACKET_NAME = /"(?<bracketName>[A-Z][A-Z0-9_]*)"/gu;

const CFG_TEST_MOD = new RegExp(
  [
    "#\\[cfg\\(test\\)\\]",
    "\\s*mod\\s+",
    "(?<modName>\\w+)",
    "\\s*(?<modPunct>;|\\{)",
  ].join(""),
  "gu"
);

const CHAR_LITERAL = /^'[^\n'\\']'/u;

/** Blank `source[from..to]` (newlines kept) in the shared char array. */
const blankRange = (out: string[], from: number, to: number): void => {
  for (let i = from; i < to; i += 1) {
    if (out[i] !== "\n") {
      out[i] = " ";
    }
  }
};

/** End (exclusive) of the block comment opening at `i` (Rust nesting). */
const blockCommentEnd = (source: string, i: number): number => {
  let depth = 1;
  let j = i + 2;

  while (j < source.length && depth > 0) {
    if (source[j] === "/" && source[j + 1] === "*") {
      depth += 1;
      j += 2;
    } else if (source[j] === "*" && source[j + 1] === "/") {
      depth -= 1;
      j += 2;
    } else {
      j += 1;
    }
  }

  return j;
};

/** End (exclusive) of the quoted literal opening at `i`. */
const quotedEnd = (source: string, i: number): number => {
  const quote = source[i];
  let j = i + 1;

  while (j < source.length && source[j] !== quote && source[j] !== "\n") {
    j += source[j] === "\\" ? 2 : 1;
  }

  if (source[j] === quote) {
    j += 1;
  }

  return j;
};

/** Blank strings, chars, line and block comments (Rust nesting included),
 * keeping length and newlines so offsets survive. */
const blankRust = (source: string): string => {
  const out = source.split("");
  let i = 0;

  while (i < source.length) {
    const c = source[i];

    if (c === "/" && source[i + 1] === "/") {
      let j = source.indexOf("\n", i);

      if (j === -1) {
        j = source.length;
      }

      blankRange(out, i, j);
      i = j;
    } else if (c === "/" && source[i + 1] === "*") {
      const j = blockCommentEnd(source, i);

      blankRange(out, i, j);
      i = j;
    } else if (c === '"' || c === "'") {
      // Char lifetimes are not literals: only a quote that opens one
      // blanks; a `'` needs a char after it.
      if (c === "'" && !CHAR_LITERAL.test(source.slice(i, i + 4))) {
        i += 1;

        continue;
      }

      const j = quotedEnd(source, i);

      blankRange(out, i, j);
      i = j;
    } else {
      i += 1;
    }
  }

  return out.join("");
};

/** Spans of inline `#[cfg(test)] mod … { … }` bodies (masked offsets). */
export const cfgTestSpans = (masked: string): [number, number][] => {
  const spans: [number, number][] = [];

  for (const match of masked.matchAll(CFG_TEST_MOD)) {
    // SAFETY: CFG_TEST_MOD binds modName and modPunct on every match.
    const { modPunct } = match.groups as { modPunct: string };

    if (modPunct !== "{") {
      continue;
    }

    let depth = 1;
    let j = (match.index ?? 0) + match[0].length;

    while (j < masked.length && depth > 0) {
      if (masked[j] === "{") {
        depth += 1;
      } else if (masked[j] === "}") {
        depth -= 1;
      }

      j += 1;
    }

    spans.push([match.index ?? 0, j]);
  }

  return spans;
};

/** Files whose whole body is test code: `tests/` dirs, `tests.rs`,
 * `*_tests.rs`, plus modules gated at declaration in a crate root. */
export const isTestFile = (rel: string, rootSource?: string): boolean => {
  if (
    rel.split(path.sep).includes("tests") ||
    rel.endsWith("tests.rs") ||
    rel.endsWith("_tests.rs")
  ) {
    return true;
  }

  if (rootSource !== undefined) {
    const base = path.basename(rel, ".rs");

    const gated = new RegExp(
      `#\\[cfg\\(test\\)\\]\\s*mod\\s+${base}\\s*;`,
      "u"
    );

    if (gated.test(rootSource)) {
      return true;
    }
  }

  return false;
};

/** Every env var read in `source` outside test modules. */
export const envReadsIn = (
  source: string,
  rootSource?: string,
  rel = ""
): Set<string> => {
  if (rel !== "" && isTestFile(rel, rootSource)) {
    return new Set();
  }

  const masked = blankRust(source);
  const spans = cfgTestSpans(masked);
  const found = new Set<string>();

  // Names live in string literals, so match the raw source but test the
  // (length-identical) masked offsets against the test spans.
  READ_CALL.lastIndex = 0;

  for (const match of source.matchAll(READ_CALL)) {
    const at = match.index ?? 0;

    if (spans.some(([from, to]) => at >= from && at < to)) {
      continue;
    }

    // SAFETY: READ_CALL's alternatives each bind their own named groups;
    // a match always carries the pair for the side that matched.
    const groups = match.groups as {
      bracket?: string;
      directName?: string;
      helperName?: string;
    };

    const names = [groups.directName, groups.helperName].filter(
      (name): name is string => name !== undefined
    );

    if (groups.bracket !== undefined) {
      BRACKET_NAME.lastIndex = 0;

      for (const inner of groups.bracket.matchAll(BRACKET_NAME)) {
        // SAFETY: BRACKET_NAME binds bracketName on every match; the
        // guard above rejected a non-match.
        const { bracketName } = inner.groups as { bracketName: string };

        names.push(bracketName);
      }
    }

    for (const name of names) {
      found.add(name);
    }
  }

  return found;
};

const walkRs = (dir: string): string[] => {
  const out: string[] = [];

  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);

    if (entry.isDirectory()) {
      out.push(...walkRs(full));
    } else if (entry.name.endsWith(".rs")) {
      out.push(full);
    }
  }

  return out;
};

/** Every env var the runner reads outside test code. */
export const runnerEnvVars = (repoRoot: string): Set<string> => {
  const src = path.join(repoRoot, RUNNER_SRC);
  const files = walkRs(src);
  const roots: Record<string, string> = {};

  for (const name of ["main.rs", "lib.rs"]) {
    try {
      roots[name] = readFileSync(path.join(src, name), "utf-8");
    } catch {
      // Crate root absent: no declaration-gated modules there.
    }
  }

  const found = new Set<string>();

  for (const full of files) {
    const rootSource = roots[path.basename(full)] ?? Object.values(roots)[0];

    for (const name of envReadsIn(
      readFileSync(full, "utf-8"),
      rootSource,
      path.relative(repoRoot, full)
    )) {
      found.add(name);
    }
  }

  return found;
};

const COMPOSE_KV = /^(?<pad> *)(?<kvKey>\S[^:]*):\s*(?<kvRest>.*)$/u;
const COMPOSE_SERVICE_LINE = /^ {2}\S/u;
const COMPOSE_KEY = /^[A-Z][A-Z0-9_]*$/u;

/** `environment:` keys of one compose service (indent-scoped block). */
export const composeEnvKeys = (
  composeYaml: string,
  service = COMPOSE_SERVICE
): Set<string> => {
  const lines = composeYaml.split("\n");
  const keys = new Set<string>();
  let inService = false;
  let serviceIndent = 0;
  let inEnv = false;
  let envIndent = 0;

  for (const line of lines) {
    const kv = COMPOSE_KV.exec(line);

    if (!kv) {
      continue;
    }

    // SAFETY: COMPOSE_KV binds pad, kvKey and kvRest on every match; the
    // guard above rejected a non-match.
    const { pad, kvKey, kvRest } = kv.groups as {
      kvKey: string;
      kvRest: string;
      pad: string;
    };

    const indent = pad.length;
    const key = kvKey.trim();

    if (indent === 0 && key === "services") {
      inService = false;
      inEnv = false;

      continue;
    }

    if (!inService) {
      if (COMPOSE_SERVICE_LINE.test(line) && key === service) {
        inService = true;
        serviceIndent = indent;
      }

      continue;
    }

    if (indent <= serviceIndent && key !== service) {
      inService = COMPOSE_SERVICE_LINE.test(line) && key === service;
      inEnv = false;

      continue;
    }

    if (key === "environment" && kvRest === "") {
      inEnv = true;
      envIndent = indent;

      continue;
    }

    if (inEnv) {
      if (indent <= envIndent) {
        inEnv = false;
      } else if (COMPOSE_KEY.test(key)) {
        keys.add(key);

        continue;
      }
    }
  }

  return keys;
};

export interface EnvDrift {
  missing: string[];
  stale: string[];
  runnerVars: number;
  composeKeys: number;
}

/**
 * New runner reads that are neither passed through, allowlisted nor on
 * the baseline, plus stale baseline entries (now passed, or no longer
 * read: remove them so the list only shrinks). All sorted.
 */
export const findDrift = (
  runnerVars: Set<string>,
  composeKeys: Set<string>,
  allowlist: Record<string, string> = ALLOWLIST,
  baseline: string[] = BASELINE
): EnvDrift => {
  const missing = [...runnerVars]
    .filter(
      (name) =>
        !composeKeys.has(name) &&
        !(name in allowlist) &&
        !baseline.includes(name)
    )
    .toSorted();

  const stale = baseline
    .filter((name) => composeKeys.has(name) || !runnerVars.has(name))
    .toSorted();

  return {
    composeKeys: composeKeys.size,
    missing,
    runnerVars: runnerVars.size,
    stale,
  };
};

const main = (): void => {
  const root = new URL("../", import.meta.url).pathname;
  let composeYaml: string;

  try {
    composeYaml = readFileSync(path.join(root, COMPOSE_FILE), "utf-8");
  } catch {
    console.log(`check-compose-env: 1 violation(s) in 0 file(s)`);
    console.log(`${COMPOSE_FILE}: missing — unreadable compose file`);

    process.exit(1);
  }

  const drift = findDrift(runnerEnvVars(root), composeEnvKeys(composeYaml));

  if (drift.missing.length > 0) {
    for (const name of drift.missing) {
      console.log(
        `${COMPOSE_FILE}: missing — runner reads ${name} but no service key passes it (pass it through or allowlist it with a reason)`
      );
    }
  }

  if (drift.stale.length > 0) {
    for (const name of drift.stale) {
      console.log(
        `${COMPOSE_FILE}: stale baseline — ${name} is now passed or no longer read (remove it from BASELINE)`
      );
    }
  }

  const violations = drift.missing.length + drift.stale.length;

  if (violations > 0) {
    console.log(
      `check-compose-env: ${violations} violation(s) (${drift.runnerVars} runner vars, ${drift.composeKeys} compose keys)`
    );

    process.exit(1);
  }

  console.log(
    `check-compose-env: clean (${drift.runnerVars} runner vars, ${drift.composeKeys} compose keys, ${BASELINE.length} baseline)`
  );
};

if (import.meta.main) {
  main();
}
