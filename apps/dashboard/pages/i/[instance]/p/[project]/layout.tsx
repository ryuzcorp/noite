// Project workspace chrome: name, production URL, live status and the tab
// bar. Every project tab renders only its body inside this layout.

import { useRouter } from "@ilha/void";
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { colors } from "coatx/tokens.stylex";
import { atom, watch } from "ilha";
import type { View } from "ilha";
import { ArrowUpRight } from "lucide";

import { Mono, Muted, Status, Note } from "../../../../_shared/ui/ui.tsx";
import { Icon } from "../../../../_shell/shell.tsx";
import type { Project } from "../../../../_shared/runner/api.ts";
import { timeAgo, shortSha } from "../../../../_shared/runner/format.ts";
import { useConsoleRoute } from "../../../../_console/route.ts";
import { readSession } from "../../../../_console/console.ts";
import { getProject } from "../../../../_instance/client.ts";
import { readStream } from "../../../../_shared/runner/stream.ts";
import { RunnerError } from "../../../../_shared/runner/transport.ts";
import { setActiveProject } from "../../../../_console/store.ts";
import { DeployDialog, ProjectTabs } from "../../../../_project/ui.tsx";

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
    alignItems: "center",
    gap: "0.5rem",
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

/** The subpath below `/p/:project` ("" for the overview). */
function projectSection(pathname: string): string {
  const parts = pathname.split("/").filter((part) => part !== "");
  if (parts[0] !== "i" || parts[2] !== "p" || parts[4] === undefined) {
    return "";
  }
  return parts.slice(4).join("/");
}

export default function ProjectLayout({ children }: { children?: View }) {
  const route = useConsoleRoute();
  const path = useRouter().path;
  const project = atom<Project | null>(null);
  const failure = atom<{ status: number; message: string } | null>(null);
  const deployOpen = atom(false);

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

  const section = projectSection(path);
  const current = project();
  const error = failure();
  const url = current === null ? null : projectUrl(current);
  const apiOrigin = readSession()?.apiOrigin ?? "";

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
          <button
            type="button"
            class={button({ size: "sm" })}
            disabled={current === null}
            onclick={() => deployOpen.set(true)}
          >
            Deploy
          </button>
        </div>
      </div>
      <ProjectTabs section={section} instanceId={route.instanceId} projectRef={route.projectRef} />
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
      {current === null ? null : (
        <DeployDialog
          open={deployOpen()}
          onClose={() => deployOpen.set(false)}
          apiOrigin={apiOrigin}
          project={current}
          instanceId={route.instanceId}
          projectRef={route.projectRef}
        />
      )}
    </div>
  );
}
