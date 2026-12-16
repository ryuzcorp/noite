// Void platform email client for `/void/projects/{id}/email/*` (proxied to
// the instance API root by the console proxy allowlist) and pure helpers for
// the project Email screen.

import { callRunner } from "./runner.ts";

export interface EmailSettings {
  sharedDomain: string;
  emailAlias: string | null;
  domains: {
    projectSlug: string;
    management: string;
  };
  sharedInbound: {
    recipient: string;
    status: string;
    reason: string;
  };
}

export interface EmailAliasResult {
  alias: string;
  address: string;
  sharedInbound: {
    recipient: string;
    status: string;
    reason: string;
  };
}

export interface EmailUsage {
  month: string;
  suspended: boolean;
  attempts: number;
  limit: number;
  remaining: number;
  received: number;
}

export interface EmailDestination {
  id: string;
  address: string;
  status: string;
}

export interface EmailDestinationResult extends EmailDestination {
  verificationSent: boolean;
  platformVerificationPending: boolean;
}

export interface EmailDomainReadiness {
  status?: string;
  reason?: string;
  observedAt?: string;
}

export interface EmailDomain {
  domain: string;
  status: string;
  managed_by?: string;
  projectId?: string;
  readiness?: {
    inbound?: EmailDomainReadiness;
    outbound?: EmailDomainReadiness;
    management?: EmailDomainReadiness;
  };
  verification?: {
    type: string;
    name: string;
    value: string;
  };
  operationId?: string;
  operationStatus?: string;
}

export interface EmailLog {
  timestamp: string;
  direction: string;
  operationId: string;
  recipient: string;
  status: string;
  errorCode: string | null;
  providerReference: string | null;
}

function emailBase(projectId: string): string {
  return `/void/projects/${encodeURIComponent(projectId)}/email`;
}

export function getEmailSettings(runnerUrl: string, projectId: string): Promise<EmailSettings> {
  return callRunner<EmailSettings>(runnerUrl, `${emailBase(projectId)}/settings`);
}

export function setEmailAlias(
  runnerUrl: string,
  projectId: string,
  alias: string,
): Promise<EmailAliasResult> {
  return callRunner<EmailAliasResult>(runnerUrl, `${emailBase(projectId)}/alias`, {
    method: "PUT",
    body: { alias },
  });
}

export function getEmailUsage(runnerUrl: string, projectId: string): Promise<EmailUsage> {
  return callRunner<EmailUsage>(runnerUrl, `${emailBase(projectId)}/usage`);
}

export function listEmailDestinations(
  runnerUrl: string,
  projectId: string,
): Promise<EmailDestination[]> {
  return callRunner<EmailDestination[]>(runnerUrl, `${emailBase(projectId)}/destinations`);
}

export function addEmailDestination(
  runnerUrl: string,
  projectId: string,
  address: string,
): Promise<EmailDestinationResult> {
  return callRunner<EmailDestinationResult>(runnerUrl, `${emailBase(projectId)}/destinations`, {
    method: "POST",
    body: { address },
  });
}

export async function removeEmailDestination(
  runnerUrl: string,
  projectId: string,
  destinationId: string,
): Promise<void> {
  await callRunner<unknown>(
    runnerUrl,
    `${emailBase(projectId)}/destinations/${encodeURIComponent(destinationId)}`,
    { method: "DELETE" },
  );
}

export function listEmailDomains(runnerUrl: string, projectId: string): Promise<EmailDomain[]> {
  return callRunner<EmailDomain[]>(runnerUrl, `${emailBase(projectId)}/domains`);
}

export function addEmailDomain(
  runnerUrl: string,
  projectId: string,
  domain: string,
): Promise<EmailDomain> {
  return callRunner<EmailDomain>(runnerUrl, `${emailBase(projectId)}/domains`, {
    method: "POST",
    body: { domain },
  });
}

export function syncEmailDomain(
  runnerUrl: string,
  projectId: string,
  domain: string,
): Promise<EmailDomain> {
  return callRunner<EmailDomain>(
    runnerUrl,
    `${emailBase(projectId)}/domains/${encodeURIComponent(domain)}/sync`,
    { method: "POST" },
  );
}

export function rotateEmailDomain(
  runnerUrl: string,
  projectId: string,
  domain: string,
): Promise<EmailDomain> {
  return callRunner<EmailDomain>(
    runnerUrl,
    `${emailBase(projectId)}/domains/${encodeURIComponent(domain)}/rotate-secret`,
    { method: "POST", body: {} },
  );
}

export async function removeEmailDomain(
  runnerUrl: string,
  projectId: string,
  domain: string,
): Promise<void> {
  await callRunner<unknown>(
    runnerUrl,
    `${emailBase(projectId)}/domains/${encodeURIComponent(domain)}`,
    { method: "DELETE" },
  );
}

export function listEmailLogs(
  runnerUrl: string,
  projectId: string,
  limit = 100,
): Promise<{ logs: EmailLog[] }> {
  return callRunner<{ logs: EmailLog[] }>(
    runnerUrl,
    `${emailBase(projectId)}/logs?limit=${encodeURIComponent(String(limit))}`,
  );
}

// --- Pure helpers ------------------------------------------------------------

/** Shared-domain default sender: `<slug>+noreply@<domain>`. */
export function defaultSender(settings: {
  sharedDomain: string;
  domains: { projectSlug: string };
}): string {
  return `${settings.domains.projectSlug}+noreply@${settings.sharedDomain}`;
}

export function recipientPolicyLabel(policy: string): string {
  return policy === "any" ? "Any recipient" : "Only verified recipients";
}

export function instanceRecipientPolicyText(policy: string): string {
  return policy === "any" ? "any recipient" : "verified recipients only";
}

export interface EmailTxtRecord {
  type: "TXT";
  name: string;
  value: string;
}

/** The DNS TXT record proving ownership of a custom email domain. */
export function emailDomainTxtRecord(
  domain: Pick<EmailDomain, "domain" | "verification">,
): EmailTxtRecord {
  const name = domain.verification?.name.trim();
  const value = domain.verification?.value.trim();
  return {
    type: "TXT",
    name: name !== undefined && name !== "" ? name : `_noite-email.${domain.domain}`,
    value: value ?? "",
  };
}

export function emailStatusLabel(status: string): string {
  const word = status.toLowerCase();
  if (word === "ready" || word === "verified") {
    return "Verified";
  }
  if (word === "pending") {
    return "Pending";
  }
  return word === "" ? "Unknown" : word.charAt(0).toUpperCase() + word.slice(1);
}

/** Percentage of the monthly allowance used, clamped to 0..100. */
export function usagePercent(attempts: number, limit: number): number {
  if (!Number.isFinite(attempts) || !Number.isFinite(limit) || limit <= 0) {
    return 0;
  }
  return Math.min(100, Math.max(0, Math.round((attempts / limit) * 100)));
}

/** Earliest retained log timestamp for a recipient ("Added"); the platform
 * destinations route does not return a creation time. */
export function emailDestinationAddedAt(
  address: string,
  logs: readonly EmailLog[] | null | undefined,
): string | null {
  const needle = address.trim().toLowerCase();
  let earliest: string | null = null;
  let earliestMs = Number.POSITIVE_INFINITY;
  for (const log of logs ?? []) {
    if (log.recipient.trim().toLowerCase() !== needle) {
      continue;
    }
    const at = Date.parse(log.timestamp);
    if (Number.isFinite(at) && at < earliestMs) {
      earliestMs = at;
      earliest = log.timestamp;
    }
  }
  return earliest;
}

/** Earliest retained timestamp we can report for a custom domain ("Added"). */
export function emailDomainAddedAt(domain: EmailDomain): string | null {
  const observed =
    domain.readiness?.outbound?.observedAt ??
    domain.readiness?.management?.observedAt ??
    domain.readiness?.inbound?.observedAt;
  return observed === undefined || observed === "" ? null : observed;
}
