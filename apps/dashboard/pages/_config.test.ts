import { expect, test, vi } from "vite-plus/test";

import { dnsRecordRows, domainModel } from "./i/[instance]/p/[project]/domains.tsx";
import voidConfig from "../void.config.ts";
import { parseDotenv } from "./i/[instance]/p/[project]/env.tsx";
import { describeCron } from "./i/[instance]/p/[project]/triggers.tsx";
import type { SettingsDomain } from "./_lib/api.ts";

vi.mock("@stylexjs/stylex", async (importOriginal) => {
  const actual = await importOriginal<Record<string, unknown>>();
  return {
    ...actual,
    create: (styles: Record<string, unknown>) => styles,
    keyframes: () => "",
  };
});

test("void D1 bindings carry a string database_id for deploy-time prerender", () => {
  // Void 1.17 boots Miniflare over the built worker before uploading and
  // passes each D1 binding's database_id straight into its options; a
  // missing id makes the deploy fail before it reaches the platform.
  const databases = voidConfig.cloudflare?.d1_databases ?? [];
  expect(databases.length).toBeGreaterThan(0);
  for (const database of databases) {
    expect(typeof database.database_id).toBe("string");
    expect(database.database_id?.length).toBeGreaterThan(0);
  }
});

test("parseDotenv reads comments, exports, quotes, escapes, and inline comments", () => {
  const parsed = parseDotenv(
    [
      "# comment",
      "",
      "API_KEY=plain",
      "export MODE=production # inline comment",
      'QUOTED="line one\\nline two" # trailing comment',
      "SINGLE='keep $not_expanded'",
      "URL=https://example.com/a#frag",
      "EMPTY=",
    ].join("\n"),
  );
  expect(parsed.errors).toEqual([]);
  expect(parsed.entries).toEqual([
    { line: 3, name: "API_KEY", value: "plain" },
    { line: 4, name: "MODE", value: "production" },
    { line: 5, name: "QUOTED", value: "line one\nline two" },
    { line: 6, name: "SINGLE", value: "keep $not_expanded" },
    { line: 7, name: "URL", value: "https://example.com/a#frag" },
    { line: 8, name: "EMPTY", value: "" },
  ]);
});

test("parseDotenv keeps the last duplicate and reports invalid lines", () => {
  const parsed = parseDotenv(
    [
      "DUP=first",
      "DUP=second",
      "not a pair",
      "1BAD=value",
      'OPEN="unterminated',
      'TAIL="ok" extra',
    ].join("\n"),
  );
  expect(parsed.entries).toEqual([{ line: 2, name: "DUP", value: "second" }]);
  expect(parsed.duplicates).toEqual(["DUP"]);
  expect(parsed.errors.map((error) => error.line)).toEqual([3, 4, 5, 6]);
});

test("describeCron describes common five-field schedules", () => {
  expect(describeCron("* * * * *")).toBe("every minute");
  expect(describeCron("*/5 * * * *")).toBe("every 5 minutes");
  expect(describeCron("0 * * * *")).toBe("every hour");
  expect(describeCron("15 * * * *")).toBe("every hour at minute 15");
  expect(describeCron("0 */2 * * *")).toBe("every 2 hours");
  expect(describeCron("0 0 * * *")).toBe("every day at 00:00");
  expect(describeCron("30 2 * * *")).toBe("every day at 02:30");
  expect(describeCron("0 9 * * 1-5")).toBe("every weekday at 09:00");
  expect(describeCron("0 0 * * 1")).toBe("every Monday at 00:00");
  expect(describeCron("0 0 * * 0,6")).toBe("every weekend at 00:00");
  expect(describeCron("0 0 1 * *")).toBe("on the 1st of every month at 00:00");
  expect(describeCron("0 0 * 1 *")).toBe("every day in January at 00:00");
  expect(describeCron("*/15 9-17 * * 1-5")).toBe(
    "every 15 minutes from 09:00 to 17:59 on weekdays",
  );
});

test("describeCron rejects malformed or out-of-range expressions", () => {
  expect(describeCron("not a cron")).toBe("Invalid cron expression");
  expect(describeCron("60 * * * *")).toBe("Invalid cron expression");
  expect(describeCron("0 24 * * *")).toBe("Invalid cron expression");
  expect(describeCron("0 0 32 * *")).toBe("Invalid cron expression");
});

function domain(overrides: Partial<SettingsDomain>): SettingsDomain {
  return {
    challengeName: "_noite-challenge.app.example.com",
    cnameTarget: "fallback.noite.now",
    hostname: "app.example.com",
    status: "pending",
    verificationToken: "token-123",
    verifiedAt: null,
    ...overrides,
  };
}

test("dnsRecordRows models the CNAME and TXT records a pending claim needs", () => {
  expect(dnsRecordRows(domain({}))).toEqual([
    { name: "app.example.com", type: "CNAME", value: "fallback.noite.now" },
    {
      name: "_noite-challenge.app.example.com",
      type: "TXT",
      value: "token-123",
    },
  ]);
  expect(
    dnsRecordRows(
      domain({
        challengeName: "",
        cnameTarget: null,
      }),
    ),
  ).toEqual([{ name: "_noite-challenge.app.example.com", type: "TXT", value: "token-123" }]);
  expect(dnsRecordRows(domain({ status: "verified", verificationToken: null }))).toEqual([
    { name: "app.example.com", type: "CNAME", value: "fallback.noite.now" },
  ]);
});

test("domainModel reports pending vs verified with TLS state", () => {
  const pending = domainModel(domain({}));
  expect(pending.statusLabel).toBe("Pending");
  expect(pending.tlsActive).toBe(false);
  expect(pending.tlsLabel).toBe("TLS pending");
  expect(pending.hiddenToken).toBe(false);

  const hidden = domainModel(domain({ verificationToken: null }));
  expect(hidden.hiddenToken).toBe(true);
  expect(hidden.records.map((row) => row.type)).toEqual(["CNAME"]);

  const verified = domainModel(
    domain({ status: "verified", verificationToken: null, verifiedAt: "2026-12-16T10:00:00Z" }),
  );
  expect(verified.statusLabel).toBe("Verified");
  expect(verified.tlsActive).toBe(true);
  expect(verified.tlsLabel).toBe("TLS active");
  expect(verified.verifiedAt).toBe("2026-12-16T10:00:00Z");
  expect(verified.records.map((row) => row.type)).toEqual(["CNAME"]);
});
