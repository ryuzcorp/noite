import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";

import { expect, test } from "vite-plus/test";

import { renderHtml } from "ilha/test";

import { NAV } from "./_nav.ts";
import { appBrand } from "./_brand.ts";
import Layout from "./layout.tsx";

// The header, sidebar, and phone tab bar render the same NAV as siblings,
// so bare `href` keys warn ILHA005 on every page. The keys are prefixed per
// list (`header:`, `sidebar:`, `tab:`); this render must stay warning-free.
test("the layout renders every nav list with unique keys", async () => {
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
    for (const { href } of NAV) {
      expect(html).toContain(`href="${href}"`);
    }
    // The brand accent scopes onto the layout root as coatx primary/ring
    // overrides, so rebranding stays a `brand.json` edit.
    expect(html).toContain(appBrand.accent);
  } finally {
    console.warn = origWarn;
  }
  expect(warns.filter((w) => w.includes("ILHA005"))).toEqual([]);
});

// The grant lives in memory only, so a document load unpairs the
// dashboard. Every in-app navigation must stay client-side through the
// Void Router's `Link`: a raw anchor with an app-path href bypasses
// interception and drops the session (seen live on /projects and
// /env→/settings, where the router fell back to a document load). Blob
// downloads (`download=`) save files instead of navigating and stay
// native; the router-less 404 document in `middleware/` has no client
// router by design.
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
