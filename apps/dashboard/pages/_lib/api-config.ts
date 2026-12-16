// Runner calls owned by the config surfaces (env secrets, labels, running
// state, triggers, deploy tokens, project delete). Existing endpoints stay in
// `runner.ts`; only the additions this slice needs live here.
//
// Transport mirrors `runner.ts`: same-origin proxy, CSRF header via
// `consoleFetch`, runner `{code, message}` errors mapped to `RunnerError`.

import type { EnvVarView } from "./api.ts";
import { consoleFetch } from "./console.ts";
import { API_TIMEOUT_MS, proxyUrl, retryAfterMs, RunnerError } from "./runner.ts";

interface RawResponse {
  status: number;
  ok: boolean;
  text: string;
  retryAfterMs: number | null;
}

async function send(
  proxyBase: string,
  path: string,
  options: { method?: string; body?: unknown; signal?: AbortSignal } = {},
): Promise<RawResponse> {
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
      signal: options.signal ?? AbortSignal.timeout(API_TIMEOUT_MS),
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
  const text = await res.text().catch(() => "");
  return {
    ok: res.ok,
    retryAfterMs: retryAfterMs(res.headers.get("retry-after")),
    status: res.status,
    text,
  };
}

function errorFrom(raw: RawResponse): RunnerError {
  try {
    const body = JSON.parse(raw.text) as Record<string, unknown>;
    if (typeof body["error"] === "string") {
      const description = body["error_description"];
      return new RunnerError(
        raw.status,
        body["error"],
        typeof description === "string" ? description : body["error"],
        raw.retryAfterMs,
      );
    }
    if (typeof body["code"] === "string" && typeof body["message"] === "string") {
      return new RunnerError(raw.status, body["code"], body["message"], raw.retryAfterMs);
    }
  } catch {
    // Falls through to the generic mapping.
  }
  if (raw.status === 404 && raw.text.trim() === "") {
    return new RunnerError(raw.status, "not_found", "Not found.", raw.retryAfterMs);
  }
  return new RunnerError(
    raw.status,
    "http_error",
    `Runner answered ${raw.status}.`,
    raw.retryAfterMs,
  );
}

async function call<T>(
  proxyBase: string,
  path: string,
  options: { method?: string; body?: unknown; signal?: AbortSignal } = {},
): Promise<T> {
  const raw = await send(proxyBase, path, options);
  if (!raw.ok) {
    throw errorFrom(raw);
  }
  if (raw.text.trim() === "") {
    return undefined as T;
  }
  try {
    return JSON.parse(raw.text) as T;
  } catch {
    throw new RunnerError(
      raw.status,
      "bad_response",
      "Runner answered with invalid JSON.",
      raw.retryAfterMs,
    );
  }
}

async function callVoid(
  proxyBase: string,
  path: string,
  options: { method?: string; body?: unknown; signal?: AbortSignal } = {},
): Promise<void> {
  const raw = await send(proxyBase, path, options);
  if (!raw.ok) {
    throw errorFrom(raw);
  }
}

function projectPath(projectId: string, suffix: string): string {
  return `/api/v1/projects/${encodeURIComponent(projectId)}${suffix}`;
}

function envPath(projectId: string, targetId?: string): string {
  const base = projectPath(projectId, "/env");
  return targetId === undefined || targetId === ""
    ? base
    : `${base}?target=${encodeURIComponent(targetId)}`;
}

// --- Environment -------------------------------------------------------------

/** `POST .../env` body; `secret` seals the value under the instance master key. */
export interface SetProjectEnvBody {
  name: string;
  value: string;
  secret?: boolean;
}

export function setProjectEnv(
  runnerUrl: string,
  projectId: string,
  body: SetProjectEnvBody,
  targetId?: string,
): Promise<EnvVarView> {
  return call<EnvVarView>(runnerUrl, envPath(projectId, targetId), { body, method: "POST" });
}

// --- Project labels ----------------------------------------------------------

/** `PATCH .../labels` body: upsert `set`, delete `unset`. */
export interface PatchLabelsBody {
  set?: Record<string, string>;
  unset?: string[];
}

export interface ProjectLabels {
  labels: Record<string, string>;
}

export function patchProjectLabels(
  runnerUrl: string,
  projectId: string,
  body: PatchLabelsBody,
): Promise<ProjectLabels> {
  return call<ProjectLabels>(runnerUrl, projectPath(projectId, "/labels"), {
    body,
    method: "PATCH",
  });
}

/** `DELETE /api/v1/projects/{id}` (202 accepted purge or 204 done). */
export function deleteProject(runnerUrl: string, projectId: string): Promise<void> {
  return callVoid(runnerUrl, projectPath(projectId, ""), { method: "DELETE" });
}

// --- Running state and fences ------------------------------------------------

export interface ProjectStateView {
  projectId: string;
  /** active | sleeping | held | suspended | expired. */
  state: string;
  updatedAt: string;
  updatedBy: string;
}

export function getProjectState(runnerUrl: string, projectId: string): Promise<ProjectStateView> {
  return call<ProjectStateView>(runnerUrl, projectPath(projectId, "/state"));
}

export function putProjectState(
  runnerUrl: string,
  projectId: string,
  state: string,
): Promise<ProjectStateView> {
  return call<ProjectStateView>(runnerUrl, projectPath(projectId, "/state"), {
    body: { state },
    method: "PUT",
  });
}

export interface QuiesceBody {
  idempotencyKey: string;
}

export interface FenceReceipt {
  projectId: string;
  fenceId: string;
  /** quiescing | quiesced | resuming | resumed. */
  state: string;
  priorState: string;
  priorDesired: string;
  holdState: string;
  startedAt: string;
  updatedAt: string;
  /** running | exited | killed | absent | blocked. */
  process: string;
  /** certified | unverified. */
  durability: string;
  retryable: boolean;
  detail: string;
  principalId: string;
  code?: string | null;
  quiescedAt?: string | null;
  resumedAt?: string | null;
}

export interface QuiesceResult {
  /** 200 certified, 202 pending, 409 incomplete or conflicting. */
  status: number;
  receipt: FenceReceipt;
}

/** `POST .../quiesce`: 409/202 still carry the fence receipt the UI needs. */
export async function quiesceProject(
  runnerUrl: string,
  projectId: string,
  body: QuiesceBody,
): Promise<QuiesceResult> {
  const raw = await send(runnerUrl, projectPath(projectId, "/quiesce"), {
    body,
    method: "POST",
  });
  if (raw.status === 200 || raw.status === 202 || raw.status === 409) {
    try {
      const parsed = JSON.parse(raw.text) as Partial<FenceReceipt>;
      if (typeof parsed.fenceId === "string") {
        return { receipt: parsed as FenceReceipt, status: raw.status };
      }
    } catch {
      // Falls through to the normal error mapping.
    }
  }
  throw errorFrom(raw);
}

export interface ResumeBody {
  fenceId: string;
}

export interface ResumeReceipt {
  projectId: string;
  fenceId: string;
  state: string;
  restoredState: string;
  restoredDesired: string;
  resumedAt: string;
  replay: boolean;
}

export function resumeProject(
  runnerUrl: string,
  projectId: string,
  body: ResumeBody,
): Promise<ResumeReceipt> {
  return call<ResumeReceipt>(runnerUrl, projectPath(projectId, "/resume"), {
    body,
    method: "POST",
  });
}

// --- Triggers (runner-observe) ----------------------------------------------

export interface TriggerCron {
  expression: string;
  lastRunAt?: string | null;
  lastStatus?: string | null;
  nextRunAt?: string | null;
}

export interface TriggerQueue {
  name: string;
  binding: string;
  role: "producer" | "consumer";
  backlog?: number | null;
}

export interface ProjectTriggers {
  crons: TriggerCron[];
  queues: TriggerQueue[];
}

export function getProjectTriggers(runnerUrl: string, projectId: string): Promise<ProjectTriggers> {
  return call<ProjectTriggers>(runnerUrl, projectPath(projectId, "/triggers"));
}

// --- Project deploy tokens (runner-core) ------------------------------------

export interface ProjectTokenSummary {
  id: string;
  name: string;
  scopes: string[];
  createdAt: string;
  expiresAt?: string | null;
  lastUsedAt?: string | null;
  revokedAt?: string | null;
}

export interface CreateProjectTokenBody {
  name: string;
  /** 1..90 days. */
  expiresInDays: number;
}

export interface ProjectTokenCreated extends ProjectTokenSummary {
  /** Shown once at creation; never persisted server-side in clear. */
  token: string;
}

export function listProjectTokens(
  runnerUrl: string,
  projectId: string,
): Promise<ProjectTokenSummary[]> {
  return call<ProjectTokenSummary[]>(runnerUrl, projectPath(projectId, "/tokens"));
}

export function createProjectToken(
  runnerUrl: string,
  projectId: string,
  body: CreateProjectTokenBody,
): Promise<ProjectTokenCreated> {
  return call<ProjectTokenCreated>(runnerUrl, projectPath(projectId, "/tokens"), {
    body,
    method: "POST",
  });
}

export function revokeProjectToken(
  runnerUrl: string,
  projectId: string,
  tokenId: string,
): Promise<void> {
  return callVoid(runnerUrl, projectPath(projectId, `/tokens/${encodeURIComponent(tokenId)}`), {
    method: "DELETE",
  });
}
