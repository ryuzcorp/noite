// Instance kit models: project grid card derivation/filtering, deployment
// activity ordering, and the invite flow state machine + validation.

import { readFileSync } from "node:fs";
import { join } from "node:path";
import { renderHtml, render } from "ilha/test";
import { expect, test } from "vite-plus/test";

import { gitOriginFor, QuickstartTabs, quickstartCommands } from "./_instance-kit.tsx";
import type { AppMetric } from "./_lib/api.ts";
import {
  deploymentActivity,
  filterProjectCards,
  formatProjectUrl,
  initialInviteFlow,
  inviteCreated,
  inviteDraftChanged,
  inviteFailed,
  inviteReset,
  inviteStarted,
  inviteValidate,
  projectCardModels,
  requestSparkSeries,
  toggleInviteScope,
  type DeploymentWithProject,
  type ProjectView,
} from "./_lib/api-instance.ts";

function metric(bucketTs: string, requests: number): AppMetric {
  return {
    appId: "app",
    bucketTs,
    requests,
    errors: 0,
    p50Ms: 0,
    p95Ms: 0,
    memoryMaxBytes: 0,
    memoryAvgBytes: 0,
    cpuMs: 0,
  };
}

function project(overrides: Partial<ProjectView> = {}): ProjectView {
  return {
    id: "app-1",
    slug: "app",
    name: "",
    status: "running",
    desiredState: "running",
    createdAt: "2026-12-01T00:00:00Z",
    updatedAt: "2026-12-01T00:00:00Z",
    ...overrides,
  };
}

test("gitOriginFor swaps a leading api label for git, preserving scheme and port", () => {
  expect(gitOriginFor("https://api.noite.now")).toBe("https://git.noite.now");
  expect(gitOriginFor("https://api.noite.now/")).toBe("https://git.noite.now");
  expect(gitOriginFor("http://API.Noite.Now:8443")).toBe("http://git.noite.now:8443");
  expect(gitOriginFor("https://noite.now")).toBe("https://git.noite.now");
  expect(gitOriginFor("http://127.0.0.1:8787")).toBe("http://git.127.0.0.1:8787");
});

test("quickstart commands use the real origins and never a placeholder instance", () => {
  const commands = quickstartCommands("https://api.noite.now");
  expect(commands.cli).toBe("void connect https://api.noite.now\nvoid deploy");
  expect(commands.git).toContain("git remote add noite 'https://git.noite.now/<app-slug>'");
  expect(commands.git).toContain('git add -A && git commit -m "init"');
  expect(commands.git).toContain("git push noite main");
});

test("QuickstartTabs renders both real-origin tabs with Copy buttons", async () => {
  const html = await renderHtml(() => <QuickstartTabs apiOrigin="https://api.noite.now" />, {
    markers: false,
    snapshot: false,
  });
  expect(html).toContain("Void CLI");
  expect(html).toContain("Git Push");
  expect(html).toContain("void connect https://api.noite.now");
  expect(html).toContain("Copy Void CLI commands");
  expect(html).not.toContain("&lt;instance&gt;");
  expect(html).not.toContain("<instance>");

  const ui = render(() => <QuickstartTabs apiOrigin="https://api.noite.now" />);
  try {
    await ui.settled();
    await ui.dispatch('[role="tab"]:last-child', new MouseEvent("click", { bubbles: true }));
    await ui.settled();
    const text = ui.query<HTMLElement>('[role="tabpanel"]')?.textContent ?? "";
    expect(text).toContain("git remote add noite 'https://git.noite.now/<app-slug>'");
    expect(text).toContain("git push noite main");
    expect(text).toContain("deploy token as the password");
    expect(text).toContain("Copy Git Push commands");
  } finally {
    ui.unmount();
  }
});

test("instance pages contain no literal <instance> placeholder", () => {
  for (const file of ["_instance-kit.tsx", "i/[instance]/index.tsx", "i/[instance]/projects.tsx"]) {
    const source = readFileSync(join(import.meta.dirname, file), "utf8");
    expect(source).not.toContain("<instance>");
  }
});

test("formatProjectUrl prefers the runner url and otherwise derives from the base domain", () => {
  expect(formatProjectUrl(project({ url: "https://app.example.com" }), "noite.now")).toBe(
    "https://app.example.com",
  );
  expect(formatProjectUrl(project({ slug: "demo" }), "https://noite.now/")).toBe(
    "https://demo.noite.now",
  );
  expect(formatProjectUrl(project({ slug: "demo" }), "")).toBe("https://demo.noite.now");
});

test("requestSparkSeries sorts buckets oldest-first and keeps the last 24", () => {
  const rows: AppMetric[] = [];
  for (let hour = 23; hour >= 0; hour -= 1) {
    rows.push(metric(`2026-12-01T${String(hour).padStart(2, "0")}:00:00Z`, hour));
  }
  const series = requestSparkSeries(rows, 24);
  expect(series).toHaveLength(24);
  expect(series[0]).toBe(0);
  expect(series[23]).toBe(23);

  const older = [
    metric("2026-12-01T03:00:00Z", 3),
    metric("2026-12-01T01:00:00Z", 1),
    metric("2026-12-01T02:00:00Z", 2),
  ];
  expect(requestSparkSeries(older, 2)).toEqual([2, 3]);
  expect(requestSparkSeries(undefined, 24)).toEqual([]);
});

test("projectCardModels maps url, status, last deploy, and 24 h request total", () => {
  const projects = [
    project({
      id: "app-1",
      slug: "store",
      name: "Storefront",
      status: "running",
      url: "https://store.example.com",
      lastDeployment: {
        id: "dep-1",
        status: "serving",
        sha: "abcdef1234567890abcdef1234567890abcdef12",
        createdAt: "2026-12-01T10:00:00Z",
        commitMessage: "Ship cart",
      },
    }),
    project({
      id: "app-2",
      slug: "api",
      name: "  ",
      status: "failed",
      lastDeployment: null,
    }),
  ];
  const cards = projectCardModels(
    projects,
    {
      "app-1": [metric("2026-12-01T09:00:00Z", 4), metric("2026-12-01T10:00:00Z", 6)],
    },
    "noite.now",
  );
  expect(cards).toHaveLength(2);
  expect(cards[0]).toMatchObject({
    id: "app-1",
    name: "Storefront",
    status: "running",
    url: "https://store.example.com",
    requestTotal: 10,
  });
  expect(cards[0].lastDeploy).toEqual({
    id: "dep-1",
    sha: "abcdef1234567890abcdef1234567890abcdef12",
    shortSha: "abcdef1",
    status: "serving",
    at: "2026-12-01T10:00:00Z",
    message: "Ship cart",
  });
  expect(cards[1].name).toBe("api");
  expect(cards[1].url).toBe("https://api.noite.now");
  expect(cards[1].lastDeploy).toBeNull();
  expect(cards[1].requestTotal).toBe(0);
});

test("filterProjectCards narrows by query and exact status", () => {
  const cards = projectCardModels(
    [
      project({ id: "app-1", slug: "store", name: "Storefront", status: "running" }),
      project({ id: "app-2", slug: "api", name: "API", status: "failed" }),
      project({ id: "app-3", slug: "docs", name: "Docs", status: "running" }),
    ],
    {},
  );
  expect(filterProjectCards(cards, { query: "store", status: "" }).map((c) => c.id)).toEqual([
    "app-1",
  ]);
  expect(filterProjectCards(cards, { query: "", status: "running" }).map((c) => c.id)).toEqual([
    "app-1",
    "app-3",
  ]);
  expect(filterProjectCards(cards, { query: "APP-2", status: "failed" }).map((c) => c.id)).toEqual([
    "app-2",
  ]);
  expect(filterProjectCards(cards, { query: "nope", status: "" })).toEqual([]);
});

test("deploymentActivity sorts newest first and breaks timestamp ties by id", () => {
  const entries: DeploymentWithProject[] = [
    {
      project: project({ id: "app-1" }),
      deployment: {
        id: "dep-a",
        projectId: "app-1",
        sourceRef: "production",
        generation: 1,
        sha: "a".repeat(40),
        intent: "deploy",
        status: "serving",
        createdAt: "2026-12-01T10:00:00Z",
        updatedAt: "2026-12-01T10:00:00Z",
      },
    },
    {
      project: project({ id: "app-2" }),
      deployment: {
        id: "dep-b",
        projectId: "app-2",
        sourceRef: "production",
        generation: 1,
        sha: "b".repeat(40),
        intent: "deploy",
        status: "serving",
        createdAt: "2026-12-01T11:00:00Z",
        updatedAt: "2026-12-01T11:00:00Z",
      },
    },
    {
      project: project({ id: "app-3" }),
      deployment: {
        id: "dep-c",
        projectId: "app-3",
        sourceRef: "production",
        generation: 1,
        sha: "c".repeat(40),
        intent: "deploy",
        status: "failed",
        createdAt: "2026-12-01T10:00:00Z",
        updatedAt: "2026-12-01T10:00:00Z",
      },
    },
  ];
  expect(deploymentActivity(entries).map((entry) => entry.deployment.id)).toEqual([
    "dep-b",
    "dep-c",
    "dep-a",
  ]);
});

test("inviteValidate builds the request for instance, project, and target invites", () => {
  const instanceDraft = initialInviteFlow().draft;
  const instanceResult = inviteValidate(instanceDraft);
  expect(instanceResult).toEqual({
    ok: true,
    body: {
      scopes: ["project:read"],
      resource: { type: "instance" },
      ttl_secs: 7 * 86400,
    },
  });

  expect(inviteValidate({ ...instanceDraft, resourceKind: "project" })).toEqual({
    ok: false,
    error: "Enter the project id.",
  });
  expect(inviteValidate({ ...instanceDraft, resourceKind: "project", projectId: " app " })).toEqual(
    {
      ok: true,
      body: {
        scopes: ["project:read"],
        resource: { type: "project", project_id: "app" },
        ttl_secs: 7 * 86400,
      },
    },
  );
  expect(
    inviteValidate({
      ...instanceDraft,
      resourceKind: "target",
      projectId: "app",
      targetId: "preview-1",
      scopes: ["project:deploy", "project:read"],
      label: "  on-call  ",
      ttlDays: "3",
    }),
  ).toEqual({
    ok: true,
    body: {
      scopes: ["project:read", "project:deploy"],
      resource: { type: "target", project_id: "app", target_id: "preview-1" },
      label: "on-call",
      ttl_secs: 3 * 86400,
    },
  });
});

test("inviteValidate enforces the 1-30 day lifetime and target ids", () => {
  const draft = initialInviteFlow().draft;
  expect(inviteValidate({ ...draft, ttlDays: "0" }).ok).toBe(false);
  expect(inviteValidate({ ...draft, ttlDays: "31" }).ok).toBe(false);
  expect(inviteValidate({ ...draft, ttlDays: "1.5" }).ok).toBe(false);
  expect(inviteValidate({ ...draft, ttlDays: "30" }).ok).toBe(true);
  expect(inviteValidate({ ...draft, resourceKind: "target", projectId: "app" })).toEqual({
    ok: false,
    error: "Enter the project id and target id.",
  });
});

test("toggleInviteScope keeps project:read locked and orders known scopes", () => {
  const draft = initialInviteFlow().draft;
  expect(toggleInviteScope(draft, "project:read", false).scopes).toEqual(["project:read"]);
  const withDeploy = toggleInviteScope(draft, "project:deploy", true);
  expect(withDeploy.scopes).toEqual(["project:read", "project:deploy"]);
  expect(toggleInviteScope(withDeploy, "project:deploy", false).scopes).toEqual(["project:read"]);
});

test("invite flow moves editing -> creating -> created/failed and drops one-time URLs on edit", () => {
  const initial = initialInviteFlow();
  expect(initial.step).toBe("editing");
  expect(
    inviteCreated(initial, {
      id: "i",
      invite_path: "/p",
      invite_url: "https://x",
      expires_at: "x",
    }),
  ).toEqual(initial);

  const started = inviteStarted(initial);
  expect(started.step).toBe("creating");
  expect(inviteDraftChanged(started, { label: "ignored" })).toBe(started);

  const created = inviteCreated(started, {
    id: "invite-1",
    invite_path: "/signup#nio_t",
    invite_url: "https://id.noite.now/signup#nio_t",
    expires_at: "2026-12-20T00:00:00Z",
  });
  expect(created.step).toBe("created");
  if (created.step === "created") {
    expect(created.created.invite_url).toBe("https://id.noite.now/signup#nio_t");
  }

  const edited = inviteDraftChanged(created, { label: "second" });
  expect(edited.step).toBe("editing");
  expect(edited.draft.label).toBe("second");
  expect("created" in edited).toBe(false);

  const reset = inviteReset(created);
  expect(reset.step).toBe("editing");
  expect(reset.draft.label).toBe("");

  const failed = inviteFailed(started, "project:read: forbidden");
  expect(failed.step).toBe("failed");
  if (failed.step === "failed") {
    expect(failed.error).toBe("project:read: forbidden");
    expect(failed.draft.scopes).toEqual(["project:read"]);
  }
  expect(inviteReset(failed).step).toBe("editing");
});
