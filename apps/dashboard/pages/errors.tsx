// Errors: grouped issues with per-status counts, one issue's occurrences,
// and resolve/ignore triage behind a confirm machine. Reads need
// `project:read`; triage needs `project:deploy` and hides without it.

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
  opsCancelled,
  opsConfirmed,
  opsDismissed,
  opsFailed,
  opsStarted,
  opsSucceeded,
  type OpsConfirm,
} from "./_lib/machines.ts";
import { getErrorDetail, listErrors, RunnerError, triageError } from "./_lib/runner.ts";
import { hasScope, sessionGrantLabel } from "./_lib/session.ts";
import { readActiveProject, readSession } from "./_lib/store.ts";
import { ProjectWorkspaceHeader } from "./_project-chrome.tsx";
import type { ErrorIssueDetail, ErrorIssueList } from "./_lib/api.ts";
import { Mono, NeedsScope, Note, PageHeader, Row, StatusBadge, Subtle, Unpaired } from "./_ui.tsx";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "1rem",
  },
});

const STATUS_FILTERS = ["open", "resolved", "ignored"];

interface Failure {
  status: number;
  code: string;
  message: string;
}

function ErrorsPanel({
  runnerUrl,
  initialProjectId = "",
}: {
  runnerUrl: string;
  initialProjectId?: string;
}) {
  const projectInput = atom(initialProjectId);
  watch.once(() => {
    if (initialProjectId !== "") {
      void load();
    }
  });
  const statusFilter = atom("open");
  const overview = atom<ErrorIssueList | null>(null);
  const detail = atom<ErrorIssueDetail | null>(null);
  const selected = atom<string | null>(null);
  const openEvent = atom<number | null>(null);
  const confirm = atom<OpsConfirm>({ _tag: "Idle" });
  const failure = atom<Failure | null>(null);
  const working = atom(false);

  function fail(error: unknown): void {
    failure.set(
      error instanceof RunnerError
        ? { code: error.code, message: error.message, status: error.status }
        : { code: "error", message: String(error), status: 0 },
    );
  }

  const canMutate = hasScope("project:deploy");

  async function load(): Promise<void> {
    const id = projectInput().trim();
    if (id === "") {
      failure.set({ code: "input", message: "Enter a project id.", status: 0 });
      return;
    }
    working.set(true);
    failure.set(null);
    try {
      overview.set(await listErrors(runnerUrl, id, statusFilter()));
    } catch (error) {
      fail(error);
    } finally {
      working.set(false);
    }
  }

  async function open(fingerprint: string): Promise<void> {
    const id = projectInput().trim();
    working.set(true);
    failure.set(null);
    try {
      selected.set(fingerprint);
      openEvent.set(null);
      detail.set(await getErrorDetail(runnerUrl, id, fingerprint));
    } catch (error) {
      fail(error);
    } finally {
      working.set(false);
    }
  }

  function review(action: string, fingerprint: string): void {
    confirm.set(
      opsStarted(action, `${action === "error.resolve" ? "Resolve" : "Ignore"} ${fingerprint}`),
    );
  }

  async function send(fingerprint: string, status: string): Promise<void> {
    const id = projectInput().trim();
    const state = opsConfirmed(confirm());
    confirm.set(state);
    if (state._tag !== "Sending") {
      return;
    }
    try {
      await triageError(runnerUrl, id, fingerprint, { status });
      confirm.set(opsSucceeded(state));
      detail.set(null);
      selected.set(null);
      await load();
    } catch (error) {
      confirm.set(
        opsFailed(
          state,
          error instanceof RunnerError ? `${error.code}: ${error.message}` : String(error),
        ),
      );
    }
  }

  const failureSnapshot = failure();
  const confirmState = confirm();
  const issues = overview()?.issues ?? [];
  const counts = overview()?.counts;
  return (
    <div class={stylex.attrs(styles.stack).class}>
      <section aria-label="Error issues" class={card()}>
        <div class={cardHeader()}>
          <h2 class={cardTitle()}>Errors</h2>
          <p class={cardDescription()}>
            Grouped issues
            {counts === undefined
              ? ""
              : ` · ${counts.open} open, ${counts.resolved} resolved, ${counts.ignored} ignored`}
            .
          </p>
        </div>
        <div class={cardContent()}>
          <div class={stylex.attrs(styles.stack).class}>
            <label class={label()} for="errors-project">
              Project id
            </label>
            <input
              id="errors-project"
              class={input()}
              type="text"
              placeholder="project id"
              autocomplete="off"
              spellcheck={false}
              value={projectInput()}
              oninput={(event) => projectInput.set((event.target as HTMLInputElement).value)}
            />
            <Row>
              {STATUS_FILTERS.map((preset) => (
                <button
                  key={preset}
                  type="button"
                  class={button({ variant: statusFilter() === preset ? "default" : "outline" })}
                  onclick={() => statusFilter.set(preset)}
                >
                  {preset}
                </button>
              ))}
              <button
                type="button"
                class={button()}
                disabled={working()}
                onclick={() => void load()}
              >
                {working() ? "Loading…" : "Load"}
              </button>
            </Row>
            {failureSnapshot === null ? null : (
              <NeedsScope
                status={failureSnapshot.status}
                code={failureSnapshot.code}
                message={failureSnapshot.message}
                scope="project:read"
              />
            )}
            {issues.length === 0 ? (
              <Subtle>No issues in this status yet.</Subtle>
            ) : (
              <div class={tableContainer()}>
                <table class={table()}>
                  <thead class={tableHeader()}>
                    <tr class={tableRow()}>
                      <th class={tableHead()}>Issue</th>
                      <th class={tableHead()}>Count</th>
                      <th class={tableHead()}>Status</th>
                      <th class={tableHead()}>Open</th>
                    </tr>
                  </thead>
                  <tbody class={tableBody()}>
                    {issues.map((issue) => (
                      <tr key={issue.fingerprint} class={tableRow()}>
                        <td class={tableCell()}>
                          {issue.kind}:{" "}
                          {issue.message.length > 60
                            ? `${issue.message.slice(0, 60)}…`
                            : issue.message}
                        </td>
                        <td class={tableCell()}>{issue.count}</td>
                        <td class={tableCell()}>
                          <StatusBadge status={issue.status} />
                        </td>
                        <td class={tableCell()}>
                          <button
                            type="button"
                            class={button({ variant: "outline" })}
                            onclick={() => void open(issue.fingerprint)}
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
      {detail() === null || selected() === null ? null : (
        <section aria-label="Issue detail" class={card()}>
          <div class={cardHeader()}>
            <h2 class={cardTitle()}>Issue</h2>
            <p class={cardDescription()}>
              {detail()?.issue.kind} · {detail()?.issue.culprit} · first seen{" "}
              {detail() === null
                ? ""
                : new Date((detail()?.issue.firstSeenUs ?? 0) / 1000).toISOString()}
            </p>
          </div>
          <div class={cardContent()}>
            <div class={stylex.attrs(styles.stack).class}>
              <Subtle>{detail()?.issue.message}</Subtle>
              {!canMutate ? (
                <Note title="Missing scope">
                  This grant has no `project:deploy` scope, so resolve and ignore hide. Pair again
                  with the deploy scope to triage this issue.
                </Note>
              ) : confirmState._tag === "Idle" ? (
                <Row>
                  <button
                    type="button"
                    class={button()}
                    onclick={() => review("error.resolve", selected() ?? "")}
                  >
                    Resolve…
                  </button>
                  <button
                    type="button"
                    class={button({ variant: "outline" })}
                    onclick={() => review("error.ignore", selected() ?? "")}
                  >
                    Ignore…
                  </button>
                </Row>
              ) : (
                <div class={stylex.attrs(styles.stack).class}>
                  <Note title={confirmState._tag === "Failed" ? "Triage failed" : "Confirm triage"}>
                    {confirmState.summary}
                    {confirmState._tag === "Failed" ? ` — ${confirmState.error}` : ""}
                  </Note>
                  <Row>
                    {confirmState._tag === "Sending" ? (
                      <Subtle>Sending…</Subtle>
                    ) : confirmState._tag === "Done" ? (
                      <button
                        type="button"
                        class={button({ variant: "outline" })}
                        onclick={() => confirm.set(opsDismissed(confirmState))}
                      >
                        Done
                      </button>
                    ) : (
                      <button
                        type="button"
                        class={button()}
                        onclick={() =>
                          void send(
                            selected() ?? "",
                            confirmState.action === "error.resolve" ? "resolved" : "ignored",
                          )
                        }
                      >
                        {confirmState._tag === "Failed" ? "Retry" : "Confirm"}
                      </button>
                    )}
                    {confirmState._tag === "Done" ? null : (
                      <button
                        type="button"
                        class={button({ variant: "outline" })}
                        onclick={() => confirm.set(opsCancelled(confirmState))}
                      >
                        Cancel
                      </button>
                    )}
                  </Row>
                </div>
              )}
              {(detail()?.events ?? []).length === 0 ? (
                <Subtle>No occurrences retained.</Subtle>
              ) : (
                <div class={tableContainer()}>
                  <table class={table()}>
                    <thead class={tableHeader()}>
                      <tr class={tableRow()}>
                        <th class={tableHead()}>When</th>
                        <th class={tableHead()}>Request</th>
                        <th class={tableHead()}>Status</th>
                        <th class={tableHead()}>Logs</th>
                      </tr>
                    </thead>
                    <tbody class={tableBody()}>
                      {(detail()?.events ?? []).map((event, index) => (
                        <tr key={`${event.tsUs}-${event.traceId}`} class={tableRow()}>
                          <td class={tableCell()}>{new Date(event.tsUs / 1000).toISOString()}</td>
                          <td class={tableCell()}>
                            {event.method} {event.path}
                          </td>
                          <td class={tableCell()}>{event.httpStatus}</td>
                          <td class={tableCell()}>
                            <button
                              type="button"
                              class={button({ variant: "outline" })}
                              onclick={() => openEvent.set(index)}
                            >
                              View
                            </button>
                          </td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </div>
              )}
              {openEvent() === null || detail() === null ? null : (
                <Mono
                  label="Occurrence logs"
                  text={(detail()?.events[openEvent() ?? 0]?.logs ?? []).join("\n")}
                />
              )}
            </div>
          </div>
        </section>
      )}
    </div>
  );
}

export default function Errors() {
  const session = readSession();
  const active = readActiveProject();
  if (session === null) {
    return (
      <div class={stylex.attrs(styles.stack).class}>
        <PageHeader title="Errors" description="Grouped issues and triage." />
        <Unpaired what="Error issues" />
      </div>
    );
  }
  return (
    <div class={stylex.attrs(styles.stack).class}>
      <ProjectWorkspaceHeader activeHref="/errors" />
      {active !== null ? null : (
        <PageHeader
          title="Errors"
          description={`Runner ${session.runnerUrl} · ${sessionGrantLabel(session)}`}
        />
      )}
      <ErrorsPanel
        key={`${session.runnerUrl}:${active?.id ?? ""}`}
        runnerUrl={session.runnerUrl}
        initialProjectId={active?.id ?? ""}
      />
    </div>
  );
}
