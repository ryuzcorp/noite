import { spawnSync } from "node:child_process";
import {
  existsSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";

import { afterEach, beforeEach, describe, expect, test } from "vite-plus/test";

//! install.sh's operator-grant plumbing: the env-writing functions run against
//! a temp `NOITE_DIR` with the network-touching helpers stubbed (domain
//! choice, download, terminal). Sourcing runs nothing (the `BASH_SOURCE`
const REPO = path.resolve(import.meta.dirname, "..");
const INSTALL = path.join(REPO, "docker", "install.sh");
let dir: string;

beforeEach(() => {
  dir = mkdtempSync(path.join(tmpdir(), "noite-install-test-"));
});

afterEach(() => {
  rmSync(dir, { force: true, recursive: true });
});

interface RunResult {
  status: number | null;
  stderr: string;
  stdout: string;
}

/** Run `body` in bash with the installer sourced and the volatile helpers
 * stubbed. `env` reaches the shell; stdin is empty so a stray terminal read
 * fails fast instead of hanging. The ambient `NOITE_*` variables are
 * scrubbed — the operator's own shell may export them — and every case
 * sets exactly what it needs. */
const runBash = (body: string, env: Record<string, string> = {}): RunResult => {
  const clean: Record<string, string | undefined> = {};

  for (const [key, value] of Object.entries(process.env)) {
    if (!key.startsWith("NOITE_")) {
      clean[key] = value;
    }
  }

  const proc = spawnSync("bash", ["-c", body], {
    env: { ...clean, ...env, NOITE_DIR: dir },
    input: "",
  });

  return {
    status: proc.status,
    stderr: proc.stderr.toString(),
    stdout: proc.stdout.toString(),
  };
};

const PRELUDE = `
source "${INSTALL}"
choose_domain() { DOMAIN="$NOITE_DOMAIN"; }
curl() { local out="" prev=""; for a in "$@"; do if [[ "$prev" == "-o" ]]; then out="$a"; fi; prev="$a"; done; printf 'services:\\napparmor:\\n' > "$out"; }
`;

const readEnv = (): string => readFileSync(path.join(dir, ".env"), "utf-8");

/** Whether `main` reached any step after the pre-reset refusal (see below). */
const stepsRan = (): boolean => existsSync(path.join(dir, "steps"));

/** An uncommented `KEY=` line (the template comments mention several keys). */
const hasActive = (env: string, key: string): boolean =>
  env.split("\n").some((line) => line.startsWith(`${key}=`));

describe("install.sh writes no identity", () => {
  test("a fresh install writes boot secrets but no identity or control settings", () => {
    const result = runBash(`${PRELUDE}\nwrite_config`, {
      NOITE_DOMAIN: "example.com",
    });

    expect(result.status).toBe(0);
    const env = readEnv();
    expect(env).toContain("BASE_DOMAIN=example.com");
    expect(env).toContain("GIT_PUBLIC_BASE=https://git.example.com");
    expect(env).toContain("RUNNER_TOKEN=");
    expect(env).not.toContain("dev-runner-token");
    expect(env).toContain("RUSTFS_ACCESS_KEY=");
    expect(env).toContain("RUSTFS_SECRET_KEY=");

    for (const dead of [
      "CONTROL_SUBDOMAIN",
      "BETTER_AUTH",
      "NOITE_ADMIN_EMAIL",
      "EMAIL_WEBHOOK",
    ]) {
      expect(hasActive(env, dead)).toBe(false);
    }
  });
  test("nothing is asked without a terminal", () => {
    const result = runBash(
      `${PRELUDE}
       can_ask() { echo "PROMPTED"; return 1; }
       write_config`,
      { NOITE_DOMAIN: "example.com" }
    );

    expect(result.status).toBe(0);
    expect(result.stdout).not.toContain("PROMPTED");
  });

  test("a stray NOITE_ADMIN_EMAIL is ignored: identity is a server-minted grant", () => {
    const result = runBash(`${PRELUDE}\nwrite_config`, {
      NOITE_ADMIN_EMAIL: "op@example.com",
      NOITE_DOMAIN: "example.com",
    });

    expect(result.status).toBe(0);
    expect(hasActive(readEnv(), "NOITE_ADMIN_EMAIL")).toBe(false);
  });

  test("localhost never writes secrets", () => {
    const result = runBash(`${PRELUDE}\nwrite_config`, {
      NOITE_DOMAIN: "noite.localhost",
    });

    expect(result.status).toBe(0);
    expect(hasActive(readEnv(), "RUNNER_TOKEN")).toBe(false);
    expect(readEnv()).toContain("BASE_DOMAIN=noite.localhost");
  });

  test("a localhost .env without BASE_DOMAIN keeps the dev default on re-run", () => {
    writeFileSync(
      path.join(dir, ".env"),
      "NOITE_IMAGE=ghcr.io/ryuzcorp/noite:0.3.0-beta.14\n"
    );

    // No public IP and no terminal: choosing a fresh domain must not run.
    const result = runBash(
      `${PRELUDE}
       public_ip() { echo 203.0.113.9; }
       can_ask() { return 1; }
       write_config`,
      {}
    );

    expect(result.status).toBe(0);
    expect(readEnv()).toContain("BASE_DOMAIN=noite.localhost");
    expect(hasActive(readEnv(), "RUNNER_TOKEN")).toBe(false);
    expect(result.stderr).toContain("keeping the dev default noite.localhost");
  });

  test("a kept .env value survives a re-run without a prompt", () => {
    writeFileSync(
      path.join(dir, ".env"),
      "BASE_DOMAIN=example.com\nRUNNER_TOKEN=kept\n"
    );

    const result = runBash(
      `${PRELUDE}
       can_ask() { echo "PROMPTED"; return 0; }
       write_config
       echo "canary=$?"`,
      { NOITE_DOMAIN: "example.com" }
    );

    expect(result.status).toBe(0);
    expect(result.stdout).not.toContain("PROMPTED");
    expect(readEnv()).toContain("RUNNER_TOKEN=kept");
  });
});

describe("install.sh parse_args", () => {
  test("--yes skips the upgrade confirmation", () => {
    const result = runBash(
      `source "${INSTALL}"\nparse_args --yes\necho "confirm=$CONFIRM_SKIP"`
    );

    expect(result.status).toBe(0);
    expect(result.stdout).toContain("confirm=1");
  });

  test("an unknown argument warns and names the only flag", () => {
    const result = runBash(`source "${INSTALL}"\nparse_args --admin-email`);

    expect(result.status).toBe(0);
    expect(result.stderr).toContain("only --yes is understood");
  });
});

describe("install.sh first-run note", () => {
  const NOTE_PRELUDE = `
source "${INSTALL}"
DOMAIN="example.com"
`;

  test("it prints admin init, the pairing dashboard and the approve command", () => {
    writeFileSync(path.join(dir, ".env"), "BASE_DOMAIN=example.com\n");
    const result = runBash(`${NOTE_PRELUDE}\nfirst_run_note`);

    expect(result.status).toBe(0);
    expect(result.stdout).toContain("noite-runner admin init");
    expect(result.stdout).toContain("https://app.noite.now");
    expect(result.stdout).toContain("https://api.example.com");
    expect(result.stdout).toContain("admin approve create");
    expect(result.stdout).toContain("--scope project:read");
    expect(result.stdout).toContain("--instance");
    expect(result.stdout).toContain("--challenge <challenge>");
  });

  test("recovery points at admin recover, not a setup code", () => {
    const result = runBash(`${NOTE_PRELUDE}\nrecovery_note`);

    expect(result.status).toBe(0);
    expect(result.stdout).toContain("noite-runner admin recover");
    expect(result.stdout).not.toContain("setup-code");
    expect(result.stdout).not.toContain("setup code");
  });

  test("the summary names no control UI and keeps compose commands intact", () => {
    writeFileSync(path.join(dir, ".env"), "BASE_DOMAIN=example.com\n");

    const result = runBash(`${NOTE_PRELUDE}\nsummary`, {
      NOITE_DOMAIN: "example.com",
    });

    expect(result.status).toBe(0);
    expect(result.stdout).toContain("Noite is running.");
    expect(result.stdout).toContain("https://app.noite.now");
    expect(result.stdout).not.toContain("Control UI");
    expect(result.stdout).not.toContain("setup-code");
    expect(result.stdout).not.toContain("docker compose-f");
  });
});

describe("install.sh pre-reset refusal", () => {
  // `main` with every step after the refusal stubbed to record that it ran:
  // a refused install must touch nothing on the host, not just the .env.
  const MAIN = `${PRELUDE}
check_system() { :; }
for step in resolve_engine setup_engine ensure_swap check_ports write_config open_firewall start_stack summary; do
  eval "$step() { echo $step >>\\"\\$NOITE_DIR/steps\\"; }"
done
main`;

  test("a .env with any CELLD_* key is refused with reinstall steps, untouched", () => {
    const before =
      "BASE_DOMAIN=example.com\nCELLD_ADVERTISE=peer\nNOITE_IMAGE=ghcr.io/ryuzcorp/noite:alpha\n";

    writeFileSync(path.join(dir, ".env"), before);

    const result = runBash(MAIN, { NOITE_DOMAIN: "example.com" });

    expect(result.status).toBe(1);
    expect(result.stderr).toContain("cannot be upgraded");
    expect(result.stderr).toContain("before the 0.2.0 beta reset");
    expect(result.stderr).toContain("down -v");
    // The moved-aside file keeps working secrets until it is deleted.
    expect(result.stderr).toContain("move the old .env aside");
    expect(result.stderr).toContain("chmod 600");
    expect(result.stderr).toContain("re-run");
    expect(readEnv()).toBe(before);
    expect(stepsRan()).toBe(false);
  });

  test("a .env pinned to a 0.1.0 image is refused with reinstall steps, untouched", () => {
    for (const pin of ["0.1.0-beta.6", "0.1.0-alpha.5"]) {
      const before = `BASE_DOMAIN=example.com\nNOITE_IMAGE=ghcr.io/ryuzcorp/noite:${pin}\n`;
      writeFileSync(path.join(dir, ".env"), before);

      const result = runBash(MAIN, { NOITE_DOMAIN: "example.com" });

      expect(result.status).toBe(1);
      expect(result.stderr).toContain("cannot be upgraded");
      expect(result.stderr).toContain("down -v");
      expect(readEnv()).toBe(before);
      expect(stepsRan()).toBe(false);
    }
  });

  test("--yes does not bypass the refusal", () => {
    writeFileSync(
      path.join(dir, ".env"),
      "BASE_DOMAIN=example.com\nCELLD_BIN=cello\n"
    );

    const result = runBash(`${MAIN} --yes`, {
      NOITE_DOMAIN: "example.com",
      NOITE_YES: "1",
    });

    expect(result.status).toBe(1);
    expect(result.stderr).toContain("cannot be upgraded");
    expect(stepsRan()).toBe(false);
  });

  test("a current-generation .env passes the refusal and main runs every step", () => {
    writeFileSync(
      path.join(dir, ".env"),
      "BASE_DOMAIN=example.com\nCELLO_BIN=cello\n"
    );

    const result = runBash(MAIN, { NOITE_DOMAIN: "example.com" });

    expect(result.status).toBe(0);
    expect(stepsRan()).toBe(true);
  });

  test("a current-generation .env still upgrades in place", () => {
    writeFileSync(
      path.join(dir, ".env"),
      "BASE_DOMAIN=example.com\nCELLO_BIN=cello\n"
    );

    const result = runBash(
      `${PRELUDE}\ncan_ask() { return 1; }\nwrite_config`,
      { NOITE_DOMAIN: "example.com" }
    );

    expect(result.status).toBe(0);
    expect(readEnv()).toContain("CELLO_BIN=cello");
  });

  test("a fresh install without a .env proceeds", () => {
    const result = runBash(
      `${PRELUDE}\ncan_ask() { return 1; }\nwrite_config`,
      { NOITE_DOMAIN: "example.com" }
    );

    expect(result.status).toBe(0);
  });
});

describe("install.sh entrypoint", () => {
  test("run.sh-style execution (bash -c, unset BASH_SOURCE) reaches main", () => {
    // run.sh invokes the installer as `bash -c "$script" install.sh`, where
    // BASH_SOURCE is unset: with `set -u` the old guard aborted before main.
    // `id` is stubbed (the script never defines it) so check_system dies
    // with its root refusal instead of running the install — as any user.
    const result = runBash(
      `id() { echo 1000; }\nexport -f id\nscript=$(cat "${INSTALL}")\nbash -c "$script" install.sh`
    );

    expect(result.status).not.toBe(0);
    expect(result.stderr).toContain("run as root");
    expect(result.stderr).not.toContain("BASH_SOURCE");
  });

  test("sourcing defines functions without running the install", () => {
    const result = runBash(
      `id() { echo 1000; }\nsource "${INSTALL}"\necho "SOURCED"\ntype main`
    );

    expect(result.status).toBe(0);
    expect(result.stdout).toContain("SOURCED");
    expect(result.stderr).not.toContain("run as root");
  });
});

describe("install.sh engine selection", () => {
  test("resolve_engine defaults to docker and normalizes case", () => {
    const result = runBash(
      `${PRELUDE}\nresolve_engine\necho "engine=$NOITE_ENGINE"`
    );

    expect(result.status).toBe(0);

    const upper = runBash(
      `${PRELUDE}\nresolve_engine\necho "engine=$NOITE_ENGINE"`,
      {
        NOITE_ENGINE: " Podman ",
      }
    );

    expect(upper.status).toBe(0);
    expect(upper.stdout).toContain("engine=podman");
  });

  test("resolve_engine refuses anything but docker or podman", () => {
    const result = runBash(`${PRELUDE}\nresolve_engine`, {
      NOITE_ENGINE: "containerd",
    });

    expect(result.status).not.toBe(0);
    expect(result.stderr).toContain('NOITE_ENGINE="containerd"');
  });

  test("a fresh podman install writes the engine and the podman socket", () => {
    const result = runBash(`${PRELUDE}\nresolve_engine\nwrite_config`, {
      NOITE_DOMAIN: "example.com",
      NOITE_ENGINE: "podman",
    });

    expect(result.status).toBe(0);
    const env = readEnv();
    expect(hasActive(env, "NOITE_ENGINE")).toBe(true);
    expect(env).toContain("NOITE_ENGINE=podman");
    expect(env).toContain("DOCKER_SOCKET=/run/podman/podman.sock");
  });

  test("a fresh docker install leaves the socket on the compose default", () => {
    const result = runBash(`${PRELUDE}\nresolve_engine\nwrite_config`, {
      NOITE_DOMAIN: "example.com",
    });

    expect(result.status).toBe(0);
    const env = readEnv();
    expect(env).toContain("NOITE_ENGINE=docker");
    expect(hasActive(env, "DOCKER_SOCKET")).toBe(false);
  });

  test("switching engines follows the default socket, custom paths survive", () => {
    // docker -> podman with no explicit socket: the podman socket is set.
    writeFileSync(
      path.join(dir, ".env"),
      "BASE_DOMAIN=example.com\nNOITE_ENGINE=docker\n"
    );

    let result = runBash(`${PRELUDE}\nresolve_engine\nwrite_config`, {
      NOITE_DOMAIN: "example.com",
      NOITE_ENGINE: "podman",
    });

    expect(result.status).toBe(0);
    expect(readEnv()).toContain("DOCKER_SOCKET=/run/podman/podman.sock");

    // podman -> docker: a default podman socket resets to the daemon socket.
    result = runBash(`${PRELUDE}\nresolve_engine\nwrite_config`, {
      NOITE_DOMAIN: "example.com",
      NOITE_ENGINE: "docker",
    });
    expect(result.status).toBe(0);
    expect(readEnv()).toContain("DOCKER_SOCKET=/var/run/docker.sock");

    // A deliberate custom socket is never rewritten by an engine switch.
    writeFileSync(
      path.join(dir, ".env"),
      "BASE_DOMAIN=example.com\nNOITE_ENGINE=podman\nDOCKER_SOCKET=/srv/custom/engine.sock\n"
    );
    result = runBash(`${PRELUDE}\nresolve_engine\nwrite_config`, {
      NOITE_DOMAIN: "example.com",
      NOITE_ENGINE: "docker",
    });
    expect(result.status).toBe(0);
    expect(readEnv()).toContain("DOCKER_SOCKET=/srv/custom/engine.sock");
  });

  test("podman mode installs the CLI and plugin only, never the daemon", () => {
    // No root: the apt paths land in the temp dir, and apt/curl/dpkg/docker
    // are stubbed to log. `have` keeps working for everything else.
    const result = runBash(
      `${PRELUDE}
       apt_log="$NOITE_DIR/apt.log"
       have() { case "$1" in docker) return 1;; apt-get) return 0;; *) command -v "$1" >/dev/null 2>&1;; esac; }
       apt-get() { printf 'apt-get %s\\n' "$*" >>"$apt_log"; return 0; }
       curl() { local out="" prev=""; for a in "$@"; do if [[ "$prev" == "-o" ]]; then out="$a"; fi; prev="$a"; done; if [[ -n "$out" ]]; then : > "$out"; fi; printf 'curl %s\n' "$*" >>"$apt_log"; return 0; }
       dpkg() { printf 'amd64'; }
       docker() { if [[ "$1" == "compose" && "$2" == "version" ]]; then return 0; fi; printf 'docker %s\\n' "$*" >>"$apt_log"; return 0; }
       ensure_docker_cli
       echo "cli-ok"`,
      {
        DOCKER_APT_KEYRING: path.join(dir, "keyrings", "docker.asc"),
        DOCKER_APT_SOURCE: path.join(dir, "docker.list"),
        DOCKER_DISTRO: "ubuntu",
      }
    );

    expect(result.status).toBe(0);
    expect(result.stdout).toContain("cli-ok");
    const log = readFileSync(path.join(dir, "apt.log"), "utf-8");
    expect(log).toContain("docker-ce-cli");
    expect(log).toContain("docker-compose-plugin");
    expect(log).not.toMatch(/docker-ce(?!-cli)/u);
    expect(log).not.toContain("containerd");
    expect(log).not.toContain("get.docker.com");
  });
});

test("every script referenced by apps/website/public/run.sh exists under docker/", () => {
  const runSh = readFileSync(
    path.join(REPO, "apps/website/public/run.sh"),
    "utf-8"
  );

  const match = /case "\$name" in\s+(?<arms>[^)]+)\)/u.exec(runSh);

  const names = (match?.groups?.arms ?? "")
    .split("|")
    .map((s) => s.trim())
    .filter((s) => s.length > 0 && s !== "*");

  expect(names.length).toBeGreaterThan(0);

  for (const name of names) {
    expect(existsSync(path.join(REPO, "docker", `${name}.sh`))).toBe(true);
  }
});
