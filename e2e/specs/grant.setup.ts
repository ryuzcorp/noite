import { expect, test as setup } from "@playwright/test";

import { grantToken, runnerApi } from "./helpers";

// Lane grant ceremony (replaces the old passkey `auth.setup`): the lane
// mints one scoped grant after boot (`docker/e2e-local.sh`, through the
// runner's local admin socket) and hands it over as `E2E_GRANT_TOKEN`. This
// project proves both lane credentials before any spec runs: the operator
// runner token on raw-port `/v1/*`, the grant on git smart-HTTP and
// `/api/v1/*`. No browser session is persisted — there is no control UI to be
// signed into — so the `e2e` project carries no `storageState`.
setup("lane grant reaches git and the versioned API", async ({ request }) => {
  const grant = grantToken();

  const readyRes = await request.get(
    `${process.env.E2E_API_BASE ?? "http://localhost:8080"}/ready`
  );

  expect(readyRes.ok()).toBe(true);

  const apps = await runnerApi<unknown[]>(request, "/v1/apps");
  expect(Array.isArray(apps)).toBe(true);

  const projects = await request.get(
    `${process.env.E2E_API_BASE ?? "http://localhost:8080"}/api/v1/projects`,
    { headers: { authorization: `Bearer ${grant}` } }
  );

  expect(projects.status()).toBe(200);

  const anonymous = await request.get(
    `${process.env.E2E_API_BASE ?? "http://localhost:8080"}/api/v1/projects`
  );

  expect(anonymous.status()).toBe(401);
});
