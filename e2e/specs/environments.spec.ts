import { cpSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import nodePath from "node:path";

import { expect, test } from "@playwright/test";
import type { APIRequestContext } from "@playwright/test";

import {
  E2E_EMAIL,
  E2E_NAME,
  createApp,
  deleteApp,
  execGit,
  grantToken,
  pushAppDir,
  runnerCall,
  waitForDeploy,
} from "./helpers";

// Preview environments, headless: create one from a branch, watch its own
// deploy history converge, set a variable on it, flip it public and serve
// its branch on its own host (`<label>.<slug>.<base>` through the edge).
// Then roll the environment back to its own earlier release and prove
// production's history never gained that row. No control UI anywhere.

const SLUG = "envs";

/** The sample app: both branches must really deploy, so the environment's
 * own deploy has something real to build. */
const SAMPLE = new URL("../test", import.meta.url);

const edgeBase = process.env.E2E_BASE_URL ?? "http://noite.localhost:8090";

interface EnvironmentRow {
  id: string;
  label: string;
  listenPort: number | null;
  public: boolean;
}

interface DeployRow {
  environmentId: string | null;
  id: string;
  sha: string | null;
  status: string;
}

/** Push `source` as a second branch of `slug` (main is pushed by
 * `pushAppDir`), so the app has a real ref that is not the default branch. */
const pushBranch = (grant: string, source: URL, slug: string): void => {
  const dir = mkdtempSync(nodePath.join(tmpdir(), `noite-${slug}-branch-`));

  try {
    cpSync(source, dir, { recursive: true });
    rmSync(nodePath.join(dir, ".git"), { force: true, recursive: true });

    const git = (args: string[]): string =>
      execGit(args, {
        cwd: dir,
        env: {
          GIT_AUTHOR_EMAIL: E2E_EMAIL,
          GIT_AUTHOR_NAME: E2E_NAME,
          GIT_COMMITTER_EMAIL: E2E_EMAIL,
          GIT_COMMITTER_NAME: E2E_NAME,
        },
      });

    git(["init", "-b", "main"]);
    git([
      "remote",
      "add",
      "origin",
      `http://git:${grant}@${(process.env.E2E_GIT_BASE ?? "http://localhost:8080/v1/git").replace(/^https?:\/\//u, "")}/${slug}`,
    ]);
    git(["add", "-A"]);
    git(["commit", "-m", `${slug} feature`]);
    git(["push", "origin", "main:refs/heads/feature"]);
  } finally {
    rmSync(dir, { force: true, recursive: true });
  }
};

const envDeploys = async (
  request: APIRequestContext,
  appId: string,
  envId: string
): Promise<DeployRow[]> => {
  const res = await runnerCall(
    request,
    `/v1/apps/${appId}/deploys?environmentId=${envId}`
  );

  expect(res.status).toBe(200);

  // SAFETY: the deploys endpoint answers a JSON array of deploy rows.
  return res.body as DeployRow[];
};

test(
  "a branch becomes an environment and serves its own host",
  { tag: "@fast" },
  async ({ request }) => {
    const grant = grantToken();

    const { appId } = await createApp(request, {
      name: "Environments",
      slug: SLUG,
    });

    try {
      pushAppDir(grant, SAMPLE, SLUG);
      pushBranch(grant, SAMPLE, SLUG);

      // --- create an environment from the branch --------------------------
      const created = await runnerCall(
        request,
        `/v1/apps/${appId}/environments`,
        { body: { branch: "feature", role: "push" }, method: "POST" }
      );

      expect(created.status, JSON.stringify(created.body)).toBe(200);

      const listed = await runnerCall(
        request,
        `/v1/apps/${appId}/environments?role=view`
      );

      expect(listed.status).toBe(200);

      // SAFETY: the environments endpoint answers a JSON array of rows.
      const env = (listed.body as EnvironmentRow[]).find(
        (row) => row.label === "feature"
      );

      expect(env).toBeDefined();
      const envId = env?.id ?? "";
      expect(envId).not.toBe("");

      // The create starts the environment's own deploy. `waitForDeploy`
      // reads production's history only, so poll the environment's own rows
      // instead of asserting once while its deploy is still in flight
      // (nightly 47652591430: production finished first, env row had not).
      const first = await waitForDeploy(request, appId, 8 * 60_000);
      expect(first.status, first.log).toBe("success");

      await expect
        .poll(
          async () => {
            const rows = await envDeploys(request, appId, envId);

            return rows.some((row) => row.status === "success" && !!row.sha);
          },
          { timeout: 8 * 60_000 }
        )
        .toBe(true);

      const firstRows = await envDeploys(request, appId, envId);

      // --- variables round-trip on the environment -------------------------
      const setVar = await runnerCall(
        request,
        `/v1/apps/${appId}/environments/${envId}/env`,
        {
          body: { name: "ENV_E2E", role: "push", value: "hello" },
          method: "POST",
        }
      );

      expect(setVar.status).toBe(200);

      const vars = await runnerCall(
        request,
        `/v1/apps/${appId}/environments/${envId}/env?role=view`
      );

      expect(vars.status).toBe(200);
      expect(JSON.stringify(vars.body)).toContain("ENV_E2E");

      // --- the environment serves its branch on its own host ---------------
      // Members-only by default, so flip it public (operator role) and read
      // it through the edge like any tenant hostname.
      const pubbed = await runnerCall(
        request,
        `/v1/apps/${appId}/environments/${envId}`,
        { body: { public: true, role: "admin" }, method: "PATCH" }
      );

      expect(pubbed.status).toBe(200);

      await expect
        .poll(
          async () => {
            const res = await request
              .get(`${edgeBase}/?read=1`, {
                headers: { host: `feature.${SLUG}.noite.localhost` },
                timeout: 60_000,
              })
              .catch(() => null);

            if (!res?.ok()) {
              return "";
            }

            // SAFETY: the sample counter answers { n } on ?read=1.
            const body = (await res.json()) as { n?: unknown };

            return Number.isInteger(body.n) ? "serving" : "";
          },
          { timeout: 180_000 }
        )
        .toBe("serving");

      // --- the environment rolls back to its own earlier release ------------
      // The environment's history is its own; a sha that succeeded there is
      // a valid target, and the rebuild stays in that environment
      // (production's history never gains this row).
      const successSha = firstRows.find(
        (row) => row.status === "success" && !!row.sha
      )?.sha;

      expect(successSha).toBeTruthy();

      const rolled = await runnerCall(request, `/v1/apps/${appId}/rollback`, {
        body: {
          environmentId: envId,
          role: "push",
          sha: successSha ?? "",
        },
        method: "POST",
      });

      expect(rolled.status).toBe(200);

      // SAFETY: the rollback endpoint answers `{ deployId }`.
      const rollbackId = (rolled.body as { deployId?: string }).deployId ?? "";
      expect(rollbackId).not.toBe("");

      await expect
        .poll(
          async () => {
            const rows = await envDeploys(request, appId, envId);

            return rows.find((row) => row.id === rollbackId)?.status ?? "";
          },
          { timeout: 8 * 60_000 }
        )
        .toBe("success");

      // Production never saw this row: the rollback rebuilt the preview only.
      const prodRows = await runnerCall(request, `/v1/apps/${appId}/deploys`);
      expect(prodRows.status).toBe(200);
      // SAFETY: the deploys endpoint answers a JSON array of deploy rows.
      expect(
        (prodRows.body as { id: string }[]).some((row) => row.id === rollbackId)
      ).toBe(false);
    } finally {
      await deleteApp(request, SLUG);
    }
  }
);
