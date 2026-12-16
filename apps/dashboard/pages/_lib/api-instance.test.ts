// Instance API helpers: audit query building and client-side action
// filtering over loaded audit entries.

import { expect, test } from "vite-plus/test";

import {
  auditQuery,
  eventsStreamQuery,
  filterAuditEntries,
  usageQuery,
  type AuditEntry,
} from "./api-instance.ts";

function entry(overrides: Partial<AuditEntry>): AuditEntry {
  return {
    id: 1,
    ts: "2026-12-01T10:00:00Z",
    actorId: "principal-1",
    grantId: "grant-1",
    action: "project.create",
    scopes: ["project:read"],
    outcome: "ok",
    ...overrides,
  };
}

test("auditQuery builds cursor, limit, and project params and omits empty values", () => {
  expect(auditQuery()).toBe("");
  expect(auditQuery({ project: "  " })).toBe("");
  expect(auditQuery({ project: "app-1" })).toBe("?project=app-1");
  expect(auditQuery({ cursor: 0, limit: 50, project: "app-1" })).toBe(
    "?cursor=0&limit=50&project=app-1",
  );
  expect(auditQuery({ cursor: "", project: "a b/c" })).toBe("?project=a+b%2Fc");
});

test("filterAuditEntries narrows case-insensitively over the loaded entries", () => {
  const rows = [
    entry({ id: 1, action: "project.create" }),
    entry({ id: 2, action: "oidc-trust.create" }),
    entry({ id: 3, action: "audit.read" }),
  ];
  expect(filterAuditEntries(rows, "").map((row) => row.id)).toEqual([1, 2, 3]);
  expect(filterAuditEntries(rows, "  ").map((row) => row.id)).toEqual([1, 2, 3]);
  expect(filterAuditEntries(rows, "create").map((row) => row.id)).toEqual([1, 2]);
  expect(filterAuditEntries(rows, "AUDIT").map((row) => row.id)).toEqual([3]);
  expect(filterAuditEntries(rows, "missing")).toEqual([]);
});

test("eventsStreamQuery encodes the project selector and optional filters", () => {
  expect(eventsStreamQuery({ projectId: "app-1" })).toBe("projectId=app-1");
  expect(
    eventsStreamQuery({ projectId: "app-1", channel: "deploy", cursor: "12", limit: 50 }),
  ).toBe("projectId=app-1&channel=deploy&cursor=12&limit=50");
});

test("usageQuery omits blanks and encodes the selected window", () => {
  expect(usageQuery()).toBe("");
  expect(usageQuery({ project: "app-1", since: "2026-12-01T00:00:00Z" })).toBe(
    "?project=app-1&since=2026-12-01T00%3A00%3A00Z",
  );
  expect(usageQuery({ project: "app 1", cursor: "", kind: "", limit: 200 })).toBe(
    "?project=app+1&limit=200",
  );
});
