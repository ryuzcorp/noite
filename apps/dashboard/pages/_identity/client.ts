// Noite ID operator invites (`instance:admin` only).
import { callRunner } from "../_shared/runner/transport.ts";
import type { InviteRequest, InviteResponse, InviteSummary } from "../_shared/runner/api.ts";
export function createInvite(runnerUrl: string, body: InviteRequest): Promise<InviteResponse> {
  return callRunner<InviteResponse>(runnerUrl, "/api/v1/invites", { method: "POST", body });
}

/** List this runner's invites, newest first (digests only, never tokens). */
export function listInvites(runnerUrl: string): Promise<InviteSummary[]> {
  return callRunner<InviteSummary[]>(runnerUrl, "/api/v1/invites");
}

/** Revoke an invite before it is redeemed. */
export function revokeInvite(runnerUrl: string, id: string): Promise<{ revoked: boolean }> {
  return callRunner<{ revoked: boolean }>(runnerUrl, `/api/v1/invites/${encodeURIComponent(id)}`, {
    method: "DELETE",
  });
}

// --- Projects & production deploys -----------------------------------------
