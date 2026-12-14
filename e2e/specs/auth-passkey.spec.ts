import { expect, test } from "@playwright/test";

// Human auth (SPEC-V2 §4.4): invite redeem, logout, and login in a real
// browser against the lane runner. The lane grant carries `instance:admin`,
// so the spec mints its own throwaway invite, enrolls a passkey on a CDP
// virtual authenticator, and proves the session cookie lifecycle end to
// end. Untagged on purpose: a new test joins the release suite, and joining
// the `@fast` gate is a separate decision.
//
// The browser half of `admin init` shares this exact ceremony: `init` prints
// an enrollment link for `/auth/enroll#…`, which runs the same
// register/options+complete handlers the redeem page uses after its invite
// check (covered at Rust level by `init_is_one_time_and_recover…` plus the
// enroll handler tests).

const apiBase = process.env.E2E_API_BASE ?? "http://localhost:8080";

const grant = (): string => {
  const token = process.env.E2E_GRANT_TOKEN;

  if (token === undefined || token === "") {
    throw new Error("E2E_GRANT_TOKEN is required for the auth spec");
  }

  return token;
};

test("invite redeem enrolls a passkey; logout and login cycle the session", async ({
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

  // The invite URL carries the runner's public API origin (`api.<base>`);
  // every browser step stays on it, since the session cookie and the
  // WebAuthn ceremony are both bound to that exact origin.
  const { origin } = new URL(invite.invite_url);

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
    // Redeem: the page shows the granted scopes, then the virtual
    // authenticator answers the creation ceremony (UV satisfied by the
    // authenticator's isUserVerified).
    await page.goto(invite.invite_url);
    await expect(page.locator("#invite")).toContainText("project:read");
    await page.locator("#redeem").click();
    await page.waitForURL("**/auth/account");

    const jar = await context.cookies();
    const sessionCookie = jar.find((c) => c.name === "__Host-noite_session");

    expect(sessionCookie?.value).not.toBe("");
    expect(sessionCookie?.httpOnly).toBe(true);
    await expect(page.locator("#who")).toContainText("Signed in as");

    // The session authorizes /auth/* only: the versioned API stays
    // bearer-only, so the cookie must not reach /api/v1/* on this origin.
    const projectsWithCookie = await page.request.get(
      `${origin}/api/v1/projects`
    );

    expect(projectsWithCookie.status()).toBe(401);

    // The redeem page consumed the invite single-use: the same link is dead.
    const reused = await request.post(`${origin}/auth/token/info`, {
      data: { token: invite.invite_url.split("#")[1] },
    });

    // SAFETY: `/auth/token/info` answers a fixed shape (`kind` plus metadata);
    // the spec only reads `kind` and tolerates its absence on spent links.
    expect((await reused.json()) as { kind?: string }).not.toHaveProperty(
      "kind",
      "invite"
    );

    // Logout clears the session and lands on sign-in.
    await page.locator("#logout").click();
    await page.waitForURL("**/auth/signin**");

    const afterLogout = await context.cookies();

    expect(
      afterLogout.find((c) => c.name === "__Host-noite_session")
    ).toBeUndefined();

    // Signed out, the account page bounces to sign-in too.
    await page.goto(`${origin}/auth/account`);
    await page.waitForURL("**/auth/signin**");

    // Login with the same virtual passkey restores the session.
    await page.goto(`${origin}/auth/signin`);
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
