import { Link, useRouter } from "@ilha/void";
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { card, cardContent, cardDescription, cardHeader, cardTitle } from "coatx/card";
import { colors } from "coatx/tokens.stylex";
import { ErrorBoundary, h, watch } from "ilha";
import type { View } from "ilha";
import type { JSX } from "ilha/jsx-runtime";
import type { IconNode } from "lucide";

import { browserEnv, startSilentReauth } from "./_lib/auth-flow.ts";
import {
  loadRememberedResource,
  loadRememberedRunner,
  loadRememberedScopes,
} from "./_lib/remembered.ts";
import { getSession } from "./_lib/session.ts";
import { ReachabilityBanner } from "./_reachability.tsx";
import { NAV } from "./_nav.ts";
import { appBrand, initials, onAccent } from "./_brand.ts";
import { brandThemeStyle } from "./_theme.ts";
// CSS order is the cascade (https://vice.ryuz.eu/stack/styling): `ui-sdk-layer.css`
// declares `@layer ui-sdk, coatx` first, then nests the ui-sdk base and all
// of coatx under those layers; `app.css` holds document defaults; the app's
// own top-level StyleX `priority*` layers emit last and sit above all of
// coatx, so every app rule beats every coatx rule on the same element.
import "./ui-sdk-layer.css";
import "./coatx-layer.css";
import "./app.css";
if (typeof window !== "undefined") {
  import("./_pwa");
  // Dev-only StyleX: the unplugin's own runtime pulls `/virtual:stylex.css`
  // into `<style id="__stylex_virtual__">` and refreshes it over HMR.
  // `import.meta.env.DEV` compiles to `false` in production, dropping the
  // branch (and the virtual chunk) from the build — verify with
  // `grep -r __stylex_virtual__ dist/` after `bun run build`.
  if (import.meta.env.DEV) {
    import("virtual:stylex:runtime");
  }
}

// Layout, in StyleX: flex column on phones (header, content, tab bar),
// sidebar row on desktop. Component surfaces are coatx recipes; everything
// here is spacing, placement, and breakpoints only.
const styles = stylex.create({
  root: {
    display: "flex",
    flexDirection: "column",
    minHeight: "100dvh",
    backgroundColor: colors.background,
    color: colors.foreground,
    "@media (min-width: 64rem)": {
      flexDirection: "row",
    },
  },
  header: {
    position: "sticky",
    top: 0,
    zIndex: 40,
    backgroundColor: colors.card,
    borderBottomWidth: 1,
    borderBottomStyle: "solid",
    borderBottomColor: colors.border,
    "@media (min-width: 64rem)": {
      display: "none",
    },
  },
  headerInner: {
    display: "flex",
    alignItems: "center",
    justifyContent: "space-between",
    width: "100%",
    maxWidth: "42rem",
    marginInlineStart: "auto",
    marginInlineEnd: "auto",
    paddingInline: "1rem",
    paddingBlock: "0.5rem",
  },
  brandLink: {
    display: "flex",
    alignItems: "center",
    gap: "0.5rem",
    fontSize: "1.125rem",
    fontWeight: 600,
    color: "inherit",
    textDecoration: "none",
  },
  headerNav: {
    display: "none",
    gap: "0.25rem",
    "@media (min-width: 40rem)": {
      display: "flex",
    },
  },
  navLink: {
    width: "100%",
    justifyContent: "flex-start",
  },
  sidebar: {
    display: "none",
    "@media (min-width: 64rem)": {
      display: "flex",
      position: "sticky",
      top: 0,
      height: "100dvh",
      width: "16rem",
      flexShrink: 0,
      flexDirection: "column",
      gap: "1.5rem",
      padding: "1.5rem",
      backgroundColor: colors.card,
      borderInlineEndWidth: 1,
      borderInlineEndStyle: "solid",
      borderInlineEndColor: colors.border,
    },
  },
  sidebarNav: {
    display: "flex",
    flexDirection: "column",
    gap: "0.25rem",
  },
  content: {
    display: "flex",
    flexDirection: "column",
    flexGrow: 1,
    minWidth: 0,
  },
  main: {
    width: "100%",
    maxWidth: "42rem",
    marginInlineStart: "auto",
    marginInlineEnd: "auto",
    flexGrow: 1,
    paddingInline: "1rem",
    paddingBlockStart: "1.5rem",
    // Bottom clears the fixed tab bar on phones: its height plus the safe
    // area plus the Free-badge strip (see below).
    paddingBlockEnd: "calc(6.5rem + env(safe-area-inset-bottom) + var(--outer-badge-space, 0px))",
    "@media (min-width: 40rem)": {
      paddingBlockEnd: "2rem",
    },
  },
  footer: {
    display: "none",
    "@media (min-width: 40rem)": {
      display: "block",
      padding: "1rem",
      textAlign: "center",
      fontSize: "0.875rem",
      color: colors.mutedForeground,
      backgroundColor: colors.muted,
    },
    "@media (min-width: 64rem)": {
      display: "none",
    },
  },
  tabbar: {
    position: "fixed",
    left: 0,
    right: 0,
    bottom: 0,
    zIndex: 40,
    backgroundColor: colors.card,
    borderTopWidth: 1,
    borderTopStyle: "solid",
    borderTopColor: colors.border,
    "@media (min-width: 40rem)": {
      display: "none",
    },
  },
  tabGrid: {
    display: "grid",
    gap: "0.25rem",
    maxWidth: "42rem",
    marginInlineStart: "auto",
    marginInlineEnd: "auto",
    paddingInline: "0.75rem",
    paddingTop: "0.25rem",
    overflowX: "auto",
  },
  tabItem: {
    minHeight: "2.75rem",
    minWidth: "3.25rem",
    flexDirection: "column",
    gap: "0.125rem",
    fontSize: "0.625rem",
  },
  mark: {
    display: "inline-flex",
    alignItems: "center",
    justifyContent: "center",
    width: "2.25rem",
    height: "2.25rem",
    borderRadius: "0.5rem",
    fontSize: "1rem",
    fontWeight: 700,
    flexShrink: 0,
  },
  errorActions: {
    display: "flex",
    flexWrap: "wrap",
    justifyContent: "center",
    gap: "0.5rem",
  },
  icon: {
    width: "1.25rem",
    height: "1.25rem",
    flexShrink: 0,
  },
});

// The brand mark: the same initials the build draws into the favicon, set in
// the brand accent with contrasting text.
export function BrandMark() {
  return (
    <span
      aria-hidden="true"
      class={stylex.attrs(styles.mark).class}
      style={`background:${appBrand.accent};color:${onAccent(appBrand.accent)}`}
    >
      {initials(appBrand.name)}
    </span>
  );
}

// Renders a Lucide icon node (plain data from `pages/_nav.ts`): the shared
// 24px outline style — no fill, currentColor stroke, weight 2, round caps
// and joins. Children pass through `h`, so every tag Lucide uses (`path`,
// `circle`, `rect`, …) renders with its own attributes. Lucide types the
// tag as plain `string`, but every node is an SVG child: narrow to those
// tags so the type-checked `h()` accepts it, and pass Lucide's own
// attributes through with the matching props type.
type IconChildTag = "circle" | "ellipse" | "g" | "line" | "path" | "polygon" | "polyline" | "rect";
function LucideIcon({ icon, class: cls }: { icon: IconNode; class?: string }) {
  return (
    <svg
      aria-hidden="true"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      stroke-width="2"
      stroke-linecap="round"
      stroke-linejoin="round"
      class={`${stylex.attrs(styles.icon).class}${cls ? ` ${cls}` : ""}`}
    >
      {icon.map(([tag, attrs], i) => {
        const name = tag as IconChildTag;
        return h(name, { ...attrs, key: i } as JSX.IntrinsicElements[typeof name]);
      })}
    </svg>
  );
}

// One nav link with a clear active state: the active page takes the
// `secondary` button fill, the rest are `ghost` until hovered. `vertical`
// renders the phone tab-bar item (icon over label); the default renders the
// header/sidebar row (icon beside label, full row width).
function NavLink({
  href,
  label,
  icon,
  active,
  vertical,
}: {
  href: string;
  label: string;
  icon: IconNode;
  active: boolean;
  vertical?: boolean;
}) {
  const layoutClass = stylex.attrs(vertical ? styles.tabItem : styles.navLink).class;
  return (
    <Link
      href={href}
      aria-current={active ? "page" : undefined}
      class={`${button({ variant: active ? "secondary" : "ghost", class: layoutClass })} nav-link`}
    >
      <LucideIcon icon={icon} />
      {label}
    </Link>
  );
}

// The error page: any subtree failure paints this instead of a blank crash.
// Same card surface as the rest of the app.
function ErrorFallback({ reset }: { error: Error; reset(): void }) {
  return (
    <div class={card()}>
      <div class={cardHeader()}>
        <h1 class={cardTitle()}>Something broke</h1>
        <p class={cardDescription()}>
          This page hit an error. Your data is safe — try again, or start over.
        </p>
      </div>
      <div class={cardContent()}>
        <div class={stylex.attrs(styles.errorActions).class}>
          <button type="button" onclick={() => reset()} class={button()}>
            Try again
          </button>
          <Link href="/" class={button({ variant: "outline" })}>
            Home
          </Link>
        </div>
      </div>
    </div>
  );
}

export default function Layout({ children }: { children?: View }) {
  // The router knows the current path on the server and the client, so the
  // nav highlights the open page after a full load and client-side
  // navigation alike.
  const path = useRouter().path;
  // Returning profile, no token in memory: one silent re-auth per page
  // load (`prompt=none` preserves this route through the callback). Fresh
  // profiles show the Sign-in button instead, and the callback page never
  // silents (its error UI would lose the race with a redirect).
  watch.once(() => {
    const env = browserEnv();
    if (env === null || path.startsWith("/oauth/callback")) {
      return;
    }
    if (getSession() !== null) {
      return;
    }
    const remembered = loadRememberedRunner();
    if (remembered === null) {
      return;
    }
    const scopes = loadRememberedScopes();
    if (scopes.length === 0) {
      return;
    }
    void startSilentReauth(env, {
      runnerUrl: remembered,
      scopes,
      resource: loadRememberedResource(),
    });
  });
  return (
    // The theme mode is scoped on `<html>` (see `void.config.ts`); the brand
    // accent overrides scope here, so rebranding stays a `brand.json` edit.
    <div class={stylex.attrs(styles.root).class} style={brandThemeStyle()}>
      {/* Phone + tablet header. Desktop keeps the brand in the sidebar. */}
      <header class={stylex.attrs(styles.header).class}>
        <div class={stylex.attrs(styles.headerInner).class}>
          <Link href="/" class={stylex.attrs(styles.brandLink).class}>
            <BrandMark />
            {appBrand.name}
          </Link>
          {/* Tablet widths have room for the links up top; phones get the
            bottom tab bar instead. */}
          <nav aria-label="Primary" class={stylex.attrs(styles.headerNav).class}>
            {NAV.map(({ href, label, icon }) => (
              // Keys are unique per list (`header:`, `sidebar:`, `tab:`):
              // sibling lists share one parent, so bare `href` keys warn
              // ILHA005 on every page.
              <NavLink
                key={`header:${href}`}
                href={href}
                label={label}
                icon={icon}
                active={path === href}
              />
            ))}
          </nav>
        </div>
      </header>
      {/* Desktop sidebar: brand, nav, and the credit line at the bottom. */}
      <aside class={stylex.attrs(styles.sidebar).class}>
        <Link href="/" class={stylex.attrs(styles.brandLink).class}>
          <BrandMark />
          {appBrand.name}
        </Link>
        <nav aria-label="Primary" class={stylex.attrs(styles.sidebarNav).class}>
          {NAV.map(({ href, label, icon }) => (
            <NavLink
              key={`sidebar:${href}`}
              href={href}
              label={label}
              icon={icon}
              active={path === href}
            />
          ))}
        </nav>
      </aside>
      <div class={stylex.attrs(styles.content).class}>
        {/* Bottom clears the fixed tab bar on phones: its own
          height plus the safe area plus the Free-badge strip. */}
        <main class={stylex.attrs(styles.main).class}>
          <ReachabilityBanner />
          <ErrorBoundary fallback={ErrorFallback}>{children}</ErrorBoundary>
        </main>
        {/* No footer on phones (the tab bar owns the bottom edge) or on
          desktop (the sidebar frames the page): tablet only. */}
        <footer class={stylex.attrs(styles.footer).class}>
          © {new Date().getFullYear()} {appBrand.name}
        </footer>
      </div>
      {/* Phone tab bar. Pinned to the very bottom of the screen; the grid
        padding holds the safe area plus the Free-badge space the proxy
        reserves (`--outer-badge-space`), so the badge sits in that strip
        below the tab items and covers nothing. Pro pages never set the
        variable, so it falls back to 0. Never cover or restyle
        `#outer-badge` — it is not the app's. */}
      <nav aria-label="Primary" class={stylex.attrs(styles.tabbar).class}>
        <div
          class={stylex.attrs(styles.tabGrid).class}
          style={`grid-template-columns:repeat(${NAV.length},minmax(3.25rem,1fr));padding-bottom:calc(env(safe-area-inset-bottom) + var(--outer-badge-space, 0px))`}
        >
          {NAV.map(({ href, label, icon }) => (
            <NavLink
              key={`tab:${href}`}
              href={href}
              label={label}
              icon={icon}
              active={path === href}
              vertical
            />
          ))}
        </div>
      </nav>
    </div>
  );
}
