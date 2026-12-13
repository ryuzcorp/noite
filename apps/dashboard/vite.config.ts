import { existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import path from "node:path";
import { voidIlha } from "@ilha/void/plugin";
import stylex from "@stylexjs/unplugin";
import { VitePWA } from "vite-plugin-pwa";
import { defineConfig } from "vite-plus";
import type { Plugin } from "vite-plus";
import { voidPlugin } from "void";

import { faviconSvg } from "./scripts/brand.mjs";

/** The brand in one place: `brand.json` names the app. The build renders it
 * into the PWA manifest and regenerates `public/favicon.svg` from it, so
 * the icon always matches the name and accent. `new URL(..., import.meta.url)`
 * keeps working after Vite bundles this config to a temp file; `dirname`
 * would point at the temp dir instead of the app root. */
const brandUrl = new URL("./brand.json", import.meta.url);
const brand = JSON.parse(readFileSync(brandUrl, "utf-8")) as {
  name: string;
  shortName: string;
  description: string;
  accent: string;
};
// `public/` holds only generated files, so a fresh clone has no such folder.
mkdirSync(new URL("./public/", import.meta.url), { recursive: true });
writeFileSync(new URL("./public/favicon.svg", import.meta.url), faviconSvg(brand));

/** The app root: this config file's own directory. */
const APP_ROOT = import.meta.dirname;

/** Top-level keys `cello deploy` accepts. An unknown key fails the deploy,
 * so anything Void emits outside this set is dropped, never passed through. */
const CELLO_KEYS = [
  "$schema",
  "name",
  "main",
  "compatibility_date",
  "compatibility_flags",
  "durable_objects",
  "migrations",
  "assets",
  "services",
  "triggers",
  "vars",
  "d1_databases",
  "kv_namespaces",
  "queues",
  "workflows",
  "r2_buckets",
] as const;

/** Write the deploy-root `dist/wrangler.json` cello deploys, derived from
 * Void's own `dist/ssr/wrangler.json` (never handwritten): `main` rewrites
 * to deploy-root-relative `ssr/…`, the asset directory to `client`, and
 * `vars` to `{}` (Outer patches the app's real env at deploy time).
 * Void's Cloudflare-only `dist/client/.assetsignore` is removed: `cello
 * deploy` refuses it outright, and its entries need no replacement —
 * `wrangler.json` is cello's config surface (never an asset).
 * Void 1.12+ writes `dist/ssr/wrangler.json` in the post `buildApp` hook of
 * its `enforce: "post"` output plugin, after every bundle has closed. This
 * plugin is `enforce: "post"` too and last in the list, so its post
 * `buildApp` runs after Void's. A missing file fails the build: without
 * `dist/wrangler.json` there is nothing to deploy. */
const emitCelloConfig = (): Plugin => ({
  enforce: "post",
  buildApp: {
    order: "post",
    handler() {
      const dist = path.resolve(APP_ROOT, "dist");

      rmSync(path.join(dist, "client", ".assetsignore"), { force: true });

      const emitted = readFileSync(path.join(dist, "ssr", "wrangler.json"), "utf-8");

      const ssr = JSON.parse(emitted) as Record<string, unknown>;

      const ssrAssets =
        typeof ssr["assets"] === "object" && ssr["assets"] !== null
          ? (ssr["assets"] as Record<string, unknown>)
          : {};

      const ssrMain = typeof ssr["main"] === "string" && ssr["main"] ? ssr["main"] : "index.js";

      const config: Record<string, unknown> = {};

      for (const key of CELLO_KEYS) {
        if (key in ssr) {
          config[key] = ssr[key];
        }
      }

      config["main"] = `ssr/${ssrMain}`;
      config["assets"] = {
        ...ssrAssets,
        directory: "client",
        run_worker_first: true,
      };

      // D1 is keyed by name: every entry carries the repo's migrations folder
      // (`db/migrations`, where `void db generate` writes) so Outer, cello
      // and `void db` agree. Void 1.12+ passes the declared dir through
      // verbatim, already relative to the app root; older Void rewrote it
      // relative to its own `dist/ssr/wrangler.json` (e.g.
      // `../../db/migrations`), which is wrong relative to this deploy root
      // and fails Outer's validation (no `.`/`..` segments). Prefer the
      // verbatim dir when it points at a real folder, otherwise resolve it
      // back against the app root. A missing value would mean Void's default
      // `migrations`, which does not exist — fall back to the template
      // convention.
      if (Array.isArray(config["d1_databases"])) {
        for (const entry of config["d1_databases"]) {
          if (typeof entry === "object" && entry !== null) {
            const record = entry as Record<string, unknown>;
            const raw = record["migrations_dir"];
            let dir = "db/migrations";
            if (typeof raw === "string" && raw) {
              // Canonical posix form first, so equivalent spellings
              // (`./db/migrations`, `db/migrations/`) reach the verbatim
              // branch; normalize keeps a leading `..`, which the guard rejects.
              const posix = path.posix
                .normalize(raw.split(path.sep).join("/"))
                .replace(/^(\.\/)+/, "")
                .replace(/\/+$/, "");
              const segments = posix.split("/");
              const clean =
                Boolean(posix) &&
                !posix.startsWith("../") &&
                posix !== ".." &&
                segments.every((s) => s && s !== "." && s !== "..");
              if (clean && existsSync(path.join(APP_ROOT, posix))) {
                dir = posix;
              } else {
                const rel = path.relative(APP_ROOT, path.resolve(dist, "ssr", raw));
                const relPosix = rel.split(path.sep).join("/");
                const relSegments = relPosix.split("/");
                if (
                  relPosix &&
                  !relPosix.startsWith("../") &&
                  relPosix !== ".." &&
                  relSegments.every((s) => s && s !== "." && s !== "..")
                ) {
                  dir = relPosix;
                }
              }
            }
            record["migrations_dir"] = dir;
          }
        }
      }

      config["vars"] = {};
      writeFileSync(path.join(dist, "wrangler.json"), `${JSON.stringify(config, null, 2)}\n`);
    },
  },
  name: "cello-config",
});

const IS_TEST = Boolean(process.env["VITEST"]);

/** Stub Vite-only virtual modules during `vp test` (build plugins are off). */
const testVirtualStubs = (): Plugin => ({
  name: "test-virtual-stubs",
  resolveId(id) {
    if (id === "virtual:stylex:runtime" || id === "virtual:pwa-register") {
      return `\0${id}`;
    }
    return undefined;
  },
  load(id) {
    if (id === "\0virtual:stylex:runtime") return "export {};";
    if (id === "\0virtual:pwa-register") return "export function registerSW() {}";
    return undefined;
  },
});

export default defineConfig({
  fmt: {
    ignorePatterns: ["dist", ".cloudflare", ".void", ".wrangler"],
  },
  lint: {
    jsPlugins: ["ilha/oxlint"],
    ignorePatterns: ["dist", ".cloudflare", ".void", ".wrangler"],
    rules: {
      "oxlint-plugin-ilha/function-in-atom": "error",
      "oxlint-plugin-ilha/no-conditional-primitive": "error",
      "oxlint-plugin-ilha/no-instruction-outside-generator": "error",
      "oxlint-plugin-ilha/no-primitive-outside-component": "error",
      "oxlint-plugin-ilha/no-react-props": "error",
      "oxlint-plugin-ilha/require-key-in-map": "error",
    },
  },
  staged: {
    "*": "vp check --fix",
  },
  test: {
    environment: "happy-dom",
    environmentOptions: {
      happyDOM: {
        url: "http://localhost/",
      },
    },
    setupFiles: ["./test-setup.ts"],
  },
  build: {
    // No sourcemaps for the worker/SSR build. Vite's own default is already
    // `false`, but @cloudflare/vite-plugin emits worker sourcemaps by
    // default (`getWorkerSourcemap` falls back to `true` unless Vite's
    // `build.sourcemap` or the Worker's `upload_source_maps` opts out) —
    // this opts the worker/SSR environment out.
    // https://vite.dev/config/build-options#build-sourcemap
    sourcemap: false,
  },
  environments: {
    // Browser bundles get hidden maps (no `sourceMappingURL` comment).
    // The deploy moves every `*.map` out of the served upload and keeps it
    // privately, to symbolicate browser errors; visitors can never download
    // them.
    client: { build: { sourcemap: "hidden" } },
  },
  plugins: IS_TEST
    ? [testVirtualStubs()]
    : [
        voidPlugin(),
        voidIlha(),
        // StyleX (@stylexjs/unplugin): compiles `stylex.create()` in app code.
        // `useCSSLayers` joins coatx's pre-compiled `priority1..7` layers, so
        // StyleX shorthand/longhand ordering holds across both stylesheets and
        // the app wins ties by loading after coatx (see `layout.tsx` import
        // order). In dev the atoms are served from `/virtual:stylex.css` and
        // pulled in by the plugin's own `virtual:stylex:runtime` module
        // (`devMode: "full"`, imported dev-only in `layout.tsx`);
        // `devPersistToDisk` shares the collected rules across Void's client +
        // SSR environments. Production appends the atoms into the client's CSS
        // asset — one stylesheet, linked through Void's document head.
        stylex.vite({ useCSSLayers: true, devMode: "full", devPersistToDisk: true }),
        // PWA: https://vite-pwa-org.netlify.app/guide/ — manifest, service
        // worker and icons are owned here; the SSR app has no index.html, so
        // registration is manual (see pages/_pwa.ts).
        VitePWA({
          // /guide/auto-update: a new SW takes control and reloads open tabs.
          // (clientsClaim + skipWaiting are forced by the plugin for autoUpdate.)
          registerType: "autoUpdate",
          // /guide/register-service-worker (Manual Registration): the SSR app
          // has no index.html for auto/script injection; pages/_pwa.ts
          // registers the SW on the client instead.
          injectRegister: null,
          // No service worker in `vite dev`.
          devOptions: { enabled: false },
          // /guide/pwa-minimal-requirements: the plugin generates
          // dist/client/manifest.webmanifest from this. Icons are injected by
          // pwaAssets (the plugin fills them in when the manifest omits them).
          manifest: {
            name: brand.name,
            short_name: brand.shortName,
            description: brand.description,
            start_url: "/",
            scope: "/",
            display: "standalone",
            theme_color: brand.accent,
            background_color: brand.accent,
          },
          // /assets-generator/integrations: build-time icons from the single
          // source public/favicon.svg (minimal-2023 preset by default).
          pwaAssets: { image: "public/favicon.svg" },
          workbox: {
            // No navigation fallback: pages are server-rendered and data is
            // live (the plugin defaults this to index.html, an SPA shell that
            // does not exist here). Navigations always go to the network, so a
            // reload always shows fresh D1 data and POSTs are never cached.
            navigateFallback: null,
            // /guide/static-assets (globPatterns): precache only the client
            // build's hashed assets plus generated icons/fonts — never HTML.
            // manifest.webmanifest is precached automatically (see
            // includeManifestIcons) and needs no pattern here.
            globPatterns: ["**/*.{js,css,png,svg,ico}"],
            // The service worker gets no sourcemap (the plugin would follow the
            // client's `sourcemap` setting and add a `sourceMappingURL`); only
            // the app's own bundles need maps for error symbolication.
            sourcemap: false,
          },
        }),
        emitCelloConfig(),
      ],
});
