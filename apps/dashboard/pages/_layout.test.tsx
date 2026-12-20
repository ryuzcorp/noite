import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";

import { expect, test, vi } from "vite-plus/test";

// Outside a Void page there is no shared data; the shell renders signed-out.
vi.mock("@ilha/void", async (importOriginal) => {
  const actual = await importOriginal<Record<string, unknown>>();
  return { ...actual, useShared: () => ({ console: null }) };
});

import { render, renderHtml } from "ilha/test";

import { appBrand } from "./_shell/brand.ts";
import type { Project } from "./_shared/runner/api.ts";
import type { InstanceSummary } from "./_console/console.ts";
import { CommandPalette, InstanceSwitcher, Sidebar } from "./_shell/shell.tsx";
import Layout from "./layout.tsx";

function instance(id: string, name: string, scopes: string[] = []): InstanceSummary {
  return {
    id,
    kind: "connected",
    signinEnabled: false,
    displayName: name,
    apiOrigin: `https://api.${id}.example`,
    issuer: `https://api.${id}.example`,
    scope: scopes.join(" "),
    scopes,
    status: "ok",
    statusMessage: null,
    createdAt: 0,
    updatedAt: 0,
    lastUsedAt: null,
  };
}

function project(slug: string): Project {
  return {
    id: `id-${slug}`,
    slug,
    name: slug.toUpperCase(),
    status: "running",
    desiredState: "running",
    createdAt: "",
    updatedAt: "",
  };
}

// Signed out of any instance, the shell still renders its frame (switcher,
// breadcrumb, search) without duplicate-key warnings.
test("the layout renders the shell frame with unique keys", async () => {
  const warns: string[] = [];
  const origWarn = console.warn;
  console.warn = (...args: unknown[]) => {
    warns.push(String(args[0]));
  };
  try {
    const html = await renderHtml(
      () => (
        <Layout>
          <p>page</p>
        </Layout>
      ),
      { markers: false, snapshot: false },
    );
    expect(html).toContain("Connect one to start");
    expect(html).toContain("Search or jump to");
    expect(html).toContain('href="/account"');
    expect(html).toContain('aria-label="Theme"');
    expect(html).toMatch(/<kbd[^>]*>(⌘K|Ctrl K)<\/kbd>/);
    // The brand accent scopes onto the layout root as coatx primary/ring
    // overrides, so rebranding stays a `brand.json` edit.
    expect(html).toContain(appBrand.accent);
  } finally {
    console.warn = origWarn;
  }
  expect(warns.filter((w) => w.includes("ILHA005"))).toEqual([]);
});

// In-app navigation stays client-side through the Void Router's `Link`.
// Selecting an instance with a document load opts in explicitly with
// `reloadDocument`. Blob downloads (`download=`) save files instead of
// navigating and stay native; the router-less 404 document in `middleware/`
// has no client router by design.
test("in-app navigation uses the router Link, never a raw anchor", () => {
  const offenders: string[] = [];
  for (const entry of readdirSync(import.meta.dirname)) {
    if (!entry.endsWith(".tsx")) {
      continue;
    }
    // Comments explain intent; only markup navigates.
    const source = readFileSync(join(import.meta.dirname, entry), "utf8")
      .split("\n")
      .map((line) => line.slice(0, line.indexOf("//") === -1 ? undefined : line.indexOf("//")))
      .join("\n");
    for (const tag of source.match(/<a(?:\s[^>]*)?>/g) ?? []) {
      if (/\bdownload\b/.test(tag)) {
        continue;
      }
      if (/\bhref=(["'])\//.test(tag) || /\bhref=\{["']\//.test(tag)) {
        offenders.push(`${entry}: ${tag}`);
      }
    }
  }
  expect(offenders).toEqual([]);
});

test("the sidebar groups navigation and never double-highlights projects", async () => {
  const prod = instance("prod", "Production", ["instance:admin"]);
  const user = { id: "u1", name: "Ada", email: "ada@example.com" };
  const projectHtml = await renderHtml(
    () => (
      <Sidebar
        user={user}
        instances={[prod]}
        current={prod}
        projects={[project("shop")]}
        activeProjectRef="shop"
        path="/i/prod/p/shop/logs"
        drawer={false}
        onnavigate={() => {}}
      />
    ),
    { markers: false, snapshot: false },
  );
  expect(projectHtml).toContain("Noite ID");
  expect(projectHtml).toContain("Operators");
  expect(projectHtml).toContain("OIDC Apps");
  expect(projectHtml).toContain("CI Trust &amp; Tokens");
  expect(projectHtml).toContain("ID Settings");
  expect(projectHtml).toContain("Audit log");
  expect(projectHtml).toContain("Light");
  expect(projectHtml).toContain("Dark");
  expect(projectHtml).toContain("System");
  const projectActive = projectHtml.match(/<a[^>]*aria-current="page"[^>]*>/g) ?? [];
  expect(projectActive).toHaveLength(1);
  expect(projectActive[0]).toContain('href="/i/prod/p/shop"');

  const identityHtml = await renderHtml(
    () => (
      <Sidebar
        user={user}
        instances={[prod]}
        current={prod}
        projects={[project("shop")]}
        activeProjectRef={null}
        path="/i/prod/identity/groups"
        drawer={false}
        onnavigate={() => {}}
      />
    ),
    { markers: false, snapshot: false },
  );
  const identityActive = identityHtml.match(/<a[^>]*aria-current="page"[^>]*>/g) ?? [];
  expect(identityActive).toHaveLength(1);
  expect(identityActive[0]).toContain('href="/i/prod/identity/groups"');
});

test("the command palette renders explicit groups and entries", async () => {
  const html = await renderHtml(
    () => (
      <CommandPalette
        open
        entries={[
          { value: "/i/prod/p/shop", label: "Shop", group: "Projects" },
          { value: "theme:dark", label: "Dark", group: "Appearance" },
        ]}
        onclose={() => {}}
      />
    ),
    { markers: false, snapshot: false },
  );
  expect(html).toContain("Projects");
  expect(html).toContain("Shop");
  expect(html).toContain("Appearance");
  expect(html).toContain("Dark");
});

test("the instance switcher menu closes on Escape and outside click", async () => {
  const prod = instance("prod", "Production");
  const staging = instance("staging", "Staging");
  const ui = render(() => <InstanceSwitcher current={prod} instances={[prod, staging]} />);
  try {
    await ui.settled();
    expect(ui.query('[role="menu"]')).toBeNull();
    await ui.click('[data-slot="menu-trigger"]');
    await ui.settled();
    expect(ui.query('[role="menu"]')).not.toBeNull();
    expect(ui.text()).toContain("Connect or manage instances");
    await ui.dispatch(
      '[role="menu"]',
      new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }),
    );
    await ui.settled();
    expect(ui.query('[role="menu"]')).toBeNull();

    await ui.click('[data-slot="menu-trigger"]');
    await ui.settled();
    expect(ui.query('[role="menu"]')).not.toBeNull();
    document.body.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true }));
    await ui.settled();
    expect(ui.query('[role="menu"]')).toBeNull();
  } finally {
    ui.unmount();
  }
});
