import { expect, test } from "@playwright/test";
import type { APIRequestContext } from "@playwright/test";

import {
  appGet,
  appOrigin,
  createApp,
  deleteApp,
  grantToken,
  pushAppDir,
  runnerApi,
  runnerCall,
  tenantAuthority,
  waitForDeploy,
} from "./helpers";

const SOURCEMAPS_SLUG = "sourcemaps";

/** The app this spec creates, dropped afterwards: the account's app quota
 * is shared by the whole lane, and a leftover slug fails the next run's
 * create on it. */
const createdApps: string[] = [];

test.afterAll(async ({ request }) => {
  for (const slug of createdApps.splice(0)) {
    // oxlint-disable-next-line eslint/no-await-in-loop -- one delete at a time; each purges a fleet on the runner
    await deleteApp(request, slug);
  }
});

interface IngestKey {
  key: string;
  projectId: number;
}

interface ErrorIssue {
  fingerprint: string;
  message: string;
}

interface ErrorList {
  counts: { ignored: number; open: number; resolved: number };
  issues: ErrorIssue[];
}

interface ErrorFrame {
  function: string;
  inApp: boolean;
  location: string;
  mappedFunction?: string | null;
  mappedLocation?: string | null;
}

interface ErrorEvent {
  frames: ErrorFrame[];
  release: string;
  source: string;
  url: string;
}

interface ErrorDetail {
  events: ErrorEvent[];
  issue: ErrorIssue;
}

/** The errors endpoints answer the shapes above; the cast stays local to
 * the one read that names the shape. */
const asJson = <T>(
  // oxlint-disable-next-line anti-slop/no-unknown-parameters -- runnerCall parses the body at the HTTP boundary; only its static type is unknown here.
  body: unknown
): T =>
  // SAFETY: the caller names the exact response type of the endpoint it hit.
  body as T;

/** One open issue whose message contains `needle`, or null. */
const findIssue = async (
  request: APIRequestContext,
  appId: string,
  needle: string
): Promise<ErrorDetail | null> => {
  const listQuery = new URLSearchParams({ status: "open" });

  const listedRes = await runnerCall(
    request,
    `/v1/apps/${encodeURIComponent(appId)}/errors?${listQuery.toString()}`
  );

  expect(listedRes.status).toBe(200);
  const listed = asJson<ErrorList>(listedRes.body);

  for (const issue of listed.issues) {
    if (issue.message.includes(needle)) {
      // oxlint-disable-next-line eslint/no-await-in-loop -- one detail read per candidate; issues are few
      const detailRes = await runnerCall(
        request,
        `/v1/apps/${encodeURIComponent(appId)}/errors/${encodeURIComponent(issue.fingerprint)}`
      );

      expect(detailRes.status).toBe(200);
      const detail = asJson<ErrorDetail>(detailRes.body);

      return detail;
    }
  }

  return null;
};

// Source maps: a browser throw symbolicates to its original file, resolved
// from the deploy's stored maps. The browser SDK still default-posts to the
// removed control route `/api/<project>/envelope/`, so the spec reroutes
// that POST to the runner's public ingest inside the page (the only hop the
// interception owns is the SDK's URL concat; bundle, stack, ingest and
// symbolication are all real). Whether the runner should serve an SDK-compat
// path or document `tunnel:` instead is an open product question for Main.
test("browser errors symbolicate to original sources", async ({
  browser,
  request,
}) => {
  createdApps.push(SOURCEMAPS_SLUG);
  const apiBase = process.env.E2E_API_BASE ?? "http://localhost:8080";

  const grant = grantToken();

  const { appId } = await createApp(request, {
    name: "Sourcemaps",
    slug: SOURCEMAPS_SLUG,
  });

  const ingestQuery = new URLSearchParams({ role: "admin" });

  const ingestRes = await runnerCall(
    request,
    `/v1/apps/${encodeURIComponent(appId)}/errors/ingest-key?${ingestQuery.toString()}`
  );

  expect(ingestRes.status).toBe(200);
  const ingest = asJson<IngestKey>(ingestRes.body);

  pushAppDir(grant, new URL("../test/vite", import.meta.url), SOURCEMAPS_SLUG);
  const deploy = await waitForDeploy(request, appId);
  expect(deploy.status, deploy.log).toBe("success");

  // The deploy row's own log proves the maps step ran for this sha.
  const deployLog = await runnerApi<{ log: string }>(
    request,
    `/v1/apps/${appId}/deploys/${deploy.id}/log`
  );

  expect(deployLog.log).toMatch(/sourcemaps: /u);

  await expect
    .poll(
      async () => {
        const res = await appGet(
          request,
          SOURCEMAPS_SLUG,
          "/api/greeting"
        ).catch(() => null);

        return res?.ok() ? await res.json() : null;
      },
      { intervals: [1000], timeout: 60_000 }
    )
    .toEqual({ greeting: "hello from vite" });

  // --- a browser throw symbolicates to the original client source -----------
  const token = `${Date.now().toString(36)}${Math.random().toString(36).slice(2, 8)}`;

  const envelopeUrl = `${apiBase}/ingest/sentry/${ingest.projectId}/envelope/?sentry_key=${ingest.key}`;

  // The SDK posts same-origin to the page's host; reroute the bytes to the
  // runner in the test process (no CORS hop, no content change).
  const context = await browser.newContext();
  const page = await context.newPage();
  await page.route("**/envelope**", async (route) => {
    const posted = route.request().postDataBuffer();

    const forwarded = await fetch(envelopeUrl, {
      body: posted ? new Uint8Array(posted) : undefined,
      headers: { "content-type": "application/x-sentry-envelope" },
      method: "POST",
    });

    await route.fulfill({
      body: await forwarded.text(),
      status: forwarded.status,
    });
  });

  try {
    const dsn = `http://${ingest.key}@${tenantAuthority(SOURCEMAPS_SLUG)}/${ingest.projectId}`;

    const envelopePosted = page.waitForResponse("**/envelope**", {
      timeout: 60_000,
    });

    await page.goto(
      `${appOrigin(SOURCEMAPS_SLUG)}/?dsn=${encodeURIComponent(dsn)}&boom=${token}`
    );
    // The SDK captured the throw and posted the envelope (rerouted above);
    // the ingest poll below only starts once the post left the tab.
    await envelopePosted;
  } finally {
    await context.close();
  }

  await expect
    .poll(() => findIssue(request, appId, `e2e-boom-${token}`), {
      intervals: [2000],
      timeout: 90_000,
    })
    .not.toBeNull();

  // Symbolication lands after ingest: the issue can appear with raw frames
  // first, so poll until a frame carries its mapped location (still under
  // the same ceiling the issue-appeared poll above uses).
  await expect
    .poll(
      async () => {
        const current = await findIssue(request, appId, `e2e-boom-${token}`);
        const frames = current?.events.flatMap((event) => event.frames) ?? [];

        return (
          frames.find((frame) => frame.mappedLocation)?.mappedLocation ?? null
        );
      },
      { intervals: [2000], timeout: 90_000 }
    )
    .toContain("src/client.ts");
});
