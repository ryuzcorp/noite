// CI runs: list, inspect, read the log, rerun, and cancel. Reads need
// `project:read`; queueing, reruns, and cancels need `project:deploy`
// (runs can gate promotion, so they are a deploy input, not a read).

import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { card, cardContent, cardDescription, cardHeader, cardTitle } from "coatx/card";
import { input } from "coatx/input";
import { label } from "coatx/label";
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
  cancelCiRun,
  ciRunLog,
  ciRunStatus,
  listCiRuns,
  queueCiRun,
  rerunCi,
  RunnerError,
  shaError,
} from "./_lib/runner.ts";
import { hasScope, sessionGrantLabel } from "./_lib/session.ts";
import { readActiveProject, readSession } from "./_lib/store.ts";
import { ProjectWorkspaceHeader } from "./_project-chrome.tsx";
import type { CiRun, CiRunLog } from "./_lib/api.ts";
import { Mono, Note, PageHeader, Row, StatusBadge, Subtle, Unpaired } from "./_ui.tsx";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "1rem",
  },
});

function short(id: string): string {
  return id.length > 12 ? `${id.slice(0, 12)}…` : id;
}

function CiPanel({
  runnerUrl,
  initialProjectId = "",
}: {
  runnerUrl: string;
  initialProjectId?: string;
}) {
  const projectInput = atom(initialProjectId);
  watch.once(() => {
    if (initialProjectId !== "") {
      void list();
    }
  });
  const shaInput = atom("");
  const runs = atom<CiRun[]>([]);
  const cursor = atom<string | null>(null);
  const selected = atom<string | null>(null);
  const detail = atom<CiRun | null>(null);
  const log = atom<CiRunLog | null>(null);
  const working = atom(false);
  const problem = atom<string | null>(null);

  function fail(error: unknown): void {
    problem.set(error instanceof RunnerError ? `${error.code}: ${error.message}` : String(error));
  }

  function projectId(): string {
    return projectInput().trim();
  }

  async function list(nextCursor?: string): Promise<void> {
    const id = projectId();
    if (id === "") {
      problem.set("Enter a project id.");
      return;
    }
    working.set(true);
    problem.set(null);
    try {
      const page = await listCiRuns(
        runnerUrl,
        id,
        nextCursor === undefined ? {} : { cursor: nextCursor },
      );
      runs.set(page.runs);
      cursor.set(page.nextCursor ?? null);
    } catch (error) {
      fail(error);
    } finally {
      working.set(false);
    }
  }

  async function queue(): Promise<void> {
    const id = projectId();
    if (id === "") {
      problem.set("Enter a project id.");
      return;
    }
    const bad = shaError(shaInput());
    if (bad !== null) {
      problem.set(bad);
      return;
    }
    working.set(true);
    problem.set(null);
    try {
      const run = await queueCiRun(runnerUrl, id, { sha: shaInput().trim() });
      detail.set(run);
      selected.set(run.runId);
      log.set(null);
      await list();
    } catch (error) {
      fail(error);
    } finally {
      working.set(false);
    }
  }

  async function open(runId: string): Promise<void> {
    selected.set(runId);
    log.set(null);
    working.set(true);
    problem.set(null);
    try {
      const [status, entry] = await Promise.all([
        ciRunStatus(runnerUrl, projectId(), runId),
        ciRunLog(runnerUrl, projectId(), runId),
      ]);
      detail.set(status);
      log.set(entry);
    } catch (error) {
      fail(error);
    } finally {
      working.set(false);
    }
  }

  async function rerun(): Promise<void> {
    const runId = selected();
    if (runId === null) {
      return;
    }
    working.set(true);
    problem.set(null);
    try {
      const run = await rerunCi(runnerUrl, projectId(), runId);
      detail.set(run);
      selected.set(run.runId);
      log.set(null);
      await list();
    } catch (error) {
      fail(error);
    } finally {
      working.set(false);
    }
  }

  async function cancel(): Promise<void> {
    const runId = selected();
    if (runId === null) {
      return;
    }
    working.set(true);
    problem.set(null);
    try {
      await cancelCiRun(runnerUrl, projectId(), runId);
      detail.set(await ciRunStatus(runnerUrl, projectId(), runId));
    } catch (error) {
      fail(error);
    } finally {
      working.set(false);
    }
  }

  const canMutate = hasScope("project:deploy");
  const current = detail();
  const entry = log();
  return (
    <div class={stylex.attrs(styles.stack).class}>
      <section aria-label="CI runs" class={card()}>
        <div class={cardHeader()}>
          <h2 class={cardTitle()}>CI runs</h2>
          <p class={cardDescription()}>
            Newest first. Queueing, reruns, and cancels need `project:deploy` — runs can block
            promotion.
          </p>
        </div>
        <div class={cardContent()}>
          <div class={stylex.attrs(styles.stack).class}>
            <label class={label()} for="ci-project">
              Project id
            </label>
            <input
              id="ci-project"
              class={input()}
              type="text"
              autocomplete="off"
              spellcheck={false}
              value={projectInput()}
              oninput={(event) => projectInput.set((event.target as HTMLInputElement).value)}
            />
            {problem() === null ? null : (
              <Note tone="destructive" title="CI call failed">
                {problem()}
              </Note>
            )}
            <Row>
              <button
                type="button"
                class={button()}
                disabled={working()}
                onclick={() => void list()}
              >
                {working() ? "Working…" : "List runs"}
              </button>
              {cursor() === null ? null : (
                <button
                  type="button"
                  class={button({ variant: "outline" })}
                  disabled={working()}
                  onclick={() => void list(cursor() ?? undefined)}
                >
                  More
                </button>
              )}
            </Row>
            {canMutate ? (
              <div class={stylex.attrs(styles.stack).class}>
                <label class={label()} for="ci-sha">
                  Queue a run at SHA
                </label>
                <input
                  id="ci-sha"
                  class={input()}
                  type="text"
                  placeholder="40-char lowercase hex SHA"
                  autocomplete="off"
                  spellcheck={false}
                  value={shaInput()}
                  oninput={(event) => shaInput.set((event.target as HTMLInputElement).value)}
                />
                <Row>
                  <button
                    type="button"
                    class={button({ variant: "outline" })}
                    disabled={working()}
                    onclick={() => void queue()}
                  >
                    Queue run
                  </button>
                </Row>
              </div>
            ) : (
              <Note title="Missing scope">
                Queueing, reruns, and cancels hide without `project:deploy`.
              </Note>
            )}
            {runs().length === 0 ? (
              <Subtle>No runs listed yet.</Subtle>
            ) : (
              <div class={tableContainer()}>
                <table class={table()}>
                  <thead class={tableHeader()}>
                    <tr class={tableRow()}>
                      <th class={tableHead()}>Run</th>
                      <th class={tableHead()}>SHA</th>
                      <th class={tableHead()}>Trigger</th>
                      <th class={tableHead()}>Status</th>
                      <th class={tableHead()}>Open</th>
                    </tr>
                  </thead>
                  <tbody class={tableBody()}>
                    {runs().map((run) => (
                      <tr key={run.runId} class={tableRow()}>
                        <td class={tableCell()}>{short(run.runId)}</td>
                        <td class={tableCell()}>{short(run.sha)}</td>
                        <td class={tableCell()}>{run.trigger}</td>
                        <td class={tableCell()}>
                          <StatusBadge status={run.conclusion ?? run.status} />
                        </td>
                        <td class={tableCell()}>
                          <button
                            type="button"
                            class={button({ variant: "outline" })}
                            disabled={working()}
                            onclick={() => void open(run.runId)}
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
          </div>
        </div>
      </section>
      {current === null ? null : (
        <section aria-label="Run detail" class={card()}>
          <div class={cardHeader()}>
            <h2 class={cardTitle()}>Run {short(current.runId)}</h2>
            <p class={cardDescription()}>
              {current.workflowName ?? "workflow"} · {current.sha} · commit {current.commitSha}
            </p>
          </div>
          <div class={cardContent()}>
            <div class={stylex.attrs(styles.stack).class}>
              <Row>
                <StatusBadge status={current.conclusion ?? current.status} />
                <Subtle>Jobs: {current.jobs.length === 0 ? "—" : current.jobs.join(", ")}</Subtle>
              </Row>
              {canMutate ? (
                <Row>
                  <button
                    type="button"
                    class={button({ variant: "outline" })}
                    disabled={working()}
                    onclick={() => void rerun()}
                  >
                    Rerun
                  </button>
                  <button
                    type="button"
                    class={button({ variant: "outline" })}
                    disabled={working()}
                    onclick={() => void cancel()}
                  >
                    Cancel
                  </button>
                </Row>
              ) : null}
              {entry === null ? (
                <Subtle>Log loads with the run.</Subtle>
              ) : (
                <Mono label="Run log" text={entry.log === "" ? "(empty log)" : entry.log} />
              )}
            </div>
          </div>
        </section>
      )}
    </div>
  );
}

export default function Ci() {
  const session = readSession();
  const active = readActiveProject();
  if (session === null) {
    return (
      <div class={stylex.attrs(styles.stack).class}>
        <PageHeader title="CI runs" description="List, inspect, rerun, and cancel CI runs." />
        <Unpaired what="CI reads" />
      </div>
    );
  }
  return (
    <div class={stylex.attrs(styles.stack).class}>
      <ProjectWorkspaceHeader activeHref="/ci" />
      {active !== null ? null : (
        <PageHeader
          title="CI runs"
          description={`Runner ${session.runnerUrl} · ${sessionGrantLabel(session)}`}
        />
      )}
      <CiPanel
        key={`${session.runnerUrl}:${active?.id ?? ""}`}
        runnerUrl={session.runnerUrl}
        initialProjectId={active?.id ?? ""}
      />
    </div>
  );
}
