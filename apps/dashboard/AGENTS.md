# AGENTS.md

Noite Farol's browser-direct dashboard (`app.noite.now` M1) on the VICE app
template. The Void server serves the shell only: NO page may add a loader
or action that calls the runner, and NO page may persist the bearer
(no localStorage/sessionStorage/cookies/URLs for the token — a reload
re-authorizes silently instead). The OAuth round-trip (`state`, PKCE
verifier, endpoints, return route — never the token) lives in sessionStorage
for the redirect and is consumed on return; the remembered runner URL,
scopes, resource, and the was-signed-in flag live in localStorage.

## Start here

- Runner contract: `pages/_lib/api/v1.ts` mirrors `apps/runner/openapi/v1.json`
  (compared by the runner's `openapi_snapshot` test — it never rewrites the
  file; regen with `UPDATE_OPENAPI=1 cargo test --locked openapi_snapshot`).
  After a runner change, regen the snapshot and update `api.ts` — `api.test.ts` fails otherwise.
- Lifecycles are closed `Data.TaggedEnum` machines (`pages/_lib/machines.ts`)
  with table tests; adding a variant updates its table first.
- Adding a page is one route file plus one line in `pages/_nav.ts`.
- Checks: `bun run check` then `bun run build` before calling anything done.
- Never use `/v1` or `RUNNER_TOKEN`. No forge/PR/source/web-commit views.

## Files

- `brand.json` — the brand in one place. Edit it to rename or rebrand; never the generated outputs (see `## Brand`).
- `pages/index.tsx` → `/`. The file path is the route; `_`-prefixed files are helpers, never routes.
- `pages/index.server.ts` — the head tags for `/`. No page has a loader or action: the server never touches the runner.
- `pages/_nav.ts` — the nav in one place. A new page is one route file plus one line here.
- `pages/settings.tsx` → `/settings` — theme picker (segmented control), install button, about.
- `pages/_theme.ts` — theme modes, persistence, `applyThemeMode`, brand token overrides.
- `middleware/01.not-found.ts` — the 404 page for unknown URLs (a middleware rewrite, so dev sources keep serving).
- `pages/_brand.ts` — reads `brand.json`; initials and contrast helpers.
- `pages/_pwa.ts` — service-worker registration + install-prompt hook.
- `pages/_virtual-modules.d.ts` — ambient types for the dev-only
  `virtual:stylex:runtime` import (the unplugin serves it under `vite dev`).
- `pages/ui-sdk-layer.css` — vendored `@ui-sdk/core` base layer (the pinned core lacks `layer.css`).
- `scripts/brand.mjs` — draws `public/favicon.svg` from `brand.json` at config load. Never commit generated icons.
- `pages/layout.tsx` — wraps every page: header, desktop nav, phone tab bar, tablet footer. Stylesheet order + `stylex.create` layout blocks.
- `void.config.ts` — Worker name, document `head` (from `brand.json`, plus the no-flash theme script), bindings. Edits take effect on the next deploy.
- Styling internals (CSS layers, StyleX dev runtime, theme tokens): https://vice.ryuz.eu/stack/styling

## Ilha

Components are functions returning JSX. Primitives are order-based: call
`atom`/`watch` at the top level, in the same order every render — never in
`if`, loops, callbacks, or after `await`. Lowercase DOM names (`onclick`,
`class`); `key` on components from `.map()`; never JSX in atoms.

```tsx
import { atom, watch } from "ilha";

export default function Counter({ start = 0 }: { start?: number }) {
  const count = atom(start); // read count(), write count.set(1)
  watch.once(() => {}); // mount-only side effect; return a cleanup if needed
  return (
    <button type="button" onclick={() => count.update((n) => n + 1)}>
      {count}
    </button>
  );
}
```

- Test with `renderHtml` from `ilha/test`. `vp test` preloads
  `test-setup.ts`, which stubs `stylex.create` to the identity — tests assert
  markup, never compiled class names.
- Every Ilha error carries a code (`ILHA002`), a `Fix:` line, and a link.

## Void (shell only)

This app's Void server serves the shell and static assets. Pages must NOT
define loaders or actions that call the runner, and must NOT import
`pages/_lib/runner.ts` into a `.server.ts` module. Every runner call is a
browser `fetch` with the in-memory grant (`pages/_lib/session.ts`).
`Link` from `@ilha/void` navigates without a reload (`prefetch` optional).

## Head

Page `title` is the short page name only (`Home`, `Settings`):
`void.config.ts` already appends `| <app name>` through `titleTemplate`.
Repeating the app name in a page title doubles it in the browser tab.

## Styling

coatx recipes first, StyleX for layout, never Tailwind:

- Surfaces are recipes: `class={button({ variant: "outline" })}`,
  `card()` / `cardHeader()` / `cardTitle()` / `cardDescription()` /
  `cardContent()`, `segmentedControl()` / `segmentedControlItem({ checked })`.
  Never hand-roll StyleX for what a recipe covers.
- Behavior is `@ilha/ui-sdk` (`SegmentedControl`, `Switch`, `Dialog`,
  `Menu`, … on https://ui-sdk.dev/docs): one recipe class per part, static
  strings so server HTML and hydration match; `class={(state) => …}`
  callbacks only for state-driven variants.
- Layout is small `stylex.create` blocks next to the markup
  (`{...stylex.attrs(styles.x)}`, or the recipe's `class` option to merge).
  Palette comes from `coatx/tokens.stylex` (`colors.background`, …) —
  never hardcoded hex outside `brand.json`.
- Brand tokens: `brandThemeStyle()` in `pages/_theme.ts` scopes the
  `brand.json` accent to `primary`/`ring`. Dark mode is `theme("dark")` on
  `<html>`; the `light` default bakes into `htmlAttrs` and an inline script
  restores the saved mode before first paint (no flash). `applyThemeMode`
  keeps it in sync; `THEME_STORAGE_KEY` is the localStorage key.
- Stylesheet order in `layout.tsx` is the cascade: `ui-sdk-layer.css`
  (declares `@layer ui-sdk, coatx`, nests the ui-sdk base) →
  `coatx-layer.css` (all of coatx nested under `coatx`) → `app.css`
  (document defaults only) → app StyleX atoms (top-level layers, above all
  of coatx). Never reorder; every app rule beats every coatx rule.
- Faint text is the `cardDescription()` recipe or `colors.mutedForeground` —
  never raw gray utilities, which break the `dark` theme.

## Phones first

Every page must work at 360px wide before it looks good on desktop: keep
`charset` + `viewport` first in `head`; stack by default, spread out from
`40rem`/`64rem` up; no fixed widths wider than the screen; `2.75rem`
tap targets and full-width inputs; `100dvh`, not `100vh`.

## cello

No module-scope state across requests; `fetch` handlers only. No Workers
AI, Vectorize, or Cache bindings. No outbound traffic to loopback, private
ranges, link-local, or metadata addresses; SMTP ports 25/465/587 are
blocked — send mail through an HTTP API with a secret. Stream large
downloads instead of buffering them.

## No D1, no Durable Objects

This app has no `d1_databases` binding and no `db/` migrations: there is no
server-side state at all. Do not re-add them — the grant lives in the
browser's memory only, and every runner read goes direct.

## Brand

`brand.json` is the one place naming the app. The build renders it into the document head, the PWA manifest, the
header and footer, the `primary`/`ring` tokens, and the favicon (`scripts/brand.mjs` draws `public/favicon.svg` at config load; `pwaAssets`
regenerates PNGs every build). After changing it, rebuild so the icons and manifest pick it up. Free apps show a badge:
keep fixed bottom UI clear of it with `var(--outer-badge-space, 0px)`; never hide or restyle the badge element.

## Effect

Keep `effect` at the server boundary: loaders and actions run `Effect`
programs (typed errors, retries, resource handling) and return plain data.
Client interactivity stays in Ilha atoms — never `Effect` in components.
`attachModelRecorder`-style observability is opt-in per feature, not global.

## PWA

`vite-plugin-pwa` owns the manifest, service worker, and icons, built from
the brand icon into `dist/client/`. `pages/_pwa.ts` registers the SW (the
SSR app has no index.html); `void.config.ts` `head` carries the
manifest/icon links. Never set `navigateFallback` or precache HTML:
navigations hit the network so reloads show fresh D1 data.

## Page text

No strong profanity in page text, seed data, or SQL string literals — the
pre-live gate reads rendered text and literals, and a blocked deploy never
goes live. Fix the flagged lines and commit again.
