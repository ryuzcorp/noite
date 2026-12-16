// Instance-plane runner client: endpoints the console instance pages call
// that are not already exposed by `runner.ts` (instance health, members,
// OIDC trust policies, audit, usage) plus the project/deployment shapes the
// runner-core slice adds. Same proxy transport as `runner.ts`: the console
// proxy injects the bearer, the browser only holds the session cookie.

import type {
  AppMetric,
  InviteRequest,
  InviteResponse,
  InviteSummary,
  OAuthError,
  Project,
  RunnerErrorBody,
  TargetAttempt,
} from "./api.ts";
import { consoleFetch } from "./console.ts";
import { shortSha } from "./format.ts";
import { API_TIMEOUT_MS, listProjects, proxyUrl, retryAfterMs, RunnerError } from "./runner.ts";
import { SCOPES } from "./scopes.ts";

// Re-export the existing invite client functions/types so instance pages
// import everything runner-instance related from one module.
export { createInvite, listInvites, revokeInvite } from "./runner.ts";
export type { InviteRequest, InviteResponse, InviteSummary };

// --- Project / deployment shapes (runner-core additions) ---------------------

export interface ProjectLastDeployment {
  id: string;
  status: string;
  sha: string;
  createdAt: string;
  updatedAt?: string;
  commitMessage?: string;
}

/** `Project` plus the runner-core fields (`url`, `domains`, `lastDeployment`). */
export interface ProjectView extends Project {
  url?: string;
  domains?: string[];
  lastDeployment?: ProjectLastDeployment | null;
}

/** `TargetAttempt` plus the runner-core fields (`commitMessage`, `actor`, …). */
export interface DeploymentAttemptView extends TargetAttempt {
  commitMessage?: string;
  commitAuthor?: string;
  actor?: string;
  finishedAt?: string;
}

export interface DeploymentPageView {
  deployments: DeploymentAttemptView[];
  nextCursor?: string;
}

export interface EventsStreamQuery {
  projectId: string;
  channel?: string;
  cursor?: string;
  limit?: number;
}

/** Query string for `/api/v1/events/stream` (project-scoped feed). */
export function eventsStreamQuery(input: EventsStreamQuery): string {
  const query = new URLSearchParams();
  query.set("projectId", input.projectId);
  if (input.channel !== undefined && input.channel !== "") {
    query.set("channel", input.channel);
  }
  if (input.cursor !== undefined && input.cursor !== "") {
    query.set("cursor", input.cursor);
  }
  if (input.limit !== undefined) {
    query.set("limit", String(input.limit));
  }
  return query.toString();
}

// --- Instance health ---------------------------------------------------------

export interface InstanceInfo {
  version: string;
  celloVersion: string;
  platformVersion?: string;
  schemaVersion?: number | string;
  channel?: string;
  baseDomain?: string;
  startedAt: string;
  projects: number;
  tenancy: string;
}

export function getInstanceInfo(runnerUrl: string): Promise<InstanceInfo> {
  return call<InstanceInfo>(runnerUrl, "/api/v1/instance");
}

// --- Members (`instance:admin`) ----------------------------------------------

export interface MemberSummary {
  principalId: string;
  kind: string;
  displayName: string;
  email?: string | null;
  scopes: string[];
  resource: string;
  createdAt: string;
  lastSeenAt?: string | null;
  disabled: boolean;
  self: boolean;
}

export function listMembers(runnerUrl: string): Promise<MemberSummary[]> {
  return call<MemberSummary[]>(runnerUrl, "/api/v1/members");
}

export async function removeMember(runnerUrl: string, principalId: string): Promise<void> {
  await call<unknown>(runnerUrl, `/api/v1/members/${encodeURIComponent(principalId)}`, {
    method: "DELETE",
  });
}

// --- OIDC trust policies (`instance:admin`) ----------------------------------
//
// The runner wire shape is snake_case here (unlike the rest of the camelCase
// DTOs): mirror it exactly in both request and response types.

export interface OidcTrustPolicy {
  id: string;
  principal_id: string;
  label: string;
  repository: string;
  repository_id?: number | null;
  ref_pattern?: string | null;
  environment_pattern?: string | null;
  job_workflow_ref_pattern?: string | null;
  scopes: string[];
  type: string;
  project_id?: string | null;
  target_id?: string | null;
  created_at: string;
}

export interface AddOidcTrustBody {
  repository: string;
  repository_id?: number;
  ref_pattern?: string;
  environment_pattern?: string;
  job_workflow_ref_pattern?: string;
  scopes: string[];
  type: string;
  project_id?: string;
  target_id?: string;
  label?: string;
}

export function listOidcTrust(runnerUrl: string): Promise<OidcTrustPolicy[]> {
  return call<OidcTrustPolicy[]>(runnerUrl, "/api/v1/oidc-trust");
}

export function addOidcTrust(runnerUrl: string, body: AddOidcTrustBody): Promise<OidcTrustPolicy> {
  return call<OidcTrustPolicy>(runnerUrl, "/api/v1/oidc-trust", { method: "POST", body });
}

export async function deleteOidcTrust(runnerUrl: string, id: string): Promise<void> {
  await call<unknown>(runnerUrl, `/api/v1/oidc-trust/${encodeURIComponent(id)}`, {
    method: "DELETE",
  });
}

// --- Audit (`instance:audit` or `instance:admin`) ----------------------------

export interface AuditEntry {
  id: number;
  ts: string;
  actorId: string;
  grantId: string;
  label?: string | null;
  action: string;
  projectId?: string | null;
  targetId?: string | null;
  sha?: string | null;
  scopes: string[];
  outcome: string;
}

export interface AuditPage {
  entries: AuditEntry[];
  nextCursor?: number | null;
}

export interface AuditQueryInput {
  cursor?: string | number | null;
  limit?: number;
  project?: string;
}

/** Build the `/api/v1/audit` query string (empty when no filters are set). */
export function auditQuery(input: AuditQueryInput = {}): string {
  const query = new URLSearchParams();
  if (input.cursor !== undefined && input.cursor !== null && String(input.cursor) !== "") {
    query.set("cursor", String(input.cursor));
  }
  if (input.limit !== undefined) {
    query.set("limit", String(input.limit));
  }
  if (input.project !== undefined && input.project.trim() !== "") {
    query.set("project", input.project.trim());
  }
  const encoded = query.toString();
  return encoded === "" ? "" : `?${encoded}`;
}

/** Action filter applied over loaded audit entries (the runner filters by
 * project server-side; action matching is a client-side narrowing). */
export function filterAuditEntries(
  entries: readonly AuditEntry[],
  actionFilter: string,
): AuditEntry[] {
  const needle = actionFilter.trim().toLowerCase();
  if (needle === "") {
    return [...entries];
  }
  return entries.filter((entry) => entry.action.toLowerCase().includes(needle));
}

export function listAudit(runnerUrl: string, input: AuditQueryInput = {}): Promise<AuditPage> {
  return call<AuditPage>(runnerUrl, `/api/v1/audit${auditQuery(input)}`);
}

// --- Usage (`instance:usage` or `instance:admin`) ----------------------------

export interface UsageRecord {
  project: string;
  kind: string;
  window: string;
  value: number;
  recordId: string;
  sampledAt?: string | null;
  source?: string | null;
  gapMs?: number | null;
  builderMs?: number | null;
}

export interface UsagePage {
  feedVersion: number;
  records: UsageRecord[];
  nextCursor?: string | null;
  resumeCursor?: string | null;
}

export interface UsageQueryInput {
  project?: string;
  kind?: string;
  since?: string;
  cursor?: string | null;
  limit?: number;
}

export function usageQuery(input: UsageQueryInput = {}): string {
  const query = new URLSearchParams();
  if (input.project !== undefined && input.project.trim() !== "") {
    query.set("project", input.project.trim());
  }
  if (input.kind !== undefined && input.kind.trim() !== "") {
    query.set("kind", input.kind.trim());
  }
  if (input.since !== undefined && input.since !== "") {
    query.set("since", input.since);
  }
  if (input.cursor !== undefined && input.cursor !== null && input.cursor !== "") {
    query.set("cursor", input.cursor);
  }
  if (input.limit !== undefined) {
    query.set("limit", String(input.limit));
  }
  const encoded = query.toString();
  return encoded === "" ? "" : `?${encoded}`;
}

export function listUsage(runnerUrl: string, input: UsageQueryInput = {}): Promise<UsagePage> {
  return call<UsagePage>(runnerUrl, `/api/v1/usage${usageQuery(input)}`);
}

// --- Project helpers ---------------------------------------------------------

/** Fetch every project page (bounded): instance pages list all projects. */
export async function listAllProjects(runnerUrl: string): Promise<ProjectView[]> {
  const all: ProjectView[] = [];
  let cursor: string | undefined;
  for (let page = 0; page < 20; page += 1) {
    const result = (await listProjects(runnerUrl, cursor, 100)) as {
      projects: ProjectView[];
      nextCursor?: string;
    };
    all.push(...result.projects);
    if (result.nextCursor === undefined || result.nextCursor === "") {
      break;
    }
    cursor = result.nextCursor;
  }
  return all;
}

// --- Transport ---------------------------------------------------------------

async function readFailure(res: Response): Promise<RunnerError> {
  const text = await res.text().catch(() => "");
  const retryMs = retryAfterMs(res.headers.get("retry-after"));
  try {
    const body = JSON.parse(text) as Partial<RunnerErrorBody & OAuthError>;
    if (typeof body.error === "string") {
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
    // Fall through to the generic mapping below.
  }
  return new RunnerError(res.status, "http_error", `Runner answered ${res.status}.`, retryMs);
}

interface CallOptions {
  method?: string;
  body?: unknown;
  signal?: AbortSignal;
}

async function call<T>(proxyBase: string, path: string, options: CallOptions = {}): Promise<T> {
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
  if (!res.ok) {
    throw await readFailure(res);
  }
  if (res.status === 204) {
    return undefined as T;
  }
  const text = await res.text();
  if (text.trim() === "") {
    return undefined as T;
  }
  return JSON.parse(text) as T;
}

/** Narrow helper used by pages that only need an invite request object. */
export function inviteRequest(input: {
  scopes: readonly string[];
  resource: { type: string; project_id?: string; target_id?: string };
  label?: string;
  ttlSecs?: number;
}): InviteRequest {
  return {
    scopes: [...input.scopes],
    resource: input.resource,
    ...(input.label !== undefined && input.label !== "" ? { label: input.label } : {}),
    ...(input.ttlSecs !== undefined ? { ttl_secs: input.ttlSecs } : {}),
  };
}

// --- Project grid model ------------------------------------------------------

export function formatProjectUrl(project: ProjectView, baseDomain = "noite.now"): string {
  const explicit = typeof project.url === "string" ? project.url.trim() : "";
  if (explicit !== "") {
    return explicit;
  }
  const raw = baseDomain
    .trim()
    .replace(/^https?:\/\//iu, "")
    .replace(/\/+$/u, "");
  const domain = raw === "" ? "noite.now" : raw;
  return `https://${project.slug}.${domain}`;
}

/** Requests per bucket over the last `hours` hourly buckets, oldest first. */
export function requestSparkSeries(
  metrics: readonly AppMetric[] | undefined,
  hours = 24,
): number[] {
  if (metrics === undefined || metrics.length === 0) {
    return [];
  }
  const sorted = [...metrics].sort((a, b) => Date.parse(a.bucketTs) - Date.parse(b.bucketTs));
  return sorted.slice(-hours).map((metric) => metric.requests);
}

export interface ProjectCardModel {
  id: string;
  slug: string;
  name: string;
  status: string;
  desiredState: string;
  url: string;
  updatedAt: string;
  lastDeploy: {
    id: string;
    sha: string;
    shortSha: string;
    status: string;
    at: string;
    message: string;
  } | null;
  requests: number[];
  requestTotal: number;
}

export function projectCardModels(
  projects: readonly ProjectView[],
  metricsByProject: Readonly<Record<string, readonly AppMetric[] | undefined>>,
  baseDomain = "noite.now",
): ProjectCardModel[] {
  return projects.map((project) => {
    const series = requestSparkSeries(metricsByProject[project.id], 24);
    const last = project.lastDeployment ?? null;
    return {
      id: project.id,
      slug: project.slug,
      name: project.name.trim() === "" ? project.slug : project.name,
      status: project.status,
      desiredState: project.desiredState,
      url: formatProjectUrl(project, baseDomain),
      updatedAt: project.updatedAt,
      lastDeploy:
        last === null
          ? null
          : {
              id: last.id,
              sha: last.sha,
              shortSha: shortSha(last.sha),
              status: last.status,
              at: last.createdAt,
              message: last.commitMessage ?? "",
            },
      requests: series,
      requestTotal: series.reduce((sum, value) => sum + value, 0),
    };
  });
}

export interface ProjectFilter {
  query: string;
  status: string;
}

export function filterProjectCards(
  cards: readonly ProjectCardModel[],
  filter: ProjectFilter,
): ProjectCardModel[] {
  const needle = filter.query.trim().toLowerCase();
  const status = filter.status.trim().toLowerCase();
  return cards.filter((card) => {
    if (status !== "" && card.status.toLowerCase() !== status) {
      return false;
    }
    if (needle === "") {
      return true;
    }
    return (
      card.name.toLowerCase().includes(needle) ||
      card.slug.toLowerCase().includes(needle) ||
      card.id.toLowerCase().includes(needle) ||
      card.url.toLowerCase().includes(needle)
    );
  });
}

export function projectStatuses(projects: readonly { status: string }[]): string[] {
  return [...new Set(projects.map((project) => project.status))].sort();
}

// --- Activity model ----------------------------------------------------------

export interface DeploymentWithProject {
  project: ProjectView;
  deployment: DeploymentAttemptView;
}

/** Newest deployment first across every project. */
export function deploymentActivity(
  entries: readonly DeploymentWithProject[],
): DeploymentWithProject[] {
  return [...entries].sort((a, b) => {
    const at = Date.parse(a.deployment.createdAt);
    const bt = Date.parse(b.deployment.createdAt);
    if (Number.isFinite(at) && Number.isFinite(bt) && at !== bt) {
      return bt - at;
    }
    return b.deployment.id.localeCompare(a.deployment.id);
  });
}

// --- Invite flow model -------------------------------------------------------

export type InviteResourceKind = "instance" | "project" | "target";

export interface InviteDraft {
  scopes: readonly string[];
  resourceKind: InviteResourceKind;
  projectId: string;
  targetId: string;
  label: string;
  ttlDays: string;
}

export type InviteFlow =
  | { step: "editing"; draft: InviteDraft }
  | { step: "creating"; draft: InviteDraft }
  | { step: "created"; draft: InviteDraft; created: InviteResponse }
  | { step: "failed"; draft: InviteDraft; error: string };

const SCOPE_ORDER = SCOPES.map((option) => option.scope);

function sortScopes(scopes: readonly string[]): string[] {
  const unique = [...new Set(scopes)];
  return unique.sort((a, b) => {
    const ai = SCOPE_ORDER.indexOf(a);
    const bi = SCOPE_ORDER.indexOf(b);
    if (ai === -1 && bi === -1) {
      return a.localeCompare(b);
    }
    if (ai === -1) {
      return 1;
    }
    if (bi === -1) {
      return -1;
    }
    return ai - bi;
  });
}

export function initialInviteDraft(): InviteDraft {
  return {
    scopes: ["project:read"],
    resourceKind: "instance",
    projectId: "",
    targetId: "",
    label: "",
    ttlDays: "7",
  };
}

export function initialInviteFlow(): InviteFlow {
  return { step: "editing", draft: initialInviteDraft() };
}

export function toggleInviteScope(draft: InviteDraft, scope: string, on: boolean): InviteDraft {
  if (scope === "project:read") {
    return draft;
  }
  const rest = draft.scopes.filter((item) => item !== scope);
  const next = on ? [...rest, scope] : rest;
  return { ...draft, scopes: sortScopes(["project:read", ...next]) };
}

/** Patch the draft. Editing after a token was shown drops the one-time URL. */
export function inviteDraftChanged(state: InviteFlow, patch: Partial<InviteDraft>): InviteFlow {
  if (state.step === "creating") {
    return state;
  }
  return { step: "editing", draft: { ...state.draft, ...patch } };
}

export type InviteValidation = { ok: true; body: InviteRequest } | { ok: false; error: string };

export function inviteValidate(draft: InviteDraft): InviteValidation {
  const projectId = draft.projectId.trim();
  const targetId = draft.targetId.trim();
  if (draft.resourceKind === "project" && projectId === "") {
    return { ok: false, error: "Enter the project id." };
  }
  if (draft.resourceKind === "target" && (projectId === "" || targetId === "")) {
    return { ok: false, error: "Enter the project id and target id." };
  }
  const rawTtl = draft.ttlDays.trim();
  const days = Number(rawTtl);
  if (rawTtl === "" || !Number.isInteger(days) || days < 1 || days > 30) {
    return { ok: false, error: "Invite lifetime must be a whole number of days from 1 to 30." };
  }
  const scopes = sortScopes(
    draft.scopes.includes("project:read") ? draft.scopes : ["project:read", ...draft.scopes],
  );
  const resource =
    draft.resourceKind === "instance"
      ? { type: "instance" }
      : draft.resourceKind === "project"
        ? { type: "project", project_id: projectId }
        : { type: "target", project_id: projectId, target_id: targetId };
  const label = draft.label.trim();
  return {
    ok: true,
    body: inviteRequest({
      scopes,
      resource,
      label: label === "" ? undefined : label,
      ttlSecs: days * 86400,
    }),
  };
}

export function inviteStarted(state: InviteFlow): InviteFlow {
  if (state.step !== "editing" && state.step !== "failed") {
    return state;
  }
  return { step: "creating", draft: state.draft };
}

export function inviteCreated(state: InviteFlow, created: InviteResponse): InviteFlow {
  if (state.step !== "creating") {
    return state;
  }
  return { step: "created", draft: state.draft, created };
}

export function inviteFailed(state: InviteFlow, error: string): InviteFlow {
  if (state.step !== "creating") {
    return state;
  }
  return { step: "failed", draft: state.draft, error };
}

/** Clear the one-time token URL (or a failure) while keeping the draft. */
export function inviteReset(state: InviteFlow): InviteFlow {
  if (state.step === "creating") {
    return state;
  }
  return { step: "editing", draft: state.draft };
}
