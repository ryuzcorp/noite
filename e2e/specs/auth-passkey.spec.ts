import { expect, test } from "@playwright/test";

// Human auth (stack spec §4.4): operator invites link a principal to a Noite
// ID account. The lane grant carries `instance:admin`, so the spec mints its
// own throwaway invite, creates a passkey on a CDP virtual authenticator at
// `id.<base>`, hands the browser back to `api.<base>` signed in, and proves
// the operator session cookie and Noite ID sign-out lifecycle end to end.
// Untagged on purpose: a new test joins the release suite, and joining the
// `@fast` gate is a separate decision.

const apiBase = process.env.E2E_API_BASE ?? "http://localhost:8080";

const grant = (): string => {
  const token = process.env.E2E_GRANT_TOKEN;

  if (token === undefined || token === "") {
    throw new Error("E2E_GRANT_TOKEN is required for the auth spec");
  }

  return token;
};

test("operator invite signs up on Noite ID; logout and login cycle the session", async ({
  browser,
  request,
}) => {
  // Throwaway invite, instance-scoped: the lane grant's `instance:admin`
  // satisfies the exactness check (it cannot grant more than it holds).
  const inviteRes = await request.post(`${apiBase}/api/v1/invites`, {
    data: {
      label: "e2e-auth-passkey",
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

  // The invite URL points at the identity host (`id.<base>`) where the
  // passkey ceremony runs; the hand-off lands signed in on `api.<base>`.
  const inviteOrigin = new URL(invite.invite_url).origin;

  const context = await browser.newContext();
  const page = await context.newPage();
  const cdp = await context.newCDPSession(page);
  // The lane's Chromium requires the virtual authenticator environment
  // explicitly enabled before an authenticator can be added.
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
    // ceremony, then the operator hand-off lands signed in on the API.
    await page.goto(invite.invite_url);
    await expect(page.locator("#invite")).toContainText("invitation");
    await page.locator("#signup").click();
    await page.waitForURL("**/auth/account");

    const apiOrigin = new URL(page.url()).origin;

    const jar = await context.cookies();
    const sessionCookie = jar.find((c) => c.name === "__Host-noite_session");

    expect(sessionCookie?.value).not.toBe("");
    expect(sessionCookie?.httpOnly).toBe(true);
    await expect(page.locator("#who")).toContainText("Signed in as");

    // The session authorizes /auth/* only: the versioned API stays
    // bearer-only, so the cookie must not reach /api/v1/* on this origin.
    const projectsWithCookie = await page.request.get(
      `${apiOrigin}/api/v1/projects`
    );

    expect(projectsWithCookie.status()).toBe(401);

    // The invitation is single-use: Noite ID refuses to start another
    // registration with the same token.
    const reused = await request.post(
      `${inviteOrigin}/identity/register/options`,
      {
        data: { invite_token: invite.invite_url.split("#")[1] },
        headers: { origin: inviteOrigin },
      }
    );

    expect(reused.status()).toBe(400);

    // Logout clears the operator session on the API and offers signing out
    // of Noite ID too.
    await page.locator("#logout").click();
    await expect(page.locator("#signed-out")).toBeVisible();
    await expect(page.locator("#id-logout")).toBeVisible();

    const afterLogout = await context.cookies();

    expect(
      afterLogout.find((c) => c.name === "__Host-noite_session")
    ).toBeUndefined();

    // Sign out of Noite ID, then the account page bounces all the way to
    // the identity sign-in page.
    await page.goto(`${inviteOrigin}/logout`);
    await page.getByRole("button", { name: "Sign out" }).click();
    await page.waitForURL("**/signin**");
    await page.goto(`${apiOrigin}/auth/account`);
    await page.waitForURL("**/signin**");

    // Login with the same virtual passkey hands the session back to the API.
    await page.locator("#login").click();
    await page.waitForURL("**/auth/account");
    const afterLogin = await context.cookies();

    expect(
      afterLogin.find((c) => c.name === "__Host-noite_session")?.value
    ).not.toBe("");
    await expect(page.locator("#who")).toContainText("Signed in as");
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
