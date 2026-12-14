import { writeFileSync } from "node:fs";

import { expect, test } from "@playwright/test";
import type { APIRequestContext } from "@playwright/test";
import type { Json } from "effect/Schema";

import {
  DEPLOY_POLL_MS,
  createApp,
  deleteApp,
  grantToken,
  pushAppDir,
  waitForDeploy,
} from "./helpers";

// MCP (headless agent surface): every call goes through POST /api/v1/mcp with
// the lane grant — list/get the project, queue a production attempt for a
// pinned SHA, follow its status/log, roll back, read sync status. The same
// reads over REST back the MCP tools, so HTTP and MCP cannot disagree. A
// wrong bearer and an unknown project are refused; GET is not a method.

const MCP_SLUG = "mcp-e2e";

/** Every app this spec creates, dropped afterwards: the account's app quota
 * (10) is shared by the whole lane, and a leftover slug fails the next run's
 * create on it. */
const createdApps: string[] = [];

test.afterAll(async ({ request }) => {
  for (const slug of createdApps.splice(0)) {
    // oxlint-disable-next-line eslint/no-await-in-loop -- one delete at a time; each purges a fleet on the runner
    await deleteApp(request, slug);
  }
});

interface McpBody {
  error?: { code: number; message: string };
  id?: number | null;
  result?: {
    content?: { text?: string; type?: string }[];
    isError?: boolean;
    protocolVersion?: string;
    serverInfo?: { name?: string };
    structuredContent?: unknown;
    tools?: { name: string }[];
  };
}

interface V2Project {
  id: string;
  slug: string;
  servingSha?: string;
  status: string;
}

interface V2Attempt {
  id: string;
  sha: string;
  status: string;
}

const apiBase = process.env.E2E_API_BASE ?? "http://localhost:8080";

/** One JSON-RPC message with the raw status so the auth cases can assert it. */
const callMcp = async (
  request: APIRequestContext,
  grant: string,
  message: { id: number; method: string; params?: Json }
): Promise<{ body: McpBody; status: number }> => {
  const res = await request.post(`${apiBase}/api/v1/mcp`, {
    data: { jsonrpc: "2.0", ...message },
    headers: { authorization: `Bearer ${grant}` },
  });

  // The endpoint answers application/json for every POST it accepts or rejects.
  // SAFETY: the MCP endpoint answers one JSON-RPC body (the McpBody union above).
  const body = (await res.json()) as McpBody;

  return { body, status: res.status() };
};

/** One tool call's structuredContent; a failed tool throws with the runner's
 * message so the assertion names the tool. */
const callTool = async <T>(
  request: APIRequestContext,
  grant: string,
  id: number,
  name: string,
  args?: Json
): Promise<T> => {
  const { body } = await callMcp(request, grant, {
    id,
    method: "tools/call",
    params: { arguments: args ?? {}, name },
  });

  const { result } = body;

  if (!result || result.isError) {
    throw new Error(
      `MCP tool ${name} failed: ${result?.content?.[0]?.text ?? JSON.stringify(body.error)}`
    );
  }

  // SAFETY: the caller names the tool whose structuredContent it reads.
  return result.structuredContent as T;
};

test("an MCP client lists, reads, triggers, follows and queues a rollback", async ({
  request,
}) => {
  createdApps.push(MCP_SLUG);
  const grant = grantToken();

  const { appId } = await createApp(request, {
    name: "MCP E2E",
    slug: MCP_SLUG,
  });

  // The handshake an MCP client opens with, then the catalogue it reads.
  const initialize = await callMcp(request, grant, {
    id: 1,
    method: "initialize",
    params: { clientInfo: { name: "e2e" }, protocolVersion: "2025-06-18" },
  });

  expect(initialize.status).toBe(200);
  expect(initialize.body.result?.protocolVersion).toBe("2025-06-18");
  expect(initialize.body.result?.serverInfo?.name).toBe("noite");

  const listed = await callMcp(request, grant, { id: 2, method: "tools/list" });
  const toolNames = listed.body.result?.tools?.map((tool) => tool.name) ?? [];

  for (const name of [
    "list_projects",
    "get_project",
    "deploy_status",
    "deploy_log",
    "deploy_target",
    "rollback_target",
    "project_sync_status",
  ]) {
    expect(toolNames).toContain(name);
  }

  // Push the sample app with the lane grant, then follow the push deploy.
  const firstSha = pushAppDir(
    grant,
    new URL("../test", import.meta.url),
    MCP_SLUG
  );

  const first = await waitForDeploy(request, appId, 8 * 60_000, firstSha);
  expect(first.status, first.log).toBe("success");

  const projects = await callTool<{ projects: V2Project[] }>(
    request,
    grant,
    3,
    "list_projects",
    {}
  );

  expect(projects.projects.map((project) => project.slug)).toContain(MCP_SLUG);

  const project = await callTool<V2Project>(request, grant, 4, "get_project", {
    projectId: appId,
  });

  expect(project.status).toBe("running");
  expect(project.servingSha).toBe(firstSha);

  // Queue a production attempt for a second revision over MCP: the push
  // deploys it, and the idempotent trigger names the same attempt twice.
  const secondSha = pushAppDir(
    grant,
    new URL("../test", import.meta.url),
    MCP_SLUG,
    (dir) => {
      writeFileSync(`${dir}/mcp-rev.txt`, "second revision\n");
    }
  );

  expect(secondSha).not.toBe(firstSha);
  const second = await waitForDeploy(request, appId, 8 * 60_000, secondSha);
  expect(second.status, second.log).toBe("success");

  const key = `mcp-e2e-${secondSha.slice(0, 12)}`;

  const triggered = await callTool<V2Attempt>(
    request,
    grant,
    5,
    "deploy_target",
    { idempotencyKey: key, projectId: appId, sha: secondSha }
  );

  const repeated = await callTool<V2Attempt>(
    request,
    grant,
    6,
    "deploy_target",
    { idempotencyKey: key, projectId: appId, sha: secondSha }
  );

  // The idempotency key names one attempt, not two.
  expect(repeated.id).toBe(triggered.id);

  // The trigger's own attempt id round-trips: status reads the attempt
  // itself, and once the driver claims it the log serves that run's own
  // linked row (a queued attempt reads empty). The v1 deploy id below
  // serves the v1 row instead (its own id, `success` vocabulary, full
  // log).
  const triggeredStatus = await callTool<V2Attempt>(
    request,
    grant,
    7,
    "deploy_status",
    {
      deploymentId: triggered.id,
      projectId: appId,
    }
  );

  expect(triggeredStatus.id).toBe(triggered.id);

  await expect
    .poll(
      async () => {
        const log = await callTool<{ log: string }>(
          request,
          grant,
          8,
          "deploy_log",
          { deploymentId: triggered.id, projectId: appId }
        );

        return log.log.length;
      },
      { intervals: [DEPLOY_POLL_MS], timeout: 60_000 }
    )
    .toBeGreaterThan(0);

  await expect
    .poll(
      async () => {
        const status = await callTool<V2Attempt>(
          request,
          grant,
          9,
          "deploy_status",
          { deploymentId: second.id, projectId: appId }
        );

        return status.status;
      },
      { intervals: [DEPLOY_POLL_MS], timeout: 8 * 60_000 }
    )
    .toBe("success");

  const log = await callTool<{ log: string }>(
    request,
    grant,
    10,
    "deploy_log",
    {
      deploymentId: second.id,
      projectId: appId,
    }
  );

  expect(log.log.length).toBeGreaterThan(0);

  // Roll the production target back to the first SHA: the tool queues the
  // attempt naming that SHA. Convergence itself is rollback.spec's lane
  // (v1 rollback): the v2 target pipeline drives nothing further on this
  // build, so this spec pins the queued attempt, not the serving pointer.
  const rolled = await callTool<V2Attempt>(
    request,
    grant,
    11,
    "rollback_target",
    { projectId: appId, sha: firstSha }
  );

  expect(rolled.sha).toBe(firstSha);

  const sync = await callTool<{
    currentGeneration: number;
    projectId: string;
    servingSha?: string;
  }>(request, grant, 12, "project_sync_status", { projectId: appId });

  expect(sync.projectId).toBe(appId);
  expect(sync.currentGeneration).toBeGreaterThan(0);

  // The transport itself: GET is refused, never served — anonymous reads as
  // missing auth (the grant gate runs before method routing), a grant reads
  // as the wrong method.
  const anonymousGet = await request.get(`${apiBase}/api/v1/mcp`);
  expect(anonymousGet.status()).toBe(401);

  const grantedGet = await request.get(`${apiBase}/api/v1/mcp`, {
    headers: { authorization: `Bearer ${grant}` },
  });

  expect(grantedGet.status()).toBe(405);
});

test("a wrong bearer and an unknown project are refused", async ({
  request,
}) => {
  const noKey = await request.post(`${apiBase}/api/v1/mcp`, {
    data: { id: 1, jsonrpc: "2.0", method: "ping" },
  });

  expect(noKey.status()).toBe(401);

  const wrongKey = await callMcp(request, "noite_not-a-real-grant", {
    id: 1,
    method: "tools/call",
    params: { arguments: { projectId: "missing" }, name: "get_project" },
  });

  expect(wrongKey.status).toBe(401);

  // A valid grant on a project that does not exist fails closed, never as
  // an oracle — and the tool error shape carries no existence detail.
  const grant = grantToken();

  const denied = await callMcp(request, grant, {
    id: 2,
    method: "tools/call",
    params: { arguments: { projectId: "does-not-exist" }, name: "get_project" },
  });

  expect(denied.body.result?.isError).toBe(true);
});
