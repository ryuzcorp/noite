// Project configuration: env vars, domains, settings, limits.
import { callRunner } from "../_shared/runner/transport.ts";
import type {
  EnvVarView,
  SetEnvBody,
  SettingsDomain,
  SettingsLimits,
  ProjectSettings,
  PatchSettingsBody,
  AddDomainBody,
  VerifyDomainBody,
  PutLimitsBody,
} from "../_shared/runner/api.ts";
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
