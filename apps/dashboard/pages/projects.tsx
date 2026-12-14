// Projects: searchable directory of runner projects + unified Project Overview
// workspace (header, horizontal tabs across Deployments/Metrics/Errors/Data/Env/
// CI/Replay/Settings, sync status cards, live fetch-SSE logs tail, and event feed).

import * as stylex from "@stylexjs/stylex";
import { avatar, avatarFallback } from "coatx/avatar";
import { badge } from "coatx/badge";
import { button } from "coatx/button";
import { card, cardContent, cardDescription, cardHeader, cardTitle } from "coatx/card";
import { input } from "coatx/input";
import {
  table,
  tableBody,
  tableCell,
  tableContainer,
  tableHead,
  tableHeader,
  tableRow,
} from "coatx/table";
import { colors } from "coatx/tokens.stylex";
import { atom, watch } from "ilha";

import { initials } from "./_brand.ts";
import {
  streamClosed,
  streamDropped,
  streamForbidden,
  streamFrameReceived,
  type StreamConnection,
} from "./_lib/machines.ts";
import {
  deploymentLog,
  deploymentStatus,
  getProject,
  getSyncStatus,
  listProjects,
  readStream,
  RunnerError,
} from "./_lib/runner.ts";
import { sessionGrantLabel } from "./_lib/session.ts";
import {
  getActiveProject,
  getSidebarProjects,
  readActiveProject,
  readSession,
  setActiveProject,
  setSidebarProjects,
} from "./_lib/store.ts";
import type { Project, ProjectSyncStatus } from "./_lib/api.ts";
import { ProjectWorkspaceHeader, queryProjectId, shortSha } from "./_project-chrome.tsx";
import {
  CopyChip,
  EmptyState,
  LoadingRows,
  Mono,
  Note,
  PageHeader,
  Row,
  StatusBadge,
  Subtle,
  Unpaired,
} from "./_ui.tsx";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "1.25rem",
  },
  innerStack: {
    display: "flex",
    flexDirection: "column",
    gap: "0.875rem",
  },
  toolbar: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    justifyContent: "space-between",
    gap: "0.75rem",
  },
  searchInput: {
    maxWidth: "22rem",
  },
  projectCell: {
    display: "flex",
    alignItems: "center",
    gap: "0.625rem",
    minWidth: 0,
  },
  projectName: {
    fontWeight: 500,
    color: colors.foreground,
  },
  projectSlug: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.75rem",
    color: colors.mutedForeground,
  },
  statGrid: {
    display: "grid",
    gridTemplateColumns: "repeat(auto-fit, minmax(11rem, 1fr))",
    gap: "0.75rem",
  },
  statBox: {
    display: "flex",
    flexDirection: "column",
    gap: "0.3rem",
    padding: "0.75rem 0.875rem",
    borderRadius: "0.5rem",
    borderWidth: 1,
    borderStyle: "solid",
    borderColor: colors.border,
    backgroundColor: colors.background,
  },
  statLabel: {
    fontSize: "0.75rem",
    fontWeight: 500,
    color: colors.mutedForeground,
  },
  statValue: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.875rem",
    fontWeight: 500,
    color: colors.foreground,
    overflowWrap: "anywhere",
  },
  sectionTitle: {
    margin: 0,
    fontSize: "0.9375rem",
    fontWeight: 600,
    color: colors.foreground,
  },
  stickyAction: {
    textAlign: "right",
    whiteSpace: "nowrap",
  },
});

const TAIL_LIMIT = 300;

function useTail(): { lines: () => string[]; push: (line: string) => void; reset: () => void } {
  const lines = atom<string[]>([]);
  return {
    lines: () => lines(),
    push: (line: string) => {
      const next = [...lines(), line];
      lines.set(next.length > TAIL_LIMIT ? next.slice(next.length - TAIL_LIMIT) : next);
    },
    reset: () => lines.set([]),
  };
}

function ProjectOverview({ projectId, runnerUrl }: { projectId: string; runnerUrl: string }) {
  const project = atom<Project | null>(null);
  const sync = atom<ProjectSyncStatus | null>(null);
  const problem = atom<string | null>(null);
  const loading = atom(true);
  const stream = atom<StreamConnection>({ _tag: "Cold" });
  const tail = useTail();
  const events = useTail();
  const controllers = atom<{ logs: AbortController | null; events: AbortController | null }>({
    events: null,
    logs: null,
  });

  async function load(): Promise<void> {
    loading.set(true);
    problem.set(null);
    try {
      const [detail, status] = await Promise.all([
        getProject(runnerUrl, projectId),
        getSyncStatus(runnerUrl, projectId),
      ]);
      project.set(detail);
      sync.set(status);
      setActiveProject(detail);
    } catch (error) {
      problem.set(error instanceof RunnerError ? `${error.code}: ${error.message}` : String(error));
    } finally {
      loading.set(false);
    }
  }

  watch.once(() => {
    void load();
  });

  watch.once(() => () => {
    controllers().logs?.abort();
    controllers().events?.abort();
  });

  async function followLogs(): Promise<void> {
    controllers().logs?.abort();
    tail.reset();
    stream.set({ _tag: "Live", frames: 0 });
    const controller = new AbortController();
    controllers.set({ ...controllers(), logs: controller });
    try {
      for await (const frame of readStream(
        runnerUrl,
        `/api/v1/projects/${encodeURIComponent(projectId)}/logs/stream`,
        { signal: controller.signal },
      )) {
        stream.set(streamFrameReceived(stream()));
        tail.push(frame.data);
      }
      stream.set(streamDropped(stream()));
    } catch (error) {
      if (controller.signal.aborted) {
        stream.set(streamClosed(stream()));
        return;
      }
      stream.set(
        error instanceof RunnerError && (error.status === 401 || error.status === 403)
          ? streamForbidden(stream(), error.code)
          : streamDropped(stream()),
      );
      problem.set(error instanceof RunnerError ? `${error.code}: ${error.message}` : String(error));
    }
  }

  async function followEvents(): Promise<void> {
    controllers().events?.abort();
    events.reset();
    const controller = new AbortController();
    controllers.set({ ...controllers(), events: controller });
    try {
      for await (const frame of readStream(
        runnerUrl,
        `/api/v1/events/stream?projectId=${encodeURIComponent(projectId)}`,
        { signal: controller.signal },
      )) {
        events.push(`[${frame.event}] ${frame.data}`);
      }
    } catch (error) {
      if (!controller.signal.aborted) {
        problem.set(
          error instanceof RunnerError ? `${error.code}: ${error.message}` : String(error),
        );
      }
    }
  }

  function stopLogs(): void {
    controllers().logs?.abort();
    controllers.set({ ...controllers(), logs: null });
    stream.set(streamClosed(stream()));
  }

  function stopEvents(): void {
    controllers().events?.abort();
    controllers.set({ ...controllers(), events: null });
  }

  async function inspectDeployment(deploymentId: string): Promise<void> {
    if (deploymentId === "") {
      return;
    }
    problem.set(null);
    try {
      const [attempt, log] = await Promise.all([
        deploymentStatus(runnerUrl, projectId, deploymentId),
        deploymentLog(runnerUrl, projectId, deploymentId),
      ]);
      tail.push(`--- ${attempt.id} [${attempt.status}] ${attempt.error ?? ""}`.trim());
      tail.push(log.log === "" ? "(no close reason recorded)" : log.log);
    } catch (error) {
      problem.set(error instanceof RunnerError ? `${error.code}: ${error.message}` : String(error));
    }
  }

  const detail = project();
  const syncState = sync();
  const streamState = stream();
  const streamFrames = streamState._tag === "Cold" ? 0 : streamState.frames;
  const serving = shortSha(detail?.servingSha);
  const desired = shortSha(syncState?.desiredSha);

  return (
    <div class={stylex.attrs(styles.stack).class}>
      <ProjectWorkspaceHeader activeHref="/projects" projectOverride={detail ?? undefined} />

      {problem() === null ? null : (
        <Note tone="destructive" title="Project read failed">
          {problem()}
        </Note>
      )}

      <section aria-label="Runtime status" class={card()}>
        <div class={cardHeader()}>
          <div class={stylex.attrs(styles.toolbar).class}>
            <div>
              <h2 class={cardTitle()}>Runtime &amp; Sync Overview</h2>
              <p class={cardDescription()}>
                Live observed state, serving commit, and Git mirror status from the runner.
              </p>
            </div>
            <button
              type="button"
              class={button({ variant: "outline", size: "sm" })}
              onclick={() => void load()}
              disabled={loading()}
            >
              {loading() ? "Refreshing…" : "Refresh"}
            </button>
          </div>
        </div>
        <div class={cardContent()}>
          {loading() && detail === null ? (
            <LoadingRows count={2} />
          ) : detail === null ? null : (
            <div class={stylex.attrs(styles.statGrid).class}>
              <div class={stylex.attrs(styles.statBox).class}>
                <span class={stylex.attrs(styles.statLabel).class}>Observed</span>
                <div>
                  <StatusBadge status={detail.status} />
                </div>
              </div>
              <div class={stylex.attrs(styles.statBox).class}>
                <span class={stylex.attrs(styles.statLabel).class}>Desired state</span>
                <span class={stylex.attrs(styles.statValue).class}>{detail.desiredState}</span>
              </div>
              <div class={stylex.attrs(styles.statBox).class}>
                <span class={stylex.attrs(styles.statLabel).class}>Serving SHA</span>
                <div>
                  {serving === null ? (
                    <span class={stylex.attrs(styles.statValue).class}>—</span>
                  ) : (
                    <CopyChip value={detail.servingSha ?? serving} display={serving} />
                  )}
                </div>
              </div>
              <div class={stylex.attrs(styles.statBox).class}>
                <span class={stylex.attrs(styles.statLabel).class}>Desired SHA</span>
                <div>
                  {desired === null ? (
                    <span class={stylex.attrs(styles.statValue).class}>—</span>
                  ) : (
                    <CopyChip value={syncState?.desiredSha ?? desired} display={desired} />
                  )}
                </div>
              </div>
              {syncState === null ? null : (
                <div class={stylex.attrs(styles.statBox).class}>
                  <span class={stylex.attrs(styles.statLabel).class}>Mirror lag</span>
                  <span class={stylex.attrs(styles.statValue).class}>
                    {syncState.mirrorLagS}s · {syncState.pendingDeliveries} pending
                  </span>
                </div>
              )}
              <div class={stylex.attrs(styles.statBox).class}>
                <span class={stylex.attrs(styles.statLabel).class}>Updated</span>
                <span class={stylex.attrs(styles.statValue).class}>
                  {new Date(detail.updatedAt).toLocaleString()}
                </span>
              </div>
            </div>
          )}
          {syncState?.blockingError ? (
            <div style="margin-top:0.75rem">
              <Note tone="destructive" title="Sync blocking error">
                {syncState.blockingError}
              </Note>
            </div>
          ) : null}
        </div>
      </section>

      <section aria-label="Live streams" class={card()}>
        <div class={cardHeader()}>
          <h2 class={cardTitle()}>Live Logs &amp; Events</h2>
          <p class={cardDescription()}>
            Fetch-based SSE stream — bearer stays in the Authorization header, stopped on unmount.
          </p>
        </div>
        <div class={cardContent()}>
          <div class={stylex.attrs(styles.innerStack).class}>
            <Row>
              {controllers().logs === null ? (
                <button
                  type="button"
                  class={button({ variant: "outline", size: "sm" })}
                  onclick={() => void followLogs()}
                >
                  Follow logs
                </button>
              ) : (
                <button
                  type="button"
                  class={button({ variant: "secondary", size: "sm" })}
                  onclick={() => stopLogs()}
                >
                  Stop logs ({streamFrames})
                </button>
              )}
              {controllers().events === null ? (
                <button
                  type="button"
                  class={button({ variant: "outline", size: "sm" })}
                  onclick={() => void followEvents()}
                >
                  Follow events
                </button>
              ) : (
                <button
                  type="button"
                  class={button({ variant: "secondary", size: "sm" })}
                  onclick={() => stopEvents()}
                >
                  Stop events
                </button>
              )}
              <span class={badge({ variant: "outline" })}>
                {controllers().logs !== null ? "streaming" : "idle"}
              </span>
            </Row>
            <Row>
              <input
                id="inspect-deployment"
                class={`${input()} ${stylex.attrs(styles.searchInput).class}`}
                type="text"
                placeholder="Inspect deployment id (press Enter)"
                onkeydown={(event) => {
                  if ((event as KeyboardEvent).key === "Enter") {
                    void inspectDeployment((event.target as HTMLInputElement).value.trim());
                  }
                }}
              />
            </Row>
            {tail.lines().length === 0 ? null : (
              <div class={stylex.attrs(styles.innerStack).class}>
                <h3 class={stylex.attrs(styles.sectionTitle).class}>Log output</h3>
                <Mono label="Log tail" text={tail.lines().join("\n")} />
              </div>
            )}
            {events.lines().length === 0 ? null : (
              <div class={stylex.attrs(styles.innerStack).class}>
                <h3 class={stylex.attrs(styles.sectionTitle).class}>Event feed</h3>
                <Mono label="Event feed" text={events.lines().join("\n")} />
              </div>
            )}
          </div>
        </div>
      </section>
    </div>
  );
}

function ProjectDirectory({ runnerUrl }: { runnerUrl: string }) {
  const projects = atom<Project[]>([...getSidebarProjects()]);
  const cursor = atom<string | null>(null);
  const filter = atom("");
  const problem = atom<string | null>(null);
  const loading = atom(projects().length === 0);

  async function load(nextCursor?: string): Promise<void> {
    loading.set(true);
    problem.set(null);
    try {
      const page = await listProjects(runnerUrl, nextCursor, 50);
      const merged = nextCursor === undefined ? page.projects : [...projects(), ...page.projects];
      projects.set(merged);
      cursor.set(page.nextCursor ?? null);
      if (nextCursor === undefined) {
        setSidebarProjects(page.projects, runnerUrl);
      }
    } catch (error) {
      problem.set(error instanceof RunnerError ? `${error.code}: ${error.message}` : String(error));
    } finally {
      loading.set(false);
    }
  }

  watch.once(() => {
    void load();
  });

  const q = filter().trim().toLowerCase();
  const rows =
    q === ""
      ? projects()
      : projects().filter(
          (item) =>
            item.name.toLowerCase().includes(q) ||
            item.slug.toLowerCase().includes(q) ||
            item.id.toLowerCase().includes(q),
        );

  return (
    <section aria-label="Projects" class={card()}>
      <div class={cardHeader()}>
        <div class={stylex.attrs(styles.toolbar).class}>
          <div>
            <h2 class={cardTitle()}>Projects ({projects().length})</h2>
            <p class={cardDescription()}>
              Click any project to open its control plane (deployments, metrics, logs, data, env,
              settings).
            </p>
          </div>
          <Row>
            <input
              aria-label="Filter projects"
              class={`${input()} ${stylex.attrs(styles.searchInput).class}`}
              type="search"
              placeholder="Filter by name or slug…"
              value={filter()}
              oninput={(event) => filter.set((event.target as HTMLInputElement).value)}
            />
            <button
              type="button"
              class={button({ variant: "outline", size: "sm" })}
              onclick={() => void load()}
              disabled={loading()}
            >
              {loading() ? "Loading…" : "Refresh"}
            </button>
          </Row>
        </div>
      </div>
      <div class={cardContent()}>
        <div class={stylex.attrs(styles.innerStack).class}>
          {problem() === null ? null : (
            <Note tone="destructive" title="List failed">
              {problem()}
            </Note>
          )}
          {loading() && projects().length === 0 ? (
            <LoadingRows count={4} />
          ) : rows.length === 0 ? (
            <EmptyState
              title={q === "" ? "No projects yet" : "No matching projects"}
              description={
                q === ""
                  ? "No projects are visible to this grant on the connected runner."
                  : `Nothing matched "${filter().trim()}".`
              }
            />
          ) : (
            <div class={tableContainer()}>
              <table class={table()}>
                <thead class={tableHeader()}>
                  <tr class={tableRow()}>
                    <th class={tableHead()}>Project</th>
                    <th class={tableHead()}>Status</th>
                    <th class={tableHead()}>Desired</th>
                    <th class={tableHead()}>Serving SHA</th>
                    <th class={`${tableHead()} ${stylex.attrs(styles.stickyAction).class}`}>
                      Action
                    </th>
                  </tr>
                </thead>
                <tbody class={tableBody()}>
                  {rows.map((project) => {
                    const sha = shortSha(project.servingSha);
                    return (
                      <tr key={project.id} class={tableRow()}>
                        <td class={tableCell()}>
                          <div class={stylex.attrs(styles.projectCell).class}>
                            <span class={avatar({ size: "sm" })} aria-hidden="true">
                              <span class={avatarFallback()}>
                                {initials(project.name || project.slug)}
                              </span>
                            </span>
                            <div>
                              <div class={stylex.attrs(styles.projectName).class}>
                                {project.name || project.slug}
                              </div>
                              <div class={stylex.attrs(styles.projectSlug).class}>
                                {project.slug}
                              </div>
                            </div>
                          </div>
                        </td>
                        <td class={tableCell()}>
                          <StatusBadge status={project.status} />
                        </td>
                        <td class={tableCell()}>
                          <Subtle>{project.desiredState}</Subtle>
                        </td>
                        <td class={tableCell()}>
                          {sha === null ? (
                            <Subtle>—</Subtle>
                          ) : (
                            <CopyChip
                              value={project.servingSha ?? sha}
                              display={sha}
                              title={`Serving SHA: ${project.servingSha}`}
                            />
                          )}
                        </td>
                        <td class={`${tableCell()} ${stylex.attrs(styles.stickyAction).class}`}>
                          <button
                            type="button"
                            class={button({ variant: "outline", size: "sm" })}
                            onclick={() => setActiveProject(project)}
                          >
                            Open
                          </button>
                        </td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
          )}
          {cursor() === null ? null : (
            <Row>
              <button
                type="button"
                class={button({ variant: "outline", size: "sm" })}
                onclick={() => {
                  const next = cursor();
                  if (next !== null) {
                    void load(next);
                  }
                }}
              >
                Load more
              </button>
            </Row>
          )}
        </div>
      </div>
    </section>
  );
}

export default function Projects() {
  const session = readSession();
  const active = readActiveProject();

  watch.once(() => {
    const fromQuery = queryProjectId();
    if (fromQuery !== null && /^[A-Za-z0-9_-]+$/u.test(fromQuery) && getActiveProject() === null) {
      const match = getSidebarProjects().find((item) => item.id === fromQuery);
      setActiveProject(
        match ?? {
          id: fromQuery,
          name: "Loading project…",
          slug: fromQuery.slice(0, 12),
          status: "pending",
        },
      );
    }
  });

  if (session === null) {
    return (
      <div class={stylex.attrs(styles.stack).class}>
        <PageHeader title="Projects" description="List and manage projects on your runner." />
        <Unpaired what="Project reads" />
      </div>
    );
  }

  if (active !== null) {
    return (
      <ProjectOverview
        key={`${session.runnerUrl}:${active.id}`}
        projectId={active.id}
        runnerUrl={session.runnerUrl}
      />
    );
  }

  return (
    <div class={stylex.attrs(styles.stack).class}>
      <PageHeader
        title="Projects"
        description={`${session.runnerUrl} · ${sessionGrantLabel(session)}`}
      />
      <ProjectDirectory key={session.runnerUrl} runnerUrl={session.runnerUrl} />
    </div>
  );
}
