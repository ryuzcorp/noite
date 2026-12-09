import { expect, test } from "@playwright/test";
import type { APIRequestContext } from "@playwright/test";

import { createApp, deleteApp, runnerCall } from "./helpers";

// Custom-domain ownership: the lane has no controllable DNS, so this covers
// the claim lifecycle that needs no real record — claim a hostname, see its
// status, watch Verify fail readably (no record), and remove it. The token
// match, first-to-verify-wins and rival-drop rules are covered by the
// runner's fake-resolver tests. The lane's tenancy decides the shape:
// `single` claims verify at once, `multi` and `hosted` stay pending until TXT
// proof (hosted strangers share base domains, so claims need proof too).
// All through the runner API with the operator role, no control UI.
const SLUG = `domains-${Date.now()}`;
const HOST = `${SLUG}.example.com`;
const MULTI = process.env.E2E_TENANCY !== "single";

interface DomainClaim {
  appId: string;
  hostname: string;
  status: "pending" | "verified";
  token: string;
}

const listDomains = async (
  request: APIRequestContext,
  appId: string
): Promise<DomainClaim[]> => {
  const res = await runnerCall(request, `/v1/apps/${appId}/domains?role=view`);
  expect(res.status).toBe(200);

  // SAFETY: the domains endpoint answers the claim list.
  return res.body as DomainClaim[];
};

test(
  "custom domain claim shows its status and verifies or fails readably",
  { tag: "@isolation" },
  async ({ request }) => {
    const { appId } = await createApp(request, {
      name: "Domains",
      slug: SLUG,
    });

    try {
      const added = await runnerCall(
        request,
        `/v1/apps/${appId}/domains?role=admin`,
        { body: { hostname: HOST }, method: "POST" }
      );

      expect(added.status).toBe(200);

      let claims = await listDomains(request, appId);
      const claim = claims.find((row) => row.hostname === HOST);
      expect(claim).toBeDefined();

      if (MULTI) {
        expect(claim?.status).toBe("pending");
        // The challenge the owner must publish as TXT.
        expect(claim?.token.length).toBeGreaterThan(0);

        const verify = await runnerCall(
          request,
          `/v1/apps/${appId}/domains/verify?role=admin`,
          { body: { hostname: HOST }, method: "POST" }
        );

        // No record exists for this name: the lookup fails, and the runner
        // names the missing TXT record instead of a generic error. Some
        // resolvers answer empty (missing record), others fail the lookup
        // outright (no such name) — both are readable 400s.
        expect(verify.status).toBe(400);
        expect(JSON.stringify(verify.body)).toMatch(
          /no TXT record|DNS lookup failed/u
        );

        // The failed verify leaves the claim pending, not verified.
        claims = await listDomains(request, appId);
        expect(claims.find((row) => row.hostname === HOST)?.status).toBe(
          "pending"
        );
      } else {
        expect(claim?.status).toBe("verified");
      }

      // Removal drops the claim: the list no longer names the hostname.
      const removed = await runnerCall(
        request,
        `/v1/apps/${appId}/domains/${encodeURIComponent(HOST)}?role=admin`,
        { method: "DELETE" }
      );

      expect(removed.status).toBe(200);

      claims = await listDomains(request, appId);
      expect(claims.some((row) => row.hostname === HOST)).toBe(false);
    } finally {
      await deleteApp(request, SLUG);
    }
  }
);
