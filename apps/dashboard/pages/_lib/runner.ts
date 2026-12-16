// Same-origin runner client: every call goes through the console proxy at
// `/api/i/<instanceId>/...` with the console session cookie. The browser
// never sees runner tokens; the server refreshes and injects the bearer.
//
// Transport rules:
// - `consoleFetch` adds the CSRF header and sends same-origin credentials.
// - `redirect: "error"` so a request can never follow a redirect elsewhere.
// - runner errors are `{code, message}`; the proxy answers the same shape.
// - SSE streams pass through the proxy unbuffered and are parsed here with a
//   `fetch` reader (EventSource cannot send the CSRF header).
import { consoleFetch } from "./console.ts";
import { isFreshAuthRequired } from "./destructive-routes.ts";
import { withFreshAuth } from "./step-up.ts";
import type {
  AddDomainBody,
  AppMetric,
  CiRun,
  CiRunLog,
  CiRunPage,
  D1Databases,
  D1DeleteRowsBody,
  D1QueryBody,
  D1Rows,
  D1RowsBody,
  D1Tables,
  D1TableSchema,
  D1WriteBody,
  DeploymentLog,
  DeploymentPage,
  DoClasses,
  DoInspect,
  EnvVarView,
  ErrorIssueDetail,
  ErrorIssueList,
  InviteRequest,
  InviteResponse,
  InviteSummary,
  MetricsBreakdown,
  MetricsVersion,
  MutationResult,
  OAuthError,
  Project,
  ProjectPage,
  ProjectSettings,
  PatchSettingsBody,
  ProjectSyncStatus,
  PutLimitsBody,
  QueueCiRunBody,
  R2Buckets,
  R2DeleteManyBody,
  R2File,
  R2Preview,
  RawQueryResult,
  ReplayDiff,
  ReplayDisplay,
  ReplayRunSummary,
  RunnerErrorBody,
  SchemaDump,
  SetEnvBody,
  SettingsDomain,
  SettingsLimits,
  StartReplayBody,
  StartReplayResult,
  TargetAttempt,
  TargetSummary,
  TriageErrorBody,
  TriggerDeploymentBody,
  TriggerRollbackBody,
  UploadResult,
  VerifyDomainBody,
} from "./api.ts";

/** How long one API call may take. The runner bounds handling at 15 s. */
export const API_TIMEOUT_MS = 30_000;

/** Map an `/api/v1/...` path onto the same-origin proxy base `/api/i/<id>`. */
export function proxyUrl(proxyBase: string, path: string): string {
  const suffix = path.startsWith("/api/v1") ? path.slice("/api/v1".length) : path;
  const base = proxyBase.endsWith("/") ? proxyBase.slice(0, -1) : proxyBase;
  if (suffix === "") {
    return base;
  }
  return `${base}${suffix.startsWith("/") ? suffix : `/${suffix}`}`;
}

export class RunnerError extends Error {
  readonly code: string;
  readonly status: number;
  /** Milliseconds from the `Retry-After` response header, if the runner sent one. */
  readonly retryAfterMs: number | null;
  constructor(status: number, code: string, message: string, retryAfterMs: number | null = null) {
    super(message);
    this.name = "RunnerError";
    this.code = code;
    this.status = status;
    this.retryAfterMs = retryAfterMs;
  }
}

/** The runner sheds load with 503 + `Retry-After: <seconds>` (data
 * `transfer_busy`/`mutation_busy`); an HTTP date answers the same way. */
export function retryAfterMs(header: string | null): number | null {
  if (header === null || header.trim() === "") {
    return null;
  }
  const seconds = Number(header);
  if (Number.isFinite(seconds)) {
    return Math.max(0, Math.floor(seconds * 1000));
  }
  const at = Date.parse(header);
  if (!Number.isNaN(at)) {
    return Math.max(0, at - Date.now());
  }
  return null;
}

/** Map a failed runner response to a RunnerError (`{code,message}` or OAuth shape). */
export async function readError(res: Response): Promise<RunnerError> {
  const text = await res.text().catch(() => "");
  const retryMs = retryAfterMs(res.headers.get("retry-after"));
  try {
    const body = JSON.parse(text) as Partial<RunnerErrorBody & OAuthError>;
    if (typeof body.error === "string") {
      // OAuth shape (pairing endpoint): `invalid_grant` and friends.
      return new RunnerError(
        res.status,
        body.error,
        typeof body.error_description === "string" ? body.error_description : body.error,
        retryMs,
      );
    }
    if (typeof body.code === "string" && typeof body.message === "string") {
      return new RunnerError(res.status, body.code, body.message, retryMs);
    }
  } catch {
    // Falls through to the generic mapping below.
  }
  if (res.status === 404 && text.trim() === "") {
    // Some reads (table lists on missing databases) answer 404 with no
    // body: name it instead of surfacing a bare "Runner answered 404."
    return new RunnerError(
      res.status,
      "not_found",
      "Not found — a preview target with no deploy yet reads as not found.",
      retryMs,
    );
  }
  return new RunnerError(res.status, "http_error", `Runner answered ${res.status}.`, retryMs);
}

export interface CallOptions {
  method?: string;
  body?: unknown;
  signal?: AbortSignal;
  /** Per-call timeout when no `signal` is given (default API_TIMEOUT_MS). */
  timeoutMs?: number;
}

function proxyInstanceId(proxyBase: string): string | undefined {
  const match = /^\/api\/i\/([^/?#]+)/u.exec(proxyBase);
  if (match === null || match[1] === undefined) {
    return undefined;
  }
  try {
    return decodeURIComponent(match[1]);
  } catch {
    return undefined;
  }
}

/** JSON call through the console proxy. Routes on the fresh-auth list
 * (`destructive-routes.ts`) prompt for a passkey on `fresh_auth_required`
 * and retry once, so every page gets step-up without wiring it. */
export function callRunner<T>(
  proxyBase: string,
  path: string,
  options: CallOptions = {},
): Promise<T> {
  if (isFreshAuthRequired(options.method ?? "GET", path)) {
    return withFreshAuth(() => callOnce<T>(proxyBase, path, options), {
      instanceId: proxyInstanceId(proxyBase),
    });
  }
  return callOnce<T>(proxyBase, path, options);
}

async function callOnce<T>(proxyBase: string, path: string, options: CallOptions = {}): Promise<T> {
  const headers: Record<string, string> = {};
  if (options.body !== undefined) {
    headers["content-type"] = "application/json";
  }
  let res: Response;
  try {
    res = await consoleFetch(proxyUrl(proxyBase, path), {
      method: options.method ?? "GET",
      headers,
      body: options.body === undefined ? undefined : JSON.stringify(options.body),
      signal: options.signal ?? AbortSignal.timeout(options.timeoutMs ?? API_TIMEOUT_MS),
    });
  } catch (error) {
    if (options.signal?.aborted === true) {
      throw new RunnerError(0, "aborted", "Request cancelled.");
    }
    throw new RunnerError(
      0,
      "network_error",
      error instanceof Error
        ? `Cannot reach the runner: ${error.message}`
        : "Cannot reach the runner.",
    );
  }
  if (!res.ok) {
    throw await readError(res);
  }
  // 204 and empty bodies (deletes, revokes) resolve to undefined.
  const text = res.status === 204 ? "" : await res.text();
  if (text.trim() === "") {
    return undefined as T;
  }
  try {
    return JSON.parse(text) as T;
  } catch {
    throw new RunnerError(res.status, "bad_response", "Runner answered with invalid JSON.");
  }
}
// --- Invites (`instance:admin` only) ------------------------------------------

/** Mint an operator invite. The token-bearing URL is in the response once. */
export function createInvite(runnerUrl: string, body: InviteRequest): Promise<InviteResponse> {
  return callRunner<InviteResponse>(runnerUrl, "/api/v1/invites", { method: "POST", body });
}

/** List this runner's invites, newest first (digests only, never tokens). */
export function listInvites(runnerUrl: string): Promise<InviteSummary[]> {
  return callRunner<InviteSummary[]>(runnerUrl, "/api/v1/invites");
}

/** Revoke an invite before it is redeemed. */
export function revokeInvite(runnerUrl: string, id: string): Promise<{ revoked: boolean }> {
  return callRunner<{ revoked: boolean }>(runnerUrl, `/api/v1/invites/${encodeURIComponent(id)}`, {
    method: "DELETE",
  });
}

// --- Projects & production deploys -----------------------------------------

export function listProjects(
  runnerUrl: string,
  cursor?: string,
  limit?: number,
): Promise<ProjectPage> {
  const query = new URLSearchParams();
  if (cursor !== undefined && cursor !== "") {
    query.set("cursor", cursor);
  }
  if (limit !== undefined) {
    query.set("limit", String(limit));
  }
  const suffix = query.size === 0 ? "" : `?${query.toString()}`;
  return callRunner<ProjectPage>(runnerUrl, `/api/v1/projects${suffix}`);
}

export function getProject(runnerUrl: string, projectId: string): Promise<Project> {
  return callRunner<Project>(runnerUrl, `/api/v1/projects/${encodeURIComponent(projectId)}`);
}

export function getSyncStatus(runnerUrl: string, projectId: string): Promise<ProjectSyncStatus> {
  return callRunner<ProjectSyncStatus>(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/sync-status`,
  );
}

export function deploymentStatus(
  runnerUrl: string,
  projectId: string,
  deploymentId: string,
): Promise<TargetAttempt> {
  return callRunner<TargetAttempt>(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/deployments/${encodeURIComponent(deploymentId)}`,
  );
}

export function deploymentLog(
  runnerUrl: string,
  projectId: string,
  deploymentId: string,
): Promise<DeploymentLog> {
  return callRunner<DeploymentLog>(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/deployments/${encodeURIComponent(deploymentId)}/log`,
  );
}

const SHA_RE = /^[0-9a-f]{40}$/;

export function shaError(sha: string): string | null {
  return SHA_RE.test(sha.trim()) ? null : "Enter the full 40-char lowercase hex commit SHA.";
}

export function newIdempotencyKey(): string {
  return crypto.randomUUID();
}

export function triggerDeployment(
  runnerUrl: string,
  projectId: string,
  body: TriggerDeploymentBody,
): Promise<TargetAttempt> {
  return callRunner<TargetAttempt>(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/deployments`,
    {
      body,
      method: "POST",
    },
  );
}

export function rollbackTarget(
  runnerUrl: string,
  projectId: string,
  body: TriggerRollbackBody,
): Promise<TargetAttempt> {
  return callRunner<TargetAttempt>(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/rollback`,
    {
      body,
      method: "POST",
    },
  );
}

// --- Replay ----------------------------------------------------------------

export function startReplay(runnerUrl: string, body: StartReplayBody): Promise<StartReplayResult> {
  return callRunner<StartReplayResult>(runnerUrl, "/api/v1/replays", { body, method: "POST" });
}

export function replayStatus(runnerUrl: string, replayId: string): Promise<ReplayRunSummary> {
  return callRunner<ReplayRunSummary>(runnerUrl, `/api/v1/replays/${encodeURIComponent(replayId)}`);
}

export function replayDiff(runnerUrl: string, replayId: string): Promise<ReplayDiff> {
  return callRunner<ReplayDiff>(runnerUrl, `/api/v1/replays/${encodeURIComponent(replayId)}/diff`);
}

export function replayDisplay(runnerUrl: string, replayId: string): Promise<ReplayDisplay> {
  return callRunner<ReplayDisplay>(
    runnerUrl,
    `/api/v1/replays/${encodeURIComponent(replayId)}/display`,
  );
}

export function cancelReplay(
  runnerUrl: string,
  replayId: string,
): Promise<{ replayId: string; status: string }> {
  return callRunner(runnerUrl, `/api/v1/replays/${encodeURIComponent(replayId)}/cancel`, {
    method: "POST",
  });
}

export function dumpSchema(
  runnerUrl: string,
  projectId: string,
  database?: string,
): Promise<SchemaDump> {
  const suffix =
    database === undefined || database === "" ? "" : `?database=${encodeURIComponent(database)}`;
  return callRunner<SchemaDump>(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/d1/schema${suffix}`,
  );
}

// --- CI runs -----------------------------------------------------------------

export interface ListCiRunsInput {
  cursor?: string;
  limit?: number;
}

export function listCiRuns(
  runnerUrl: string,
  projectId: string,
  input: ListCiRunsInput = {},
): Promise<CiRunPage> {
  const query = new URLSearchParams();
  if (input.cursor !== undefined && input.cursor !== "") {
    query.set("cursor", input.cursor);
  }
  if (input.limit !== undefined) {
    query.set("limit", String(input.limit));
  }
  const suffix = query.size === 0 ? "" : `?${query.toString()}`;
  return callRunner<CiRunPage>(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/ci/runs${suffix}`,
  );
}

export function queueCiRun(
  runnerUrl: string,
  projectId: string,
  body: QueueCiRunBody,
): Promise<CiRun> {
  return callRunner<CiRun>(runnerUrl, `/api/v1/projects/${encodeURIComponent(projectId)}/ci/runs`, {
    body,
    method: "POST",
  });
}

export function ciRunStatus(runnerUrl: string, projectId: string, runId: string): Promise<CiRun> {
  return callRunner<CiRun>(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/ci/runs/${encodeURIComponent(runId)}`,
  );
}

export function ciRunLog(runnerUrl: string, projectId: string, runId: string): Promise<CiRunLog> {
  return callRunner<CiRunLog>(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/ci/runs/${encodeURIComponent(runId)}/log`,
  );
}

export function rerunCi(runnerUrl: string, projectId: string, runId: string): Promise<CiRun> {
  return callRunner<CiRun>(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/ci/runs/${encodeURIComponent(runId)}/rerun`,
    { method: "POST" },
  );
}

export function cancelCiRun(
  runnerUrl: string,
  projectId: string,
  runId: string,
): Promise<{ runId: string; status: string }> {
  return callRunner(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/ci/runs/${encodeURIComponent(runId)}/cancel`,
    {
      method: "POST",
    },
  );
}

// --- Ops: deployments, targets, metrics, errors, env, settings ---------------
//
// Reads need `project:read`; every mutation needs `project:deploy` and hides
// in the UI without it. A 403 answers `forbidden` — pages render that as a
// "needs scope" note, never a dead end.

export interface ListDeploymentsInput {
  cursor?: string;
  limit?: number;
  status?: string;
  targetId?: string;
}

export function listDeployments(
  runnerUrl: string,
  projectId: string,
  input: ListDeploymentsInput = {},
): Promise<DeploymentPage> {
  const query = new URLSearchParams();
  if (input.cursor !== undefined && input.cursor !== "") {
    query.set("cursor", input.cursor);
  }
  if (input.limit !== undefined) {
    query.set("limit", String(input.limit));
  }
  if (input.status !== undefined && input.status !== "") {
    query.set("status", input.status);
  }
  if (input.targetId !== undefined && input.targetId !== "") {
    query.set("targetId", input.targetId);
  }
  const suffix = query.size === 0 ? "" : `?${query.toString()}`;
  return callRunner<DeploymentPage>(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/deployments${suffix}`,
  );
}

export function listTargets(runnerUrl: string, projectId: string): Promise<TargetSummary[]> {
  return callRunner<TargetSummary[]>(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/targets`,
  );
}

export interface MetricsWindowInput {
  hours?: number;
  limit?: number;
  environmentId?: string;
}

function windowQuery(input: MetricsWindowInput): string {
  const query = new URLSearchParams();
  if (input.hours !== undefined) {
    query.set("hours", String(input.hours));
  }
  if (input.limit !== undefined) {
    query.set("limit", String(input.limit));
  }
  if (input.environmentId !== undefined && input.environmentId !== "") {
    query.set("environmentId", input.environmentId);
  }
  return query.size === 0 ? "" : `?${query.toString()}`;
}

export function getMetrics(
  runnerUrl: string,
  projectId: string,
  input: MetricsWindowInput = {},
): Promise<AppMetric[]> {
  return callRunner<AppMetric[]>(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/metrics${windowQuery(input)}`,
  );
}

export function getBreakdown(
  runnerUrl: string,
  projectId: string,
  input: MetricsWindowInput = {},
): Promise<MetricsBreakdown> {
  return callRunner<MetricsBreakdown>(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/metrics/breakdown${windowQuery(input)}`,
  );
}

export function getMetricsVersion(
  runnerUrl: string,
  projectId: string,
  environmentId?: string,
): Promise<MetricsVersion> {
  const input: MetricsWindowInput = environmentId === undefined ? {} : { environmentId };
  return callRunner<MetricsVersion>(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/metrics/version${windowQuery(input)}`,
  );
}

export function getLogHistory(
  runnerUrl: string,
  projectId: string,
  input: MetricsWindowInput = {},
): Promise<string[]> {
  return callRunner<string[]>(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/logs${windowQuery(input)}`,
  );
}

export function listErrors(
  runnerUrl: string,
  projectId: string,
  status?: string,
  environmentId?: string,
): Promise<ErrorIssueList> {
  const query = new URLSearchParams();
  if (status !== undefined && status !== "") {
    query.set("status", status);
  }
  if (environmentId !== undefined && environmentId !== "") {
    query.set("environmentId", environmentId);
  }
  const suffix = query.size === 0 ? "" : `?${query.toString()}`;
  return callRunner<ErrorIssueList>(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/errors${suffix}`,
  );
}

export function getErrorDetail(
  runnerUrl: string,
  projectId: string,
  fingerprint: string,
): Promise<ErrorIssueDetail> {
  return callRunner<ErrorIssueDetail>(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/errors/${encodeURIComponent(fingerprint)}`,
  );
}

export function triageError(
  runnerUrl: string,
  projectId: string,
  fingerprint: string,
  body: TriageErrorBody,
): Promise<{ ok: boolean }> {
  return callRunner(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/errors/${encodeURIComponent(fingerprint)}`,
    { body, method: "PATCH" },
  );
}

export function listEnv(
  runnerUrl: string,
  projectId: string,
  targetId?: string,
): Promise<EnvVarView[]> {
  const base = `/api/v1/projects/${encodeURIComponent(projectId)}/env`;
  const path =
    targetId === undefined || targetId === ""
      ? base
      : `${base}?target=${encodeURIComponent(targetId)}`;
  return callRunner<EnvVarView[]>(runnerUrl, path);
}

export function setEnv(
  runnerUrl: string,
  projectId: string,
  body: SetEnvBody,
  targetId?: string,
): Promise<EnvVarView> {
  const base = `/api/v1/projects/${encodeURIComponent(projectId)}/env`;
  const path =
    targetId === undefined || targetId === ""
      ? base
      : `${base}?target=${encodeURIComponent(targetId)}`;
  return callRunner<EnvVarView>(runnerUrl, path, {
    body,
    method: "POST",
  });
}

export function deleteEnv(
  runnerUrl: string,
  projectId: string,
  name: string,
  targetId?: string,
): Promise<{ ok: boolean }> {
  const base = `/api/v1/projects/${encodeURIComponent(projectId)}/env/${encodeURIComponent(name)}`;
  const path =
    targetId === undefined || targetId === ""
      ? base
      : `${base}?target=${encodeURIComponent(targetId)}`;
  return callRunner(runnerUrl, path, { method: "DELETE" });
}

export function getSettings(runnerUrl: string, projectId: string): Promise<ProjectSettings> {
  return callRunner<ProjectSettings>(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/settings`,
  );
}

export function patchSettings(
  runnerUrl: string,
  projectId: string,
  body: PatchSettingsBody,
): Promise<ProjectSettings> {
  return callRunner<ProjectSettings>(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/settings`,
    { body, method: "PATCH" },
  );
}

export function listDomains(runnerUrl: string, projectId: string): Promise<SettingsDomain[]> {
  return callRunner<SettingsDomain[]>(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/domains`,
  );
}

export function addDomain(
  runnerUrl: string,
  projectId: string,
  body: AddDomainBody,
): Promise<SettingsDomain[]> {
  return callRunner<SettingsDomain[]>(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/domains`,
    { body, method: "POST" },
  );
}

export function verifyDomain(
  runnerUrl: string,
  projectId: string,
  body: VerifyDomainBody,
): Promise<SettingsDomain[]> {
  return callRunner<SettingsDomain[]>(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/domains/verify`,
    { body, method: "POST" },
  );
}

export function removeDomain(
  runnerUrl: string,
  projectId: string,
  hostname: string,
): Promise<SettingsDomain[]> {
  return callRunner<SettingsDomain[]>(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/domains/${encodeURIComponent(hostname)}`,
    { method: "DELETE" },
  );
}

export function getLimits(runnerUrl: string, projectId: string): Promise<SettingsLimits> {
  return callRunner<SettingsLimits>(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/limits`,
  );
}

export function putLimits(
  runnerUrl: string,
  projectId: string,
  body: PutLimitsBody,
): Promise<SettingsLimits> {
  return callRunner<SettingsLimits>(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/limits`,
    {
      body,
      method: "PUT",
    },
  );
}
// --- Data: D1 / Durable Objects / R2 -------------------------------------------
//
// Reads need `project:data:read`; every mutation — including every raw
// query — needs `project:data:write`. Every data call takes an optional
// `targetId` naming a `deployment_target` row (absent = production): each
// target serves its own isolated storage, and a target-scoped grant may
// address only its own target. `{code, message}` envelopes map to
// `RunnerError` in `readError`.

function dataPath(projectId: string, suffix: string, targetId?: string): string {
  const base = `/api/v1/projects/${encodeURIComponent(projectId)}/data${suffix}`;
  return targetId === undefined || targetId === ""
    ? base
    : `${base}?target=${encodeURIComponent(targetId)}`;
}

export function listDatabases(
  runnerUrl: string,
  projectId: string,
  targetId?: string,
): Promise<D1Databases> {
  return callRunner<D1Databases>(runnerUrl, dataPath(projectId, "/d1", targetId));
}

export function listTables(
  runnerUrl: string,
  projectId: string,
  database: string,
  targetId?: string,
): Promise<D1Tables> {
  return callRunner<D1Tables>(
    runnerUrl,
    dataPath(projectId, `/d1/${encodeURIComponent(database)}/tables`, targetId),
  );
}

export function tableSchema(
  runnerUrl: string,
  projectId: string,
  database: string,
  table: string,
  targetId?: string,
): Promise<D1TableSchema> {
  return callRunner<D1TableSchema>(
    runnerUrl,
    dataPath(
      projectId,
      `/d1/${encodeURIComponent(database)}/tables/${encodeURIComponent(table)}/schema`,
      targetId,
    ),
  );
}

export function tableRows(
  runnerUrl: string,
  projectId: string,
  database: string,
  table: string,
  body: D1RowsBody,
  targetId?: string,
): Promise<D1Rows> {
  return callRunner<D1Rows>(
    runnerUrl,
    dataPath(
      projectId,
      `/d1/${encodeURIComponent(database)}/tables/${encodeURIComponent(table)}/rows`,
      targetId,
    ),
    { body, method: "POST" },
  );
}

export function d1Write(
  runnerUrl: string,
  projectId: string,
  database: string,
  body: D1WriteBody,
  targetId?: string,
): Promise<MutationResult> {
  return callRunner<MutationResult>(
    runnerUrl,
    dataPath(projectId, `/d1/${encodeURIComponent(database)}/write`, targetId),
    {
      body,
      method: "POST",
    },
  );
}

export function d1DeleteRows(
  runnerUrl: string,
  projectId: string,
  database: string,
  body: D1DeleteRowsBody,
  targetId?: string,
): Promise<MutationResult> {
  return callRunner<MutationResult>(
    runnerUrl,
    dataPath(projectId, `/d1/${encodeURIComponent(database)}/delete-rows`, targetId),
    { body, method: "POST" },
  );
}

export function d1Query(
  runnerUrl: string,
  projectId: string,
  database: string,
  body: D1QueryBody,
  targetId?: string,
): Promise<RawQueryResult> {
  return callRunner<RawQueryResult>(
    runnerUrl,
    dataPath(projectId, `/d1/${encodeURIComponent(database)}/query`, targetId),
    {
      body,
      method: "POST",
    },
  );
}

export function listDoClasses(
  runnerUrl: string,
  projectId: string,
  targetId?: string,
): Promise<DoClasses> {
  return callRunner<DoClasses>(runnerUrl, dataPath(projectId, "/do", targetId));
}

export function inspectDoClass(
  runnerUrl: string,
  projectId: string,
  className: string,
  targetId?: string,
): Promise<DoInspect> {
  return callRunner<DoInspect>(
    runnerUrl,
    dataPath(projectId, `/do/${encodeURIComponent(className)}`, targetId),
  );
}

export function listBuckets(
  runnerUrl: string,
  projectId: string,
  targetId?: string,
): Promise<R2Buckets> {
  return callRunner<R2Buckets>(runnerUrl, dataPath(projectId, "/r2", targetId));
}

export interface ListObjectsInput {
  prefix?: string;
  cursor?: string;
  limit?: number;
}

export function listObjects(
  runnerUrl: string,
  projectId: string,
  bucket: string,
  input: ListObjectsInput = {},
  targetId?: string,
): Promise<R2Preview> {
  const params = new URLSearchParams();
  if (targetId !== undefined && targetId !== "") {
    params.set("target", targetId);
  }
  if (input.prefix !== undefined) {
    params.set("prefix", input.prefix);
  }
  if (input.cursor !== undefined) {
    params.set("cursor", input.cursor);
  }
  if (input.limit !== undefined) {
    params.set("limit", String(input.limit));
  }
  const query = params.size > 0 ? `?${params.toString()}` : "";
  return callRunner<R2Preview>(
    runnerUrl,
    `${dataPath(projectId, `/r2/${encodeURIComponent(bucket)}`)}${query}`,
  );
}

export function objectPreview(
  runnerUrl: string,
  projectId: string,
  bucket: string,
  key: string,
  targetId?: string,
): Promise<R2File> {
  const params = new URLSearchParams({ key });
  if (targetId !== undefined && targetId !== "") {
    params.set("target", targetId);
  }
  return callRunner<R2File>(
    runnerUrl,
    `${dataPath(projectId, `/r2/${encodeURIComponent(bucket)}/object`)}?${params.toString()}`,
  );
}

/** Raw bytes as an opaque `application/octet-stream` Blob: the bearer never
 * reaches the browser or the URL, and stored object types can never execute
 * on the console origin through a blob URL. */
export async function downloadObject(
  runnerUrl: string,
  projectId: string,
  bucket: string,
  key: string,
  signal?: AbortSignal,
  targetId?: string,
): Promise<Blob> {
  const params = new URLSearchParams({ key });
  if (targetId !== undefined && targetId !== "") {
    params.set("target", targetId);
  }
  let res: Response;
  try {
    res = await consoleFetch(
      proxyUrl(
        runnerUrl,
        `${dataPath(projectId, `/r2/${encodeURIComponent(bucket)}/object/raw`)}?${params.toString()}`,
      ),
      { signal: signal ?? AbortSignal.timeout(API_TIMEOUT_MS) },
    );
  } catch (error) {
    throw new RunnerError(
      0,
      "network_error",
      error instanceof Error
        ? `Cannot reach the runner: ${error.message}`
        : "Cannot reach the runner.",
    );
  }
  if (!res.ok) {
    throw await readError(res);
  }
  return new Blob([await res.arrayBuffer()], { type: "application/octet-stream" });
}

export interface UploadInput {
  /** MIME type for the stored object; defaults to the file's own type. */
  contentType?: string;
  signal?: AbortSignal;
}

/** Extra abort budget per completed 10 MiB past the base timeout, so a
 * healthy-but-slow uplink fails the lifecycle instead of hanging it. */
const UPLOAD_TIMEOUT_STEP_BYTES = 10 * 1024 * 1024;
const UPLOAD_TIMEOUT_STEP_MS = 30_000;
const UPLOAD_TIMEOUT_MAX_MS = 300_000;

/** Abort budget for one object PUT: the base transport timeout plus a
 * per-size allowance, capped so a stalled body still reaches Failed. */
export function uploadTimeoutMs(size: number): number {
  const steps = Math.floor(Math.max(0, size) / UPLOAD_TIMEOUT_STEP_BYTES);
  return Math.min(UPLOAD_TIMEOUT_MAX_MS, API_TIMEOUT_MS + steps * UPLOAD_TIMEOUT_STEP_MS);
}

/** One object PUT. The `File`/`Blob` itself is the body so the browser
 * streams it from disk natively: a hand-rolled `ReadableStream` wrapper
 * needs `duplex: "half"`, which only HTTP/2+ allows, so uploads broke on
 * every HTTP/1.1 runner (localhost dev, h1-terminated edges). Progress is
 * indeterminate by design — byte counters need that same wrapper — and
 * the runner still refuses past its cap with 413 (`body_too_large`). */
export async function uploadObject(
  runnerUrl: string,
  projectId: string,
  bucket: string,
  key: string,
  file: Blob,
  input: UploadInput = {},
  targetId?: string,
): Promise<UploadResult> {
  const params = new URLSearchParams({ key });
  if (targetId !== undefined && targetId !== "") {
    params.set("target", targetId);
  }
  const contentType = input.contentType ?? file.type;
  const headers: Record<string, string> = {};
  if (contentType !== "") {
    headers["content-type"] = contentType;
  }
  let res: Response;
  try {
    res = await consoleFetch(
      proxyUrl(
        runnerUrl,
        `${dataPath(projectId, `/r2/${encodeURIComponent(bucket)}/object`)}?${params.toString()}`,
      ),
      {
        method: "PUT",
        headers,
        body: file,
        signal: input.signal ?? AbortSignal.timeout(uploadTimeoutMs(file.size)),
      } as RequestInit,
    );
  } catch (error) {
    throw new RunnerError(
      0,
      "network_error",
      error instanceof Error
        ? `Cannot reach the runner: ${error.message}`
        : "Cannot reach the runner.",
    );
  }
  if (!res.ok) {
    throw await readError(res);
  }
  return (await res.json()) as UploadResult;
}

export function deleteObject(
  runnerUrl: string,
  projectId: string,
  bucket: string,
  key: string,
  targetId?: string,
): Promise<MutationResult> {
  const params = new URLSearchParams({ key });
  if (targetId !== undefined && targetId !== "") {
    params.set("target", targetId);
  }
  return callRunner<MutationResult>(
    runnerUrl,
    `${dataPath(projectId, `/r2/${encodeURIComponent(bucket)}/object`)}?${params.toString()}`,
    { method: "DELETE" },
  );
}

export function deleteManyObjects(
  runnerUrl: string,
  projectId: string,
  bucket: string,
  body: R2DeleteManyBody,
  targetId?: string,
): Promise<MutationResult> {
  return callRunner<MutationResult>(
    runnerUrl,
    dataPath(projectId, `/r2/${encodeURIComponent(bucket)}/delete`, targetId),
    {
      body,
      method: "POST",
    },
  );
}

// --- Fetch-based SSE ----------------------------------------------------------
//
// The runner's streams are authenticated by the console proxy injecting the
// bearer; the browser uses `fetch` (not EventSource) so the CSRF header and
// same-origin cookie travel with the request. This reader parses the SSE
// framing: resolves on each `data:` frame, reconnects with backoff on drops,
// and stops on abort (callers abort on unmount).

export interface StreamFrame {
  event: string;
  data: string;
}

export interface StreamOptions {
  signal: AbortSignal;
  /** Reconnect attempts after a drop before giving up. */
  retries?: number;
}

const STREAM_RETRY_BASE_MS = 1000;
const STREAM_RETRY_MAX_MS = 15_000;
/** A single SSE line may never grow past this: a newline-free flood is a
 * broken or hostile frame, not a slow one. */
export const STREAM_MAX_LINE_BYTES = 256 * 1024;

export async function* readStream(
  runnerUrl: string,
  path: string,
  options: StreamOptions,
): AsyncGenerator<StreamFrame, void, void> {
  const retries = options.retries ?? 5;
  let attempt = 0;
  let buffer = "";
  let pendingEvent = "message";

  const connect = async (): Promise<Response> => {
    const res = await consoleFetch(proxyUrl(runnerUrl, path), {
      headers: { accept: "text/event-stream" },
      signal: options.signal,
    });
    if (!res.ok || res.body === null) {
      throw await readError(res);
    }
    return res;
  };

  while (true) {
    let res: Response;
    try {
      res = await connect();
    } catch (error) {
      if (options.signal.aborted || attempt >= retries) {
        throw error;
      }
      attempt += 1;
      await sleep(
        Math.min(STREAM_RETRY_BASE_MS * 2 ** (attempt - 1), STREAM_RETRY_MAX_MS),
        options.signal,
      );
      continue;
    }
    attempt = 0;
    if (options.signal.aborted) {
      // Aborted while connecting (before the abort listener below
      // existed): adding a listener now would never fire, so drop the
      // fresh body instead of starting a read that pends forever.
      await res.body!.cancel().catch(() => {});
      return;
    }
    buffer = "";
    pendingEvent = "message";
    try {
      const reader = res.body!.getReader();
      const onAbort = (): void => {
        reader.cancel().catch(() => {});
      };
      options.signal.addEventListener("abort", onAbort, { once: true });
      try {
        const decoder = new TextDecoder();
        for (;;) {
          const { done, value } = await reader.read();
          if (done) {
            break;
          }
          buffer += decoder.decode(value, { stream: true });
          if (buffer.length > STREAM_MAX_LINE_BYTES && !buffer.includes("\n")) {
            throw new RunnerError(502, "protocol_error", "Stream frame exceeded the line limit.");
          }
          let index: number;
          while ((index = buffer.indexOf("\n")) !== -1) {
            const line = buffer.slice(0, index).replace(/\r$/, "");
            buffer = buffer.slice(index + 1);
            if (line === "") {
              pendingEvent = "message";
              continue;
            }
            if (line.startsWith(":")) {
              continue; // heartbeat comment
            }
            if (line.startsWith("event:")) {
              pendingEvent = line.slice(6).trim();
              continue;
            }
            if (line.startsWith("data:")) {
              const data = line.slice(5).replace(/^ /, "");
              yield { data, event: pendingEvent };
              pendingEvent = "message";
            }
          }
        }
      } finally {
        options.signal.removeEventListener("abort", onAbort);
      }
    } catch (error) {
      if (options.signal.aborted) {
        return;
      }
      if (attempt >= retries) {
        throw error;
      }
      attempt += 1;
      await sleep(
        Math.min(STREAM_RETRY_BASE_MS * 2 ** (attempt - 1), STREAM_RETRY_MAX_MS),
        options.signal,
      );
      continue;
    }
    if (options.signal.aborted) {
      return;
    }
    if (attempt >= retries) {
      return;
    }
    attempt += 1;
    await sleep(
      Math.min(STREAM_RETRY_BASE_MS * 2 ** (attempt - 1), STREAM_RETRY_MAX_MS),
      options.signal,
    );
  }
}

function sleep(ms: number, signal: AbortSignal): Promise<void> {
  const { promise, reject, resolve } = Promise.withResolvers<void>();
  if (signal.aborted) {
    reject(new DOMException("Aborted", "AbortError"));
    return promise;
  }
  const timer = setTimeout(() => {
    signal.removeEventListener("abort", onAbort);
    resolve();
  }, ms);
  const onAbort = () => {
    clearTimeout(timer);
    reject(new DOMException("Aborted", "AbortError"));
  };
  signal.addEventListener("abort", onAbort, { once: true });
  return promise;
}
