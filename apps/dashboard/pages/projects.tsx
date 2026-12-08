// Projects: keyset-paginated list plus one project detail (status,
// desiredState, servingSha), sync status, the live logs tail, and the
// project event feed. Streams run over `fetch` (the grant travels in the
// `Authorization` header, which `EventSource` cannot send) and stop on
// unmount via the `AbortController` the cleanup aborts.

import * as stylex from "@stylexjs/stylex";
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
import { atom, watch } from "ilha";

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
import { readSession } from "./_lib/store.ts";
import { sessionGrantLabel } from "./_lib/session.ts";
import type { Project, ProjectSyncStatus } from "./_lib/v2.ts";
import { Mono, Note, PageHeader, Row, StatusBadge, Subtle, Unpaired } from "./_ui.tsx";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "1rem",
  },
  detailGrid: {
    display: "grid",
    gridTemplateColumns: "repeat(auto-fit, minmax(10rem, 1fr))",
    gap: "0.75rem",
  },
  detailLabel: {
    fontSize: "0.75rem",
    fontWeight: 600,
    textTransform: "uppercase",
    letterSpacing: "0.04em",
  },
  detailValue: {
    fontFamily: "ui-monospace, monospace",
    fontSize: "0.8125rem",
    overflowWrap: "anywhere",
    margin: "0.25rem 0 0",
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

function ProjectDetail({
  projectId,
  runnerUrl,
  onClose,
}: {
  projectId: string;
  runnerUrl: string;
  onClose: () => void;
}) {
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
    } catch (error) {
      problem.set(error instanceof RunnerError ? `${error.code}: ${error.message}` : String(error));
    } finally {
      loading.set(false);
    }
  }

  // Mount-only: render-phase `load()` re-ran on every atom set (its own
  // `loading`/`project` writes), spawning an unbounded fetch loop.
  watch.once(() => {
    void load();
  });

  // Stopping every stream when this detail unmounts (project switch/close).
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
        `/v2/projects/${encodeURIComponent(projectId)}/logs/stream`,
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
        `/v2/events/stream?projectId=${encodeURIComponent(projectId)}`,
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
  const streamState = stream();
  const streamFrames = streamState._tag === "Cold" ? 0 : streamState.frames;
  return (
    <section aria-label="Project detail" class={card()}>
      <div class={cardHeader()}>
        <h2 class={cardTitle()}>{detail?.name ?? projectId}</h2>
        <p class={cardDescription()}>
          {detail === null ? "Loading…" : `${detail.id} · slug ${detail.slug}`}
        </p>
      </div>
      <div class={cardContent()}>
        <div class={stylex.attrs(styles.stack).class}>
          {problem() === null ? null : (
            <Note tone="destructive" title="Project read failed">
              {problem()}
            </Note>
          )}
          {loading() ? (
            <Subtle>Loading project…</Subtle>
          ) : detail === null ? null : (
            <div class={stylex.attrs(styles.detailGrid).class}>
              <div>
                <p class={stylex.attrs(styles.detailLabel).class}>Observed</p>
                <p class={stylex.attrs(styles.detailValue).class}>
                  <StatusBadge status={detail.status} />
                </p>
              </div>
              <div>
                <p class={stylex.attrs(styles.detailLabel).class}>Desired</p>
                <p class={stylex.attrs(styles.detailValue).class}>{detail.desiredState}</p>
              </div>
              <div>
                <p class={stylex.attrs(styles.detailLabel).class}>Serving SHA</p>
                <p class={stylex.attrs(styles.detailValue).class}>{detail.servingSha ?? "—"}</p>
              </div>
              <div>
                <p class={stylex.attrs(styles.detailLabel).class}>Updated</p>
                <p class={stylex.attrs(styles.detailValue).class}>{detail.updatedAt}</p>
              </div>
            </div>
          )}
          {sync() === null ? null : (
            <div class={stylex.attrs(styles.detailGrid).class}>
              <div>
                <p class={stylex.attrs(styles.detailLabel).class}>Desired SHA</p>
                <p class={stylex.attrs(styles.detailValue).class}>{sync()?.desiredSha ?? "—"}</p>
              </div>
              <div>
                <p class={stylex.attrs(styles.detailLabel).class}>Pending deliveries</p>
                <p class={stylex.attrs(styles.detailValue).class}>{sync()?.pendingDeliveries}</p>
              </div>
              <div>
                <p class={stylex.attrs(styles.detailLabel).class}>Mirror lag</p>
                <p class={stylex.attrs(styles.detailValue).class}>{sync()?.mirrorLagS}s</p>
              </div>
              <div>
                <p class={stylex.attrs(styles.detailLabel).class}>Blocking error</p>
                <p class={stylex.attrs(styles.detailValue).class}>{sync()?.blockingError ?? "—"}</p>
              </div>
            </div>
          )}
          <Row>
            <button
              type="button"
              class={button({ variant: "outline" })}
              onclick={() => void load()}
            >
              Refresh
            </button>
            <button type="button" class={button({ variant: "ghost" })} onclick={onClose}>
              Close
            </button>
          </Row>
          <h3>Live logs tail</h3>
          <Row>
            {controllers().logs === null ? (
              <button
                type="button"
                class={button({ variant: "outline" })}
                onclick={() => void followLogs()}
              >
                Follow logs
              </button>
            ) : (
              <button
                type="button"
                class={button({ variant: "outline" })}
                onclick={() => stopLogs()}
              >
                Stop ({streamFrames} frames)
              </button>
            )}
            <Subtle>
              Fetch-based SSE: the grant travels in the header, rechecked on every frame.
            </Subtle>
          </Row>
          {tail.lines().length === 0 ? null : (
            <Mono label="Log tail" text={tail.lines().join("\n")} />
          )}
          <h3>Project events</h3>
          <Row>
            {controllers().events === null ? (
              <button
                type="button"
                class={button({ variant: "outline" })}
                onclick={() => void followEvents()}
              >
                Follow events
              </button>
            ) : (
              <button
                type="button"
                class={button({ variant: "outline" })}
                onclick={() => stopEvents()}
              >
                Stop events
              </button>
            )}
            <label class={badge()} for="inspect-deployment">
              Inspect a deployment by id
            </label>
          </Row>
          <Row>
            <input
              id="inspect-deployment"
              class={input()}
              type="text"
              placeholder="deployment attempt id"
              onkeydown={(event) => {
                if ((event as KeyboardEvent).key === "Enter") {
                  void inspectDeployment((event.target as HTMLInputElement).value.trim());
                }
              }}
            />
          </Row>
          {events.lines().length === 0 ? null : (
            <Mono label="Event feed" text={events.lines().join("\n")} />
          )}
        </div>
      </div>
    </section>
  );
}

function ProjectList({ runnerUrl }: { runnerUrl: string }) {
  const projects = atom<Project[]>([]);
  const cursor = atom<string | null>(null);

  const limit = atom(20);
  const selected = atom<string | null>(null);
  const problem = atom<string | null>(null);
  const loading = atom(true);

  async function load(nextCursor?: string): Promise<void> {
    loading.set(true);
    problem.set(null);
    try {
      const page = await listProjects(runnerUrl, nextCursor, limit());
      projects.set(page.projects);
      cursor.set(page.nextCursor ?? null);
    } catch (error) {
      problem.set(error instanceof RunnerError ? `${error.code}: ${error.message}` : String(error));
    } finally {
      loading.set(false);
    }
  }

  // Mount-only: see the detail panel above — render-phase `load()` looped.
  watch.once(() => {
    void load();
  });

  function more(): void {
    const next = cursor();
    if (next === null) {
      return;
    }
    void load(next);
  }

  const rows = projects();
  return (
    <div class={stylex.attrs(styles.stack).class}>
      <section aria-label="Projects" class={card()}>
        <div class={cardHeader()}>
          <h2 class={cardTitle()}>Projects</h2>
          <p class={cardDescription()}>
            What this grant may see — an instance grant pages the whole table, a project grant
            narrows to its row.
          </p>
        </div>
        <div class={cardContent()}>
          <div class={stylex.attrs(styles.stack).class}>
            {problem() === null ? null : (
              <Note tone="destructive" title="List failed">
                {problem()}
              </Note>
            )}
            {loading() && rows.length === 0 ? (
              <Subtle>Loading projects…</Subtle>
            ) : (
              <div class={tableContainer()}>
                <table class={table()}>
                  <thead class={tableHeader()}>
                    <tr class={tableRow()}>
                      <th class={tableHead()}>Slug</th>
                      <th class={tableHead()}>Status</th>
                      <th class={tableHead()}>Desired</th>
                      <th class={tableHead()}>Serving SHA</th>
                      <th class={tableHead()}>Open</th>
                    </tr>
                  </thead>
                  <tbody class={tableBody()}>
                    {rows.map((project) => (
                      <tr key={project.id} class={tableRow()}>
                        <td class={tableCell()}>{project.slug}</td>
                        <td class={tableCell()}>
                          <StatusBadge status={project.status} />
                        </td>
                        <td class={tableCell()}>{project.desiredState}</td>
                        <td class={tableCell()}>{project.servingSha ?? "—"}</td>
                        <td class={tableCell()}>
                          <button
                            type="button"
                            class={button({ variant: "outline" })}
                            onclick={() => selected.set(project.id)}
                          >
                            Open
                          </button>
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            )}
            <Row>
              <button
                type="button"
                class={button({ variant: "outline" })}
                onclick={() => void load()}
                disabled={loading()}
              >
                Refresh
              </button>
              {cursor() === null ? null : (
                <button type="button" class={button({ variant: "outline" })} onclick={() => more()}>
                  More
                </button>
              )}
              <Subtle>
                {rows.length === 0 && !loading()
                  ? "No projects visible to this grant."
                  : `${rows.length} shown`}
              </Subtle>
            </Row>
          </div>
        </div>
      </section>
      {selected() === null ? null : (
        <ProjectDetail
          key={selected() ?? ""}
          projectId={selected() ?? ""}
          runnerUrl={runnerUrl}
          onClose={() => selected.set(null)}
        />
      )}
    </div>
  );
}

export default function Projects() {
  const session = readSession();
  if (session === null) {
    return (
      <div class={stylex.attrs(styles.stack).class}>
        <PageHeader title="Projects" description="List and inspect projects." />
        <Unpaired what="Project reads" />
      </div>
    );
  }
  return (
    <div class={stylex.attrs(styles.stack).class}>
      <PageHeader
        title="Projects"
        description={`Runner ${session.runnerUrl} · ${sessionGrantLabel(session)}`}
      />
      <ProjectList key={session.grantId} runnerUrl={session.runnerUrl} />
    </div>
  );
}
