import { expect, test } from "@playwright/test";
import type { APIRequestContext } from "@playwright/test";

import { createApp, deleteApp, grantToken, runnerApi } from "./helpers";

// Non-serving build checks (stack spec §4.6): a caller builds a named draft
// without deploying it. The lane proves the two outcomes the contract sells —
// a clean tree succeeds and a broken build fails — and that neither creates a
// host, a fleet, an environment, a deploy row or a serving SHA. Runs on the
// hosted tenancy lane (`@isolation`), where the per-project uid drop and the
// capped build cgroup are real.
const apiBase = process.env.E2E_API_BASE ?? "http://localhost:8080";

interface DraftCommit {
  sha: string;
  ref: string;
}

interface Build {
  id: string;
  projectId: string;
  ref: string;
  sha: string;
  status: "queued" | "running" | "success" | "failed" | "stale";
  error?: string;
  logTruncated: boolean;
}

interface BuildLog {
  buildId: string;
  status: string;
  log: string;
  offset: number;
  nextOffset: number;
  eof: boolean;
}

interface V2Project {
  id: string;
  status: string;
  desiredState: string;
  servingSha?: string;
}

interface RunnerApp {
  status: string;
}

const auth = () => ({ authorization: `Bearer ${grantToken()}` });

const commitDraft = async (
  request: APIRequestContext,
  appId: string,
  draft: string,
  parent: string | null,
  puts: { path: string; content: string }[]
): Promise<DraftCommit> => {
  const res = await request.post(
    `${apiBase}/api/v1/projects/${appId}/commits`,
    {
      data: {
        author: { email: "e2e@noite.local", name: "E2E" },
        draft,
        message: `build check ${draft}`,
        mode: "draft",
        parent,
        puts,
      },
      headers: auth(),
    }
  );

  expect(res.status(), await res.text()).toBe(201);

  // SAFETY: the commits route answers the CommitCreated DTO (raw JSON).
  return (await res.json()) as DraftCommit;
};

const startBuild = async (
  request: APIRequestContext,
  appId: string,
  ref: string,
  key: string
): Promise<{ status: number; build: Build }> => {
  const res = await request.post(`${apiBase}/api/v1/projects/${appId}/builds`, {
    data: { idempotencyKey: key, ref },
    headers: auth(),
  });

  const text = await res.text();

  expect([200, 202], text).toContain(res.status());

  // SAFETY: 200/202 bodies are the Build DTO (raw JSON), asserted above.
  return { build: JSON.parse(text) as Build, status: res.status() };
};

const waitForBuild = async (
  request: APIRequestContext,
  appId: string,
  id: string
): Promise<Build> => {
  let latest: Build | undefined;

  await expect
    .poll(
      async () => {
        const res = await request.get(
          `${apiBase}/api/v1/projects/${appId}/builds/${id}`,
          { headers: auth() }
        );

        if (!res.ok()) {
          return `http-${res.status()}`;
        }

        // SAFETY: the status route answers the Build DTO (raw JSON).
        latest = (await res.json()) as Build;

        return latest.status;
      },
      { timeout: 8 * 60_000 }
    )
    .toMatch(/^(?:success|failed|stale)$/u);

  if (!latest) {
    throw new Error("build never answered");
  }

  return latest;
};

const buildLog = async (
  request: APIRequestContext,
  appId: string,
  id: string
): Promise<BuildLog> => {
  const res = await request.get(
    `${apiBase}/api/v1/projects/${appId}/builds/${id}/log?offset=0`,
    { headers: auth() }
  );

  expect(res.ok(), await res.text()).toBe(true);

  // SAFETY: the log route answers the BuildLog DTO (raw JSON).
  return (await res.json()) as BuildLog;
};

test(
  "draft build checks succeed and fail without creating a host",
  { tag: "@isolation" },
  async ({ request }) => {
    const slug = "e2e-build-check";

    const { appId } = await createApp(request, {
      name: "Build Check",
      slug,
    });

    try {
      // The draft starts from a root commit, so nothing was ever pushed to
      // main: the app has no deploy history, host or fleet at any point. The
      // check proves the same install → build → deploy-root path a deploy
      // would run.
      const worker =
        "export default { async fetch() { return new Response('ok'); } };\n";

      const wrangler = JSON.stringify(
        { compatibility_date: "2026-01-01", main: "index.js", name: "bc" },
        null,
        2
      );

      const okDraft = await commitDraft(request, appId, "bc-ok", null, [
        { content: worker, path: "index.js" },
        {
          content: JSON.stringify(
            { name: "bc", private: true, type: "module" },
            null,
            2
          ),
          path: "package.json",
        },
        { content: wrangler, path: "wrangler.json" },
      ]);

      const accepted = await startBuild(request, appId, okDraft.ref, "bc-ok-1");

      expect(accepted.status).toBe(202);
      expect(accepted.build.sha).toBe(okDraft.sha);
      expect(accepted.build.status).toBe("queued");

      // Idempotent replay returns the same attempt.
      const replay = await startBuild(request, appId, okDraft.ref, "bc-ok-1");

      expect(replay.status).toBe(200);
      expect(replay.build.id).toBe(accepted.build.id);

      const ok = await waitForBuild(request, appId, accepted.build.id);

      expect(ok.status, ok.error).toBe("success");
      expect(ok.sha).toBe(okDraft.sha);

      const okLog = await buildLog(request, appId, accepted.build.id);

      expect(okLog.eof).toBe(true);
      expect(okLog.log).toContain("▸ source");

      // Failure: a package build script that exits non-zero.
      const badDraft = await commitDraft(request, appId, "bc-bad", null, [
        {
          content: JSON.stringify(
            {
              name: "broken",
              private: true,
              scripts: { build: "exit 7" },
              type: "module",
            },
            null,
            2
          ),
          path: "package.json",
        },
        { content: worker, path: "index.js" },
      ]);

      const failedAdmission = await startBuild(
        request,
        appId,
        badDraft.ref,
        "bc-bad-1"
      );

      const bad = await waitForBuild(request, appId, failedAdmission.build.id);

      expect(bad.status).toBe("failed");
      expect(bad.error ?? "").not.toBe("");

      const badLog = await buildLog(request, appId, failedAdmission.build.id);

      expect(badLog.log).toContain("ERROR:");

      // Neither check deployed anything: the project never served, no
      // deployment exists, and the app is not running a fleet.
      const app = await runnerApi<RunnerApp>(request, `/v1/apps/${appId}`);

      const deploys = await runnerApi<unknown[]>(
        request,
        `/v1/apps/${appId}/deploys`
      );

      const projectRes = await request.get(
        `${apiBase}/api/v1/projects/${appId}`,
        {
          headers: auth(),
        }
      );

      // SAFETY: the project read answers the Project DTO (raw JSON).
      const v2 = (await projectRes.json()) as V2Project;

      expect(v2.servingSha ?? null).toBeNull();
      expect(app.status).not.toBe("running");
      expect(deploys).toHaveLength(0);
    } finally {
      await deleteApp(request, slug);
    }
  }
);
