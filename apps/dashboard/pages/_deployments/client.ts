// Deployments, CI runs, and replay (`project:deploy` and friends).
import { callRunner } from "../_shared/runner/transport.ts";
import type {
  TargetAttempt,
  DeploymentLog,
  TriggerDeploymentBody,
  TriggerRollbackBody,
  StartReplayBody,
  StartReplayResult,
  ReplayRunSummary,
  ReplayDiff,
  ReplayDisplay,
  SchemaDump,
  QueueCiRunBody,
  CiRun,
  CiRunPage,
  CiRunLog,
  DeploymentPage,
} from "../_shared/runner/api.ts";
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
