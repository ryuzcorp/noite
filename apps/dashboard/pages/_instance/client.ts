// Instance-plane runner client: endpoints the console instance pages call
// that are not already exposed by `runner.ts` (instance health, members,
// OIDC trust policies, audit, usage) plus the project/deployment shapes the
// runner-core slice adds. Same proxy transport as `runner.ts`: the console
// proxy injects the bearer, the browser only holds the session cookie.

import type {
  AppMetric,
  InviteRequest,
  InviteResponse,
  Project,
  ProjectPage,
  ProjectSyncStatus,
  TargetAttempt,
} from "../_shared/runner/api.ts";
import { shortSha } from "../_shared/runner/format.ts";
import { callRunner } from "../_shared/runner/transport.ts";
import { SCOPES } from "../_identity/scopes.ts";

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

export interface InstanceAiStatus {
  enabled: boolean;
  upstreamHost: string;
  aliases: number;
}

export interface InstanceEmailStatus {
  enabled: boolean;
  domain: string;
  recipients: "verified" | "any";
  monthlyLimit: number;
  minuteLimit: number;
}

export interface InstanceIdentityStatus {
  issuer: string;
}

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
  ai?: InstanceAiStatus;
  email?: InstanceEmailStatus;
  identity?: InstanceIdentityStatus;
}

export function getInstanceInfo(runnerUrl: string): Promise<InstanceInfo> {
  return callRunner<InstanceInfo>(runnerUrl, "/api/v1/instance");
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
  return callRunner<MemberSummary[]>(runnerUrl, "/api/v1/members");
}

export async function removeMember(runnerUrl: string, principalId: string): Promise<void> {
  await callRunner<unknown>(runnerUrl, `/api/v1/members/${encodeURIComponent(principalId)}`, {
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
  return callRunner<OidcTrustPolicy[]>(runnerUrl, "/api/v1/oidc-trust");
}

export function addOidcTrust(runnerUrl: string, body: AddOidcTrustBody): Promise<OidcTrustPolicy> {
  return callRunner<OidcTrustPolicy>(runnerUrl, "/api/v1/oidc-trust", { method: "POST", body });
}

export async function deleteOidcTrust(runnerUrl: string, id: string): Promise<void> {
  await callRunner<unknown>(runnerUrl, `/api/v1/oidc-trust/${encodeURIComponent(id)}`, {
    method: "DELETE",
  });
}

// --- Cello workload trust policies (`instance:admin`) ------------------------
//
// One policy per project: a worker JWT minted by the project's fleet
// exchanges for a short-lived project grant. Same snake_case wire shape as
// the OIDC trust policies above.

export interface WorkloadTrustPolicy {
  id: string;
  principal_id: string;
  project_id: string;
  scopes: string[];
  created_at: string;
}

export interface AddWorkloadTrustBody {
  project_id: string;
  scopes: string[];
}

export function listWorkloadTrust(runnerUrl: string): Promise<WorkloadTrustPolicy[]> {
  return callRunner<WorkloadTrustPolicy[]>(runnerUrl, "/api/v1/workload-trust");
}

export function addWorkloadTrust(
  runnerUrl: string,
  body: AddWorkloadTrustBody,
): Promise<WorkloadTrustPolicy> {
  return callRunner<WorkloadTrustPolicy>(runnerUrl, "/api/v1/workload-trust", {
    method: "POST",
    body,
  });
}

export async function deleteWorkloadTrust(runnerUrl: string, id: string): Promise<void> {
  await callRunner<unknown>(runnerUrl, `/api/v1/workload-trust/${encodeURIComponent(id)}`, {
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
  return callRunner<AuditPage>(runnerUrl, `/api/v1/audit${auditQuery(input)}`);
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
  return callRunner<UsagePage>(runnerUrl, `/api/v1/usage${usageQuery(input)}`);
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

/** Card model for one project; `rows` may be undefined while metrics load. */
export function projectCardModel(
  project: ProjectView,
  rows: readonly AppMetric[] | undefined,
  baseDomain = "noite.now",
): ProjectCardModel {
  const series = requestSparkSeries(rows, 24);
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
}

export function projectCardModels(
  projects: readonly ProjectView[],
  metricsByProject: Readonly<Record<string, readonly AppMetric[] | undefined>>,
  baseDomain = "noite.now",
): ProjectCardModel[] {
  return projects.map((project) =>
    projectCardModel(project, metricsByProject[project.id], baseDomain),
  );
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

// --- Project reads ------------------------------------------------------------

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
