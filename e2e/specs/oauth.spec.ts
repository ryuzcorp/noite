import { createHash, randomBytes } from "node:crypto";

import { expect, test } from "@playwright/test";

// OAuth 2.1 authorization server (stack spec §4.4) end to end in a real
// browser against the lane runner: DCR-register a public client, enroll a
// passkey on a CDP virtual authenticator, run authorize → consent → code →
// token, prove the bearer authorizes `/api/v1/mcp`, then prove `prompt=none`
// re-authorizes silently on the stored consent and that refresh rotation
// hands over while replay burns the family. Untagged on purpose like the
// passkey spec: joining the release suite is decided separately.
//
// The consent decision goes through the real rendered form (top-level
// navigation POST), so the browser attaches the real Origin — regression
// cover for the `no-referrer` document policy that once sent `Origin: null`
// and killed interactive consent in every browser.

const apiBase = process.env.E2E_API_BASE ?? "http://localhost:8080";

const grant = (): string => {
  const token = process.env.E2E_GRANT_TOKEN;

  if (token === undefined || token === "") {
    throw new Error("E2E_GRANT_TOKEN is required for the oauth spec");
  }

  return token;
};

const form = (pairs: [string, string][]): string =>
  pairs
    .map(([k, v]) => `${encodeURIComponent(k)}=${encodeURIComponent(v)}`)
    .join("&");

test("oauth code flow, silent re-auth, and refresh rotation", async ({
  browser,
  request,
}) => {
  // Throwaway invite, instance-scoped: the lane grant's `instance:admin`
  // satisfies the exactness check.
  const inviteRes = await request.post(`${apiBase}/api/v1/invites`, {
    data: {
      label: "e2e-oauth",
      resource: { type: "instance" },
      scopes: ["project:read"],
    },
    headers: { authorization: `Bearer ${grant()}` },
  });

  expect(inviteRes.ok()).toBe(true);

  // SAFETY: the invites endpoint's shape is pinned by the runner's OpenAPI
  // snapshot and `inviteRes.ok()` above; the spec only reads these fields.
  const invite = (await inviteRes.json()) as {
    id: string;
    invite_url: string;
  };

  const inviteOrigin = new URL(invite.invite_url).origin;

  const apiPort = new URL(process.env.E2E_API_BASE ?? "http://localhost:8080")
    .port;

  // Redirect target: loopback http (the RFC 8252 shape DCR accepts
  // for native clients). The spec reads the issued code off the
  // consent POST's 302 response, so it never depends on loading the
  // callback URL.
  const redirectUri = `http://localhost:${apiPort}/oauth/cb`;

  // A public DCR client on that redirect: the non-browser shape the
  // MCP hosts and CLIs use.
  const registerRes = await request.post(`${apiBase}/oauth/register`, {
    data: {
      redirect_uris: [redirectUri],
      client_name: "e2e-oauth-client",
    },
  });

  expect(registerRes.ok()).toBe(true);

  // SAFETY: the DCR response shape is `{client_id, ...}`; the spec only
  // reads `client_id`.
  const registered = (await registerRes.json()) as { client_id: string };
  const clientId = registered.client_id;

  expect(clientId.startsWith("nc_")).toBe(true);

  const verifier = randomBytes(48).toString("base64url");

  const challenge = createHash("sha256").update(verifier).digest("base64url");

  const state = randomBytes(8).toString("hex");

  const authorizeParams = new URLSearchParams({
    client_id: clientId,
    redirect_uri: redirectUri,
    response_type: "code",
    scope: "project:read offline_access",
    state,
    code_challenge: challenge,
    code_challenge_method: "S256",
    resource: "noite:instance",
  }).toString();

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
    // Sign up on Noite ID: the virtual authenticator answers the creation
    // ceremony and the hand-off lands signed in on the API.
    await page.goto(invite.invite_url);
    await expect(page.locator("#invite")).toContainText("invitation");
    await page.locator("#signup").click();
    await page.waitForURL("**/auth/account");

    const apiOrigin = new URL(page.url()).origin;
    expect(apiOrigin).not.toBe(inviteOrigin);

    // First contact: the third-party client renders the consent page.
    await page.goto(`${apiOrigin}/oauth/authorize?${authorizeParams}`);
    await expect(page.locator("form[action='/oauth/consent']")).toBeVisible();
    await expect(page.locator("code")).toContainText(["project:read"]);

    // `offline_access` defaults off (refusing it must never silently
    // grant); this flow wants a refresh token, so check it explicitly.
    await page.locator('input[name="scope"][value="offline_access"]').check();

    const [consentRes] = await Promise.all([
      page.waitForResponse(
        (res) => res.url().endsWith("/oauth/consent") && res.status() === 302
      ),
      page.locator('button[value="allow"]').click(),
    ]);

    const consentLocation = consentRes.headers()["location"] ?? "";
    const consentUrl = new URL(consentLocation);

    expect(consentUrl.searchParams.get("state")).toBe(state);

    const code = consentUrl.searchParams.get("code");

    expect(code).not.toBeNull();

    // Exchange the code: the access bearer plus a refresh token, since the
    // client allows refresh and `offline_access` was approved.
    const tokenRes = await page.request.post(`${apiOrigin}/oauth/token`, {
      data: form([
        ["grant_type", "authorization_code"],
        ["code", code ?? ""],
        ["redirect_uri", redirectUri],
        ["client_id", clientId],
        ["code_verifier", verifier],
      ]),
      headers: { "content-type": "application/x-www-form-urlencoded" },
    });

    expect(tokenRes.status()).toBe(200);

    // SAFETY: the token endpoint's success shape is pinned by the runner's
    // OpenAPI snapshot; the spec only reads three fields.
    const tokens = (await tokenRes.json()) as {
      access_token: string;
      refresh_token?: string;
      scope: string;
    };

    expect(tokens.access_token.startsWith("nt_")).toBe(true);
    expect(tokens.refresh_token?.startsWith("rt_")).toBe(true);
    expect(tokens.scope).toBe("project:read");

    // The OAuth bearer authorizes the MCP endpoint.
    const mcpRes = await page.request.post(`${apiOrigin}/api/v1/mcp`, {
      data: {
        jsonrpc: "2.0",
        id: 7,
        method: "tools/list",
        params: {},
      },
      headers: { authorization: `Bearer ${tokens.access_token}` },
    });

    expect(mcpRes.status()).toBe(200);

    // SAFETY: JSON-RPC success shape is `{result, ...}`; the spec only
    // checks `result` exists.
    expect(
      ((await mcpRes.json()) as { result?: unknown }).result
    ).toBeDefined();

    // And the MCP 401 advertises the protected-resource discovery URL.
    const anonRes = await request.post(`${apiOrigin}/api/v1/mcp`, { data: {} });

    expect(anonRes.status()).toBe(401);
    expect(anonRes.headers()["www-authenticate"] ?? "").toContain(
      "resource_metadata="
    );

    // Silent re-auth: consent now covers the request, so `prompt=none`
    // returns a fresh code with no page.
    const silentRes = await page.request.get(
      `${apiOrigin}/oauth/authorize?${authorizeParams}&prompt=none`,
      { maxRedirects: 0 }
    );

    expect(silentRes.status()).toBe(302);

    const silentLocation = silentRes.headers()["location"] ?? "";
    const silentCode = new URL(silentLocation).searchParams.get("code");

    expect(silentCode).not.toBeNull();
    expect(silentCode).not.toBe(code);

    // Rotate the refresh token once, then replay the old one: the second
    // use burns the whole family.
    const refresh = tokens.refresh_token ?? "";

    const rotateRes = await page.request.post(`${apiOrigin}/oauth/token`, {
      data: form([
        ["grant_type", "refresh_token"],
        ["refresh_token", refresh],
        ["client_id", clientId],
      ]),
      headers: { "content-type": "application/x-www-form-urlencoded" },
    });

    expect(rotateRes.status()).toBe(200);

    // SAFETY: the token endpoint's success shape is pinned above
    // (`access_token`, `token_type`, `expires_in`, `scope`,
    // `refresh_token`); the spec only reads two fields.
    const rotated = (await rotateRes.json()) as {
      access_token: string;
      refresh_token: string;
    };

    expect(rotated.refresh_token.startsWith("rt_")).toBe(true);
    expect(rotated.refresh_token).not.toBe(refresh);

    const replayRes = await page.request.post(`${apiOrigin}/oauth/token`, {
      data: form([
        ["grant_type", "refresh_token"],
        ["refresh_token", refresh],
        ["client_id", clientId],
      ]),
      headers: { "content-type": "application/x-www-form-urlencoded" },
    });

    expect(replayRes.status()).toBe(400);

    // SAFETY: the token endpoint's error shape is `{error,
    // error_description}`; the spec only reads `error`.
    expect(((await replayRes.json()) as { error?: string }).error).toBe(
      "invalid_grant"
    );
  } finally {
    await cdp.send("WebAuthn.removeVirtualAuthenticator", {
      authenticatorId,
    });
    await context.close();
    // Hygiene: the invite row is spent; remove it so the lane lists stay
    // clean for the next file.
    await request.delete(`${apiBase}/api/v1/invites/${invite.id}`, {
      headers: { authorization: `Bearer ${grant()}` },
    });
  }
});
