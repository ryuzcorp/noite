import { Link, useRouter } from "@ilha/void";
import * as stylex from "@stylexjs/stylex";
import { badge } from "coatx/badge";
import { button } from "coatx/button";
import { card, cardContent, cardDescription, cardHeader, cardTitle } from "coatx/card";
import {
  sidebar,
  sidebarContent,
  sidebarFooter,
  sidebarGroup,
  sidebarGroupLabel,
  sidebarHeader,
  sidebarMenu,
  sidebarMenuBadge,
  sidebarMenuButton,
  sidebarMenuItem,
  sidebarMenuSub,
} from "coatx/sidebar";
import { colors } from "coatx/tokens.stylex";
import { ErrorBoundary, h, watch } from "ilha";
import type { View } from "ilha";
import type { JSX } from "ilha/jsx-runtime";
import type { IconNode } from "lucide";

import {
  loadConsole,
  onConsoleChange,
  readConsoleState,
  readSession,
  type ConsoleSession,
} from "./_lib/console.ts";
import { listProjects } from "./_lib/runner.ts";
import {
  clearActiveProject,
  getSidebarLoadedFor,
  readActiveProject,
  readSidebarProjects,
  setActiveProject,
  setSidebarProjects,
} from "./_lib/store.ts";
import { appBrand } from "./_brand.ts";
import { NAV } from "./_nav.ts";
import { brandThemeStyle } from "./_theme.ts";
import { StatusDot } from "./_ui.tsx";
// CSS order is the cascade: `ui-sdk-layer.css` declares `@layer ui-sdk, coatx`
// first; `coatx-layer.css` nests coatx under `coatx`; `app.css` loads Geist
// fonts and document defaults; StyleX emits last and wins ties.
import "./ui-sdk-layer.css";
import "./coatx-layer.css";
import "./app.css";

if (typeof window !== "undefined") {
  import("./_pwa");
  if (import.meta.env.DEV) {
    import("virtual:stylex:runtime");
  }
}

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
  mobileHeader: {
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
  mobileHeaderInner: {
    display: "flex",
    alignItems: "center",
    justifyContent: "space-between",
    gap: "0.75rem",
    width: "100%",
    paddingInline: "1rem",
    paddingBlock: "0.625rem",
  },
  headerNav: {
    display: "none",
    gap: "0.25rem",
    "@media (min-width: 40rem)": {
      display: "flex",
    },
  },
  brandLink: {
    display: "inline-flex",
    alignItems: "center",
    gap: "0.625rem",
    fontSize: "1.0625rem",
    fontWeight: 600,
    letterSpacing: "-0.02em",
    color: colors.foreground,
    textDecoration: "none",
  },
  logoMark: {
    width: "1.5rem",
    height: "1.375rem",
    color: colors.primary,
    flexShrink: 0,
  },
  desktopRail: {
    display: "none",
    "@media (min-width: 64rem)": {
      display: "flex",
      position: "sticky",
      top: 0,
      height: "100dvh",
      width: "16.5rem",
      flexShrink: 0,
    },
  },
  sidebarHeaderRow: {
    display: "flex",
    alignItems: "center",
    justifyContent: "space-between",
    gap: "0.5rem",
    paddingBlock: "0.25rem",
  },
  projectSubItem: {
    display: "flex",
    alignItems: "center",
    gap: "0.5rem",
    minWidth: 0,
    textDecoration: "none",
  },
  truncate: {
    overflow: "hidden",
    textOverflow: "ellipsis",
    whiteSpace: "nowrap",
    minWidth: 0,
  },
  runnerCard: {
    display: "flex",
    flexDirection: "column",
    gap: "0.35rem",
    padding: "0.625rem 0.75rem",
    borderRadius: "0.5rem",
    borderWidth: 1,
    borderStyle: "solid",
    borderColor: colors.border,
    backgroundColor: colors.background,
    textDecoration: "none",
    color: colors.foreground,
  },
  runnerHostRow: {
    display: "flex",
    alignItems: "center",
    gap: "0.5rem",
    fontSize: "0.8125rem",
    fontWeight: 500,
    minWidth: 0,
  },
  runnerMeta: {
    fontSize: "0.75rem",
    color: colors.mutedForeground,
  },
  content: {
    display: "flex",
    flexDirection: "column",
    flexGrow: 1,
    minWidth: 0,
  },
  main: {
    width: "100%",
    maxWidth: "78rem",
    marginInlineStart: "auto",
    marginInlineEnd: "auto",
    flexGrow: 1,
    paddingInline: "1rem",
    paddingBlockStart: "1.25rem",
    paddingBlockEnd: "calc(5.5rem + env(safe-area-inset-bottom) + var(--outer-badge-space, 0px))",
    "@media (min-width: 40rem)": {
      paddingInline: "1.5rem",
      paddingBlockEnd: "2rem",
    },
    "@media (min-width: 64rem)": {
      paddingInline: "2rem",
      paddingBlockStart: "1.75rem",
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
    paddingInline: "0.5rem",
    paddingTop: "0.25rem",
  },
  tabItem: {
    minHeight: "2.75rem",
    flexDirection: "column",
    gap: "0.125rem",
    fontSize: "0.6875rem",
  },
  errorActions: {
    display: "flex",
    flexWrap: "wrap",
    justifyContent: "center",
    gap: "0.5rem",
  },
  icon: {
    width: "1rem",
    height: "1rem",
    flexShrink: 0,
  },
  iconSm: {
    width: "1.125rem",
    height: "1.125rem",
    flexShrink: 0,
  },
});

/** The geometric Noite logo mark from the original control plane, tinted by
 * `currentColor` so it adapts cleanly to light and dark modes. */
export function BrandMark({ class: cls }: { class?: string }) {
  return (
    <svg
      aria-hidden="true"
      viewBox="0 0 360 324"
      fill="currentColor"
      class={`${stylex.attrs(styles.logoMark).class}${cls ? ` ${cls}` : ""}`}
    >
      <path d="M20.13 0C8.88 0 0 8.88 0 20.13v56.25c0 11.84 9.47 21.32 21.32 21.32h61.58c8.29 0 15.99 4.74 20.13 11.84l113.09 201.91c3.55 7.1 11.25 11.84 19.54 11.84h103.03c11.84 0 21.32-9.47 21.32-21.32v-54.47c0-11.84-9.47-21.32-21.32-21.32h-54.47c-8.29 0-15.99-4.74-20.13-11.84L149.8 12.43C145.66 4.74 137.96 0 129.08 0H20.13Z" />
      <path d="M36 202.5h25.11a36 36 0 0 1 36 36v49.38a36 36 0 0 1-36 36H36a36 36 0 0 1-36-36v-49.38a36 36 0 0 1 36-36Z" />
    </svg>
  );
}

type IconChildTag = "circle" | "ellipse" | "g" | "line" | "path" | "polygon" | "polyline" | "rect";
export function LucideIcon({ icon, class: cls }: { icon: IconNode; class?: string }) {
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

function runnerHost(url: string): string {
  try {
    return new URL(url).host;
  } catch {
    return url;
  }
}

function sessionModeShort(session: ConsoleSession): string {
  return session.instance.status === "ok" ? `${session.instance.kind}` : session.instance.status;
}

function ErrorFallback({ reset }: { error: Error; reset(): void }) {
  return (
    <div class={card()}>
      <div class={cardHeader()}>
        <h1 class={cardTitle()}>Something broke</h1>
        <p class={cardDescription()}>
          This page hit an error. Your session is safe — try again, or return home.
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
  const path = useRouter().path;
  const session = readSession();
  const consoleState = readConsoleState();
  const activeProject = readActiveProject();
  const sidebarProjects = readSidebarProjects();
  const publicPage = path === "/login" || path === "/setup";

  watch.once((ctx) => {
    if (ctx.ssr || typeof window === "undefined" || publicPage) {
      return;
    }
    if (consoleState.status === "idle") {
      void loadConsole();
    }
  });

  watch.once(() => {
    if (typeof window === "undefined") {
      return;
    }
    let lastSession: ConsoleSession | null = null;
    const syncProjects = (): void => {
      const current = readSession();
      if (current === null) {
        if (lastSession !== null) {
          lastSession = null;
          clearActiveProject();
        }
        return;
      }
      if (lastSession?.instanceId === current.instanceId) {
        return;
      }
      lastSession = current;
      clearActiveProject();
      if (getSidebarLoadedFor() === current.instanceId) {
        return;
      }
      const targetBase = current.runnerUrl;
      void listProjects(targetBase, undefined, 50)
        .then((page) => {
          const live = readSession();
          if (live?.instanceId === current.instanceId) {
            setSidebarProjects(page.projects, current.instanceId);
          }
        })
        .catch(() => {
          // Individual pages surface transport/scope errors cleanly.
        });
    };
    syncProjects();
    return onConsoleChange(syncProjects);
  });

  if (publicPage) {
    return (
      <div class={stylex.attrs(styles.root).class} style={brandThemeStyle()}>
        <div class={stylex.attrs(styles.content).class}>
          <main class={stylex.attrs(styles.main).class}>
            <ErrorBoundary fallback={ErrorFallback}>{children}</ErrorBoundary>
          </main>
        </div>
      </div>
    );
  }

  return (
    <div class={stylex.attrs(styles.root).class} style={brandThemeStyle()}>
      {/* Mobile + tablet header. Desktop keeps navigation in the sidebar. */}
      <header class={stylex.attrs(styles.mobileHeader).class}>
        <div class={stylex.attrs(styles.mobileHeaderInner).class}>
          <Link href="/" class={stylex.attrs(styles.brandLink).class}>
            <BrandMark />
            <span>{appBrand.name}</span>
          </Link>
          <nav aria-label="Primary" class={stylex.attrs(styles.headerNav).class}>
            {NAV.map(({ href, label, icon }) => (
              <Link
                key={`header:${href}`}
                href={href}
                aria-current={path === href ? "page" : undefined}
                class={`${button({ variant: path === href ? "secondary" : "ghost", size: "sm" })} nav-link`}
              >
                <LucideIcon icon={icon} />
                {label}
              </Link>
            ))}
          </nav>
        </div>
      </header>

      {/* Desktop control-plane sidebar built on coatx/sidebar. */}
      <aside class={`${sidebar()} ${stylex.attrs(styles.desktopRail).class}`}>
        <div class={sidebarHeader()}>
          <div class={stylex.attrs(styles.sidebarHeaderRow).class}>
            <Link href="/" class={stylex.attrs(styles.brandLink).class}>
              <BrandMark />
              <span>{appBrand.name}</span>
            </Link>
            <span class={badge({ variant: "secondary" })}>console</span>
          </div>
        </div>

        <div class={sidebarContent()}>
          <nav aria-label="Primary" class={sidebarGroup()}>
            <div class={sidebarGroupLabel()}>Workspace</div>
            <ul class={sidebarMenu()}>
              {NAV.map(({ href, label, icon }) => {
                const isActive = path === href;
                return (
                  <li key={`sidebar:${href}`} class={sidebarMenuItem()}>
                    <Link
                      href={href}
                      aria-current={isActive ? "page" : undefined}
                      class={`${sidebarMenuButton({ active: isActive })} nav-link`}
                    >
                      <LucideIcon icon={icon} />
                      <span class={stylex.attrs(styles.truncate).class}>{label}</span>
                    </Link>
                    {href === "/projects" && sidebarProjects.length > 0 ? (
                      <span class={sidebarMenuBadge()}>{sidebarProjects.length}</span>
                    ) : null}
                    {href === "/projects" && sidebarProjects.length > 0 ? (
                      <ul class={sidebarMenuSub()}>
                        {sidebarProjects.map((project) => {
                          const selected = activeProject?.id === project.id;
                          return (
                            <li key={`sb-proj:${project.id}`} class={sidebarMenuItem()}>
                              <Link
                                href={`/projects?project=${encodeURIComponent(project.id)}`}
                                class={`${sidebarMenuButton({ active: selected, size: "sm" })} ${stylex.attrs(styles.projectSubItem).class} nav-link`}
                                onclick={() => setActiveProject(project)}
                              >
                                <StatusDot status={project.status} />
                                <span class={stylex.attrs(styles.truncate).class}>
                                  {project.name || project.slug}
                                </span>
                              </Link>
                            </li>
                          );
                        })}
                      </ul>
                    ) : null}
                  </li>
                );
              })}
            </ul>
          </nav>
        </div>

        <div class={sidebarFooter()}>
          {session === null ? (
            <Link href="/instances" class={button({ variant: "outline", size: "sm" })}>
              Connect an instance
            </Link>
          ) : (
            <Link href="/instances" class={stylex.attrs(styles.runnerCard).class}>
              <span class={stylex.attrs(styles.runnerHostRow).class}>
                <StatusDot status={session.instance.status === "ok" ? "running" : "warning"} />
                <span class={stylex.attrs(styles.truncate).class}>
                  {session.displayName || runnerHost(session.apiOrigin)}
                </span>
              </span>
              <span class={stylex.attrs(styles.runnerMeta).class}>
                {sessionModeShort(session)} · manage
              </span>
            </Link>
          )}
        </div>
      </aside>

      <div class={stylex.attrs(styles.content).class}>
        <main class={stylex.attrs(styles.main).class}>
          <ErrorBoundary fallback={ErrorFallback}>{children}</ErrorBoundary>
        </main>
      </div>

      {/* Compact mobile bottom bar: 4 clean destinations, never overlapping. */}
      <nav aria-label="Mobile" class={stylex.attrs(styles.tabbar).class}>
        <div
          class={stylex.attrs(styles.tabGrid).class}
          style={`grid-template-columns:repeat(${NAV.length},minmax(0,1fr));padding-bottom:calc(env(safe-area-inset-bottom) + var(--outer-badge-space, 0px))`}
        >
          {NAV.map(({ href, label, icon }) => (
            <Link
              key={`tab:${href}`}
              href={href}
              aria-current={path === href ? "page" : undefined}
              class={`${button({ variant: path === href ? "secondary" : "ghost", class: stylex.attrs(styles.tabItem).class })} nav-link`}
            >
              <LucideIcon icon={icon} class={stylex.attrs(styles.iconSm).class} />
              {label}
            </Link>
          ))}
        </div>
      </nav>
    </div>
  );
}
