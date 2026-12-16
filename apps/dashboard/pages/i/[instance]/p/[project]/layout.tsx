// Project workspace chrome: name, production URL, live status and the tab
// bar. Every project tab renders only its body inside this layout.

import { Link, useRouter } from "@ilha/void";
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { colors } from "coatx/tokens.stylex";
import { atom, watch } from "ilha";
import type { View } from "ilha";
import { ArrowUpRight } from "lucide";

import { Mono, Muted, Status } from "../../../../_kit.tsx";
import { Note } from "../../../../_ui.tsx";
import { Icon } from "../../../../_shell.tsx";
import type { Project } from "../../../../_lib/api.ts";
import { timeAgo, shortSha } from "../../../../_lib/format.ts";
import { parseConsolePath, projectHref, useConsoleRoute } from "../../../../_lib/route.ts";
import { getProject, readStream, RunnerError } from "../../../../_lib/runner.ts";
import { setActiveProject } from "../../../../_lib/store.ts";
import { PROJECT_TABS } from "../../../../_nav.ts";

const styles = stylex.create({
  header: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "flex-end",
    justifyContent: "space-between",
    gap: "1rem",
    paddingBlockEnd: "1rem",
  },
  identity: {
    display: "flex",
    flexDirection: "column",
    gap: "0.375rem",
    minWidth: 0,
  },
  name: {
    margin: 0,
    fontSize: "1.5rem",
    fontWeight: 600,
    letterSpacing: "-0.02em",
    lineHeight: 1.2,
    color: colors.foreground,
  },
  meta: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    columnGap: "1rem",
    rowGap: "0.25rem",
    fontSize: "0.8125rem",
    color: colors.mutedForeground,
  },
  urlLink: {
    display: "inline-flex",
    alignItems: "center",
    gap: "0.25rem",
    color: colors.foreground,
    textDecoration: { default: "none", ":hover": "underline" },
    minWidth: 0,
  },
  actions: {
    display: "flex",
    gap: "0.5rem",
  },
  tabs: {
    display: "flex",
    gap: "0.25rem",
    overflowX: "auto",
    scrollbarWidth: "none",
    borderBottomWidth: 1,
    borderBottomStyle: "solid",
    borderBottomColor: colors.border,
    marginBlockEnd: "1.5rem",
  },
  tab: {
    position: "relative",
    flexShrink: 0,
    paddingBlock: "0.625rem",
    paddingInline: "0.625rem",
    fontSize: "0.875rem",
    color: { default: colors.mutedForeground, ":hover": colors.foreground },
    textDecoration: "none",
    whiteSpace: "nowrap",
    borderBottomWidth: 2,
    borderBottomStyle: "solid",
    borderBottomColor: "transparent",
    marginBlockEnd: -1,
  },
  tabActive: {
    color: colors.foreground,
    fontWeight: 600,
    borderBottomColor: colors.foreground,
  },
  skeletonName: {
    display: "inline-block",
    width: "12rem",
    height: "1.75rem",
    borderRadius: "0.375rem",
    backgroundColor: colors.muted,
  },
});

/** The production URL the runner reports (runner-core `url`), if any. */
function projectUrl(project: Project): string | null {
  const url = (project as Project & { url?: string }).url;
  return typeof url === "string" && url !== "" ? url : null;
}

function hostOf(url: string): string {
  try {
    return new URL(url).host;
  } catch {
    return url;
  }
}

export default function ProjectLayout({ children }: { children?: View }) {
  const route = useConsoleRoute();
  const path = useRouter().path;
  const project = atom<Project | null>(null);
  const failure = atom<{ status: number; message: string } | null>(null);

  watch.once((ctx) => {
    if (ctx.ssr || typeof window === "undefined") {
      return;
    }
    const controller = new AbortController();
    let timer: number | undefined;
    const load = (): void => {
      void getProject(route.runnerUrl, route.projectRef)
        .then((next) => {
          project.set(next);
          failure.set(null);
          setActiveProject(next);
        })
        .catch((error: unknown) => {
          failure.set(
            error instanceof RunnerError
              ? { status: error.status, message: error.message }
              : { status: 0, message: "The instance did not answer." },
          );
        });
    };
    load();
    // Status changes (deploys, stops) arrive on the project event stream;
    // refetch the header shortly after each burst.
    void (async () => {
      try {
        for await (const _frame of readStream(
          route.runnerUrl,
          `/api/v1/events/stream?projectId=${encodeURIComponent(route.projectRef)}`,
          { signal: controller.signal },
        )) {
          clearTimeout(timer);
          timer = window.setTimeout(load, 750);
        }
      } catch {
        // The header keeps its last good state; pages show their own errors.
      }
    })();
    return () => {
      controller.abort();
      clearTimeout(timer);
    };
  });

  const section = parseConsolePath(path).section;
  const current = project();
  const error = failure();
  const url = current === null ? null : projectUrl(current);

  return (
    <div>
      <div class={stylex.attrs(styles.header).class}>
        <div class={stylex.attrs(styles.identity).class}>
          {current === null ? (
            <span class={stylex.attrs(styles.skeletonName).class} aria-hidden="true" />
          ) : (
            <h1 class={stylex.attrs(styles.name).class}>{current.name || current.slug}</h1>
          )}
          {current === null ? null : (
            <div class={stylex.attrs(styles.meta).class}>
              <Status status={current.desiredState === "stopped" ? "stopped" : current.status} />
              {url === null ? null : (
                <a
                  href={url}
                  target="_blank"
                  rel="noopener"
                  class={stylex.attrs(styles.urlLink).class}
                >
                  <Mono>{hostOf(url)}</Mono>
                </a>
              )}
              {current.servingSha === undefined ? (
                <Muted>Not deployed yet</Muted>
              ) : (
                <Muted title={current.servingSha}>
                  {shortSha(current.servingSha)} · updated {timeAgo(current.updatedAt)}
                </Muted>
              )}
            </div>
          )}
        </div>
        <div class={stylex.attrs(styles.actions).class}>
          {url === null ? null : (
            <a
              href={url}
              target="_blank"
              rel="noopener"
              class={button({ variant: "outline", size: "sm" })}
            >
              Visit
              <Icon icon={ArrowUpRight} />
            </a>
          )}
          <Link
            href={projectHref(route.instanceId, route.projectRef, "deployments")}
            class={button({ size: "sm" })}
          >
            Deployments
          </Link>
        </div>
      </div>
      <nav aria-label="Project" class={stylex.attrs(styles.tabs).class}>
        {PROJECT_TABS.map((tab) => {
          const active = section === tab.segment;
          return (
            <Link
              key={tab.segment}
              href={projectHref(route.instanceId, route.projectRef, tab.segment)}
              aria-current={active ? "page" : undefined}
              class={stylex.attrs(styles.tab, active && styles.tabActive).class}
            >
              {tab.label}
            </Link>
          );
        })}
      </nav>
      {error === null ? null : error.status === 404 ? (
        <Note tone="warning" title="Project not found">
          No project matches “{route.projectRef}” on this instance.
        </Note>
      ) : (
        <Note tone="destructive" title="Cannot load this project">
          {error.message}
        </Note>
      )}
      {error?.status === 404 ? null : children}
    </div>
  );
}
