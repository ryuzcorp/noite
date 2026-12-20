// Logs, metrics, and error observability reads.
import { callRunner } from "../_shared/runner/transport.ts";
import type {
  TargetSummary,
  AppMetric,
  MetricsBreakdown,
  MetricsVersion,
  ErrorIssueList,
  ErrorIssueDetail,
  TriageErrorBody,
} from "../_shared/runner/api.ts";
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
