import { expect, test } from "@playwright/test";
import type { APIRequestContext } from "@playwright/test";

import {
  createApp,
  deleteApp,
  grantToken,
  pushAppDir,
  runnerApi,
} from "./helpers";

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
  parent: string,
  puts: { path: string; content: string }[]
): Promise<DraftCommit> => {
  const res = await request.post(`${apiBase}/v2/projects/${appId}/commits`, {
    data: {
      author: { email: "e2e@noite.local", name: "E2E" },
      draft,
      message: `build check ${draft}`,
      mode: "draft",
      parent,
      puts,
    },
    headers: auth(),
  });

  expect(res.status(), await res.text()).toBe(201);

  return (await res.json()) as DraftCommit;
};

const startBuild = async (
  request: APIRequestContext,
  appId: string,
  ref: string,
  key: string
): Promise<{ status: number; build: Build }> => {
  const res = await request.post(`${apiBase}/v2/projects/${appId}/builds`, {
    data: { idempotencyKey: key, ref },
    headers: auth(),
  });
  const text = await res.text();

  expect([200, 202], text).toContain(res.status());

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
          `${apiBase}/v2/projects/${appId}/builds/${id}`,
          { headers: auth() }
        );

        if (!res.ok()) {
          return `http-${res.status()}`;
        }

        latest = (await res.json()) as Build;

        return latest.status;
      },
      { timeout: 8 * 60_000 }
    )
    .toMatch(/^(success|failed|stale)$/u);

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
    `${apiBase}/v2/projects/${appId}/builds/${id}/log?offset=0`,
    { headers: auth() }
  );

  expect(res.ok(), await res.text()).toBe(true);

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
      // A real tree on main: the check builds the same language/toolchain a
      // deploy would.
      const mainSha = pushAppDir(
        grantToken(),
        new URL("../test", import.meta.url),
        slug
      );

      // Success: an extra file over main's tree still produces a deploy root.
      const okDraft = await commitDraft(request, appId, "bc-ok", mainSha, [
        { content: "build check\n", path: "build-check.txt" },
      ]);
      const accepted = await startBuild(
        request,
        appId,
        okDraft.ref,
        "bc-ok-1"
      );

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
      expect(okLog.log).toContain("▸ build");

      // Failure: a package build script that exits non-zero.
      const badDraft = await commitDraft(request, appId, "bc-bad", mainSha, [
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
        { content: "export default { fetch: () => new Response('x') };\n", path: "index.js" },
      ]);
      const failedAdmission = await startBuild(
        request,
        appId,
        badDraft.ref,
        "bc-bad-1"
      );
      const bad = await waitForBuild(
        request,
        appId,
        failedAdmission.build.id
      );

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
      const v2 = (await (
        await request.get(`${apiBase}/v2/projects/${appId}`, {
          headers: auth(),
        })
      ).json()) as V2Project;

      expect(v2.servingSha ?? null).toBeNull();
      expect(app.status).not.toBe("running");
      expect(deploys).toHaveLength(0);
    } finally {
      await deleteApp(request, slug);
    }
  }
);
