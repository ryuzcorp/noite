import { expect, test } from "@playwright/test";

import {
  E2E_SLUG,
  appGet,
  createApp,
  deleteApp,
  grantJson,
  grantToken,
  pushSampleApp,
  readSampleApp,
  runnerApi,
  runnerCall,
  waitForDeploy,
} from "./helpers";

// Full loop, headless: create app → stock-git push with the lane grant →
// deploy → serve on the raw fleet port → the versioned API agrees. Then the
// operator lever parks the fleet and brings it back, and the app serves
// again. No control UI anywhere: the runner API, git smart-HTTP and the
// fleet port are the whole surface.

interface V2Project {
  id: string;
  slug: string;
  status: string;
  desiredState: string;
  servingSha?: string;
}

const createdApps: string[] = [];

test.afterAll(async ({ request }) => {
  await deleteApp(request, E2E_SLUG);
  createdApps.splice(0);
});

test(
  "push to deploy serves traffic",
  { tag: ["@fast", "@isolation"] },
  async ({ request }) => {
    createdApps.push(E2E_SLUG);
    const grant = grantToken();

    const { appId } = await createApp(request, {
      name: "E2E App",
      slug: E2E_SLUG,
    });

    const sha = pushSampleApp(grant);

    const deploy = await waitForDeploy(request, appId, 8 * 60_000, sha);
    expect(deploy.status, deploy.log).toBe("success");

    const body = await readSampleApp(request, E2E_SLUG);
    expect(Number.isInteger(body.n)).toBe(true);

    // The versioned API reports the same reality: running, serving this SHA.
    const project = await grantJson<V2Project>(
      request,
      `/api/v1/projects/${appId}`
    );

    expect(project.slug).toBe(E2E_SLUG);
    expect(project.status).toBe("running");
    expect(project.servingSha).toBe(sha);

    // The operator lever parks the fleet...
    const stopped = await runnerCall(request, `/v1/apps/${appId}`, {
      body: { desiredState: "stopped" },
      method: "PATCH",
    });

    expect(stopped.status).toBe(200);

    await expect
      .poll(async () => {
        const app = await runnerApi<{ status: string }>(
          request,
          `/v1/apps/${appId}`
        );

        return app.status;
      })
      .toBe("stopped");

    // ...and brings it back: the app is running again and serves reads.
    const started = await runnerCall(request, `/v1/apps/${appId}`, {
      body: { desiredState: "running" },
      method: "PATCH",
    });

    expect(started.status).toBe(200);

    await expect
      .poll(async () => {
        const app = await runnerApi<{ status: string }>(
          request,
          `/v1/apps/${appId}`
        );

        return app.status;
      })
      .toBe("running");

    // A parked fleet wakes on edge traffic: one request through the edge
    // wakes it ("Running" then means spawned, not yet listening — a read in
    // that gap is refused, so keep polling the edge).
    await appGet(request, E2E_SLUG, "/?read=1", { timeout: 120_000 }).catch(
      () => null
    );
    await expect(async () => {
      const restarted = await readSampleApp(request, E2E_SLUG);
      expect(Number.isInteger(restarted.n)).toBe(true);
    }).toPass({ timeout: 60_000 });
  }
);
