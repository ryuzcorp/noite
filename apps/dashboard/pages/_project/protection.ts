// Project Void access protection (`/api/v1/projects/{id}/protection`) and
// helpers for the project Access screen.

import { callRunner } from "../_shared/runner/transport.ts";

export interface ProjectProtection {
  protected: boolean;
  allowedGroups: string[];
}

function protectionPath(projectRef: string): string {
  return `/api/v1/projects/${encodeURIComponent(projectRef)}/protection`;
}

export function getProjectProtection(
  runnerUrl: string,
  projectRef: string,
): Promise<ProjectProtection> {
  return callRunner<ProjectProtection>(runnerUrl, protectionPath(projectRef));
}

export function putProjectProtection(
  runnerUrl: string,
  projectRef: string,
  body: ProjectProtection,
): Promise<ProjectProtection> {
  return callRunner<ProjectProtection>(runnerUrl, protectionPath(projectRef), {
    method: "PUT",
    body: { protected: body.protected, allowedGroups: body.allowedGroups },
  });
}

export function protectionChanged(saved: ProjectProtection, draft: ProjectProtection): boolean {
  if (saved.protected !== draft.protected) {
    return true;
  }
  if (saved.allowedGroups.length !== draft.allowedGroups.length) {
    return true;
  }
  const savedSet = new Set(saved.allowedGroups);
  return draft.allowedGroups.some((id) => !savedSet.has(id));
}
