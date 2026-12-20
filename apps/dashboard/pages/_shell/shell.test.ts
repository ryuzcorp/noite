import { expect, test } from "vite-plus/test";

import type { Project } from "../_shared/runner/api.ts";
import type { InstanceSummary } from "../_console/console.ts";
import { duration, refLabel, timeAgo } from "../_shared/runner/format.ts";
import { instanceHref, parseConsolePath, projectHref } from "../_console/route.ts";
import { bindPaletteShortcut, crumbsFor, paletteEntries } from "./shell.tsx";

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

test("console paths parse into instance, project and section", () => {
  expect(parseConsolePath("/i/abc")).toEqual({ instanceId: "abc", projectRef: null, section: "" });
  expect(parseConsolePath("/i/abc/members")).toEqual({
    instanceId: "abc",
    projectRef: null,
    section: "members",
  });
  expect(parseConsolePath("/i/abc/p/shop/deployments/d1")).toEqual({
    instanceId: "abc",
    projectRef: "shop",
    section: "deployments",
  });
  expect(parseConsolePath("/instances")).toEqual({
    instanceId: null,
    projectRef: null,
    section: "instances",
  });
  expect(projectHref("a b", "shop", "logs")).toBe("/i/a%20b/p/shop/logs");
  expect(instanceHref("abc", "")).toBe("/i/abc");
});

test("breadcrumbs name the instance, project and tab; the last crumb is not a link", () => {
  const prod = instance("prod", "Production");
  const crumbs = crumbsFor("/i/prod/p/shop/logs", prod, "Shop");
  expect(crumbs).toEqual([
    { label: "Production", href: "/i/prod" },
    { label: "Shop", href: "/i/prod/p/shop" },
    { label: "Observability" },
  ]);
  expect(crumbsFor("/i/prod/p/shop", prod, null)).toEqual([
    { label: "Production", href: "/i/prod" },
    { label: "shop" },
  ]);
  expect(crumbsFor("/i/prod/audit", prod, null)).toEqual([
    { label: "Production", href: "/i/prod" },
    { label: "Audit log" },
  ]);
  expect(crumbsFor("/i/prod/settings", prod, null)).toEqual([
    { label: "Production", href: "/i/prod" },
    { label: "Instance settings" },
  ]);
  expect(crumbsFor("/settings", null, null)).toEqual([{ label: "Console" }]);
});

test("Noite ID breadcrumbs group nested pages under Noite ID", () => {
  const prod = instance("prod", "Production");
  expect(crumbsFor("/i/prod/identity", prod, null)).toEqual([
    { label: "Production", href: "/i/prod" },
    { label: "Noite ID" },
  ]);
  expect(crumbsFor("/i/prod/identity/groups", prod, null)).toEqual([
    { label: "Production", href: "/i/prod" },
    { label: "Noite ID", href: "/i/prod/identity" },
    { label: "Groups" },
  ]);
  expect(crumbsFor("/i/prod/identity/clients", prod, null)).toEqual([
    { label: "Production", href: "/i/prod" },
    { label: "Noite ID", href: "/i/prod/identity" },
    { label: "OIDC clients" },
  ]);
  expect(crumbsFor("/i/prod/identity/settings", prod, null)).toEqual([
    { label: "Production", href: "/i/prod" },
    { label: "Noite ID", href: "/i/prod/identity" },
    { label: "ID settings" },
  ]);
  expect(crumbsFor("/i/prod/members", prod, null)).toEqual([
    { label: "Production", href: "/i/prod" },
    { label: "Noite ID", href: "/i/prod/identity" },
    { label: "Operators" },
  ]);
  expect(crumbsFor("/i/prod/tokens", prod, null)).toEqual([
    { label: "Production", href: "/i/prod" },
    { label: "Noite ID", href: "/i/prod/identity" },
    { label: "Instance trust" },
  ]);
});

test("the palette offers projects, project tabs, scoped instance pages and other instances", () => {
  const prod = instance("prod", "Production");
  const staging = instance("staging", "Staging", ["instance:admin"]);
  const entries = paletteEntries([prod, staging], prod, [project("shop")], "shop");
  const values = entries.map((entry) => entry.value);
  expect(values).toContain("/i/prod/p/shop");
  expect(values).toContain("/i/prod/p/shop/env");
  expect(values).toContain("/i/prod/p/shop/domains");
  expect(values).toContain("/i/prod/p/shop/logs");
  expect(values).toContain("/i/prod/p/shop/settings");
  expect(values).toContain("/i/prod/p/shop/labs/replay");
  expect(values).toContain("/i/staging");
  const projectValues = entries
    .filter((entry) => entry.group === "This project")
    .map((entry) => entry.value);
  expect(projectValues).toEqual([
    "/i/prod/p/shop",
    "/i/prod/p/shop/deployments",
    "/i/prod/p/shop/logs",
    "/i/prod/p/shop/data",
    "/i/prod/p/shop/env",
    "/i/prod/p/shop/domains",
    "/i/prod/p/shop/settings",
    "/i/prod/p/shop/labs/replay",
  ]);
  // Noite ID pages need instance:admin, which the current grant lacks.
  expect(values).not.toContain("/i/prod/members");
  expect(values).not.toContain("/i/prod/identity");
  expect(values).not.toContain("/i/prod/identity/groups");
  expect(values).not.toContain("/i/prod/tokens");
  const adminEntries = paletteEntries([staging], staging, [], null);
  const adminValues = adminEntries.map((entry) => entry.value);
  expect(adminValues).toContain("/i/staging/members");
  expect(adminValues).toContain("/i/staging/identity");
  expect(adminValues).toContain("/i/staging/identity/groups");
  expect(adminValues).toContain("/i/staging/identity/clients");
  expect(adminValues).toContain("/i/staging/tokens");
  expect(adminValues).toContain("/i/staging/identity/settings");
  const noiteIdGroup = adminEntries
    .filter((entry) => entry.group === "Noite ID")
    .map((entry) => entry.label);
  expect(noiteIdGroup).toEqual([
    "Users",
    "Operators",
    "Groups",
    "OIDC clients",
    "Instance trust",
    "ID settings",
  ]);
  expect(adminValues).toContain("theme:light");
  expect(adminValues).toContain("theme:dark");
  expect(adminValues).toContain("theme:system");
  expect(adminValues).toContain("/account");
  expect(adminValues).toContain("/instances");
  // No project tabs outside a project.
  expect(adminEntries.some((entry) => entry.group === "This project")).toBe(false);
});

test("the palette shortcut toggles open and closed", () => {
  let calls = 0;
  const unbind = bindPaletteShortcut(() => {
    calls += 1;
  });
  try {
    const openEvent = new KeyboardEvent("keydown", {
      key: "k",
      metaKey: true,
      bubbles: true,
      cancelable: true,
    });
    window.dispatchEvent(openEvent);
    expect(calls).toBe(1);
    expect(openEvent.defaultPrevented).toBe(true);
    window.dispatchEvent(
      new KeyboardEvent("keydown", { key: "K", ctrlKey: true, bubbles: true, cancelable: true }),
    );
    expect(calls).toBe(2);
  } finally {
    unbind();
  }
  window.dispatchEvent(new KeyboardEvent("keydown", { key: "k", metaKey: true, bubbles: true }));
  expect(calls).toBe(2);
});

test("formatting helpers render compact operator copy", () => {
  const now = Date.parse("2026-12-16T12:00:00Z");
  expect(timeAgo("2026-12-16T11:59:30Z", now)).toBe("just now");
  expect(timeAgo("2026-12-16T11:55:00Z", now)).toBe("5m ago");
  expect(timeAgo("2026-12-16T09:00:00Z", now)).toBe("3h ago");
  expect(timeAgo("2026-12-23T12:00:00Z", now)).toBe("in 7 days");
  expect(timeAgo("2026-12-16T13:00:00Z", now)).toBe("in 1 hour");
  expect(timeAgo("2026-12-16T12:05:00Z", now)).toBe("in 5 minutes");
  expect(timeAgo("2026-12-17T12:00:00Z", now)).toBe("in 1 day");
  expect(timeAgo(null, now)).toBe("never");
  expect(duration(850)).toBe("850ms");
  expect(duration(184_000)).toBe("3m 04s");
  expect(refLabel("refs/heads/feature-x")).toBe("feature-x");
});
