// Deployments: the target list (production + previews) and the paginated
// deploy history with status/target filters. Row inspect reuses the same
// deployment status and build-log reads the projects detail uses, so a
// history entry links straight into its attempt outcome.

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
  deploymentLog,
  deploymentStatus,
  listDeployments,
  listTargets,
  RunnerError,
} from "./_lib/runner.ts";
import { readActiveProject, readSession } from "./_lib/store.ts";
import { ProjectWorkspaceHeader, shortSha } from "./_project-chrome.tsx";
import { sessionGrantLabel } from "./_lib/session.ts";
import type { DeploymentPage, TargetAttempt, TargetSummary } from "./_lib/api.ts";
import {
  CopyChip,
  Mono,
  NeedsScope,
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
    gap: "1rem",
  },
});

const STATUS_PRESETS = ["serving", "failed", "superseded", "queued", "building", "staging"];

interface Failure {
  status: number;
  code: string;
  message: string;
}

function HistoryPanel({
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
  const statusFilter = atom("");
  const targetFilter = atom("");
  const page = atom<DeploymentPage | null>(null);
  const targets = atom<TargetSummary[]>([]);
  const inspected = atom<TargetAttempt | null>(null);
  const inspectedLog = atom<string | null>(null);
  const working = atom(false);
  const failure = atom<Failure | null>(null);

  function fail(error: unknown): void {
    failure.set(
      error instanceof RunnerError
        ? { code: error.code, message: error.message, status: error.status }
        : { code: "error", message: String(error), status: 0 },
    );
  }

  async function load(nextCursor?: string): Promise<void> {
    const id = projectInput().trim();
    if (id === "") {
      failure.set({ code: "input", message: "Enter a project id.", status: 0 });
      return;
    }
    working.set(true);
    failure.set(null);
    try {
      const [history, targetList] = await Promise.all([
        listDeployments(
          runnerUrl,
          id,
          nextCursor === undefined
            ? {
                status: statusFilter() === "" ? undefined : statusFilter(),
                targetId: targetFilter() === "" ? undefined : targetFilter(),
              }
            : {
                cursor: nextCursor,
                status: statusFilter() === "" ? undefined : statusFilter(),
                targetId: targetFilter() === "" ? undefined : targetFilter(),
              },
        ),
        nextCursor === undefined ? listTargets(runnerUrl, id) : Promise.resolve(targets()),
      ]);
      page.set(history);
      targets.set(targetList);
    } catch (error) {
      fail(error);
    } finally {
      working.set(false);
    }
  }

  async function inspect(attemptId: string): Promise<void> {
    const id = projectInput().trim();
    failure.set(null);
    try {
      const [attempt, log] = await Promise.all([
        deploymentStatus(runnerUrl, id, attemptId),
        deploymentLog(runnerUrl, id, attemptId),
      ]);
      inspected.set(attempt);
      inspectedLog.set(log.log);
    } catch (error) {
      fail(error);
    }
  }

  const failureSnapshot = failure();
  const current = page();
  const rows = current?.deployments ?? [];
  return (
    <div class={stylex.attrs(styles.stack).class}>
      <section aria-label="Targets" class={card()}>
        <div class={cardHeader()}>
          <h2 class={cardTitle()}>Targets</h2>
          <p class={cardDescription()}>
            Production plus preview branches: what each target wants, serves, and attempted last.
          </p>
        </div>
        <div class={cardContent()}>
          <div class={stylex.attrs(styles.stack).class}>
            <label class={label()} for="deployments-project">
              Project id
            </label>
            <input
              id="deployments-project"
              class={input()}
              type="text"
              placeholder="project id"
              autocomplete="off"
              spellcheck={false}
              value={projectInput()}
              oninput={(event) => projectInput.set((event.target as HTMLInputElement).value)}
            />
            <Row>
              {STATUS_PRESETS.map((preset) => (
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
                class={button({ variant: statusFilter() === "" ? "default" : "outline" })}
                onclick={() => statusFilter.set("")}
              >
                All
              </button>
            </Row>
            <label class={label()} for="deployments-target">
              Target id filter (optional)
            </label>
            <input
              id="deployments-target"
              class={input()}
              type="text"
              placeholder="target row id"
              autocomplete="off"
              spellcheck={false}
              value={targetFilter()}
              oninput={(event) => targetFilter.set((event.target as HTMLInputElement).value)}
            />
            <Row>
              <button
                type="button"
                class={button()}
                disabled={working()}
                onclick={() => void load()}
              >
                {working() ? "Loading…" : "Load history"}
              </button>
              {current?.nextCursor == null ? null : (
                <button
                  type="button"
                  class={button({ variant: "outline" })}
                  disabled={working()}
                  onclick={() => void load(current?.nextCursor ?? undefined)}
                >
                  More
                </button>
              )}
              <Subtle>
                {rows.length === 0 && !working()
                  ? "No attempts loaded yet."
                  : `${rows.length} shown`}
              </Subtle>
            </Row>
            {failureSnapshot === null ? null : (
              <NeedsScope
                status={failureSnapshot.status}
                code={failureSnapshot.code}
                message={failureSnapshot.message}
                scope="project:read"
              />
            )}
            {targets().length === 0 ? null : (
              <div class={tableContainer()}>
                <table class={table()}>
                  <thead class={tableHeader()}>
                    <tr class={tableRow()}>
                      <th class={tableHead()}>Target</th>
                      <th class={tableHead()}>Source ref</th>
                      <th class={tableHead()}>Serving</th>
                      <th class={tableHead()}>Last attempt</th>
                    </tr>
                  </thead>
                  <tbody class={tableBody()}>
                    {targets().map((target) => (
                      <tr key={target.id} class={tableRow()}>
                        <td class={tableCell()}>{target.kind}</td>
                        <td class={tableCell()}>{target.sourceRef}</td>
                        <td class={tableCell()}>
                          {shortSha(target.servingSha) === null ? (
                            "—"
                          ) : (
                            <CopyChip
                              value={target.servingSha ?? ""}
                              display={shortSha(target.servingSha) ?? ""}
                            />
                          )}
                        </td>
                        <td class={tableCell()}>
                          {target.lastStatus === undefined || target.lastStatus === null ? (
                            "—"
                          ) : (
                            <StatusBadge status={target.lastStatus} />
                          )}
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
      <section aria-label="Deploy history" class={card()}>
        <div class={cardHeader()}>
          <h2 class={cardTitle()}>Deploy history</h2>
          <p class={cardDescription()}>
            Newest first. Inspecting an entry reads its attempt status and close reason.
          </p>
        </div>
        <div class={cardContent()}>
          <div class={stylex.attrs(styles.stack).class}>
            {rows.length === 0 ? (
              <Subtle>Load the history to see attempts.</Subtle>
            ) : (
              <div class={tableContainer()}>
                <table class={table()}>
                  <thead class={tableHeader()}>
                    <tr class={tableRow()}>
                      <th class={tableHead()}>Attempt</th>
                      <th class={tableHead()}>Status</th>
                      <th class={tableHead()}>SHA</th>
                      <th class={tableHead()}>Inspect</th>
                    </tr>
                  </thead>
                  <tbody class={tableBody()}>
                    {rows.map((attempt) => (
                      <tr key={attempt.id} class={tableRow()}>
                        <td class={tableCell()}>
                          <CopyChip value={attempt.id} display={attempt.id.slice(0, 8)} />
                        </td>
                        <td class={tableCell()}>
                          <StatusBadge status={attempt.status} />
                        </td>
                        <td class={tableCell()}>
                          <CopyChip
                            value={attempt.sha}
                            display={shortSha(attempt.sha) ?? attempt.sha}
                          />
                        </td>
                        <td class={tableCell()}>
                          <button
                            type="button"
                            class={button({ variant: "outline" })}
                            onclick={() => void inspect(attempt.id)}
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
            {inspected() === null ? null : (
              <div class={stylex.attrs(styles.stack).class}>
                <Row>
                  <StatusBadge status={inspected()?.status ?? ""} />
                  <Subtle>
                    {inspected()?.id} · target {inspected()?.targetId ?? "—"} · generation{" "}
                    {inspected()?.generation} · {inspected()?.sourceRef}
                  </Subtle>
                </Row>
                {inspected()?.error === undefined || inspected()?.error === null ? null : (
                  <Subtle>{inspected()?.error}</Subtle>
                )}
                <Mono
                  label="Attempt close reason"
                  text={
                    inspectedLog() === null || inspectedLog() === ""
                      ? "(no close reason recorded)"
                      : (inspectedLog() ?? "")
                  }
                />
              </div>
            )}
          </div>
        </div>
      </section>
    </div>
  );
}

export default function Deployments() {
  const session = readSession();
  const active = readActiveProject();
  if (session === null) {
    return (
      <div class={stylex.attrs(styles.stack).class}>
        <PageHeader title="Deployments" description="Targets and deploy history." />
        <Unpaired what="Deploy history" />
      </div>
    );
  }
  return (
    <div class={stylex.attrs(styles.stack).class}>
      <ProjectWorkspaceHeader activeHref="/deployments" />
      {active !== null ? null : (
        <PageHeader
          title="Deployments"
          description={`Runner ${session.runnerUrl} · ${sessionGrantLabel(session)}`}
        />
      )}
      <HistoryPanel
        key={`${session.runnerUrl}:${active?.id ?? ""}`}
        runnerUrl={session.runnerUrl}
        initialProjectId={active?.id ?? ""}
      />
    </div>
  );
}
