// Contract pin: the hand-maintained `v2.ts` types must match the committed
// OpenAPI snapshot (`apps/runner/openapi/v2.json`, dumped by the runner's
// `openapi_snapshot` test from the exact document served at
// `GET /v2/openapi.json`). Every route this dashboard calls must exist with
// the right method, and every schema field it reads must exist on the
// snapshot schema. After a runner change, regenerate the snapshot
// (`cargo test --locked openapi_snapshot` in apps/runner) and update
// `v2.ts` to match — this test fails otherwise.

import { describe, expect, test } from "bun:test";

const snapshotUrl = new URL("../../../runner/openapi/v2.json", import.meta.url);
const snapshot = (await Bun.file(snapshotUrl).json()) as {
  paths: Record<string, Record<string, { security?: Array<Record<string, string[]>> }>>;
  components: {
    schemas: Record<string, { properties?: Record<string, unknown>; required?: string[] }>;
  };
};

function pathItem(path: string): Record<string, { security?: Array<Record<string, string[]>> }> {
  const item = snapshot.paths[path];
  if (item === undefined) {
    throw new Error(`OpenAPI snapshot is missing route ${path}`);
  }
  return item;
}

function schemaProperties(name: string): Record<string, unknown> {
  const schema = snapshot.components.schemas[name];
  if (schema === undefined) {
    throw new Error(`OpenAPI snapshot is missing schema ${name}`);
  }
  return schema.properties ?? {};
}

function expectMethod(path: string, method: "get" | "post"): void {
  expect(pathItem(path)[method], `${method.toUpperCase()} ${path}`).toBeDefined();
}

function expectFields(schema: string, fields: readonly string[]): void {
  const properties = schemaProperties(schema);
  for (const field of fields) {
    expect(properties[field] !== undefined, `${schema}.${field}`).toBe(true);
  }
}

describe("routes the dashboard calls", () => {
  test("pairing: public token, authenticated revoke", () => {
    // The public token endpoint carries an empty requirement (`[{}]`);
    // every other route names the `grant` scheme.
    expect(pathItem("/v2/pairing/token").post?.security).toEqual([{}]);
    expect(pathItem("/v2/pairing/revoke").post?.security).toEqual([{ grant: [] }]);
  });

  test("projects, sync status, and production deploys", () => {
    for (const path of [
      "/v2/projects",
      "/v2/projects/{project_id}",
      "/v2/projects/{project_id}/sync-status",
      "/v2/projects/{project_id}/deployments/{deployment_id}",
      "/v2/projects/{project_id}/deployments/{deployment_id}/log",
    ]) {
      expectMethod(path, "get");
    }
  });

  test("streams the dashboard follows", () => {
    for (const path of [
      "/v2/events/stream",
      "/v2/projects/{project_id}/logs/stream",
      "/v2/projects/{project_id}/deployments/{deployment_id}/stream",
    ]) {
      expectMethod(path, "get");
    }
  });

  test("Replay reads and lifecycle", () => {
    expectMethod("/v2/replays", "post");
    for (const path of [
      "/v2/replays/{replay_id}",
      "/v2/replays/{replay_id}/diff",
      "/v2/replays/{replay_id}/display",
      "/v2/projects/{project_id}/d1/schema",
    ]) {
      expectMethod(path, "get");
    }
    expectMethod("/v2/replays/{replay_id}/cancel", "post");
  });

  test("CI runs", () => {
    for (const path of [
      "/v2/projects/{project_id}/ci/runs",
      "/v2/projects/{project_id}/ci/runs/{run_id}",
      "/v2/projects/{project_id}/ci/runs/{run_id}/log",
    ]) {
      expectMethod(path, "get");
    }
    expectMethod("/v2/projects/{project_id}/ci/runs/{run_id}/rerun", "post");
    expectMethod("/v2/projects/{project_id}/ci/runs/{run_id}/cancel", "post");
  });
});

describe("schemas the dashboard reads", () => {
  test("project and deploy DTOs", () => {
    expectFields("Project", ["id", "slug", "status", "desiredState", "servingSha", "createdAt"]);
    expectFields("ProjectPage", ["projects", "nextCursor"]);
    expectFields("TargetAttempt", ["id", "projectId", "sha", "status", "sourceRef", "generation"]);
    expectFields("DeploymentLog", ["projectId", "deploymentId", "status", "log"]);
    expectFields("ProjectSyncStatus", ["projectId", "mirrorLagS", "pendingDeliveries"]);
  });

  test("pairing DTOs (snake_case on the wire)", () => {
    expectFields("TokenResponse", ["access_token", "scope", "grant_id", "principal_id"]);
    expectFields("OAuthError", ["error", "error_description"]);
  });

  test("Replay and CI DTOs", () => {
    expectFields("RunSummary", ["replayId", "status", "baseSha", "headSha"]);
    expectFields("DiffView", ["replayId", "verdict", "matched", "stepDiffs", "tableDiffs"]);
    expectFields("ReplayDisplay", ["replayId", "status", "mode"]);
    expectFields("SchemaDump", ["projectId", "database", "tables", "schema"]);
    expectFields("WorkflowRunView", ["runId", "projectId", "sha", "status", "trigger"]);
    expectFields("WorkflowRunPage", ["runs", "nextCursor"]);
    expectFields("RunLogView", ["runId", "status", "log"]);
  });
});
