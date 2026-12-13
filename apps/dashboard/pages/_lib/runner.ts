// Browser-direct runner client: every call is a browser `fetch` straight
// to the runner's /v2 API with the session bearer in the `Authorization`
// header. The Void server never sees the bearer and serves no runner data:
// no loader or action in this app may import this module.
//
// Transport rules (mirroring `packages/cli/src/farol-projects.ts` and
// `examples/dashboard/index.html`):
// - runner URL: https, or http on loopback only; origin only (no creds,
//   query, fragment, or path).
// - bearer travels in exactly one place: the `Authorization` header.
// - `redirect: "error"` (the bearer must never leak onto another origin),
//   `credentials: "omit"`, `AbortSignal.timeout` (the runner bounds
//   handling at 15 s).
// - runner errors are `{code, message}`; the pairing and OAuth endpoints
//   answer with standardized OAuth errors instead.
// - OAuth sessions re-auth silently on expiry/401 (`auth-flow.ts`); the
//   pre-expiry skew below starts the redirect just before the bearer dies.
import { SCOPES } from "./scopes.ts";
import { clearSession, getGrant, getSession, setSession } from "./session.ts";
import { bumpSession } from "./store.ts";
import { browserEnv, handleUnauthorized } from "./auth-flow.ts";
import { noteHttpResponse, notePaired, noteRefused, noteTransportDown } from "./reachability.ts";
import { rememberPairing } from "./remembered.ts";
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
  TokenResponse,
  TriageErrorBody,
  TriggerDeploymentBody,
  TriggerRollbackBody,
  UploadResult,
  VerifyDomainBody,
} from "./v2.ts";

/** How long one v2 call may take. The runner bounds handling at 15 s. */
export const V2_TIMEOUT_MS = 30_000;

/** Re-auth starts this far before the bearer dies, so expiry never wins a
 * race with a call in flight. */
export const EXPIRY_SKEW_MS = 30_000;

const LOOPBACK: Record<string, true> = {
  "::1": true,
  "[::1]": true,
  "127.0.0.1": true,
  localhost: true,
};

/** Any `*.localhost` name resolves to loopback (RFC 6761) and is a secure
 * context in every browser — this is the documented Farol dev setup
 * (`http://api.noite.localhost:9080`), not a public host. */
function isLoopbackHost(hostname: string): boolean {
  return LOOPBACK[hostname] === true || hostname.endsWith(".localhost");
}

/** Why a runner URL is unusable, or `null` when it may carry a bearer. */
export function runnerUrlError(raw: string): string | null {
  let url: URL;
  try {
    url = new URL(raw.trim());
  } catch {
    return `Runner URL is not a valid URL: ${raw.trim()}`;
  }
  if (url.username !== "" || url.password !== "") {
    return "Runner URL must not contain credentials.";
  }
  if (url.search !== "" || url.hash !== "") {
    return "Runner URL must not contain a query or fragment.";
  }
  if (url.pathname !== "/") {
    return "Enter the runner origin only, without a path.";
  }
  if (url.protocol === "https:") {
    return null;
  }
  if (url.protocol === "http:" && isLoopbackHost(url.hostname)) {
    return null;
  }
  return "Runner URL must be https (plain http is loopback-only).";
}

/** Why a runner URL cannot be used for direct operator bearer sign-in, or
 * `null` when it is a loopback-only origin. Remote origins are refused so a
 * pasted operator grant can never be sent off-host. */
export function loopbackRunnerUrlError(raw: string): string | null {
  const problem = runnerUrlError(raw);
  if (problem !== null) {
    return problem;
  }
  const url = new URL(raw.trim());
  if (!isLoopbackHost(url.hostname)) {
    return "Operator bearer sign-in is loopback-only (localhost, *.localhost, 127.0.0.1, ::1).";
  }
  return null;
}

/** Validated by `runnerUrlError` first; strips the trailing slash. */
export function normalizeApiBase(raw: string): string {
  const problem = runnerUrlError(raw);
  if (problem !== null) {
    throw new RunnerError(400, "invalid_runner_url", problem);
  }
  return new URL(raw.trim()).origin;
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

async function readError(res: Response): Promise<RunnerError> {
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

interface CallOptions {
  /** Bearer override for the pairing exchange (no grant yet). */
  grant?: string;
  method?: string;
  body?: unknown;
  signal?: AbortSignal;
}

async function call<T>(runnerUrl: string, path: string, options: CallOptions = {}): Promise<T> {
  const session = getSession();
  if (
    session?.kind === "oauth" &&
    session.expiresAt !== null &&
    Date.parse(session.expiresAt) - Date.now() < EXPIRY_SKEW_MS
  ) {
    // The bearer is (near-)expired: re-auth before sending a doomed call,
    // preserving the current route. A dead runner keeps the session and
    // reads as an outage instead.
    const env = browserEnv();
    const outcome = env === null ? "ended" : await handleUnauthorized(env);
    if (outcome === "redirecting") {
      throw new RunnerError(401, "reauth_redirect", "Signing in again — one moment.");
    }
    if (outcome === "offline") {
      noteTransportDown();
      throw new RunnerError(0, "network_error", "Cannot reach the runner.");
    }
    throw new RunnerError(401, "not_paired", "Sign in again.");
  }
  const grant = options.grant ?? getGrant();
  if (grant === null || grant === "") {
    throw new RunnerError(401, "not_paired", "Pair with the runner first.");
  }
  const headers: Record<string, string> = {
    authorization: `Bearer ${grant}`,
    "content-type": "application/json",
  };
  let res: Response;
  try {
    res = await fetch(`${runnerUrl}${path}`, {
      method: options.method ?? "GET",
      headers,
      body: options.body === undefined ? undefined : JSON.stringify(options.body),
      redirect: "error",
      credentials: "omit",
      cache: "no-store",
      signal: options.signal ?? AbortSignal.timeout(V2_TIMEOUT_MS),
    });
  } catch (error) {
    if (options.signal?.aborted === true) {
      // The caller went away (unmount abort): not an outage, so the
      // reachability note stays untouched.
      throw new RunnerError(0, "aborted", "Request cancelled.");
    }
    noteTransportDown();
    throw new RunnerError(
      0,
      "network_error",
      error instanceof Error
        ? `Cannot reach the runner: ${error.message}. Is the URL right and this origin allowed?`
        : "Cannot reach the runner.",
    );
  }
  if (!res.ok) {
    if (res.status === 401) {
      // The bearer is dead (revoked or expired): OAuth sessions re-auth
      // silently, preserving the route; anything else ends the session so
      // the banner offers sign-in. A 401 proves the runner is up, so even
      // an unanswered discovery ends the session — outages never do.
      noteHttpResponse(res.status);
      const env = browserEnv();
      const outcome = env === null ? "ended" : await handleUnauthorized(env);
      if (outcome === "redirecting") {
        throw new RunnerError(401, "reauth_redirect", "Signing in again — one moment.");
      }
      if (outcome === "offline") {
        clearSession();
        bumpSession();
        noteRefused();
      }
    } else {
      noteHttpResponse(res.status);
    }
    throw await readError(res);
  }
  noteHttpResponse(res.status);
  return (await res.json()) as T;
}

/** Project ids are runner-issued (`[A-Za-z0-9_-]`): anything else is dropped
 * from the command rather than interpolated into a shell line. */
const PROJECT_ID_RE = /^[A-Za-z0-9_-]+$/;

/** The exact admin-socket command the operator runs to approve a challenge. */
export function approveCommand(
  challenge: string,
  scopes: readonly string[],
  projectId?: string,
): string {
  const scopeFlags = scopes.map((scope) => ` \\\n  --scope ${scope}`).join("");
  const project = (projectId ?? "").trim();
  // No project picked → an instance grant. A project id that fails the
  // pattern gets no resource flag at all (the runner refuses the command)
  // rather than silently widening to `--instance`.
  const resourceFlag =
    project === ""
      ? " \\\n  --instance"
      : PROJECT_ID_RE.test(project)
        ? ` \\\n  --project ${project}`
        : "";
  return `noite-runner admin approve create --principal <id>${scopeFlags}${resourceFlag} \\\n  --challenge ${challenge}`;
}

export interface ExchangeInput {
  runnerUrl: string;
  code: string;
  verifier: string;
}

/** Exchange the one-use `ap_…` code for a scoped grant (public endpoint). */
export async function exchangeCode(input: ExchangeInput): Promise<void> {
  let res: Response;
  try {
    res = await fetch(`${input.runnerUrl}/v2/pairing/token`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        grant_type: "authorization_code",
        code: input.code.trim(),
        code_verifier: input.verifier,
      }),
      redirect: "error",
      credentials: "omit",
      cache: "no-store",
      signal: AbortSignal.timeout(V2_TIMEOUT_MS),
    });
  } catch (error) {
    throw new RunnerError(
      0,
      "network_error",
      error instanceof Error
        ? `Cannot reach the runner: ${error.message}.`
        : "Cannot reach the runner.",
    );
  }
  if (!res.ok) {
    throw await readError(res);
  }
  const token = (await res.json()) as TokenResponse;
  const scopes = token.scope.split(" ").filter((scope) => scope !== "");
  setSession(
    {
      kind: "pairing",
      expiresAt: token.expires_at ?? null,
      grantId: token.grant_id,
      principalId: token.principal_id,
      runnerUrl: input.runnerUrl,
      scope: token.scope,
      scopes,
      resource: null,
    },
    token.access_token,
  );
  // The grant stays in memory only — but its origin (never the bearer) is
  // remembered on this device, so a reload re-pairs in one click.
  rememberPairing(input.runnerUrl, scopes);
  notePaired();
}

/** Visible ASCII only: prevents whitespace or header-control injection. */
const BEARER_TOKEN_RE = /^[\x21-\x7E]+$/u;

export interface LoopbackGrantInput {
  runnerUrl: string;
  grant: string;
  /** Optional UI scope hints; the runner still enforces the minted grant's
   * real scopes on every request. */
  scopes?: readonly string[];
}

/**
 * Connect directly to a loopback-only runner (e.g. an SSH tunnel to a hosted
 * `NOITE_TENANCY=hosted` instance where pairing is disabled and WebAuthn
 * origins are pinned to the public domain) using a short-lived bearer minted
 * via `noite-runner admin grant create`.
 *
 * Security invariants:
 * - Refuses any non-loopback origin before issuing a request.
 * - Verifies the bearer live against `GET /v2/projects?limit=1` with
 *   `redirect: "error"`, `credentials: "omit"`, `cache: "no-store"`.
 * - Keeps the bearer strictly in memory (`setSession`) and never writes
 *   anything (not even the loopback URL) to browser storage.
 */
export async function connectLoopbackGrant(input: LoopbackGrantInput): Promise<void> {
  const urlProblem = loopbackRunnerUrlError(input.runnerUrl);
  if (urlProblem !== null) {
    throw new RunnerError(400, "loopback_only", urlProblem);
  }
  const token = input.grant.trim();
  if (token === "") {
    throw new RunnerError(400, "invalid_grant", "Paste an operator bearer token.");
  }
  if (!BEARER_TOKEN_RE.test(token)) {
    throw new RunnerError(
      400,
      "invalid_grant",
      "Operator bearer token must not contain spaces or control characters.",
    );
  }
  const runnerUrl = new URL(input.runnerUrl.trim()).origin;
  let res: Response;
  try {
    res = await fetch(`${runnerUrl}/v2/projects?limit=1`, {
      method: "GET",
      headers: {
        authorization: `Bearer ${token}`,
      },
      redirect: "error",
      credentials: "omit",
      cache: "no-store",
      signal: AbortSignal.timeout(V2_TIMEOUT_MS),
    });
  } catch (error) {
    throw new RunnerError(
      0,
      "network_error",
      error instanceof Error
        ? `Cannot reach the loopback runner: ${error.message}. Is the SSH tunnel running?`
        : "Cannot reach the loopback runner.",
    );
  }
  if (!res.ok) {
    throw await readError(res);
  }
  let body: Partial<ProjectPage> | null = null;
  try {
    body = (await res.json()) as Partial<ProjectPage>;
  } catch {
    body = null;
  }
  if (body === null || typeof body !== "object" || !Array.isArray(body.projects)) {
    throw new RunnerError(
      502,
      "unexpected_response",
      "The loopback endpoint did not answer like a Noite runner (/v2/projects).",
    );
  }
  const uiScopes =
    input.scopes !== undefined && input.scopes.length > 0
      ? [...input.scopes]
      : SCOPES.map((option) => option.scope);
  setSession(
    {
      kind: "operator-loopback",
      expiresAt: null,
      grantId: "",
      principalId: "",
      runnerUrl,
      scope: "runner-enforced scopes",
      scopes: uiScopes,
      resource: null,
    },
    token,
  );
  notePaired();
}

/** Revoke the caller's own grant, then drop the session either way. */
export async function unpair(runnerUrl: string): Promise<void> {
  try {
    await call<{ revoked: boolean }>(runnerUrl, "/v2/pairing/revoke", { method: "POST" });
  } finally {
    clearSession();
  }
}

// --- Invites (`instance:admin` only) ------------------------------------------

/** Mint an operator invite. The token-bearing URL is in the response once. */
export function createInvite(runnerUrl: string, body: InviteRequest): Promise<InviteResponse> {
  return call<InviteResponse>(runnerUrl, "/v2/invites", { method: "POST", body });
}

/** List this runner's invites, newest first (digests only, never tokens). */
export function listInvites(runnerUrl: string): Promise<InviteSummary[]> {
  return call<InviteSummary[]>(runnerUrl, "/v2/invites");
}

/** Revoke an invite before it is redeemed. */
export function revokeInvite(runnerUrl: string, id: string): Promise<{ revoked: boolean }> {
  return call<{ revoked: boolean }>(runnerUrl, `/v2/invites/${encodeURIComponent(id)}`, {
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
  return call<ProjectPage>(runnerUrl, `/v2/projects${suffix}`);
}

export function getProject(runnerUrl: string, projectId: string): Promise<Project> {
  return call<Project>(runnerUrl, `/v2/projects/${encodeURIComponent(projectId)}`);
}

export function getSyncStatus(runnerUrl: string, projectId: string): Promise<ProjectSyncStatus> {
  return call<ProjectSyncStatus>(
    runnerUrl,
    `/v2/projects/${encodeURIComponent(projectId)}/sync-status`,
  );
}

export function deploymentStatus(
  runnerUrl: string,
  projectId: string,
  deploymentId: string,
): Promise<TargetAttempt> {
  return call<TargetAttempt>(
    runnerUrl,
    `/v2/projects/${encodeURIComponent(projectId)}/deployments/${encodeURIComponent(deploymentId)}`,
  );
}

export function deploymentLog(
  runnerUrl: string,
  projectId: string,
  deploymentId: string,
): Promise<DeploymentLog> {
  return call<DeploymentLog>(
    runnerUrl,
    `/v2/projects/${encodeURIComponent(projectId)}/deployments/${encodeURIComponent(deploymentId)}/log`,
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
  return call<TargetAttempt>(
    runnerUrl,
    `/v2/projects/${encodeURIComponent(projectId)}/deployments`,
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
  return call<TargetAttempt>(runnerUrl, `/v2/projects/${encodeURIComponent(projectId)}/rollback`, {
    body,
    method: "POST",
  });
}

// --- Replay ----------------------------------------------------------------

export function startReplay(runnerUrl: string, body: StartReplayBody): Promise<StartReplayResult> {
  return call<StartReplayResult>(runnerUrl, "/v2/replays", { body, method: "POST" });
}

export function replayStatus(runnerUrl: string, replayId: string): Promise<ReplayRunSummary> {
  return call<ReplayRunSummary>(runnerUrl, `/v2/replays/${encodeURIComponent(replayId)}`);
}

export function replayDiff(runnerUrl: string, replayId: string): Promise<ReplayDiff> {
  return call<ReplayDiff>(runnerUrl, `/v2/replays/${encodeURIComponent(replayId)}/diff`);
}

export function replayDisplay(runnerUrl: string, replayId: string): Promise<ReplayDisplay> {
  return call<ReplayDisplay>(runnerUrl, `/v2/replays/${encodeURIComponent(replayId)}/display`);
}

export function cancelReplay(
  runnerUrl: string,
  replayId: string,
): Promise<{ replayId: string; status: string }> {
  return call(runnerUrl, `/v2/replays/${encodeURIComponent(replayId)}/cancel`, { method: "POST" });
}

export function dumpSchema(
  runnerUrl: string,
  projectId: string,
  database?: string,
): Promise<SchemaDump> {
  const suffix =
    database === undefined || database === "" ? "" : `?database=${encodeURIComponent(database)}`;
  return call<SchemaDump>(
    runnerUrl,
    `/v2/projects/${encodeURIComponent(projectId)}/d1/schema${suffix}`,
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
  return call<CiRunPage>(
    runnerUrl,
    `/v2/projects/${encodeURIComponent(projectId)}/ci/runs${suffix}`,
  );
}

export function queueCiRun(
  runnerUrl: string,
  projectId: string,
  body: QueueCiRunBody,
): Promise<CiRun> {
  return call<CiRun>(runnerUrl, `/v2/projects/${encodeURIComponent(projectId)}/ci/runs`, {
    body,
    method: "POST",
  });
}

export function ciRunStatus(runnerUrl: string, projectId: string, runId: string): Promise<CiRun> {
  return call<CiRun>(
    runnerUrl,
    `/v2/projects/${encodeURIComponent(projectId)}/ci/runs/${encodeURIComponent(runId)}`,
  );
}

export function ciRunLog(runnerUrl: string, projectId: string, runId: string): Promise<CiRunLog> {
  return call<CiRunLog>(
    runnerUrl,
    `/v2/projects/${encodeURIComponent(projectId)}/ci/runs/${encodeURIComponent(runId)}/log`,
  );
}

export function rerunCi(runnerUrl: string, projectId: string, runId: string): Promise<CiRun> {
  return call<CiRun>(
    runnerUrl,
    `/v2/projects/${encodeURIComponent(projectId)}/ci/runs/${encodeURIComponent(runId)}/rerun`,
    { method: "POST" },
  );
}

export function cancelCiRun(
  runnerUrl: string,
  projectId: string,
  runId: string,
): Promise<{ runId: string; status: string }> {
  return call(
    runnerUrl,
    `/v2/projects/${encodeURIComponent(projectId)}/ci/runs/${encodeURIComponent(runId)}/cancel`,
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
  return call<DeploymentPage>(
    runnerUrl,
    `/v2/projects/${encodeURIComponent(projectId)}/deployments${suffix}`,
  );
}

export function listTargets(runnerUrl: string, projectId: string): Promise<TargetSummary[]> {
  return call<TargetSummary[]>(runnerUrl, `/v2/projects/${encodeURIComponent(projectId)}/targets`);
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
  return call<AppMetric[]>(
    runnerUrl,
    `/v2/projects/${encodeURIComponent(projectId)}/metrics${windowQuery(input)}`,
  );
}

export function getBreakdown(
  runnerUrl: string,
  projectId: string,
  input: MetricsWindowInput = {},
): Promise<MetricsBreakdown> {
  return call<MetricsBreakdown>(
    runnerUrl,
    `/v2/projects/${encodeURIComponent(projectId)}/metrics/breakdown${windowQuery(input)}`,
  );
}

export function getMetricsVersion(
  runnerUrl: string,
  projectId: string,
  environmentId?: string,
): Promise<MetricsVersion> {
  const input: MetricsWindowInput = environmentId === undefined ? {} : { environmentId };
  return call<MetricsVersion>(
    runnerUrl,
    `/v2/projects/${encodeURIComponent(projectId)}/metrics/version${windowQuery(input)}`,
  );
}

export function getLogHistory(
  runnerUrl: string,
  projectId: string,
  input: MetricsWindowInput = {},
): Promise<string[]> {
  return call<string[]>(
    runnerUrl,
    `/v2/projects/${encodeURIComponent(projectId)}/logs${windowQuery(input)}`,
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
  return call<ErrorIssueList>(
    runnerUrl,
    `/v2/projects/${encodeURIComponent(projectId)}/errors${suffix}`,
  );
}

export function getErrorDetail(
  runnerUrl: string,
  projectId: string,
  fingerprint: string,
): Promise<ErrorIssueDetail> {
  return call<ErrorIssueDetail>(
    runnerUrl,
    `/v2/projects/${encodeURIComponent(projectId)}/errors/${encodeURIComponent(fingerprint)}`,
  );
}

export function triageError(
  runnerUrl: string,
  projectId: string,
  fingerprint: string,
  body: TriageErrorBody,
): Promise<{ ok: boolean }> {
  return call(
    runnerUrl,
    `/v2/projects/${encodeURIComponent(projectId)}/errors/${encodeURIComponent(fingerprint)}`,
    { body, method: "PATCH" },
  );
}

export function listEnv(
  runnerUrl: string,
  projectId: string,
  targetId?: string,
): Promise<EnvVarView[]> {
  const base = `/v2/projects/${encodeURIComponent(projectId)}/env`;
  const path =
    targetId === undefined || targetId === ""
      ? base
      : `${base}?target=${encodeURIComponent(targetId)}`;
  return call<EnvVarView[]>(runnerUrl, path);
}

export function setEnv(
  runnerUrl: string,
  projectId: string,
  body: SetEnvBody,
  targetId?: string,
): Promise<EnvVarView> {
  const base = `/v2/projects/${encodeURIComponent(projectId)}/env`;
  const path =
    targetId === undefined || targetId === ""
      ? base
      : `${base}?target=${encodeURIComponent(targetId)}`;
  return call<EnvVarView>(runnerUrl, path, {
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
  const base = `/v2/projects/${encodeURIComponent(projectId)}/env/${encodeURIComponent(name)}`;
  const path =
    targetId === undefined || targetId === ""
      ? base
      : `${base}?target=${encodeURIComponent(targetId)}`;
  return call(runnerUrl, path, { method: "DELETE" });
}

export function getSettings(runnerUrl: string, projectId: string): Promise<ProjectSettings> {
  return call<ProjectSettings>(runnerUrl, `/v2/projects/${encodeURIComponent(projectId)}/settings`);
}

export function patchSettings(
  runnerUrl: string,
  projectId: string,
  body: PatchSettingsBody,
): Promise<ProjectSettings> {
  return call<ProjectSettings>(
    runnerUrl,
    `/v2/projects/${encodeURIComponent(projectId)}/settings`,
    { body, method: "PATCH" },
  );
}

export function listDomains(runnerUrl: string, projectId: string): Promise<SettingsDomain[]> {
  return call<SettingsDomain[]>(runnerUrl, `/v2/projects/${encodeURIComponent(projectId)}/domains`);
}

export function addDomain(
  runnerUrl: string,
  projectId: string,
  body: AddDomainBody,
): Promise<SettingsDomain[]> {
  return call<SettingsDomain[]>(
    runnerUrl,
    `/v2/projects/${encodeURIComponent(projectId)}/domains`,
    { body, method: "POST" },
  );
}

export function verifyDomain(
  runnerUrl: string,
  projectId: string,
  body: VerifyDomainBody,
): Promise<SettingsDomain[]> {
  return call<SettingsDomain[]>(
    runnerUrl,
    `/v2/projects/${encodeURIComponent(projectId)}/domains/verify`,
    { body, method: "POST" },
  );
}

export function removeDomain(
  runnerUrl: string,
  projectId: string,
  hostname: string,
): Promise<SettingsDomain[]> {
  return call<SettingsDomain[]>(
    runnerUrl,
    `/v2/projects/${encodeURIComponent(projectId)}/domains/${encodeURIComponent(hostname)}`,
    { method: "DELETE" },
  );
}

export function getLimits(runnerUrl: string, projectId: string): Promise<SettingsLimits> {
  return call<SettingsLimits>(runnerUrl, `/v2/projects/${encodeURIComponent(projectId)}/limits`);
}

export function putLimits(
  runnerUrl: string,
  projectId: string,
  body: PutLimitsBody,
): Promise<SettingsLimits> {
  return call<SettingsLimits>(runnerUrl, `/v2/projects/${encodeURIComponent(projectId)}/limits`, {
    body,
    method: "PUT",
  });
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
  const base = `/v2/projects/${encodeURIComponent(projectId)}/data${suffix}`;
  return targetId === undefined || targetId === ""
    ? base
    : `${base}?target=${encodeURIComponent(targetId)}`;
}

export function listDatabases(
  runnerUrl: string,
  projectId: string,
  targetId?: string,
): Promise<D1Databases> {
  return call<D1Databases>(runnerUrl, dataPath(projectId, "/d1", targetId));
}

export function listTables(
  runnerUrl: string,
  projectId: string,
  database: string,
  targetId?: string,
): Promise<D1Tables> {
  return call<D1Tables>(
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
  return call<D1TableSchema>(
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
  return call<D1Rows>(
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
  return call<MutationResult>(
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
  return call<MutationResult>(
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
  return call<RawQueryResult>(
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
  return call<DoClasses>(runnerUrl, dataPath(projectId, "/do", targetId));
}

export function inspectDoClass(
  runnerUrl: string,
  projectId: string,
  className: string,
  targetId?: string,
): Promise<DoInspect> {
  return call<DoInspect>(
    runnerUrl,
    dataPath(projectId, `/do/${encodeURIComponent(className)}`, targetId),
  );
}

export function listBuckets(
  runnerUrl: string,
  projectId: string,
  targetId?: string,
): Promise<R2Buckets> {
  return call<R2Buckets>(runnerUrl, dataPath(projectId, "/r2", targetId));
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
  return call<R2Preview>(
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
  return call<R2File>(
    runnerUrl,
    `${dataPath(projectId, `/r2/${encodeURIComponent(bucket)}/object`)}?${params.toString()}`,
  );
}

/** Raw bytes as a `Blob`: the bearer travels in the `Authorization`
 * header, never in the URL — the returned object URL carries no token, so
 * it is safe to hand to a download link. */
export async function downloadObject(
  runnerUrl: string,
  projectId: string,
  bucket: string,
  key: string,
  signal?: AbortSignal,
  targetId?: string,
): Promise<Blob> {
  const grant = getGrant();
  if (grant === null || grant === "") {
    throw new RunnerError(401, "not_paired", "Pair with the runner first.");
  }
  const params = new URLSearchParams({ key });
  if (targetId !== undefined && targetId !== "") {
    params.set("target", targetId);
  }
  let res: Response;
  try {
    res = await fetch(
      `${runnerUrl}${dataPath(projectId, `/r2/${encodeURIComponent(bucket)}/object/raw`)}?${params.toString()}`,
      {
        headers: { authorization: `Bearer ${grant}` },
        redirect: "error",
        credentials: "omit",
        cache: "no-store",
        signal: signal ?? AbortSignal.timeout(V2_TIMEOUT_MS),
      },
    );
  } catch (error) {
    throw new RunnerError(
      0,
      "network_error",
      error instanceof Error
        ? `Cannot reach the runner: ${error.message}. Is the URL right and this origin allowed?`
        : "Cannot reach the runner.",
    );
  }
  if (!res.ok) {
    throw await readError(res);
  }
  return await res.blob();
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
  return Math.min(UPLOAD_TIMEOUT_MAX_MS, V2_TIMEOUT_MS + steps * UPLOAD_TIMEOUT_STEP_MS);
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
  const grant = getGrant();
  if (grant === null || grant === "") {
    throw new RunnerError(401, "not_paired", "Pair with the runner first.");
  }
  const params = new URLSearchParams({ key });
  if (targetId !== undefined && targetId !== "") {
    params.set("target", targetId);
  }
  const contentType = input.contentType ?? file.type;
  const headers: Record<string, string> = { authorization: `Bearer ${grant}` };
  if (contentType !== "") {
    headers["content-type"] = contentType;
  }
  let res: Response;
  try {
    res = await fetch(
      `${runnerUrl}${dataPath(projectId, `/r2/${encodeURIComponent(bucket)}/object`)}?${params.toString()}`,
      {
        method: "PUT",
        headers,
        body: file,
        redirect: "error",
        credentials: "omit",
        cache: "no-store",
        signal: input.signal ?? AbortSignal.timeout(uploadTimeoutMs(file.size)),
      } as RequestInit,
    );
  } catch (error) {
    throw new RunnerError(
      0,
      "network_error",
      error instanceof Error
        ? `Cannot reach the runner: ${error.message}. Is the URL right and this origin allowed?`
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
  return call<MutationResult>(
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
  return call<MutationResult>(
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
// The runner's streams authenticate with an `Authorization` header and
// recheck the grant on every frame, so the browser's `EventSource` cannot
// be used (it sends no headers). This reader parses the SSE framing over
// `fetch` instead: resolves on each `data:` frame, reconnects with
// backoff on drops, and stops on abort (callers abort on unmount).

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
  const grant = getGrant();
  if (grant === null || grant === "") {
    throw new RunnerError(401, "not_paired", "Pair with the runner first.");
  }
  const retries = options.retries ?? 5;
  let attempt = 0;
  let buffer = "";
  let pendingEvent = "message";

  const connect = async (): Promise<Response> => {
    const res = await fetch(`${runnerUrl}${path}`, {
      headers: { authorization: `Bearer ${grant}`, accept: "text/event-stream" },
      redirect: "error",
      credentials: "omit",
      cache: "no-store",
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
