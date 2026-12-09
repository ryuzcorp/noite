import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";

//! migrate-engine.sh: the Docker <-> Podman move, plus the lib.sh helpers it
//! shares with backup.sh/restore.sh. The engine CLIs are stub `docker`/`nft`
//! binaries on PATH (no daemon, no sleeps: --dry-run never sleeps), the
//! install dir is a temp tree, and ambient NOITE_*/DOCKER_HOST/PROJECT leak
//! in from the operator's shell is scrubbed — every case sets exactly what
//! it needs.
const REPO = path.resolve(import.meta.dir, "..");
const MIGRATE = path.join(REPO, "docker", "migrate-engine.sh");
const LIB = path.join(REPO, "docker", "lib.sh");

let dir: string;
let fakebin: string;
let noiteDir: string;

beforeEach(() => {
  dir = mkdtempSync(path.join(tmpdir(), "noite-migrate-test-"));
  fakebin = path.join(dir, "fakebin");
  noiteDir = path.join(dir, "noite");
  Bun.spawnSync(["mkdir", "-p", fakebin, noiteDir]);
});

afterEach(() => {
  rmSync(dir, { force: true, recursive: true });
});

const DOCKER_STUB = String.raw`#!/bin/sh
echo "docker :: $*" >>"$STUB_LOG"
case "$*" in
*" config"*)
  cat "$STUB_CONFIG"
  exit 0
  ;;
*"/ready"*)
  printf '{"ok":true,"sandbox":{"engine":true,"engineName":"%s","relay":true}}' "$STUB_ENGINE"
  exit 0
  ;;
*"volume ls"*)
  printf '%s\n' "$STUB_VOLUMES"
  exit 0
  ;;
esac
exit 0
`;

const NFT_STUB = String.raw`#!/bin/sh
echo "nft :: $*" >>"$STUB_LOG"
cat "$STUB_FW"
exit 0
`;

const LOOPBACK_CONFIG = `services:
  noite:
    ports:
      - mode: ingress
        target: 8080
        published: "18080"
        host_ip: 127.0.0.1
        protocol: tcp
`;

const WILDCARD_CONFIG = `services:
  noite:
    ports:
      - mode: ingress
        target: 80
        published: "8080"
        host_ip: 0.0.0.0
        protocol: tcp
`;

const FW_TABLE = `table inet noite_fw {
	chain forward {
		type filter hook forward priority 0; policy drop;
	}
}
`;

interface RunOpts {
  args?: string[];
  env?: Record<string, string | undefined>;
  envFile?: string;
}

interface RunResult {
  status: number | null;
  stdout: string;
  stderr: string;
}

const cleanEnv = () => {
  const clean: Record<string, string | undefined> = {};

  for (const [key, value] of Object.entries(process.env)) {
    if (
      !key.startsWith("NOITE_") &&
      key !== "DOCKER_HOST" &&
      key !== "DOCKER_SOCKET" &&
      key !== "PROJECT" &&
      key !== "COMPOSE_PROJECT_NAME" &&
      key !== "COMPOSE_FILES" &&
      key !== "PODMAN_SOCKET" &&
      key !== "APPARMOR_FLAG_FILE"
    ) {
      clean[key] = value;
    }
  }

  return clean;
};

const writeStub = (name: string, body: string): void => {
  const file = path.join(fakebin, name);
  writeFileSync(file, body, { mode: 0o755 });
};

const setupNoiteDir = (envFile: string): void => {
  writeFileSync(
    path.join(noiteDir, "compose.yaml"),
    "services:\n  noite:\n    image: stub\n"
  );
  writeFileSync(path.join(noiteDir, ".env"), envFile);
};

const setupStubs = (
  opts: { config?: string; engine?: string } = {}
): string => {
  writeStub("docker", DOCKER_STUB);
  writeStub("nft", NFT_STUB);
  const configFile = path.join(dir, "config.yaml");
  writeFileSync(configFile, opts.config ?? LOOPBACK_CONFIG);
  const fwFile = path.join(dir, "fw.nft");
  writeFileSync(fwFile, FW_TABLE);
  const aaFile = path.join(dir, "aa-flag");
  writeFileSync(aaFile, "Y\n");

  return path.join(dir, "stub.log");
};

const stubEnv = (logFile: string, engine: string) => ({
  PATH: `${fakebin}:/usr/bin:/bin`,
  STUB_LOG: logFile,
  STUB_CONFIG: path.join(dir, "config.yaml"),
  STUB_FW: path.join(dir, "fw.nft"),
  STUB_VOLUMES: "mig_noite-data\nmig_noite-relay\nmig_rustfs-data",
  STUB_ENGINE: engine,
  APPARMOR_FLAG_FILE: path.join(dir, "aa-flag"),
  MIGRATE_ALLOW_NONROOT: "1",
  NOITE_DIR: noiteDir,
  PROJECT: "mig",
});

const runMigrate = (opts: RunOpts = {}): RunResult => {
  const logFile = setupStubs();

  const proc = Bun.spawnSync(["sh", MIGRATE, ...(opts.args ?? [])], {
    env: { ...cleanEnv(), ...stubEnv(logFile, "docker"), ...opts.env },
    stderr: "pipe",
    stdin: new Uint8Array(),
    stdout: "pipe",
  });

  return {
    status: proc.exitCode,
    stdout: proc.stdout.toString(),
    stderr: proc.stderr.toString(),
  };
};

const runLib = (
  body: string,
  workdir: string,
  env: Record<string, string | undefined> = {}
): RunResult => {
  const proc = Bun.spawnSync(["sh", "-c", `. ${LIB}; ${body}`], {
    cwd: workdir,
    env: { ...cleanEnv(), PATH: `/usr/bin:/bin`, ...env },
    stderr: "pipe",
    stdin: new Uint8Array(),
    stdout: "pipe",
  });

  return {
    status: proc.exitCode,
    stdout: proc.stdout.toString(),
    stderr: proc.stderr.toString(),
  };
};

describe("lib.sh migration helpers", () => {
  test("env_set replaces and appends", () => {
    writeFileSync(
      path.join(dir, ".env"),
      "NOITE_ENGINE=docker\nRUNNER_TOKEN=x\n"
    );

    const res = runLib(
      "env_set NOITE_ENGINE podman .env && env_set DOCKER_SOCKET /run/podman/podman.sock .env && cat .env",
      dir
    );

    expect(res.status).toBe(0);
    const body = res.stdout;
    expect(body).toContain("NOITE_ENGINE=podman");
    expect(body).toContain("DOCKER_SOCKET=/run/podman/podman.sock");
    expect(body).toContain("RUNNER_TOKEN=x");
  });

  test("env_get returns the last value", () => {
    writeFileSync(path.join(dir, ".env"), "A=first\nA=second\n");
    const res = runLib("env_get A", dir);
    expect(res.status).toBe(0);
    expect(res.stdout.trim()).toBe("second");
  });

  test("require_no_docker_host fails closed", () => {
    expect(runLib("require_no_docker_host", dir).status).toBe(0);
    expect(
      runLib("require_no_docker_host", dir, {
        DOCKER_HOST: "unix:///run/podman/podman.sock",
      }).status
    ).not.toBe(0);
  });

  test("assert_loopback_only passes loopback and empty, refuses the rest", () => {
    let n = 0;

    const pass = (input: string): number | null => {
      n += 1;
      const file = path.join(dir, `ports-${n}.yaml`);
      writeFileSync(file, input);

      return Bun.spawnSync(
        ["sh", "-c", `. "${LIB}"; assert_loopback_only < "${file}"`],
        {
          cwd: dir,
          env: { ...cleanEnv(), PATH: "/usr/bin:/bin" },
          stderr: "pipe",
          stdin: new Uint8Array(),
          stdout: "pipe",
        }
      ).exitCode;
    };

    expect(pass(LOOPBACK_CONFIG)).toBe(0);
    expect(pass("services:\n  noite:\n    ports: []\n")).toBe(0);
    expect(pass(WILDCARD_CONFIG)).not.toBe(0);
  });
  test("drop_stale_cello_bridges dels existing bridges, skips the rest", () => {
    const calls = path.join(dir, "ip-calls.log");
    writeFileSync(
      path.join(fakebin, "ip"),
      `#!/bin/sh\necho "ip $*" >>"${calls}"\nif [ "$1 $2 $3" = "link show dev" ]; then\n  [ "$4" = "cello0" ] && exit 0\n  exit 1\nfi\nexit 0\n`,
      { mode: 0o755 }
    );

    const res = runLib("drop_stale_cello_bridges", dir, {
      PATH: `${fakebin}:/usr/bin:/bin`,
    });

    expect(res.status).toBe(0);

    const logged = readFileSync(calls, "utf-8");

    expect(logged).toContain("link del dev cello0");
    expect(logged).not.toContain("link del dev cello1");
  });

  test("drop_stale_cello_bridges succeeds without a working ip", () => {
    writeFileSync(path.join(fakebin, "ip"), `#!/bin/sh\nexit 127\n`, {
      mode: 0o755,
    });

    const res = runLib("drop_stale_cello_bridges; echo survived", dir, {
      PATH: `${fakebin}:/usr/bin:/bin`,
    });

    expect(res.status).toBe(0);

    expect(res.stdout).toContain("survived");
  });
});

describe("migrate-engine.sh --dry-run", () => {
  test("forward dry-run plans without touching anything", () => {
    setupNoiteDir(
      "NOITE_TENANCY=single\nNOITE_ENGINE=docker\nRUNNER_TOKEN=test-token\nNOITE_IMAGE=stub-image\n"
    );
    const envBefore = readFileSync(path.join(noiteDir, ".env"), "utf-8");
    const res = runMigrate({ args: ["--to=podman", "--dry-run"] });
    expect(res.status).toBe(0);
    expect(res.stdout).toContain("target: podman");
    expect(res.stdout).toContain("dry-run:");
    expect(res.stdout.includes("already on podman")).toBe(false);
    expect(readFileSync(path.join(noiteDir, ".env"), "utf-8")).toBe(envBefore);
    const log = readFileSync(path.join(dir, "stub.log"), "utf-8");
    expect(log).not.toContain(" run ");
    expect(log).not.toContain("compose stop");
    expect(log).not.toContain("compose up");
  });

  test("wildcard publish refuses before anything stops", () => {
    setupNoiteDir(
      "NOITE_TENANCY=single\nNOITE_ENGINE=docker\nRUNNER_TOKEN=test-token\nNOITE_IMAGE=stub-image\n"
    );
    const logFile = setupStubs({ config: WILDCARD_CONFIG });

    const proc = Bun.spawnSync(["sh", MIGRATE, "--to=podman", "--dry-run"], {
      env: { ...cleanEnv(), ...stubEnv(logFile, "docker") },
      stderr: "pipe",
      stdin: new Uint8Array(),
      stdout: "pipe",
    });

    expect(proc.exitCode).not.toBe(0);
    expect(proc.stderr.toString() + proc.stdout.toString()).toContain(
      "non-loopback"
    );
  });

  test("rollback dry-run and already-migrated short-circuit", () => {
    setupNoiteDir(
      "NOITE_TENANCY=single\nNOITE_ENGINE=podman\nRUNNER_TOKEN=test-token\nNOITE_IMAGE=stub-image\nDOCKER_SOCKET=/run/podman/podman.sock\n"
    );
    const logFile = setupStubs();

    const proc = Bun.spawnSync(["sh", MIGRATE, "--to=podman", "--dry-run"], {
      env: { ...cleanEnv(), ...stubEnv(logFile, "podman") },
      stderr: "pipe",
      stdin: new Uint8Array(),
      stdout: "pipe",
    });

    expect(proc.exitCode).toBe(0);
    expect(proc.stdout.toString()).toContain("already on podman");
  });

  test("flag errors fail fast", () => {
    setupNoiteDir("NOITE_ENGINE=docker\n");
    expect(runMigrate({ args: ["--to=bogus"] }).status).toBe(2);
    expect(runMigrate({ args: ["--to=docker", "--finalize"] }).status).toBe(2);
    expect(
      runMigrate({ args: ["--dry-run"], env: { DOCKER_HOST: "unix:///x" } })
        .status
    ).not.toBe(0);
  });

  test("disabled AppArmor refuses the Podman move", () => {
    setupNoiteDir(
      "NOITE_TENANCY=single\nNOITE_ENGINE=docker\nRUNNER_TOKEN=test-token\nNOITE_IMAGE=stub-image\n"
    );
    const logFile = setupStubs();
    writeFileSync(path.join(dir, "aa-flag"), "N\n");

    const proc = Bun.spawnSync(["sh", MIGRATE, "--to=podman", "--dry-run"], {
      env: { ...cleanEnv(), ...stubEnv(logFile, "docker") },
      stderr: "pipe",
      stdin: new Uint8Array(),
      stdout: "pipe",
    });

    expect(proc.exitCode).not.toBe(0);
    expect(proc.stderr.toString()).toContain("AppArmor");
  });
});
