import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";

import { expect, test, vi } from "vite-plus/test";

// Outside a Void page there is no shared data; the shell renders signed-out.
vi.mock("@ilha/void", async (importOriginal) => {
  const actual = await importOriginal<Record<string, unknown>>();
  return { ...actual, useShared: () => ({ console: null }) };
});

import { renderHtml } from "ilha/test";

import { appBrand } from "./_brand.ts";
import Layout from "./layout.tsx";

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
    expect(html).toContain("Connect or manage instances");
    expect(html).toContain("Search or jump to");
    expect(html).toContain('href="/account"');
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
