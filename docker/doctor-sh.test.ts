import { spawnSync } from "node:child_process";
import {
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";

import { afterEach, beforeEach, describe, expect, test } from "vite-plus/test";

//! doctor.sh's generation gate (the 0.3.0 clean break): the runner refuses
//! pre-0.3 data on stderr, so the boot-log capture must merge stderr, and
//! the verdict must match the break-specific marker — `Plan::TooNew` also
//! says "refusing to start" + "cannot be upgraded", and misreading it as
//! pre-0.3 tells the operator to delete volumes. The whole script runs
//! with a fake `docker` (ps/exec/logs) and a failing `curl`.
const REPO = path.resolve(import.meta.dirname, "..");
const DOCTOR = path.join(REPO, "docker", "doctor.sh");

const PRE_03_REFUSAL =
  "refusing to start: this database was written by a Noite release before 0.3.0 and cannot be upgraded. Back it up if you need it, wipe the data volume and the bucket prefix (or use an empty bucket), then install fresh.";

const TOO_NEW_REFUSAL =
  "refusing to start: this database was written by a newer Noite release (schema version 301; this image only understands up to 300). Install the image matching that schema version, or restore a backup taken before the upgrade. Downgrading across a schema change is not supported.";

let dir: string;

beforeEach(() => {
  dir = mkdtempSync(path.join(tmpdir(), "noite-doctor-test-"));
});

afterEach(() => {
  rmSync(dir, { force: true, recursive: true });
});

interface RunResult {
  status: number | null;
  stdout: string;
}

/** Run the real doctor.sh with every external touch faked. `logs` prints
 * `out` on stdout and `err` on stderr to prove which stream the capture
 * reads; `ready` is the `/ready` body (never ok here). */
const runDoctor = (args: {
  ready?: string;
  out?: string;
  err?: string;
  exit?: number;
}): RunResult => {
  const bin = path.join(dir, "bin");
  mkdirSync(bin, { recursive: true });

  // SAFETY: test-only fake; quoted env values never reach a shell unquoted
  // beyond this printf (single shell, no eval of the values).
  writeFileSync(
    path.join(bin, "docker"),
    `#!/bin/sh
case "$1" in
  ps) echo "deadbeef testproj_noite_1" ;;
  exec) printf '%s' "$FAKE_READY" ;;
  logs) printf '%s' "$FAKE_OUT"; printf '%s' "$FAKE_ERR" >&2; exit "$FAKE_EXIT" ;;
esac
`
  );
  writeFileSync(path.join(bin, "curl"), "#!/bin/sh\nexit 1\n");

  for (const name of ["docker", "curl"]) {
    spawnSync("chmod", ["+x", path.join(bin, name)]);
  }

  const proc = spawnSync("sh", [DOCTOR], {
    env: {
      ...process.env,
      FAKE_ERR: args.err ?? "",
      FAKE_EXIT: String(args.exit ?? 0),
      FAKE_OUT: args.out ?? "",
      FAKE_READY: args.ready ?? '{"ok":false}',
      PATH: `${bin}:${process.env.PATH}`,
      PROJECT: "testproj",
    },
  });

  return {
    status: proc.status,
    stdout: proc.stdout.toString(),
  };
};

describe("doctor.sh generation gate", () => {
  test("a pre-0.3 refusal on stderr is diagnosed", () => {
    const result = runDoctor({ err: `boom\n${PRE_03_REFUSAL}\n` });

    expect(result.stdout).toContain("FAIL pre-0.3 data");
  });

  test("a pre-0.3 refusal on stdout is diagnosed", () => {
    const result = runDoctor({ out: PRE_03_REFUSAL });

    expect(result.stdout).toContain("FAIL pre-0.3 data");
  });

  test("a newer-schema refusal is not a pre-0.3 verdict", () => {
    const result = runDoctor({ err: TOO_NEW_REFUSAL, out: TOO_NEW_REFUSAL });

    expect(result.stdout).not.toContain("FAIL pre-0.3 data");
    expect(result.stdout).toContain("newer Noite release");
  });

  test("a direct-TLS HTTP redirect probes the HTTPS edge on loopback", () => {
    const bin = path.join(dir, "bin");
    const curlLog = path.join(dir, "curl.log");
    mkdirSync(bin, { recursive: true });
    writeFileSync(
      path.join(bin, "docker"),
      `#!/bin/sh
case "$1" in
  ps) echo "deadbeef testproj_noite_1" ;;
  exec) printf '%s' "$FAKE_READY" ;;
  logs) exit 0 ;;
  *) exit 0 ;;
esac
`
    );
    writeFileSync(
      path.join(bin, "curl"),
      `#!/bin/sh
printf '%s\\n' "$*" >> "$FAKE_CURL_LOG"
last=""
for a in "$@"; do last="$a"; done
case "$last" in
  http://127.0.0.1:9080/api/v1/projects) printf 308; exit 0 ;;
  https://api.example.com:443/api/v1/projects)
    case "$*" in *"%{http_code}"*) printf 401 ;; esac
    exit 0 ;;
esac
exit 0
`
    );

    for (const name of ["docker", "curl"]) {
      spawnSync("chmod", ["+x", path.join(bin, name)]);
    }

    const proc = spawnSync("sh", [DOCTOR], {
      env: {
        ...process.env,
        BASE_DOMAIN: "example.com",
        FAKE_CURL_LOG: curlLog,
        FAKE_READY: JSON.stringify({
          ok: true,
          credentials: "scoped (rustfs)",
          cgroups: { active: true, detail: "ok" },
          snapshot: {
            owner: true,
            last_upload_secs_ago: null,
            last_error: null,
          },
          sandbox: { enabled: false, detail: "off" },
        }),
        HTTPS_PORT: "443",
        HTTP_PORT: "9080",
        PATH: `${bin}:${process.env.PATH}`,
        PROJECT: "testproj",
        RUNNER_TOKEN: "tok",
      },
    });

    const stdout = proc.stdout.toString();
    const log = readFileSync(curlLog, "utf-8");

    expect(proc.status).toBe(0);
    expect(stdout).toContain("ok   edge refuses anonymous /api/v1");
    expect(stdout).not.toContain("FAIL edge");
    expect(log).toContain("--insecure --resolve api.example.com:443:127.0.0.1");
    expect(log).toContain("https://api.example.com:443/api/v1/projects");
  });
});
