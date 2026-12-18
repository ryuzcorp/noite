import { cpSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import nodePath from "node:path";

import { expect, test } from "@playwright/test";
import type { APIRequestContext, APIResponse } from "@playwright/test";

import {
  createApp,
  deleteApp,
  execGit,
  grantToken,
  pushAppDir,
  runnerCall,
  waitForDeploy,
} from "./helpers";

// Private preview browser sign-in (stack spec §5.3): an unauthenticated hit to
// a private preview challenges to the runner-owned
// `GET /api/v1/preview-auth?host=&return=`; a session whose principal holds
// `project:preview` mints a one-time host-bound code; the preview host
// exchanges it for a host-only `__noite_preview` cookie; the cookie serves
// the preview; tearing the preview down denies the cookie. Untagged on
// purpose: a new test joins the release suite, and joining the `@fast` gate
// is a separate decision.
//
// The browser signs up on the identity origin with a CDP virtual
// authenticator (invite link, exactly like the auth-passkey spec), lands on
// the API origin, and authorizes from there: preview hosts
// are reached with `Host`-header requests, the way the environments spec
// proves serving, because wildcard preview DNS does not resolve in the
// lane. Redirects are followed by hand (`maxRedirects: 0`), since the
// authorize step bounces at the API origin while the exchange must run
// through the edge.

const SLUG = "pvauth";
const SAMPLE = new URL("../test", import.meta.url);

const edgeBase = process.env.E2E_BASE_URL ?? "http://noite.localhost:8090";
const apiBase = process.env.E2E_API_BASE ?? "http://localhost:8080";

/** Push `source` as the `feature` branch of `slug` (main is pushed by
 * `pushAppDir`), so the app has a real ref that is not the default branch. */
const pushBranch = (grant: string, source: URL, slug: string): void => {
  const dir = mkdtempSync(nodePath.join(tmpdir(), `noite-${slug}-branch-`));

  try {
    cpSync(source, dir, { recursive: true });
    rmSync(nodePath.join(dir, ".git"), { force: true, recursive: true });

    const git = (args: string[]): string =>
      execGit(args, {
        cwd: dir,
        env: {
          GIT_AUTHOR_EMAIL: "e2e@noite.local",
          GIT_AUTHOR_NAME: "E2E",
          GIT_COMMITTER_EMAIL: "e2e@noite.local",
          GIT_COMMITTER_NAME: "E2E",
        },
      });

    git(["init", "-b", "main"]);
    git([
      "remote",
      "add",
      "origin",
      `http://git:${grant}@${(process.env.E2E_GIT_BASE ?? "http://localhost:8080/v1/git").replace(/^https?:\/\//u, "")}/${slug}`,
    ]);
    git(["add", "-A"]);
    git(["commit", "-m", `${slug} feature`]);
    git(["push", "origin", "main:refs/heads/feature"]);
  } finally {
    rmSync(dir, { force: true, recursive: true });
  }
};

interface EnvironmentRow {
  id: string;
  label: string;
}

const previewGet = (
  request: APIRequestContext,
  path: string,
  host: string,
  cookie?: string
): Promise<APIResponse> => {
  if (cookie === undefined) {
    return request.get(`${edgeBase}${path}`, {
      headers: { host },
      maxRedirects: 0,
      timeout: 60_000,
    });
  }

  return request.get(`${edgeBase}${path}`, {
    headers: { cookie, host },
    maxRedirects: 0,
    timeout: 60_000,
  });
};

test("private preview sign-in lands on the preview and dies with it", async ({
  browser,
  request,
}) => {
  const grant = grantToken();

  const { appId } = await createApp(request, {
    name: "Preview Auth",
    slug: SLUG,
  });

  let inviteId = "";

  try {
    pushAppDir(grant, SAMPLE, SLUG);
    pushBranch(grant, SAMPLE, SLUG);

    const created = await runnerCall(
      request,
      `/v1/apps/${appId}/environments`,
      { body: { branch: "feature", role: "push" }, method: "POST" }
    );

    expect(created.status, JSON.stringify(created.body)).toBe(200);

    const listed = await runnerCall(
      request,
      `/v1/apps/${appId}/environments?role=view`
    );

    expect(listed.status).toBe(200);

    // SAFETY: the environments endpoint answers a JSON array of rows.
    const env = (listed.body as EnvironmentRow[]).find(
      (row) => row.label === "feature"
    );

    expect(env).toBeDefined();
    const envId = env?.id ?? "";
    expect(envId).not.toBe("");

    const first = await waitForDeploy(request, appId, 8 * 60_000);
    expect(first.status, first.log).toBe("success");

    const previewHost = `feature.${SLUG}.noite.localhost`;

    // --- unauthenticated: the gate challenges to the runner-owned authorize
    const challenged = await previewGet(request, "/?read=1", previewHost);

    expect(challenged.status()).toBe(302);

    const authorizeUrl = new URL(
      challenged.headers()["location"] ?? "",
      edgeBase
    );

    expect(authorizeUrl.pathname).toBe("/api/v1/preview-auth");
    expect(authorizeUrl.searchParams.get("host")).toBe(previewHost);

    // --- invite with project:preview, redeem with a virtual passkey --------
    const inviteRes = await request.post(`${apiBase}/api/v1/invites`, {
      data: {
        label: "e2e-preview-auth",
        resource: { project_id: appId, type: "project" },
        scopes: ["project:preview"],
      },
      headers: { authorization: `Bearer ${grant}` },
    });

    expect(inviteRes.ok()).toBe(true);

    // SAFETY: the invites endpoint's shape is pinned by the runner's
    // OpenAPI snapshot and `inviteRes.ok()` above.
    const invite = (await inviteRes.json()) as {
      id: string;
      invite_url: string;
    };

    inviteId = invite.id;

    const context = await browser.newContext();
    const page = await context.newPage();
    const cdp = await context.newCDPSession(page);
    await cdp.send("WebAuthn.enable", { enableUI: false });

    // SAFETY: `addVirtualAuthenticator` always resolves with the new
    // authenticator's id per the CDP WebAuthn domain contract.
    const { authenticatorId } = (await cdp.send(
      "WebAuthn.addVirtualAuthenticator",
      {
        options: {
          hasResidentKey: true,
          hasUserVerification: true,
          automaticPresenceSimulation: true,
          isUserVerified: true,
          protocol: "ctap2",
          transport: "internal",
        },
      }
    )) as { authenticatorId: string };

    try {
      await page.goto(invite.invite_url);
      await expect(page.locator("#invite")).toContainText("invitation");
      await page.locator("#signup").click();
      await page.waitForURL("**/auth/account");

      const jar = await context.cookies();

      const sessionCookie = jar.find((c) => c.name === "__Host-noite_session");

      expect(sessionCookie?.value).not.toBe("");

      // --- authorize with the session: a one-time code for this host -----
      // The authorize URL came from the gate, so it is the exact challenge
      // the preview bounced to; the browser context carries the session.
      const authorized = await page.request.get(authorizeUrl.toString(), {
        maxRedirects: 0,
      });

      expect(authorized.status()).toBe(302);

      const handBack = new URL(
        authorized.headers()["location"] ?? "",
        authorizeUrl
      );

      expect(handBack.pathname).toBe("/__noite/preview-auth");
      const code = handBack.searchParams.get("code") ?? "";
      expect(code).not.toBe("");

      // --- exchange on the preview host through the edge -------------------
      // Only the path and code travel: the exchange must run against the
      // edge with the preview Host, not the API origin and port the
      // authorize step bounced at.
      const exchanged = await previewGet(
        request,
        `${handBack.pathname}${handBack.search}`,
        previewHost
      );

      expect(exchanged.status()).toBe(302);
      const setCookie = exchanged.headers()["set-cookie"] ?? "";

      expect(setCookie).toContain("__noite_preview=");
      expect(setCookie).toContain("HttpOnly");
      expect(setCookie).toContain("SameSite=Lax");
      expect(setCookie).not.toContain("Domain=");

      const previewCookie = (setCookie.split(";")[0] ?? "").trim();

      expect(previewCookie).not.toBe("");

      // --- the cookie serves the preview ------------------------------------
      const served = await previewGet(
        request,
        "/?read=1",
        previewHost,
        previewCookie
      );

      expect(served.status()).toBe(200);
      // SAFETY: the sample counter answers { n } on ?read=1.
      expect(
        Number.isInteger(((await served.json()) as { n?: unknown }).n)
      ).toBe(true);

      // --- the code is single-use -------------------------------------------
      const replayed = await previewGet(
        request,
        `${handBack.pathname}${handBack.search}`,
        previewHost
      );

      expect(replayed.status()).toBe(400);

      // --- tearing the preview down denies the cookie -----------------------
      const deleted = await runnerCall(
        request,
        `/v1/apps/${appId}/environments/${envId}?role=admin`,
        { method: "DELETE" }
      );

      expect(deleted.status, JSON.stringify(deleted.body)).toBe(200);

      const denied = await previewGet(
        request,
        "/?read=1",
        previewHost,
        previewCookie
      );

      expect([302, 404]).toContain(denied.status());
    } finally {
      await cdp.send("WebAuthn.removeVirtualAuthenticator", {
        authenticatorId,
      });
      await context.close();
    }
  } finally {
    if (inviteId !== "") {
      await request.delete(`${apiBase}/api/v1/invites/${inviteId}`, {
        headers: { authorization: `Bearer ${grant}` },
      });
    }

    await deleteApp(request, SLUG);
  }
});
