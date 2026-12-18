import { spawnSync } from "node:child_process";
import { existsSync } from "node:fs";
import { homedir } from "node:os";
import nodePath from "node:path";
import { fileURLToPath } from "node:url";

import { expect, test } from "@playwright/test";

import {
  CHILD_PROC_TIMEOUT_MS,
  createApp,
  deleteApp,
  grantToken,
  pushAppDir,
  readSampleApp,
  waitForDeploy,
} from "./helpers";

// The merged Rust `noite` binary, built from the tree and driven through the
// lane exactly like an operator's machine: stock git pushes to the runner,
// the CLI talks to the versioned API with the lane grant bearer
// (`NOITE_GRANT`, never a flag), and the app serves on its fleet port.
const CLI_SLUG = "cli";

const cliDir = fileURLToPath(new URL("../../apps/cli", import.meta.url));
const cliBin = nodePath.join(cliDir, "target", "debug", "noite");
const cargoDefault = nodePath.join(homedir(), ".cargo", "bin", "cargo");
const cargo = existsSync(cargoDefault) ? cargoDefault : "cargo";

/** Run the built binary directly, resolving stdout. The CLI prints its JSON
 * answer on stdout and its logs on stderr by contract, so only stdout parses
 * — stderr joins the failure message when the command exits non-zero. */
const runCli = (
  args: readonly string[],
  env: Record<string, string>
): string => {
  const proc = spawnSync(cliBin, args, {
    encoding: "utf-8",
    env: { ...process.env, ...env },
    killSignal: "SIGKILL",
    timeout: CHILD_PROC_TIMEOUT_MS,
  });

  if (proc.error) {
    throw proc.error;
  }

  if (proc.status !== 0) {
    throw new Error(
      `noite ${args.join(" ")} failed:\n${proc.stdout}${proc.stderr}`
    );
  }

  return proc.stdout;
};

interface V2Project {
  id: string;
  servingSha?: string;
  slug: string;
  status: string;
}

interface V2Attempt {
  id: string;
  sha: string;
  status: string;
}

/** Parse one CLI command's stdout: every `project` subcommand prints its
 * endpoint DTO as JSON. */
const parseCli = <T>(output: string): T =>
  // SAFETY: the CLI prints the endpoint's JSON DTO on stdout (or exits non-zero, which runCli rejects).
  JSON.parse(output) as T;

/** Every app this spec creates, dropped after the file. */
const createdApps: string[] = [];

test.afterAll(async ({ request }) => {
  for (const slug of createdApps.splice(0)) {
    // oxlint-disable-next-line eslint/no-await-in-loop -- one delete at a time; each purges a fleet on the runner
    await deleteApp(request, slug);
  }
});

test.beforeAll(() => {
  const proc = spawnSync(cargo, ["build", "--locked"], {
    cwd: cliDir,
    encoding: "utf-8",
    env: { ...process.env, CARGO_TARGET_DIR: nodePath.join(cliDir, "target") },
    killSignal: "SIGKILL",
    timeout: CHILD_PROC_TIMEOUT_MS,
  });

  if (proc.error) {
    throw proc.error;
  }

  expect(proc.status, proc.stdout + proc.stderr).toBe(0);
  expect(existsSync(cliBin)).toBe(true);
});

test("noite project drives the versioned API with the lane grant", async ({
  request,
}) => {
  createdApps.push(CLI_SLUG);
  const grant = grantToken();
  const runnerUrl = process.env.E2E_API_BASE ?? "http://localhost:8080";
  const cliEnv = { NOITE_GRANT: grant, NOITE_RUNNER_URL: runnerUrl };

  const { appId } = await createApp(request, {
    name: "CLI",
    slug: CLI_SLUG,
  });

  // Stock git pushes the sample; the CLI only ever reads and triggers.
  const sha = pushAppDir(grant, new URL("../test", import.meta.url), CLI_SLUG);
  const deploy = await waitForDeploy(request, appId, 8 * 60_000, sha);
  expect(deploy.status, deploy.log).toBe("success");

  // `project list` names the pushed app...
  const list = parseCli<{ projects: V2Project[] }>(
    runCli(["project", "list"], cliEnv)
  );

  expect(list.projects.map((project) => project.slug)).toContain(CLI_SLUG);

  // ...`project get` reports it running on the pushed SHA...
  const project = parseCli<V2Project>(
    runCli(["project", "get", appId], cliEnv)
  );

  expect(project.status).toBe("running");
  expect(project.servingSha).toBe(sha);

  // ...and `project deploy` names one attempt for the same SHA twice (the
  // idempotency key), which serves and carries its own run's build log.
  const key = `cli-e2e-${sha.slice(0, 12)}`;

  const first = parseCli<V2Attempt>(
    runCli(["project", "deploy", sha, appId, "--idempotency-key", key], cliEnv)
  );

  const second = parseCli<V2Attempt>(
    runCli(["project", "deploy", sha, appId, "--idempotency-key", key], cliEnv)
  );

  expect(second.id).toBe(first.id);

  // The trigger's own attempt id round-trips: status reads the attempt
  // itself, and once the driver claims it the log serves that run's own
  // linked row (a queued attempt reads empty). The v1 deploy id below
  // serves the v1 row instead (its own id, `success` vocabulary, full
  // log).
  const triggeredStatus = parseCli<V2Attempt>(
    runCli(["project", "deploy-status", first.id, appId], cliEnv)
  );

  expect(triggeredStatus.id).toBe(first.id);

  await expect
    .poll(
      () =>
        parseCli<{ log: string }>(
          runCli(["project", "deploy-log", first.id, appId], cliEnv)
        ).log.length,
      { timeout: 60_000 }
    )
    .toBeGreaterThan(0);

  await expect
    .poll(
      () =>
        parseCli<V2Attempt>(
          runCli(["project", "deploy-status", deploy.id, appId], cliEnv)
        ),
      { timeout: 8 * 60_000 }
    )
    .toMatchObject({ status: "success" });

  const log = parseCli<{ log: string }>(
    runCli(["project", "deploy-log", deploy.id, appId], cliEnv)
  );

  expect(log.log.length).toBeGreaterThan(0);

  // `project sync-status` reports the production pointers the deploy set.
  const sync = parseCli<{ projectId: string; servingSha?: string }>(
    runCli(["project", "sync-status", appId], cliEnv)
  );

  expect(sync.projectId).toBe(appId);
  expect(sync.servingSha).toBe(sha);

  // The deployed app serves reads through the edge.
  const body = await readSampleApp(request, CLI_SLUG);
  expect(Number.isInteger(body.n)).toBe(true);

  // The grant never travels in argv: it is env-only by construction, and
  // the CLI refuses to run without it.
  const denied = spawnSync(cliBin, ["project", "list"], {
    encoding: "utf-8",
    env: { ...process.env, NOITE_GRANT: "", NOITE_RUNNER_URL: runnerUrl },
    killSignal: "SIGKILL",
    timeout: CHILD_PROC_TIMEOUT_MS,
  });

  expect(denied.status).not.toBe(0);
});
