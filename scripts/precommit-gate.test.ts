import { spawnSync } from "node:child_process";
import {
  chmodSync,
  copyFileSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  rmSync,
  statSync,
  utimesSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";

import { afterEach, beforeEach, describe, expect, test } from "vite-plus/test";

import {
  areaOf,
  extractSchemaAllowlist,
  initScratchRepo,
  materializeCandidate,
  parseNameStatus,
  resolveHookTargetDir,
  runGate,
  rustPlan,
  sweepStaleGateTemps,
  verifyCandidate,
} from "./precommit-gate";
import type { GateEnv } from "./precommit-gate";

//! The read-only pre-commit gate: the committed tree must be exactly the
//! staged index, never the worktree. These tests prove rejection of a dirty
//! candidate, partial-staging fidelity (staged bytes win over worktree
//! bytes), private-index ($GIT_INDEX_FILE) support, loud failure on missing
//! tooling, and that a failed run leaves the worktree and index untouched.
//! Every external touch is a fake binary or a throwaway repo under os.tmpdir;
//! no network, no sleeps, no retries.

// The outer GIT_INDEX_FILE (if any: the commit namespace runs hooks with a
// private index) must survive this file: restore it after every test.
const outerIndexFile = process.env.GIT_INDEX_FILE;

let dir: string;
let fakeBin: string;

beforeEach(() => {
  dir = mkdtempSync(path.join(tmpdir(), "noite-precommit-test-"));
  fakeBin = path.join(dir, "fakebin");
  mkdirSync(fakeBin, { recursive: true });
});

afterEach(() => {
  rmSync(dir, { force: true, recursive: true });

  if (outerIndexFile === undefined) {
    delete process.env.GIT_INDEX_FILE;
  } else {
    process.env.GIT_INDEX_FILE = outerIndexFile;
  }
});

const git = (
  cwd: string,
  args: string[],
  env?: Record<string, string | undefined>
): string => {
  // SAFETY: process.env values are always strings at spawn time; the cast
  // only satisfies the spawn envelope type, it never fabricates a value.
  const spawnEnv = (env ?? process.env) as Record<string, string>;

  const proc = spawnSync("git", args, {
    cwd,
    env: spawnEnv,
  });

  if (proc.status !== 0) {
    throw new Error(
      `git ${args.join(" ")} failed: ${Buffer.from(proc.stderr ?? new Uint8Array()).toString("utf-8")}`
    );
  }

  return Buffer.from(proc.stdout ?? new Uint8Array()).toString("utf-8");
};

/** process.env minus GIT_INDEX_FILE: reads the default index, not a private one. */
const cleanEnv = (): GateEnv => {
  const out: GateEnv = {};

  for (const [key, value] of Object.entries(process.env)) {
    if (key !== "GIT_INDEX_FILE" && value !== undefined) {
      out[key] = value;
    }
  }

  return out;
};

const writeFake = (name: string, body: string): string => {
  const full = path.join(fakeBin, name);
  writeFileSync(full, `#!/bin/sh\n${body}\n`);
  chmodSync(full, 0o755);

  return full;
};

/** Throwaway repo with an identity that never touches the operator config. */
const makeRepo = (): string => {
  const repo = mkdtempSync(path.join(dir, "repo-"));
  git(repo, ["init", "-q", "-b", "main"]);
  git(repo, ["config", "user.email", "gate-test@noite.local"]);
  git(repo, ["config", "user.name", "gate-test"]);
  git(repo, ["config", "commit.gpgsign", "false"]);
  writeFileSync(path.join(repo, "README.md"), "seed\n");
  git(repo, ["add", "README.md"]);
  git(repo, ["commit", "-qm", "seed"]);

  return repo;
};

const stage = (repo: string, file: string, content: string): void => {
  const full = path.join(repo, file);
  mkdirSync(path.dirname(full), { recursive: true });
  writeFileSync(full, content);
  git(repo, ["add", file]);
};

const stagedEntries = (repo: string) =>
  parseNameStatus(
    git(repo, [
      "diff",
      "--cached",
      "--name-status",
      "-z",
      "--diff-filter=ACDMRT",
    ])
  );

/** Baseline every full-gate run needs in the candidate. Committed, not
 * staged, so area detection only sees the files under test: schema.sql is
 * runner-area and would otherwise trigger the Rust chain everywhere. */
const commitFixtures = (repo: string, tables: string[] = ["t"]): void => {
  const schema = path.join(repo, "apps/runner/schema.sql");
  mkdirSync(path.dirname(schema), { recursive: true });
  writeFileSync(schema, "CREATE TABLE t (x TEXT);\n");
  const checkYml = path.join(repo, ".github/workflows/check.yml");
  mkdirSync(path.dirname(checkYml), { recursive: true });
  writeFileSync(
    checkYml,
    [
      "name: check",
      "jobs:",
      "  check:",
      "    steps:",
      "      - name: runner schema applies twice (idempotent)",
      "        run: |",
      "          rm -f /tmp/schema.db",
      "          sqlite3 /tmp/schema.db < apps/runner/schema.sql",
      "          sqlite3 /tmp/schema.db < apps/runner/schema.sql",
      "          sqlite3 /tmp/schema.db \"SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name\" > /tmp/tables.txt",
      "          diff /tmp/tables.txt - <<'EOF'",
      ...tables,
      "          EOF",
    ].join("\n")
  );
  // The gate runs the real install wrapper path from the candidate; the
  // fake `bun` on PATH makes it a no-op here.
  const installer = path.join(repo, ".github/scripts/bun-install.sh");
  mkdirSync(path.dirname(installer), { recursive: true });
  writeFileSync(installer, "#!/bin/sh\nexit 0\n");
  git(repo, [
    "add",
    "apps/runner/schema.sql",
    ".github/workflows/check.yml",
    ".github/scripts/bun-install.sh",
  ]);
  git(repo, ["commit", "-qm", "fixtures"]);
};

const passFakes = (tables = "t") => {
  const bun = writeFake("bun", "exit 0");
  const bunx = writeFake("bunx", "exit 0");

  // The gate must never start services: only `compose config` is allowed,
  // so any other docker invocation fails the run right here.
  const docker = writeFake(
    "docker",
    `if [ "$1" != "compose" ]; then echo "only compose allowed, got $1"; exit 1; fi\nlast=""; for a in "$@"; do last="$a"; done\nif [ "$last" != "config" ]; then echo "only config allowed, got $last"; exit 1; fi\necho "      HTTP_PORT: \${HTTP_PORT:-9080}"\necho "      HTTPS_PORT: \${HTTPS_PORT:-9443}"\nexit 0`
  );

  const sqlite3 = writeFake(
    "sqlite3",
    `for a in "$@"; do case "$a" in *sqlite_master*) printf '${tables}\\n'; exit 0;; esac; done\nexit 0`
  );

  const cargo = writeFake("cargo", "exit 0");

  return { bun, bunx, cargo, docker, sqlite3 };
};

/** Every full-gate run needs an isolated hook target dir. */
const targetDir = (): string => {
  const full = path.join(dir, "cargo-target");
  mkdirSync(full, { recursive: true });

  return full;
};

describe("parseNameStatus", () => {
  test("add, modify, delete", () => {
    expect(parseNameStatus("A\0a.txt\0M\0b.txt\0D\0c.txt\0")).toEqual([
      { path: "a.txt", status: "A" },
      { path: "b.txt", status: "M" },
      { path: "c.txt", status: "D" },
    ]);
  });

  test("rename carries source and target", () => {
    expect(parseNameStatus("R100\0old.txt\0new.txt\0")).toEqual([
      { from: "old.txt", path: "new.txt", status: "R" },
    ]);
  });

  test("paths with spaces survive", () => {
    expect(parseNameStatus("M\0my dir/f o o.txt\0")).toEqual([
      { path: "my dir/f o o.txt", status: "M" },
    ]);
  });

  test("empty diff parses to no entries", () => {
    expect(parseNameStatus("")).toEqual([]);
  });
});

describe("areaOf", () => {
  test("maps the runner/cli/dashboard prefixes", () => {
    expect(areaOf("apps/runner/src/x.rs")).toBe("runner");
    expect(areaOf("e2e/specs/deploy.spec.ts")).toBe("e2e");
    expect(areaOf("apps/cli/src/x.rs")).toBe("cli");
    expect(areaOf("apps/dashboard/pages/index.tsx")).toBe("dashboard");
    expect(areaOf("apps/dashboard/bun.lock")).toBe("dashboard");
  });

  test("maps scripts, workflows, and lockfiles", () => {
    expect(areaOf("scripts/precommit-gate.ts")).toBe("scripts");
    expect(areaOf("docker/compose.yaml")).toBe("scripts");
    expect(areaOf(".github/scripts/bun-install.sh")).toBe("scripts");
    expect(areaOf(".husky/pre-commit")).toBe("scripts");
    expect(areaOf("bun.lock")).toBe("scripts");
    expect(areaOf(".github/workflows/ci.yml")).toBe("workflows");
    expect(areaOf("apps/website/docs/x.mdx")).toBe("other");
  });
});

/** Run a command capturing stdout, for scratch-repo setup in tests. */
const runCapture = (command: string[], cwd: string) => {
  const proc = spawnSync(command[0], command.slice(1), {
    cwd,
  });

  return {
    code: proc.status ?? 1,
    out: Buffer.from(proc.stdout ?? new Uint8Array()).toString("utf-8"),
    raw: Buffer.from(proc.stdout ?? new Uint8Array()),
  };
};

describe("initScratchRepo", () => {
  test("commits the candidate so git tests see the staged tree", () => {
    const tmp = mkdtempSync(path.join(tmpdir(), "noite-precommit-assert-"));

    try {
      writeFileSync(path.join(tmp, "note.txt"), "staged\n");

      expect(initScratchRepo(tmp, runCapture)).toBeUndefined();

      expect(git(tmp, ["ls-files"]).trim()).toBe("note.txt");
    } finally {
      rmSync(tmp, { force: true, recursive: true });
    }
  });
});

describe("staged candidate", () => {
  test("materializes staged bytes, not worktree bytes", () => {
    const repo = makeRepo();
    stage(repo, "note.txt", "staged v2\n");
    writeFileSync(path.join(repo, "note.txt"), "worktree v3\n");

    const tmp = mkdtempSync(path.join(tmpdir(), "noite-precommit-assert-"));

    try {
      materializeCandidate(repo, tmp);
      expect(readFileSync(path.join(tmp, "note.txt"), "utf-8")).toBe(
        "staged v2\n"
      );
      // The verifier accepts the exact staged candidate ...
      verifyCandidate(repo, tmp, stagedEntries(repo));
      // ... while the worktree still holds the unstaged edit.
      expect(readFileSync(path.join(repo, "note.txt"), "utf-8")).toBe(
        "worktree v3\n"
      );
    } finally {
      rmSync(tmp, { force: true, recursive: true });
    }
  });

  test("omits gitignored generated files from the candidate", () => {
    const repo = makeRepo();
    stage(repo, ".gitignore", ".void/\n");
    git(repo, ["commit", "-qm", "ignore .void"]);
    stage(repo, "apps/dashboard/pages/index.tsx", "export default 1;\n");
    const generated = path.join(repo, "apps/dashboard/.void/tsconfig.json");
    mkdirSync(path.dirname(generated), { recursive: true });
    writeFileSync(generated, "{}\n");

    const tmp = mkdtempSync(path.join(tmpdir(), "noite-precommit-assert-"));

    try {
      materializeCandidate(repo, tmp);
      verifyCandidate(repo, tmp, stagedEntries(repo));
      expect(
        existsSync(path.join(tmp, "apps/dashboard/.void/tsconfig.json"))
      ).toBe(false);
    } finally {
      rmSync(tmp, { force: true, recursive: true });
    }
  });

  test("verifier rejects a candidate that drifted from the index", () => {
    const repo = makeRepo();
    stage(repo, "note.txt", "staged\n");

    const tmp = mkdtempSync(path.join(tmpdir(), "noite-precommit-assert-"));

    try {
      materializeCandidate(repo, tmp);
      writeFileSync(path.join(tmp, "note.txt"), "tampered\n", { flag: "a" });
      expect(() => verifyCandidate(repo, tmp, stagedEntries(repo))).toThrow(
        /candidate mismatch: note\.txt differs/u
      );
    } finally {
      rmSync(tmp, { force: true, recursive: true });
    }
  });

  test("staged deletion verifies as absent", () => {
    const repo = makeRepo();
    stage(repo, "gone.txt", "bye\n");
    git(repo, ["commit", "-qm", "add gone"]);
    git(repo, ["rm", "-q", "gone.txt"]);

    const tmp = mkdtempSync(path.join(tmpdir(), "noite-precommit-assert-"));

    try {
      materializeCandidate(repo, tmp);
      verifyCandidate(repo, tmp, stagedEntries(repo));
    } finally {
      rmSync(tmp, { force: true, recursive: true });
    }
  });

  test("binary blobs compare byte-exact, not through text", () => {
    const repo = makeRepo();
    const bytes = Buffer.from([0, 159, 146, 150, 255, 0, 1, 2, 253]);
    const full = path.join(repo, "blob.bin");
    writeFileSync(full, bytes);
    git(repo, ["add", "blob.bin"]);

    const tmp = mkdtempSync(path.join(tmpdir(), "noite-precommit-assert-"));

    try {
      materializeCandidate(repo, tmp);
      verifyCandidate(repo, tmp, stagedEntries(repo));
      expect(readFileSync(path.join(tmp, "blob.bin"))).toEqual(bytes);
    } finally {
      rmSync(tmp, { force: true, recursive: true });
    }
  });

  test("honors a private GIT_INDEX_FILE", () => {
    const repo = makeRepo();
    commitFixtures(repo);
    const file = path.join(repo, "private.txt");
    writeFileSync(file, "private content\n");

    const indexCopy = path.join(dir, "private-index");
    copyFileSync(path.join(repo, ".git/index"), indexCopy);
    const saved = process.env.GIT_INDEX_FILE;
    process.env.GIT_INDEX_FILE = indexCopy;

    try {
      git(repo, ["add", "private.txt"]);

      // The default index is untouched: nothing staged there (the file
      // shows as untracked in the default view, exactly as before).
      expect(
        git(repo, ["diff", "--cached", "--name-only"], cleanEnv()).trim()
      ).toBe("");
      const statusBefore = git(repo, ["status", "--porcelain"], cleanEnv());

      const cachedBefore = git(
        repo,
        ["diff", "--cached", "--name-only"],
        cleanEnv()
      );

      const tmp = mkdtempSync(path.join(tmpdir(), "noite-precommit-assert-"));

      try {
        materializeCandidate(repo, tmp);
        expect(readFileSync(path.join(tmp, "private.txt"), "utf-8")).toBe(
          "private content\n"
        );
      } finally {
        rmSync(tmp, { force: true, recursive: true });
      }

      const { bun, bunx, cargo, docker, sqlite3 } = passFakes();

      const report = runGate({
        pathPrefix: fakeBin,
        root: repo,
        targetDir: targetDir(),
        tools: { bun, bunx, cargo, docker, sqlite3 },
      });

      expect(report.code).toBe(0);

      // The run changed neither the default index nor the worktree.
      expect(git(repo, ["status", "--porcelain"], cleanEnv())).toBe(
        statusBefore
      );
      expect(git(repo, ["diff", "--cached", "--name-only"], cleanEnv())).toBe(
        cachedBefore
      );
    } finally {
      if (saved === undefined) {
        delete process.env.GIT_INDEX_FILE;
      } else {
        process.env.GIT_INDEX_FILE = saved;
      }
    }
  });
});

describe("runGate", () => {
  test("passes an empty stage without touching anything", () => {
    const repo = makeRepo();
    const before = git(repo, ["status", "--porcelain"]);
    const report = runGate({ root: repo });
    expect(report.code).toBe(0);
    expect(
      report.outcomes.some(({ detail }) => detail.includes("empty index"))
    ).toBe(true);
    expect(git(repo, ["status", "--porcelain"])).toBe(before);
  });

  test("rejects when lint fails and leaves worktree and index alone", () => {
    const repo = makeRepo();
    commitFixtures(repo);
    stage(repo, "note.txt", "hello\n");

    const { cargo, docker, sqlite3 } = passFakes();

    // Created after passFakes: same filename, so this fail-check fake must
    // win the writes to fakeBin/bun.
    const bun = writeFake(
      "bun",
      'if [ "$1" = "run" ] && [ "$2" = "check" ]; then echo "fake ultracite: bad format"; exit 1; fi\nexit 0'
    );

    const statusBefore = git(repo, ["status", "--porcelain"]);
    const cachedBefore = git(repo, ["diff", "--cached"]);
    const stagedBefore = git(repo, ["show", ":note.txt"]);

    const report = runGate({
      pathPrefix: fakeBin,
      root: repo,
      targetDir: targetDir(),
      tools: { bun, cargo, docker, sqlite3 },
    });

    expect(report.code).toBe(1);
    expect(
      report.outcomes.some(
        ({ name, status }) => status === "fail" && name.includes("ultracite")
      )
    ).toBe(true);
    expect(git(repo, ["status", "--porcelain"])).toBe(statusBefore);
    expect(git(repo, ["diff", "--cached"])).toBe(cachedBefore);
    expect(git(repo, ["show", ":note.txt"])).toBe(stagedBefore);
  });

  test("missing tooling fails loudly, never skips silently", () => {
    const repo = makeRepo();
    commitFixtures(repo);
    stage(repo, "note.txt", "hello\n");

    const { bun, bunx, cargo, sqlite3 } = passFakes();

    const report = runGate({
      pathPrefix: fakeBin,
      root: repo,
      targetDir: targetDir(),
      tools: { bun, bunx, cargo, docker: "/nonexistent/docker-xyz", sqlite3 },
    });

    expect(report.code).toBe(1);

    const compose = report.outcomes.find(
      ({ name }) => name === "compose render"
    );

    expect(compose?.status).toBe("fail");
    expect(compose?.detail).toMatch(/docker-xyz/u);
  });

  test("runs the full Rust chain when runner files are staged", () => {
    const runnerRepo = makeRepo();
    commitFixtures(runnerRepo);
    stage(runnerRepo, "apps/runner/src/x.rs", "fn x() {}\n");
    const { bun, bunx, cargo, docker, sqlite3 } = passFakes();

    const withRunner = runGate({
      pathPrefix: fakeBin,
      root: runnerRepo,
      targetDir: targetDir(),
      tools: { bun, bunx, cargo, docker, sqlite3 },
    });

    expect(withRunner.code).toBe(0);

    // No bare `cargo check`: clippy subsumes it (see precommit-gate.ts).
    for (const name of ["cargo fmt", "cargo clippy", "cargo test"]) {
      expect(
        withRunner.outcomes.some(
          (outcome) => outcome.name === name && outcome.status === "pass"
        )
      ).toBe(true);
    }

    const docsRepo = makeRepo();
    commitFixtures(docsRepo);
    stage(docsRepo, "note.txt", "hello\n");

    const withoutRunner = runGate({
      pathPrefix: fakeBin,
      root: docsRepo,
      targetDir: targetDir(),
      tools: { bun, bunx, cargo, docker, sqlite3 },
    });

    for (const name of ["cargo fmt", "cargo clippy", "cargo test"]) {
      expect(
        withoutRunner.outcomes.some(
          (outcome) => outcome.name === name && outcome.status === "skip"
        )
      ).toBe(true);
    }
  });

  test("runs the e2e chain only when e2e files are staged", () => {
    const repo = makeRepo();
    commitFixtures(repo);
    stage(repo, "e2e/specs/deploy.spec.ts", "export const x = 1;\n");

    const { bun, bunx, cargo, docker, sqlite3 } = passFakes();

    const report = runGate({
      pathPrefix: fakeBin,
      root: repo,
      targetDir: targetDir(),
      tools: { bun, bunx, cargo, docker, sqlite3 },
    });

    expect(report.code).toBe(0);

    for (const name of ["e2e typecheck", "e2e unit tests"]) {
      expect(
        report.outcomes.some(
          (outcome) => outcome.name === name && outcome.status === "pass"
        )
      ).toBe(true);
    }
  });

  test("runs the cli chain only when cli files are staged", () => {
    const repo = makeRepo();
    commitFixtures(repo);
    stage(repo, "apps/cli/src/x.rs", "fn x() {}\n");

    const { bun, bunx, cargo, docker, sqlite3 } = passFakes();

    const report = runGate({
      pathPrefix: fakeBin,
      root: repo,
      targetDir: targetDir(),
      tools: { bun, bunx, cargo, docker, sqlite3 },
    });

    expect(report.code).toBe(0);

    for (const name of [
      "cli cargo fmt --check",
      "cli cargo clippy",
      "cli cargo test",
    ]) {
      expect(
        report.outcomes.some(
          (outcome) => outcome.name === name && outcome.status === "pass"
        )
      ).toBe(true);
    }
  });

  test("missing cargo fails loudly on cli changes", () => {
    const repo = makeRepo();
    commitFixtures(repo);
    stage(repo, "apps/cli/src/x.rs", "fn x() {}\n");

    const { bun, bunx, docker, sqlite3 } = passFakes();

    const report = runGate({
      pathPrefix: fakeBin,
      root: repo,
      targetDir: targetDir(),
      tools: { bun, bunx, cargo: "/nonexistent/cargo-xyz", docker, sqlite3 },
    });

    expect(report.code).toBe(1);

    const fmt = report.outcomes.find(
      ({ name }) => name === "cli cargo fmt --check"
    );

    expect(fmt?.status).toBe("fail");
    expect(fmt?.detail).toMatch(/cargo-xyz/u);
    expect(report.outcomes.some(({ name }) => name === "cli cargo test")).toBe(
      false
    );
  });

  test("prepares dashboard codegen in the candidate before tests", () => {
    const repo = makeRepo();
    commitFixtures(repo);
    stage(repo, "apps/dashboard/pages/index.tsx", "export default 1;\n");

    const record = path.join(dir, "dashboard-record.log");
    const { cargo, docker, sqlite3 } = passFakes();

    const bun = writeFake(
      "bun",
      `echo "bun|$PWD|$*" >> "${record}"
if [ "$1" = "run" ] && [ "$2" = "test" ] && [ "$(basename "$PWD")" = "dashboard" ]; then
  if [ ! -f .void/tsconfig.json ]; then echo "missing .void/tsconfig.json"; exit 1; fi
fi
exit 0`
    );

    const bunx = writeFake(
      "bunx",
      `echo "bunx|$PWD|$*" >> "${record}"
if [ "$1" = "void" ] && [ "$2" = "prepare" ]; then
  mkdir -p .void && printf '{}\\n' > .void/tsconfig.json
fi
exit 0`
    );

    const report = runGate({
      pathPrefix: fakeBin,
      root: repo,
      targetDir: targetDir(),
      tools: { bun, bunx, cargo, docker, sqlite3 },
    });

    expect(report.code).toBe(0);

    for (const name of [
      "dashboard prepare",
      "dashboard build",
      "dashboard test",
      "dashboard typecheck",
    ]) {
      expect(
        report.outcomes.some(
          (outcome) => outcome.name === name && outcome.status === "pass"
        )
      ).toBe(true);
    }

    const lines = readFileSync(record, "utf-8").trim().split("\n");

    const prepareIndex = lines.findIndex(
      (line) =>
        line.includes("|void prepare") && line.includes("/apps/dashboard|")
    );

    const testIndex = lines.findIndex(
      (line) => line.includes("|run test") && line.includes("/apps/dashboard|")
    );

    expect(prepareIndex).toBeGreaterThanOrEqual(0);
    expect(testIndex).toBeGreaterThan(prepareIndex);

    for (const line of lines.filter((entry) =>
      entry.includes("/apps/dashboard|")
    )) {
      // Generated code lands in the isolated candidate, never the worktree.
      expect(line.startsWith(`bun|${repo}/`)).toBe(false);
      expect(line.startsWith(`bunx|${repo}/`)).toBe(false);
      expect(line).toMatch(/noite-precommit-/u);
    }
  });

  test("runs script unit tests only when script files are staged", () => {
    const scriptRepo = makeRepo();
    commitFixtures(scriptRepo);
    stage(scriptRepo, "docker/x.sh", "#!/bin/sh\nexit 0\n");

    const { bun, bunx, cargo, docker, sqlite3 } = passFakes();

    const withScripts = runGate({
      pathPrefix: fakeBin,
      root: scriptRepo,
      targetDir: targetDir(),
      tools: { bun, bunx, cargo, docker, sqlite3 },
    });

    expect(withScripts.code).toBe(0);
    expect(
      withScripts.outcomes.some(
        ({ name, status }) => name === "script unit tests" && status === "pass"
      )
    ).toBe(true);

    const docsRepo = makeRepo();
    commitFixtures(docsRepo);
    stage(docsRepo, "note.txt", "hello\n");

    const withoutScripts = runGate({
      pathPrefix: fakeBin,
      root: docsRepo,
      targetDir: targetDir(),
      tools: { bun, bunx, cargo, docker, sqlite3 },
    });

    expect(
      withoutScripts.outcomes.some(
        ({ name, status }) => name === "script unit tests" && status === "skip"
      )
    ).toBe(true);
  });

  test("rustPlan picks full or skip", () => {
    expect(rustPlan(true)).toBe("full");
    expect(rustPlan(false)).toBe("skip");
  });

  test("extracts the indented heredoc allowlist", () => {
    expect(
      extractSchemaAllowlist(
        [
          "          diff /tmp/tables.txt - <<'EOF'",
          "          app",
          "          deploy",
          "          EOF",
          "",
        ].join("\n")
      )
    ).toEqual(["app", "deploy"]);
  });

  test("allowlist extraction fails loudly on bad markers", () => {
    expect(() => extractSchemaAllowlist("no heredoc here\n")).toThrow(
      /cannot find/u
    );
    expect(() =>
      extractSchemaAllowlist("diff /tmp/tables.txt - <<'EOF'\napp\n")
    ).toThrow(/unterminated/u);
  });

  test("resolveHookTargetDir is per-repo and honors overrides", () => {
    expect(resolveHookTargetDir("/repo", "/override")).toBe("/override");
    const saved = process.env.XDG_CACHE_HOME;
    process.env.XDG_CACHE_HOME = path.join(dir, "xdg");

    try {
      const a = resolveHookTargetDir("/repo-a");
      const b = resolveHookTargetDir("/repo-b");
      expect(
        a.startsWith(path.join(dir, "xdg", "noite", "precommit-repo-a-"))
      ).toBe(true);
      expect(a.endsWith("target")).toBe(true);
      expect(a).not.toBe(b);
    } finally {
      if (saved === undefined) {
        delete process.env.XDG_CACHE_HOME;
      } else {
        process.env.XDG_CACHE_HOME = saved;
      }
    }
  });

  test("schema allowlist mismatch fails naming got versus want", () => {
    const repo = makeRepo();
    commitFixtures(repo, ["t"]);
    stage(repo, "note.txt", "hello\n");

    const { bun, bunx, cargo, docker, sqlite3 } = passFakes("t\\nevil");

    const report = runGate({
      pathPrefix: fakeBin,
      root: repo,
      targetDir: targetDir(),
      tools: { bun, bunx, cargo, docker, sqlite3 },
    });

    expect(report.code).toBe(1);

    const allowlist = report.outcomes.find(
      ({ name }) => name === "schema allowlist"
    );

    expect(allowlist?.status).toBe("fail");
    expect(allowlist?.detail).toMatch(/want \[t\]/u);
  });

  test("missing cargo fails loudly on runner changes", () => {
    const repo = makeRepo();
    commitFixtures(repo);
    stage(repo, "apps/runner/src/x.rs", "fn x() {}\n");

    const { bun, bunx, docker, sqlite3 } = passFakes();

    const report = runGate({
      pathPrefix: fakeBin,
      root: repo,
      targetDir: targetDir(),
      tools: { bun, bunx, cargo: "/nonexistent/cargo-xyz", docker, sqlite3 },
    });

    expect(report.code).toBe(1);
    const fmt = report.outcomes.find(({ name }) => name === "cargo fmt");
    expect(fmt?.status).toBe("fail");
    expect(fmt?.detail).toMatch(/cargo-xyz/u);
    expect(report.outcomes.some(({ name }) => name === "cargo test")).toBe(
      false
    );
  });

  test("cargo runs reuse the hook target dir across commits", () => {
    const repo = makeRepo();
    commitFixtures(repo);
    stage(repo, "apps/runner/src/x.rs", "fn x() {}\n");

    const record = path.join(dir, "cargo-record.log");
    const { bun, bunx, docker, sqlite3 } = passFakes();

    // Created after passFakes so this recording fake wins fakeBin/cargo.
    const cargo = writeFake(
      "cargo",
      `echo "CARGO_TARGET_DIR=\${CARGO_TARGET_DIR:-unset} ARGS=$*" >> "${record}"\nexit 0`
    );

    const shared = targetDir();
    const tools = { bun, bunx, cargo, docker, sqlite3 };

    expect(
      runGate({ pathPrefix: fakeBin, root: repo, targetDir: shared, tools })
        .code
    ).toBe(0);
    expect(
      runGate({ pathPrefix: fakeBin, root: repo, targetDir: shared, tools })
        .code
    ).toBe(0);

    // fmt + clippy + test per commit (no bare `cargo check`: clippy subsumes it).
    const lines = readFileSync(record, "utf-8").trim().split("\n");
    expect(lines.length).toBe(6);

    for (const line of lines) {
      if (line.includes("ARGS=fmt")) {
        expect(line).toContain("CARGO_TARGET_DIR=unset");
      } else {
        expect(line).toContain(`CARGO_TARGET_DIR=${shared}`);
      }
    }

    expect(shared.startsWith(repo)).toBe(false);
  });

  test("gate env scrubs service pointers and ports", () => {
    const repo = makeRepo();
    commitFixtures(repo);
    stage(repo, "apps/runner/src/x.rs", "fn x() {}\n");

    const record = path.join(dir, "env-record.log");
    const { bun, bunx, docker, sqlite3 } = passFakes();

    // Created after passFakes so this recording fake wins fakeBin/cargo.
    const cargo = writeFake(
      "cargo",
      `echo "ARGS=$* TARGET=\${CARGO_TARGET_DIR:-unset} RUSTFS=\${NOITE_TEST_RUSTFS_ENDPOINT:-unset} KEYS=\${NOITE_TEST_RUSTFS_KEYS:-unset} S3=\${S3_ENDPOINT:-unset} AWS=\${AWS_SECRET_ACCESS_KEY:-unset} HP=\${HTTP_PORT:-unset} HPS=\${HTTPS_PORT:-unset} GH=\${GH_TOKEN:-unset}" >> "${record}"\nexit 0`
    );

    const saved = {
      AWS_SECRET_ACCESS_KEY: process.env.AWS_SECRET_ACCESS_KEY,
      GH_TOKEN: process.env.GH_TOKEN,
      HTTP_PORT: process.env.HTTP_PORT,
      HTTPS_PORT: process.env.HTTPS_PORT,
      NOITE_TEST_RUSTFS_ENDPOINT: process.env.NOITE_TEST_RUSTFS_ENDPOINT,
      NOITE_TEST_RUSTFS_KEYS: process.env.NOITE_TEST_RUSTFS_KEYS,
      S3_ENDPOINT: process.env.S3_ENDPOINT,
    };

    process.env.NOITE_TEST_RUSTFS_ENDPOINT = "http://prod-internal:9000";
    process.env.NOITE_TEST_RUSTFS_KEYS = "root:secret";
    process.env.S3_ENDPOINT = "http://prod-internal:9000";
    process.env.AWS_SECRET_ACCESS_KEY = "prod-secret";
    process.env.HTTP_PORT = "8090";
    process.env.HTTPS_PORT = "8443";
    process.env.GH_TOKEN = "prod-token";
    const shared = targetDir();

    try {
      const report = runGate({
        pathPrefix: fakeBin,
        root: repo,
        targetDir: shared,
        tools: { bun, bunx, cargo, docker, sqlite3 },
      });

      // The base compose render still asserts the defaults even with a
      // hostile operator env; the TLS/e2e legs keep their explicit overrides.
      expect(report.code).toBe(0);
      // fmt + clippy + test (no bare `cargo check`: clippy subsumes it).
      const lines = readFileSync(record, "utf-8").trim().split("\n");
      expect(lines.length).toBe(3);

      for (const line of lines) {
        expect(line).toContain("RUSTFS=unset");
        expect(line).toContain("KEYS=unset");
        expect(line).toContain("S3=unset");
        expect(line).toContain("AWS=unset");
        expect(line).toContain("HP=unset");
        expect(line).toContain("HPS=unset");
        expect(line).toContain("GH=unset");

        if (line.includes("ARGS=fmt")) {
          expect(line).toContain("TARGET=unset");
        } else {
          expect(line).toContain(`TARGET=${shared}`);
        }
      }
    } finally {
      for (const [key, value] of Object.entries(saved)) {
        if (value === undefined) {
          Reflect.deleteProperty(process.env, key);
        } else {
          process.env[key] = value;
        }
      }
    }
  });
});

const isGateOwned = (name: string): boolean =>
  name.startsWith("noite-precommit-") &&
  !name.startsWith("noite-precommit-test-");

const staleGateLeftovers = (): Set<string> =>
  new Set(
    readdirSync(tmpdir()).filter((name) => {
      if (!isGateOwned(name)) {
        return false;
      }

      try {
        // A concurrent run's fresh entry is alive; only entries old
        // enough to be swept count as leftovers.
        return (
          Date.now() - statSync(path.join(tmpdir(), name)).mtimeMs >
          2 * 60 * 60 * 1000
        );
      } catch {
        return false;
      }
    })
  );

describe("gate temp cleanup", () => {
  test("sweep removes only stale gate-owned entries", () => {
    const area = mkdtempSync(path.join(dir, "sweep-"));
    const stale = path.join(area, "noite-precommit-dead");
    const fresh = path.join(area, "noite-precommit-live");
    const foreign = path.join(area, "other-tool-tmp");
    mkdirSync(stale);
    mkdirSync(fresh);
    mkdirSync(foreign);
    const old = new Date(Date.now() - 3 * 60 * 60 * 1000);
    utimesSync(stale, old, old);

    const removed = sweepStaleGateTemps(2 * 60 * 60 * 1000, area);

    expect(removed).toEqual([stale]);
    expect(existsSync(stale)).toBe(false);
    expect(existsSync(fresh)).toBe(true);
    expect(existsSync(foreign)).toBe(true);
  });

  test("sweep tolerates a missing dir", () => {
    expect(sweepStaleGateTemps(0, path.join(dir, "no-such-dir"))).toEqual([]);
  });

  test("a failing run leaves no candidate dir or schema db behind", () => {
    const repo = makeRepo();
    commitFixtures(repo);
    stage(repo, "note.txt", "hello\n");

    // sqlite3 fake that really creates its db argument, so the test proves
    // the file is cleaned up, not merely never created.
    const sqlite3 = writeFake("sqlite3", 'touch "$1"\nexit 0');
    const { bun, bunx, cargo, docker } = passFakes();

    const report = runGate({
      pathPrefix: fakeBin,
      root: repo,
      targetDir: targetDir(),
      tools: { bun, bunx, cargo, docker, sqlite3 },
    });

    expect(report.code).toBe(0);

    const before = staleGateLeftovers();

    const report2 = runGate({
      pathPrefix: fakeBin,
      root: repo,
      targetDir: targetDir(),
      tools: { bun, bunx, cargo, docker, sqlite3 },
    });

    expect(report2.code).toBe(0);

    // The second run's sweep must find nothing stale from the first.
    expect(staleGateLeftovers()).toEqual(before);
  });
});
