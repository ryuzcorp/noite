// Project error alerts API client (GET/PUT /api/v1/projects/{id}/alerts)
// and the recipient draft parser. Same-origin console proxy rules as the
// other observe clients: cookies + CSRF header, never a bearer.

import { callRunner } from "../_shared/runner/transport.ts";

export interface ProjectAlerts {
  enabled: boolean;
  recipients: string[];
  defaultRecipients: string[];
  usesDefaultRecipients: boolean;
  smtpConfigured: boolean;
  disabledReason?: string;
}

export interface ProjectAlertsInput {
  enabled: boolean;
  recipients: string[];
}

export function getProjectAlerts(runnerUrl: string, projectId: string): Promise<ProjectAlerts> {
  return callRunner<ProjectAlerts>(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/alerts`,
  );
}

export function putProjectAlerts(
  runnerUrl: string,
  projectId: string,
  body: ProjectAlertsInput,
): Promise<ProjectAlerts> {
  return callRunner<ProjectAlerts>(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/alerts`,
    { method: "PUT", body },
  );
}

/** Parse a comma, newline or whitespace separated recipient draft. */
export function parseRecipients(draft: string): string[] {
  return draft
    .split(/[\s,;]+/u)
    .map((entry) => entry.trim())
    .filter((entry) => entry !== "");
}
