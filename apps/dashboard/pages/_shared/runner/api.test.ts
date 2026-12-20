// Contract pin: the hand-maintained `api.ts` types must match the committed
// OpenAPI snapshot (`apps/runner/openapi/v1.json`, dumped by the runner's
// `openapi_snapshot` test from the exact document served at
// `GET /api/v1/openapi.json`). Every route this dashboard calls must exist with
// the right method, and every schema field it reads must exist on the
// snapshot schema. After a runner change, regenerate the snapshot
// (`cargo test --locked openapi_snapshot` in apps/runner) and update
// `api.ts` to match — this test fails otherwise.

import { readFileSync } from "node:fs";
import path from "node:path";
import { describe, expect, test } from "vite-plus/test";

const snapshotPath = path.resolve(import.meta.dirname, "../../../../runner/openapi/v1.json");
const snapshot = JSON.parse(readFileSync(snapshotPath, "utf-8")) as {
  paths: Record<string, Record<string, PathOperation>>;
  components: {
    schemas: Record<
      string,
      { properties?: Record<string, unknown>; required?: string[]; enum?: string[] }
    >;
  };
};

interface PathOperation {
  security?: Array<Record<string, string[]>>;
  parameters?: Array<{ name: string; in: string }>;
}

function pathItem(path: string): Record<string, PathOperation> {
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

function expectMethod(path: string, method: "get" | "post" | "patch" | "put" | "delete"): void {
  expect(pathItem(path)[method], `${method.toUpperCase()} ${path}`).toBeDefined();
}

/** The dashboard builds these as `?name=` pairs: a runner that reads them
 * from the path would never see them. */
function expectQueryParams(path: string, method: string, names: readonly string[]): void {
  const params = pathItem(path)[method]?.parameters ?? [];
  for (const name of names) {
    const param = params.find((entry) => entry.name === name);
    expect(param, `${method.toUpperCase()} ${path} ?${name}`).toBeDefined();
    expect(param?.in).toBe("query");
  }
}

function expectFields(schema: string, fields: readonly string[]): void {
  const properties = schemaProperties(schema);
  for (const field of fields) {
    expect(properties[field] !== undefined, `${schema}.${field}`).toBe(true);
  }
}

function expectEnum(schema: string, values: readonly string[]): void {
  const entry = snapshot.components.schemas[schema];
  if (entry === undefined) {
    throw new Error(`OpenAPI snapshot is missing schema ${schema}`);
  }
  expect(entry.enum).toEqual([...values]);
}
describe("routes the dashboard calls", () => {
  test("pairing: public token, authenticated revoke", () => {
    // The public token endpoint carries an empty requirement (`[{}]`);
    // every other route names the `grant` scheme.
    expect(pathItem("/api/v1/pairing/token").post?.security).toEqual([{}]);
    expect(pathItem("/api/v1/pairing/revoke").post?.security).toEqual([{ grant: [] }]);
  });

  test("invites: mint, list, revoke (instance:admin)", () => {
    expectMethod("/api/v1/invites", "post");
    expectMethod("/api/v1/invites", "get");
    expectMethod("/api/v1/invites/{id}", "delete");
  });

  test("workload trust: register, list, remove (instance:admin)", () => {
    expectMethod("/api/v1/workload-trust", "post");
    expectMethod("/api/v1/workload-trust", "get");
    expectMethod("/api/v1/workload-trust/{id}", "delete");
  });

  test("projects, sync status, and production deploys", () => {
    for (const path of [
      "/api/v1/projects",
      "/api/v1/projects/{project_id}",
      "/api/v1/projects/{project_id}/sync-status",
      "/api/v1/projects/{project_id}/deployments/{deployment_id}",
      "/api/v1/projects/{project_id}/deployments/{deployment_id}/log",
    ]) {
      expectMethod(path, "get");
    }
  });

  test("streams the dashboard follows", () => {
    for (const path of [
      "/api/v1/events/stream",
      "/api/v1/projects/{project_id}/logs/stream",
      "/api/v1/projects/{project_id}/deployments/{deployment_id}/stream",
    ]) {
      expectMethod(path, "get");
    }
  });

  test("Replay reads and lifecycle", () => {
    expectMethod("/api/v1/replays", "post");
    for (const path of [
      "/api/v1/replays/{replay_id}",
      "/api/v1/replays/{replay_id}/diff",
      "/api/v1/replays/{replay_id}/display",
      "/api/v1/projects/{project_id}/d1/schema",
    ]) {
      expectMethod(path, "get");
    }
    expectMethod("/api/v1/replays/{replay_id}/cancel", "post");
  });

  test("CI runs", () => {
    for (const path of [
      "/api/v1/projects/{project_id}/ci/runs",
      "/api/v1/projects/{project_id}/ci/runs/{run_id}",
      "/api/v1/projects/{project_id}/ci/runs/{run_id}/log",
    ]) {
      expectMethod(path, "get");
    }
    expectMethod("/api/v1/projects/{project_id}/ci/runs/{run_id}/rerun", "post");
    expectMethod("/api/v1/projects/{project_id}/ci/runs/{run_id}/cancel", "post");
  });

  test("ops history: deployments, targets, metrics, logs", () => {
    for (const path of [
      "/api/v1/projects/{project_id}/deployments",
      "/api/v1/projects/{project_id}/targets",
      "/api/v1/projects/{project_id}/metrics",
      "/api/v1/projects/{project_id}/metrics/breakdown",
      "/api/v1/projects/{project_id}/metrics/version",
      "/api/v1/projects/{project_id}/logs",
    ]) {
      expectMethod(path, "get");
    }
  });

  test("ops errors: list, detail, triage", () => {
    expectMethod("/api/v1/projects/{project_id}/errors", "get");
    expectMethod("/api/v1/projects/{project_id}/errors/{fingerprint}", "get");
    expectMethod("/api/v1/projects/{project_id}/errors/{fingerprint}", "patch");
  });

  test("ops env: masked list, set, delete", () => {
    expectMethod("/api/v1/projects/{project_id}/env", "get");
    expectMethod("/api/v1/projects/{project_id}/env", "post");
    expectMethod("/api/v1/projects/{project_id}/env/{name}", "delete");
  });

  test("ops settings: identity, domains, limits", () => {
    expectMethod("/api/v1/projects/{project_id}/settings", "get");
    expectMethod("/api/v1/projects/{project_id}/settings", "patch");
    expectMethod("/api/v1/projects/{project_id}/domains", "get");
    expectMethod("/api/v1/projects/{project_id}/domains", "post");
    expectMethod("/api/v1/projects/{project_id}/domains/verify", "post");
    expectMethod("/api/v1/projects/{project_id}/domains/{hostname}", "delete");
    expectMethod("/api/v1/projects/{project_id}/limits", "get");
    expectMethod("/api/v1/projects/{project_id}/limits", "put");
  });

  test("data D1: databases, tables, schema, rows, writes, query", () => {
    expectMethod("/api/v1/projects/{project_id}/data/d1", "get");
    expectMethod("/api/v1/projects/{project_id}/data/d1/{database}/tables", "get");
    expectMethod("/api/v1/projects/{project_id}/data/d1/{database}/tables/{table}/schema", "get");
    expectMethod("/api/v1/projects/{project_id}/data/d1/{database}/tables/{table}/rows", "post");
    expectMethod("/api/v1/projects/{project_id}/data/d1/{database}/write", "post");
    expectMethod("/api/v1/projects/{project_id}/data/d1/{database}/delete-rows", "post");
    expectMethod("/api/v1/projects/{project_id}/data/d1/{database}/query", "post");
    expectQueryParams("/api/v1/projects/{project_id}/data/d1", "get", ["target"]);
  });

  test("data DO: classes and read-only inspection", () => {
    expectMethod("/api/v1/projects/{project_id}/data/do", "get");
    expectMethod("/api/v1/projects/{project_id}/data/do/{class}", "get");
    expectQueryParams("/api/v1/projects/{project_id}/data/do", "get", ["target"]);
    expectQueryParams("/api/v1/projects/{project_id}/data/do/{class}", "get", ["target"]);
  });

  test("data R2: buckets, listing, preview, download, upload, deletes", () => {
    expectMethod("/api/v1/projects/{project_id}/data/r2", "get");
    expectMethod("/api/v1/projects/{project_id}/data/r2/{bucket}", "get");
    expectMethod("/api/v1/projects/{project_id}/data/r2/{bucket}/object", "get");
    expectMethod("/api/v1/projects/{project_id}/data/r2/{bucket}/object", "put");
    expectMethod("/api/v1/projects/{project_id}/data/r2/{bucket}/object", "delete");
    expectMethod("/api/v1/projects/{project_id}/data/r2/{bucket}/object/raw", "get");
    expectMethod("/api/v1/projects/{project_id}/data/r2/{bucket}/delete", "post");
    expectQueryParams("/api/v1/projects/{project_id}/data/r2/{bucket}", "get", [
      "prefix",
      "cursor",
      "limit",
      "target",
    ]);
    expectQueryParams("/api/v1/projects/{project_id}/data/r2/{bucket}/object", "get", [
      "key",
      "target",
    ]);
    expectQueryParams("/api/v1/projects/{project_id}/data/r2/{bucket}/object/raw", "get", [
      "key",
      "target",
    ]);
  });
});

describe("schemas the dashboard reads", () => {
  test("project and deploy DTOs", () => {
    expectFields("Project", ["id", "slug", "status", "desiredState", "servingSha", "createdAt"]);
    expectFields("ProjectPage", ["projects", "nextCursor"]);
    expectFields("TargetAttempt", [
      "id",
      "projectId",
      "sha",
      "status",
      "sourceRef",
      "generation",
      "workloadIdentity",
    ]);
    expectFields("WorkloadIdentity", ["issuer", "federatedIssuer", "subject"]);
    expectFields("WorkloadPolicyRequest", ["project_id", "scopes"]);
    expectFields("WorkloadPolicyResponse", [
      "id",
      "principal_id",
      "project_id",
      "scopes",
      "created_at",
    ]);
    expectFields("DeploymentLog", ["projectId", "deploymentId", "status", "log"]);
    expectFields("ProjectSyncStatus", ["projectId", "mirrorLagS", "pendingDeliveries"]);
  });

  test("pairing DTOs (snake_case on the wire)", () => {
    expectFields("TokenResponse", ["access_token", "scope", "grant_id", "principal_id"]);
    expectFields("OAuthError", ["error", "error_description"]);
  });

  test("OAuth token and invite DTOs", () => {
    expectFields("TokenOk", ["access_token", "token_type", "expires_in", "scope"]);
    expectFields("InviteRequest", ["scopes", "resource"]);
    expectFields("InviteResponse", ["id", "invite_path", "invite_url", "expires_at"]);
    expectFields("InviteSummary", [
      "id",
      "label",
      "scopes",
      "resource",
      "created_at",
      "expires_at",
      "consumed_at",
    ]);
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

  test("ops deploy history and targets", () => {
    expectFields("DeploymentPage", ["deployments", "nextCursor"]);
    expectFields("TargetSummary", [
      "id",
      "projectId",
      "kind",
      "sourceRef",
      "currentGeneration",
      "createdAt",
    ]);
  });

  test("ops env and settings", () => {
    expectFields("EnvVarView", ["name", "value", "secret", "updatedAt"]);
    expectFields("SetEnvBody", ["name", "value"]);
    expectFields("ProjectSettings", ["project", "domains", "limits"]);
    expectFields("SettingsDomain", [
      "hostname",
      "status",
      "verificationToken",
      "verifiedAt",
      "challengeName",
      "cnameTarget",
    ]);
    expectFields("SettingsLimits", [
      "clientRpm",
      "appRpm",
      "memoryMb",
      "cpuMaxPercent",
      "pidsMax",
      "sleepAfterS",
      "monthlyCap",
      "indexPolicy",
      "logRetentionDays",
      "backupsKeep",
    ]);
    expectFields("TriageErrorBody", ["status"]);
    expectFields("AddDomainBody", ["hostname"]);
    expectFields("VerifyDomainBody", ["hostname"]);
    expectFields("PutLimitsBody", [
      "clientRpm",
      "appRpm",
      "memoryMb",
      "cpuMaxPercent",
      "pidsMax",
      "sleepAfterS",
      "monthlyCap",
      "indexPolicy",
      "logRetentionDays",
      "backupsKeep",
    ]);
  });

  test("data D1 DTOs", () => {
    expectFields("D1Databases", ["databases"]);
    expectFields("D1Tables", ["databaseId", "tables"]);
    expectFields("D1TableInfo", ["name", "rowCount"]);
    expectFields("D1TableSchemaRaw", ["table", "columns", "foreignKeys", "indexes", "sql"]);
    expectFields("D1Column", ["name", "type", "notNull", "pk", "defaultValue"]);
    expectFields("D1ForeignKey", ["from", "table", "to"]);
    expectFields("D1Index", ["name", "unique", "columns"]);
    expectFields("D1Rows", ["table", "columns", "rows", "total", "page", "pageSize"]);
    expectFields("D1RowsBody", ["page", "pageSize", "sort", "filters", "search"]);
    expectFields("D1Filter", ["column", "op", "value"]);
    expectFields("D1Sort", ["column", "desc"]);
    expectFields("D1WriteBody", ["op", "table", "key", "values"]);
    expectFields("D1DeleteRowsBody", ["table", "keys"]);
    expectEnum("D1WriteOp", ["insert", "update", "delete"]);
    expectFields("MutationResult", ["ok", "deleted"]);
    expectFields("DataError", ["code", "message"]);
  });

  test("data DO and R2 DTOs", () => {
    expectFields("DoClasses", ["classes"]);
    expectFields("DoInspect", ["className", "instances", "truncated"]);
    expectFields("DoInstance", ["id", "scope", "preview"]);
    expectFields("R2Buckets", ["buckets"]);
    expectFields("R2Preview", [
      "appId",
      "appSlug",
      "bucket",
      "prefix",
      "folders",
      "objects",
      "nextCursor",
    ]);
    expectFields("R2Folder", ["name", "prefix"]);
    expectFields("R2Object", ["key", "name", "size", "lastModified", "contentType", "etag"]);
    expectFields("R2File", ["key", "size", "truncated", "contentType", "text"]);
    expectFields("R2DeleteManyBody", ["keys"]);
    expectFields("UploadResult", ["ok", "key", "bytes"]);
  });
});
