import { expect, test } from "vite-plus/test";

import type { Project } from "./_lib/api.ts";
import type { InstanceSummary } from "./_lib/console.ts";
import { duration, refLabel, timeAgo } from "./_lib/format.ts";
import { instanceHref, parseConsolePath, projectHref } from "./_lib/route.ts";
import { crumbsFor, paletteEntries } from "./_shell.tsx";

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
    { label: "Logs" },
  ]);
  expect(crumbsFor("/i/prod/p/shop", prod, null)).toEqual([
    { label: "Production", href: "/i/prod" },
    { label: "shop" },
  ]);
  expect(crumbsFor("/i/prod/audit", prod, null)).toEqual([
    { label: "Production", href: "/i/prod" },
    { label: "Audit log" },
  ]);
});

test("the palette offers projects, project tabs, scoped instance pages and other instances", () => {
  const prod = instance("prod", "Production");
  const staging = instance("staging", "Staging", ["instance:admin"]);
  const entries = paletteEntries([prod, staging], prod, [project("shop")], "shop");
  const values = entries.map((entry) => entry.value);
  expect(values).toContain("/i/prod/p/shop");
  expect(values).toContain("/i/prod/p/shop/env");
  expect(values).toContain("/i/prod/p/shop/access");
  expect(values).toContain("/i/prod/p/shop/email");
  expect(values).toContain("/i/staging");
  // Members and Identity need instance:admin, which the current grant lacks.
  expect(values).not.toContain("/i/prod/members");
  expect(values).not.toContain("/i/prod/identity");
  const adminEntries = paletteEntries([staging], staging, [], null);
  expect(adminEntries.map((entry) => entry.value)).toContain("/i/staging/members");
  expect(adminEntries.map((entry) => entry.value)).toContain("/i/staging/identity");
  // No project tabs outside a project.
  expect(adminEntries.some((entry) => entry.group === "This project")).toBe(false);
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
