import { expect, test } from "vite-plus/test";
import { renderHtml } from "ilha/test";

import { sanitizeErrorHint } from "./i/[instance]/p/[project]/labs/replay.tsx";
import {
  activeTabFor,
  deriveGitUrl,
  DeployDialog,
  DeploymentsSubNav,
  gitDeployCommands,
  ObservabilitySubNav,
  ProjectTabs,
  RepoOriginBar,
  SettingsSubNav,
  sourceModeOf,
  tabForRoute,
  TOP_TABS,
  voidDeployCommands,
} from "./_project-kit.tsx";

test("deriveGitUrl prefers an explicit non-empty origin", () => {
  expect(deriveGitUrl("https://api.noite.dev", "app", "https://github.com/acme/app.git")).toBe(
    "https://github.com/acme/app.git",
  );
  expect(deriveGitUrl("https://api.noite.dev", "app", "  https://github.com/acme/app.git  ")).toBe(
    "https://github.com/acme/app.git",
  );
});

test("deriveGitUrl strips a leading api. prefix from the API hostname", () => {
  expect(deriveGitUrl("https://api.noite.dev", "app")).toBe("https://git.noite.dev/app");
  expect(deriveGitUrl("https://api.example.com", "shop")).toBe("https://git.example.com/shop");
  expect(deriveGitUrl("https://console.noite.dev", "app")).toBe(
    "https://git.console.noite.dev/app",
  );
});

test("deriveGitUrl falls back to git.localhost when the origin cannot be parsed", () => {
  expect(deriveGitUrl("", "app")).toBe("https://git.localhost/app");
  expect(deriveGitUrl("/api", "app")).toBe("https://git.localhost/app");
  expect(deriveGitUrl("not a url", "app")).toBe("https://git.localhost/app");
  expect(deriveGitUrl("not a url", "app", "   ")).toBe("https://git.localhost/app");
});

test("sourceModeOf prefers explicit mode, then gitUrl, else unlinked", () => {
  expect(sourceModeOf({ slug: "a", sourceMode: "void" })).toBe("void");
  expect(sourceModeOf({ slug: "a", sourceMode: "git", gitUrl: "" })).toBe("git");
  expect(sourceModeOf({ slug: "a", sourceMode: "unlinked", gitUrl: "https://git.x/a" })).toBe(
    "unlinked",
  );
  expect(sourceModeOf({ slug: "a", gitUrl: "https://git.x/a" })).toBe("git");
  expect(sourceModeOf({ slug: "a", gitUrl: "   " })).toBe("unlinked");
  expect(sourceModeOf({ slug: "a" })).toBe("unlinked");
});

test("deriveGitUrl rejects malicious explicit origins and accepts loopback http", () => {
  const bad = [
    "https://git.noite.dev/app\ngit push",
    "https://git.noite.dev/app; rm -rf /",
    "https://git.noite.dev/app$(id)",
    "https://git.noite.dev/app`id`",
    'https://git.noite.dev/app"x',
    "https://user:pass@git.noite.dev/app",
    "http://git.noite.dev/app",
    "file:///etc/passwd",
    "javascript:alert(1)",
    "https://git.noite.dev/app with space",
    "https://git.noite.dev/a'pp",
  ];
  for (const explicit of bad) {
    expect(deriveGitUrl("https://api.noite.dev", "app", explicit)).toBeNull();
  }
  expect(deriveGitUrl("https://api.noite.dev", "app", "http://localhost:3000/acme/app")).toBe(
    "http://localhost:3000/acme/app",
  );
  expect(deriveGitUrl("https://api.noite.dev", "app", "http://foo.localhost:3000/x")).toBe(
    "http://foo.localhost:3000/x",
  );
  expect(deriveGitUrl("https://api.noite.dev", "app", "http://127.0.0.1:3000/x")).toBe(
    "http://127.0.0.1:3000/x",
  );
  expect(deriveGitUrl("https://api.noite.dev", "app", "http://[::1]:3000/x")).toBe(
    "http://[::1]:3000/x",
  );
});

test("deriveGitUrl returns null when new-runner sourceMode has no explicit origin", () => {
  expect(deriveGitUrl("https://api.noite.dev", "app", undefined, "git")).toBeNull();
  expect(deriveGitUrl("https://api.noite.dev", "app", "", "void")).toBeNull();
  expect(deriveGitUrl("https://api.noite.dev", "app", "   ", "unlinked")).toBeNull();
});

test("deriveGitUrl keeps the legacy fallback with scheme, port and validated slug", () => {
  expect(deriveGitUrl("http://api.noite.dev:8443", "app")).toBe("http://git.noite.dev:8443/app");
  expect(deriveGitUrl("https://api.noite.dev", "bad slug")).toBeNull();
  expect(deriveGitUrl("https://api.noite.dev", "../escape")).toBeNull();
});

test("gitDeployCommands builds the remote, commit and push steps", () => {
  expect(gitDeployCommands("https://git.noite.dev/app")).toEqual([
    "git remote add noite https://git.noite.dev/app",
    'git add -A && git commit -m "deploy"',
    "git push noite main",
  ]);
  expect(gitDeployCommands(null)).toEqual([]);
});

test("command builders single-quote unsafe arguments and reject control characters", () => {
  expect(gitDeployCommands("https://git.noite.dev/ac'me")).toEqual([
    "git remote add noite 'https://git.noite.dev/ac'\\''me'",
    'git add -A && git commit -m "deploy"',
    "git push noite main",
  ]);
  expect(gitDeployCommands("https://git.noite.dev/app?ref=a&b=c")[0]).toBe(
    "git remote add noite 'https://git.noite.dev/app?ref=a&b=c'",
  );
  expect(voidDeployCommands("https://api.noite.dev/a?b=c")).toEqual([
    "void connect 'https://api.noite.dev/a?b=c'",
    "void deploy",
    "void deploy --preview <branch>",
  ]);
  expect(() => gitDeployCommands("https://git.noite.dev/app\nrm -rf /")).toThrow();
  expect(() => voidDeployCommands("https://api.noite.dev\r\nrm")).toThrow();
});

test("voidDeployCommands connects and deploys against the real API origin", () => {
  expect(voidDeployCommands("https://api.noite.dev")).toEqual([
    "void connect https://api.noite.dev",
    "void deploy",
    "void deploy --preview <branch>",
  ]);
});

test("TOP_TABS exposes the seven project tabs in order", () => {
  expect(TOP_TABS.map((tab) => tab.segment)).toEqual([
    "",
    "deployments",
    "logs",
    "data",
    "env",
    "domains",
    "settings",
  ]);
  expect(TOP_TABS.map((tab) => tab.label)).toEqual([
    "Overview",
    "Deployments",
    "Observability",
    "Data",
    "Environment",
    "Domains",
    "Settings",
  ]);
});

test("all project routes map to one of the seven tabs", () => {
  const expected: readonly [string, string][] = [
    ["", ""],
    ["deployments", "deployments"],
    ["deployments/abc123", "deployments"],
    ["ci", "deployments"],
    ["labs/replay", "deployments"],
    ["logs", "logs"],
    ["analytics", "logs"],
    ["errors", "logs"],
    ["data", "data"],
    ["data/d1", "data"],
    ["r2", "data"],
    ["kv", "data"],
    ["do", "data"],
    ["env", "env"],
    ["domains", "domains"],
    ["settings", "settings"],
    ["access", "settings"],
    ["email", "settings"],
    ["triggers", "settings"],
  ];
  for (const [route, segment] of expected) {
    expect(activeTabFor(route)).toBe(segment);
    expect(tabForRoute(route).segment).toBe(segment);
  }
  expect(tabForRoute("deployments").label).toBe("Deployments");
  expect(tabForRoute("analytics").label).toBe("Observability");
  expect(tabForRoute("data/d1").label).toBe("Data");
  expect(tabForRoute("access").label).toBe("Settings");
});

test("ProjectTabs renders seven links with the active one marked current", async () => {
  const html = await renderHtml(
    () => <ProjectTabs section="data/d1" instanceId="inst" projectRef="proj" />,
    { markers: false, snapshot: false },
  );
  expect(html).toContain("Overview");
  expect(html).toContain("Deployments");
  expect(html).toContain("Observability");
  expect(html).toContain("Data");
  expect(html).toContain("Environment");
  expect(html).toContain("Domains");
  expect(html).toContain("Settings");
  expect(html).toContain('href="/i/inst/p/proj"');
  expect(html).toContain('href="/i/inst/p/proj/data"');
  expect(html).toContain('href="/i/inst/p/proj/settings"');
  const current = html.match(/aria-current="page"/g) ?? [];
  expect(current).toHaveLength(1);
});

test("sub-navs link to section routes and mark the active section", async () => {
  const deployments = await renderHtml(
    () => <DeploymentsSubNav section="labs/replay" instanceId="inst" projectRef="proj" />,
    { markers: false, snapshot: false },
  );
  expect(deployments).toContain("History");
  expect(deployments).toContain("CI Runs");
  expect(deployments).toContain("Replay");
  expect(deployments).toContain('href="/i/inst/p/proj/ci"');
  expect(deployments).toContain('href="/i/inst/p/proj/labs/replay"');

  const observability = await renderHtml(
    () => <ObservabilitySubNav section="errors" instanceId="inst" projectRef="proj" />,
    { markers: false, snapshot: false },
  );
  expect(observability).toContain("Logs &amp; Requests");
  expect(observability).toContain("Analytics");
  expect(observability).toContain("Errors &amp; Alerts");

  const settings = await renderHtml(
    () => <SettingsSubNav section="access" instanceId="inst" projectRef="proj" />,
    { markers: false, snapshot: false },
  );
  expect(settings).toContain("General &amp; Git");
  expect(settings).toContain("Access (Noite ID)");
  expect(settings).toContain("Email");
  expect(settings).toContain("Triggers");
  expect(settings).toContain("Limits &amp; Tokens");
  expect(settings).toContain('href="/i/inst/p/proj/settings#deploy-tokens"');
});

test("DeployDialog renders equal Git and Void CLI tabs with commands", async () => {
  const html = await renderHtml(
    () => (
      <DeployDialog
        open
        onClose={() => {}}
        apiOrigin="https://api.noite.dev"
        project={{ slug: "app", sourceMode: "git", gitUrl: "https://git.noite.dev/app" }}
        instanceId="inst"
        projectRef="app"
      />
    ),
    { markers: false, snapshot: false },
  );
  expect(html).toContain('role="dialog"');
  expect(html).toContain('role="tablist"');
  expect(html).toContain(">Git<");
  expect(html).toContain(">Void CLI<");
  expect(html).toContain("Repository Origin");
  expect(html).toContain("https://git.noite.dev/app");
  expect(html).toContain("git remote add noite https://git.noite.dev/app");
  expect(html).toContain("/i/inst/p/app/settings#deploy-tokens");
});

test("disabled git push renders no fabricated origin in DeployDialog and RepoOriginBar", async () => {
  const dialog = await renderHtml(
    () => (
      <DeployDialog
        open
        onClose={() => {}}
        apiOrigin="https://api.noite.dev"
        project={{ slug: "app", sourceMode: "unlinked" }}
        instanceId="inst"
        projectRef="app"
      />
    ),
    { markers: false, snapshot: false },
  );
  expect(dialog).toContain("Git push is disabled on this instance");
  expect(dialog).toContain("Void CLI");
  expect(dialog).toContain("GitHub sync");
  expect(dialog).not.toContain("https://git.noite.dev/app");

  const bar = await renderHtml(
    () => (
      <RepoOriginBar
        project={{ slug: "app", sourceMode: "unlinked" }}
        apiOrigin="https://api.noite.dev"
        variant="card"
        instanceId="inst"
        projectRef="app"
      />
    ),
    { markers: false, snapshot: false },
  );
  expect(bar).toContain("Git push disabled on this instance");
  expect(bar).not.toContain("Repository Origin");
  expect(bar).not.toContain("Copy repository origin");
  expect(bar).not.toContain("https://git.noite.dev/app");
});

test("sanitizeErrorHint trims, strips control characters and caps length", () => {
  expect(sanitizeErrorHint("  boom\x00\x07\x1b  ")).toBe("boom");
  expect(sanitizeErrorHint("a".repeat(200))).toHaveLength(128);
  expect(sanitizeErrorHint(null)).toBe("");
});

test("RepoOriginBar shows the source badge, origin and deploy instructions", async () => {
  const html = await renderHtml(
    () => (
      <RepoOriginBar
        project={{ slug: "app", gitUrl: "https://github.com/acme/app.git" }}
        apiOrigin="https://api.noite.dev"
        variant="card"
        instanceId="inst"
        projectRef="app"
      />
    ),
    { markers: false, snapshot: false },
  );
  expect(html).toContain("Repository Origin");
  expect(html).toContain("https://github.com/acme/app.git");
  expect(html).toContain("Deploy instructions");
  expect(html).toContain("Git");
});
