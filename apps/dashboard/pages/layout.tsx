import { Link, useRouter, useShared } from "@ilha/void";
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { card, cardContent, cardDescription, cardHeader, cardTitle } from "coatx/card";
import { colors } from "coatx/tokens.stylex";
import { atom, ErrorBoundary, watch } from "ilha";
import type { View } from "ilha";
import type { IconNode } from "lucide";

import {
  loadConsole,
  onConsoleChange,
  readConsoleState,
  getSession,
  readSession,
  seedConsole,
  type InstanceSummary,
} from "./_lib/console.ts";
import { parseConsolePath } from "./_lib/route.ts";
import { listProjects } from "./_lib/runner.ts";
import {
  getSidebarLoadedFor,
  readActiveProject,
  readSidebarProjects,
  setSidebarProjects,
} from "./_lib/store.ts";
import {
  bindPaletteShortcut,
  CommandPalette,
  crumbsFor,
  Icon,
  paletteEntries,
  Scrim,
  Sidebar,
  Topbar,
} from "./_shell.tsx";
import { brandThemeStyle } from "./_theme.ts";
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
    minHeight: "100dvh",
    backgroundColor: colors.background,
    color: colors.foreground,
  },
  column: {
    display: "flex",
    flexDirection: "column",
    flexGrow: 1,
    minWidth: 0,
  },
  main: {
    width: "100%",
    maxWidth: "75rem",
    marginInline: "auto",
    flexGrow: 1,
    paddingInline: { default: "1rem", "@media (min-width: 40rem)": "1.5rem" },
    paddingBlock: { default: "1.25rem 3rem", "@media (min-width: 64rem)": "1.5rem 4rem" },
  },
  publicMain: {
    width: "100%",
    maxWidth: "26rem",
    marginInline: "auto",
    paddingInline: "1rem",
    paddingBlock: "12vh 3rem",
  },
  errorActions: {
    display: "flex",
    flexWrap: "wrap",
    gap: "0.5rem",
  },
  logoMark: {
    width: "1.5rem",
    height: "1.375rem",
    color: colors.primary,
    flexShrink: 0,
  },
});

/** The geometric Noite logo mark, tinted by `currentColor`. */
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

/** Lucide icon in currentColor (kept for pages that import it from here). */
export function LucideIcon({ icon }: { icon: IconNode; class?: string }) {
  return <Icon icon={icon} />;
}

function ErrorFallback({ reset }: { error: Error; reset(): void }) {
  return (
    <div class={card()}>
      <div class={cardHeader()}>
        <h1 class={cardTitle()}>Something broke</h1>
        <p class={cardDescription()}>This page hit an error. Your session is safe.</p>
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

const PUBLIC_PATHS: Record<string, true> = {
  "/login": true,
  "/setup": true,
  "/signup": true,
  "/oauth/callback": true,
};

function pickCurrent(
  instances: readonly InstanceSummary[],
  pathInstance: string | null,
): InstanceSummary | null {
  if (pathInstance !== null) {
    return instances.find((instance) => instance.id === pathInstance) ?? null;
  }
  return [...instances].sort((a, b) => (b.lastUsedAt ?? 0) - (a.lastUsedAt ?? 0))[0] ?? null;
}

export default function Layout({ children }: { children?: View }) {
  const path = useRouter().path;
  const shared = useShared();
  const drawer = atom(false);
  const palette = atom(false);
  const publicPage = PUBLIC_PATHS[path] === true;

  if (!publicPage) {
    seedConsole(shared?.console ?? null);
  }
  const consoleState = readConsoleState();
  const session = readSession();
  const activeProject = readActiveProject();
  const sidebarProjects = readSidebarProjects();

  watch.once((ctx) => {
    if (ctx.ssr || typeof window === "undefined" || publicPage) {
      return;
    }
    if (consoleState.status === "idle") {
      void loadConsole();
    }
  });

  watch.once(() => {
    if (typeof window === "undefined" || publicPage) {
      return;
    }
    const unbind = bindPaletteShortcut(() => palette.set(true));
    let loadedFor: string | null = null;
    const syncProjects = (): void => {
      const current = getSession();
      if (current === null || loadedFor === current.instanceId) {
        return;
      }
      loadedFor = current.instanceId;
      if (getSidebarLoadedFor() === current.instanceId) {
        return;
      }
      void listProjects(current.runnerUrl, undefined, 100)
        .then((page) => {
          if (getSession()?.instanceId === current.instanceId) {
            setSidebarProjects(page.projects, current.instanceId);
          }
        })
        .catch(() => {
          // Pages surface transport and scope errors themselves.
        });
    };
    syncProjects();
    const unsubscribe = onConsoleChange(syncProjects);
    return () => {
      unbind();
      unsubscribe();
    };
  });

  if (publicPage) {
    return (
      <div class={stylex.attrs(styles.root).class} style={brandThemeStyle()}>
        <main class={stylex.attrs(styles.publicMain).class}>
          <ErrorBoundary fallback={ErrorFallback}>{children}</ErrorBoundary>
        </main>
      </div>
    );
  }

  // First paint (SSR and before hydration) renders from the server's shared
  // data; afterwards the browser store is the source of truth.
  const user = consoleState.user ?? shared?.console?.user ?? null;
  const instances =
    consoleState.status === "ready" ? consoleState.instances : (shared?.console?.instances ?? []);
  const parsed = parseConsolePath(path);
  const current = session?.instance ?? pickCurrent(instances, parsed.instanceId);
  const projects = current !== null && getSidebarLoadedFor() === current.id ? sidebarProjects : [];
  const projectName =
    activeProject !== null &&
    (activeProject.slug === parsed.projectRef || activeProject.id === parsed.projectRef)
      ? activeProject.name || activeProject.slug
      : null;
  const closeDrawer = (): void => drawer.set(false);

  return (
    <div class={stylex.attrs(styles.root).class} style={brandThemeStyle()}>
      <Sidebar
        user={user}
        instances={instances}
        current={current}
        projects={projects}
        activeProjectRef={parsed.projectRef}
        path={path}
        drawer={false}
        onnavigate={closeDrawer}
      />
      {drawer() ? (
        <>
          <Scrim onclose={closeDrawer} />
          <Sidebar
            user={user}
            instances={instances}
            current={current}
            projects={projects}
            activeProjectRef={parsed.projectRef}
            path={path}
            drawer
            onnavigate={closeDrawer}
          />
        </>
      ) : null}
      <div class={stylex.attrs(styles.column).class}>
        <Topbar
          crumbs={crumbsFor(path, current, projectName)}
          onmenu={() => drawer.set(true)}
          onsearch={() => palette.set(true)}
        />
        <main class={stylex.attrs(styles.main).class}>
          <ErrorBoundary fallback={ErrorFallback}>{children}</ErrorBoundary>
        </main>
      </div>
      <CommandPalette
        open={palette()}
        entries={paletteEntries(instances, current, projects, parsed.projectRef)}
        onclose={() => palette.set(false)}
      />
    </div>
  );
}
