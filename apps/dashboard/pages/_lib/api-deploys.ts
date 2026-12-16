// Deployment domain for the console: runner reads/writes for deployments,
// previews, cancel and KV namespace counts, plus the pure row, filter,
// timeline and KPI models the deploy pages render and test.
//
// Runner calls reuse `runner.ts`; only the endpoints it does not expose live
// here (`GET .../previews/{target}`, `POST .../deployments/{id}/cancel`,
// `GET .../data/kv`, and the extended project/attempt field views).

import type { AppMetric, Project, TargetAttempt, TargetSummary } from "./api.ts";
import { consoleFetch } from "./console.ts";
import {
  API_TIMEOUT_MS,
  deploymentStatus,
  getProject,
  proxyUrl,
  retryAfterMs,
  RunnerError,
  triggerDeployment,
  type ListDeploymentsInput,
} from "./runner.ts";
import { duration, shortSha, span, timeAgo } from "./format.ts";

/** `lastDeployment` summary added to Project by runner-core. */
export interface LastDeployment {
  id: string;
  status: string;
  sha: string;
  createdAt: string;
  updatedAt: string;
  commitMessage?: string | null;
}

/** Project plus the optional deploy-facing fields runner-core returns. */
export interface ProjectDeployView extends Project {
  url?: string | null;
  domains?: readonly string[] | null;
  lastDeployment?: LastDeployment | null;
}

/** Deployment attempt plus the optional commit/actor fields runner-core adds. */
export interface DeploymentAttempt extends TargetAttempt {
  commitMessage?: string | null;
  commitAuthor?: string | null;
  actor?: string | null;
  finishedAt?: string | null;
}

/** `GET .../previews/{target_id}`: one preview target and its flat hostname. */
export interface PreviewDetail {
  target: TargetSummary;
  url: string;
  urls: string[];
}

/** `GET .../data/kv`: bound KV namespaces. */
export interface KvBinding {
  binding: string;
  namespaceId: string;
}

async function readError(res: Response): Promise<RunnerError> {
  const text = await res.text().catch(() => "");
  const retry = retryAfterMs(res.headers.get("retry-after"));
  try {
    const body = JSON.parse(text) as Record<string, unknown>;
    if (typeof body["error"] === "string") {
      const message =
        typeof body["error_description"] === "string" ? body["error_description"] : body["error"];
      return new RunnerError(res.status, body["error"], message, retry);
    }
    if (typeof body["code"] === "string" && typeof body["message"] === "string") {
      return new RunnerError(res.status, body["code"], body["message"], retry);
    }
  } catch {
    // Falls through to the generic mapping below.
  }
  return new RunnerError(res.status, "http_error", `Runner answered ${res.status}.`, retry);
}

interface CallOptions {
  method?: string;
  body?: unknown;
  signal?: AbortSignal;
}

async function call<T>(runnerUrl: string, path: string, options: CallOptions = {}): Promise<T> {
  const headers: Record<string, string> = {};
  if (options.body !== undefined) {
    headers["content-type"] = "application/json";
  }
  let res: Response;
  try {
    res = await consoleFetch(proxyUrl(runnerUrl, path), {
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
  if (!res.ok) {
    throw await readError(res);
  }
  return (await res.json()) as T;
}

/** Project read preserving the optional deploy fields runner-core sends. */
export async function getProjectDeploys(
  runnerUrl: string,
  projectId: string,
): Promise<ProjectDeployView> {
  return (await getProject(runnerUrl, projectId)) as ProjectDeployView;
}

/** One deployment attempt (or v1 deploy row) preserving the optional fields. */
export async function getDeploymentAttempt(
  runnerUrl: string,
  projectId: string,
  deploymentId: string,
): Promise<DeploymentAttempt> {
  return (await deploymentStatus(runnerUrl, projectId, deploymentId)) as DeploymentAttempt;
}

/** One preview target's canonical flat URL. */
export function getPreviewDetail(
  runnerUrl: string,
  projectId: string,
  targetId: string,
): Promise<PreviewDetail> {
  return call<PreviewDetail>(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/previews/${encodeURIComponent(targetId)}`,
  );
}

/** Cancel an in-flight deployment. Returns the updated attempt on success. */
export function cancelDeployment(
  runnerUrl: string,
  projectId: string,
  deploymentId: string,
): Promise<DeploymentAttempt> {
  return call<DeploymentAttempt>(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/deployments/${encodeURIComponent(deploymentId)}/cancel`,
    { method: "POST" },
  );
}

/** Promote a preview's serving commit to production as a normal deploy. */
export function promoteDeployment(
  runnerUrl: string,
  projectId: string,
  sha: string,
  idempotencyKey?: string,
): Promise<DeploymentAttempt> {
  return triggerDeployment(runnerUrl, projectId, {
    intent: "promote",
    sha,
    ...(idempotencyKey === undefined ? {} : { idempotencyKey }),
  });
}

/** Bound KV namespaces (runner-observe's data route). */
export function listKvBindings(runnerUrl: string, projectId: string): Promise<KvBinding[]> {
  return call<KvBinding[]>(runnerUrl, `/api/v1/projects/${encodeURIComponent(projectId)}/data/kv`);
}

// --- Pure models -------------------------------------------------------------

const STATUS_LABELS: Record<string, string> = {
  serving: "Ready",
  running: "Ready",
  success: "Ready",
  ok: "Ready",
  queued: "Queued",
  building: "Building",
  checking: "Checking",
  staging: "Staging",
  migrating: "Migrating",
  activating: "Activating",
  deploying: "Deploying",
  failed: "Failed",
  error: "Failed",
  cancelled: "Cancelled",
  canceled: "Cancelled",
  stopped: "Stopped",
  superseded: "Superseded",
  stalled: "Stalled",
};

/** Sentence-case label matching the console kit's status vocabulary. */
export function deploymentStatusLabel(status: string | null | undefined): string {
  const word = (status ?? "").trim().toLowerCase();
  if (STATUS_LABELS[word] !== undefined) {
    return STATUS_LABELS[word];
  }
  return word === "" ? "Unknown" : word.charAt(0).toUpperCase() + word.slice(1).replace(/_/g, " ");
}

const IN_FLIGHT: Record<string, true> = {
  queued: true,
  building: true,
  checking: true,
  staging: true,
  migrating: true,
  activating: true,
  deploying: true,
  pending: true,
  in_progress: true,
};

/** True while the attempt can still change state. */
export function isInFlight(status: string | null | undefined): boolean {
  return IN_FLIGHT[(status ?? "").trim().toLowerCase()] === true;
}

const READY: Record<string, true> = {
  serving: true,
  success: true,
  running: true,
  ok: true,
};

/** True for a terminal successful attempt (a preview's serving commit). */
export function isReady(status: string | null | undefined): boolean {
  return READY[(status ?? "").trim().toLowerCase()] === true;
}

export interface DeploymentTargetLabel {
  kind: "production" | "preview";
  label: string;
}

/** `production` or `refs/heads/<branch>` (or a draft ref) → target display. */
export function deploymentTarget(sourceRef: string | null | undefined): DeploymentTargetLabel {
  const ref = (sourceRef ?? "").trim();
  if (ref === "" || ref === "production") {
    return { kind: "production", label: "Production" };
  }
  if (ref.startsWith("refs/heads/")) {
    return { kind: "preview", label: ref.slice("refs/heads/".length) };
  }
  if (ref.startsWith("refs/drafts/")) {
    return { kind: "preview", label: `draft ${ref.slice("refs/drafts/".length)}` };
  }
  return { kind: "preview", label: ref };
}

export interface DeploymentRow {
  id: string;
  sha: string;
  shortSha: string;
  commitMessage: string;
  targetKind: "production" | "preview";
  targetLabel: string;
  actor: string;
  status: string;
  statusLabel: string;
  createdAt: string;
  timeLabel: string;
  durationLabel: string;
  inFlight: boolean;
}

/** Display model for one deployment row. Tolerates absent optional fields. */
export function deploymentRow(attempt: DeploymentAttempt, now = Date.now()): DeploymentRow {
  const target = deploymentTarget(attempt.sourceRef);
  const status = (attempt.status ?? "").trim().toLowerCase();
  const inFlight = isInFlight(status);
  const createdAt = attempt.createdAt ?? "";
  const finishedAt =
    attempt.finishedAt ??
    (inFlight || createdAt === "" ? undefined : attempt.updatedAt || undefined);
  const durationLabel =
    finishedAt !== undefined
      ? span(createdAt, finishedAt)
      : inFlight && createdAt !== ""
        ? duration(Math.max(0, now - Date.parse(createdAt)))
        : "—";
  const message = (attempt.commitMessage ?? "").trim().split(/\r?\n/, 1)[0]?.trim() ?? "";
  return {
    id: attempt.id,
    sha: attempt.sha ?? "",
    shortSha: shortSha(attempt.sha),
    commitMessage: message,
    targetKind: target.kind,
    targetLabel: target.label,
    actor: (attempt.actor ?? attempt.commitAuthor ?? "").trim() || "—",
    status,
    statusLabel: deploymentStatusLabel(status),
    createdAt,
    timeLabel: timeAgo(createdAt, now),
    durationLabel,
    inFlight,
  };
}

/** Optional filter → runner query object; empty values are omitted. */
export function deploymentFilters(input: {
  status?: string;
  targetId?: string;
  cursor?: string;
  limit?: number;
}): ListDeploymentsInput {
  const out: ListDeploymentsInput = {};
  if (input.status !== undefined && input.status.trim() !== "") {
    out.status = input.status.trim();
  }
  if (input.targetId !== undefined && input.targetId.trim() !== "") {
    out.targetId = input.targetId.trim();
  }
  if (input.cursor !== undefined && input.cursor !== "") {
    out.cursor = input.cursor;
  }
  if (input.limit !== undefined) {
    out.limit = input.limit;
  }
  return out;
}

export interface FilterChoice {
  value: string;
  label: string;
}

/** Status filter choices: All plus every lifecycle word deployments use. */
export const DEPLOYMENT_STATUS_FILTERS: readonly string[] = [
  "",
  "serving",
  "queued",
  "building",
  "checking",
  "staging",
  "migrating",
  "activating",
  "failed",
  "cancelled",
  "superseded",
  "stopped",
];

/** Target filter choices: All targets, Production, then each preview. */
export function targetFilterChoices(targets: readonly TargetSummary[]): FilterChoice[] {
  const choices: FilterChoice[] = [{ value: "", label: "All targets" }];
  const seen = new Set<string>();
  const production: TargetSummary[] = [];
  const previews: TargetSummary[] = [];
  for (const target of targets) {
    const isProduction = target.kind === "production" || target.sourceRef === "production";
    (isProduction ? production : previews).push(target);
  }
  for (const target of [...production, ...previews]) {
    if (seen.has(target.id)) {
      continue;
    }
    seen.add(target.id);
    choices.push({ value: target.id, label: deploymentTarget(target.sourceRef).label });
  }
  return choices;
}

/** Merge live-refetched rows into the loaded list; optional status filter. */
export function mergeDeploymentRows(
  current: readonly DeploymentAttempt[],
  incoming: readonly DeploymentAttempt[],
  statusFilter = "",
): DeploymentAttempt[] {
  const byId = new Map<string, DeploymentAttempt>();
  for (const row of current) {
    byId.set(row.id, row);
  }
  for (const row of incoming) {
    byId.set(row.id, row);
  }
  const filter = statusFilter.trim().toLowerCase();
  const merged = [...byId.values()].filter(
    (row) => filter === "" || (row.status ?? "").trim().toLowerCase() === filter,
  );
  merged.sort((a, b) => {
    const at = Date.parse(a.createdAt);
    const bt = Date.parse(b.createdAt);
    if (Number.isFinite(at) && Number.isFinite(bt) && at !== bt) {
      return bt - at;
    }
    return (b.createdAt ?? "").localeCompare(a.createdAt ?? "");
  });
  return merged;
}

// --- Status timeline ---------------------------------------------------------

const TIMELINE_STAGES: readonly (readonly [string, string])[] = [
  ["queued", "Queued"],
  ["building", "Building"],
  ["checking", "Checking"],
  ["staging", "Staging"],
  ["migrating", "Migrating"],
  ["activating", "Activating"],
  ["serving", "Serving"],
];

const STAGE_ALIASES: Record<string, string> = {
  success: "serving",
  deploying: "staging",
};

export type StageState = "done" | "current" | "pending";

export interface TimelineStage {
  key: string;
  label: string;
  state: StageState;
  /** Known timestamp for this stage (ISO string), absent when unreported. */
  at?: string;
}

export interface TimelineOutcome {
  status: string;
  label: string;
  at?: string;
  tone: "ok" | "bad" | "idle";
}

export interface DeploymentTimeline {
  stages: TimelineStage[];
  outcome: TimelineOutcome | null;
}

const BAD_STATUS: Record<string, true> = {
  failed: true,
  error: true,
  cancelled: true,
  canceled: true,
  stopped: true,
  superseded: true,
  stalled: true,
};

/**
 * Derive the ordered lifecycle rail from the persisted attempt. The runner
 * only carries the current status plus `createdAt`, `updatedAt` and
 * `finishedAt`, so a stage timestamp is filled only where it is known:
 * queued gets `createdAt`, the active stage gets `updatedAt`, serving gets
 * `finishedAt ?? updatedAt`. Terminal non-serving outcomes append an outcome
 * line at `finishedAt ?? updatedAt`.
 */
export function deploymentTimeline(
  attempt: Pick<DeploymentAttempt, "status" | "createdAt" | "updatedAt" | "finishedAt">,
): DeploymentTimeline {
  const raw = (attempt.status ?? "").trim().toLowerCase();
  const status = STAGE_ALIASES[raw] ?? raw;
  const keys = TIMELINE_STAGES.map(([key]) => key);
  const index = keys.indexOf(status);
  const createdAt = attempt.createdAt ?? "";
  const updatedAt = attempt.updatedAt ?? "";
  const finishedAt = attempt.finishedAt ?? undefined;
  const terminalAt = finishedAt ?? (updatedAt !== "" ? updatedAt : undefined);

  if (index >= 0) {
    const doneAll = status === "serving";
    const stages: TimelineStage[] = TIMELINE_STAGES.map(([key, label], i) => {
      if (doneAll) {
        const at = i === 0 ? createdAt : key === "serving" ? terminalAt : undefined;
        return withAt({ key, label, state: "done" }, at);
      }
      if (i < index) {
        return withAt({ key, label, state: "done" }, i === 0 ? createdAt : undefined);
      }
      if (i === index) {
        return withAt({ key, label, state: "current" }, i === 0 ? createdAt : updatedAt);
      }
      return { key, label, state: "pending" };
    });
    if (!doneAll) {
      return { stages, outcome: null };
    }
    return {
      stages,
      outcome: {
        status,
        label: deploymentStatusLabel(status),
        tone: "ok",
        ...(terminalAt === undefined ? {} : { at: terminalAt }),
      },
    };
  }

  const failed = BAD_STATUS[raw] === true;
  const stages: TimelineStage[] = TIMELINE_STAGES.map(([key, label], i) =>
    i === 0 ? withAt({ key, label, state: "done" }, createdAt) : { key, label, state: "pending" },
  );
  return {
    stages,
    outcome: {
      status: raw === "" ? "unknown" : raw,
      label: deploymentStatusLabel(raw),
      tone: failed ? "bad" : "idle",
      ...(terminalAt === undefined ? {} : { at: terminalAt }),
    },
  };
}

function withAt(stage: TimelineStage, at: string | undefined): TimelineStage {
  return at === undefined || at === "" ? stage : { ...stage, at };
}

// --- 24 h KPI model ----------------------------------------------------------

export interface KpiSeries {
  total: number;
  series: number[];
}

export interface MetricKpis {
  requests: KpiSeries;
  errorRate: KpiSeries;
  p95: KpiSeries;
  cpu: KpiSeries;
}

/**
 * Fold hourly metric rows (oldest first) into the four overview KPIs:
 * total requests, error ratio, request-weighted p95 latency and CPU ms per
 * request, each with its per-hour sparkline series.
 */
export function metricKpis(rows: readonly AppMetric[]): MetricKpis {
  const ordered = [...rows].sort((a, b) => (a.bucketTs ?? "").localeCompare(b.bucketTs ?? ""));
  let requests = 0;
  let errors = 0;
  let p95Weighted = 0;
  let p95Plain = 0;
  let p95Buckets = 0;
  let cpuMs = 0;
  const requestSeries: number[] = [];
  const errorSeries: number[] = [];
  const p95Series: number[] = [];
  const cpuSeries: number[] = [];
  for (const row of ordered) {
    const req = finiteNonNegative(row.requests);
    const err = finiteNonNegative(row.errors);
    const p95 = finiteNonNegative(row.p95Ms);
    const cpu = finiteNonNegative(row.cpuMs);
    requests += req;
    errors += err;
    cpuMs += cpu;
    if (req > 0) {
      p95Weighted += p95 * req;
    }
    p95Plain += p95;
    p95Buckets += 1;
    requestSeries.push(req);
    errorSeries.push(req > 0 ? err / req : 0);
    p95Series.push(p95);
    cpuSeries.push(req > 0 ? cpu / req : 0);
  }
  return {
    requests: { total: requests, series: requestSeries },
    errorRate: { total: requests > 0 ? errors / requests : 0, series: errorSeries },
    p95: {
      total: requests > 0 ? p95Weighted / requests : p95Buckets > 0 ? p95Plain / p95Buckets : 0,
      series: p95Series,
    },
    cpu: { total: requests > 0 ? cpuMs / requests : 0, series: cpuSeries },
  };
}

function finiteNonNegative(value: number | null | undefined): number {
  return typeof value === "number" && Number.isFinite(value) && value > 0 ? value : 0;
}
