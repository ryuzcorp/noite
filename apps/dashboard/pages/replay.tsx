// Replay: start a run, follow its status, read the immutable redacted
// diff and the display summary, cancel a queued run, and dump the live
// D1 schema. Needs the `project:replay` scope for runs; the diff of a
// finished run reads with `project:read`.

import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { card, cardContent, cardDescription, cardHeader, cardTitle } from "coatx/card";
import { input } from "coatx/input";
import { label } from "coatx/label";
import { atom } from "ilha";

import {
  cancelReplay,
  dumpSchema,
  replayDiff,
  replayDisplay,
  replayStatus,
  RunnerError,
  shaError,
  startReplay,
} from "./_lib/runner.ts";
import { hasScope, sessionGrantLabel } from "./_lib/session.ts";
import { readActiveProject, readSession } from "./_lib/store.ts";
import { ProjectWorkspaceHeader } from "./_project-chrome.tsx";
import type { ReplayDiff, ReplayDisplay, ReplayRunSummary, SchemaDump } from "./_lib/api.ts";
import { Mono, Note, PageHeader, Row, StatusBadge, Subtle, Unpaired } from "./_ui.tsx";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "1rem",
  },
});

function ReplayPanel({
  runnerUrl,
  initialProjectId = "",
}: {
  runnerUrl: string;
  initialProjectId?: string;
}) {
  const projectInput = atom(initialProjectId);
  const baseInput = atom("");
  const headInput = atom("");
  const scenarioInput = atom("");
  const replayId = atom("");
  const run = atom<ReplayRunSummary | null>(null);
  const diff = atom<ReplayDiff | null>(null);
  const display = atom<ReplayDisplay | null>(null);
  const schema = atom<SchemaDump | null>(null);
  const working = atom(false);
  const problem = atom<string | null>(null);

  function fail(error: unknown): void {
    problem.set(error instanceof RunnerError ? `${error.code}: ${error.message}` : String(error));
  }

  async function start(): Promise<void> {
    problem.set(null);
    diff.set(null);
    display.set(null);
    const projectId = projectInput().trim();
    if (projectId === "") {
      problem.set("Enter a project id.");
      return;
    }
    for (const [name, value] of [
      ["base SHA", baseInput()],
      ["head SHA", headInput()],
    ] as const) {
      const bad = shaError(value);
      if (bad !== null) {
        problem.set(`${name}: ${bad}`);
        return;
      }
    }
    if (scenarioInput().trim() === "") {
      problem.set("Describe the scenario to reproduce.");
      return;
    }
    working.set(true);
    try {
      const started = await startReplay(runnerUrl, {
        baseSha: baseInput().trim(),
        headSha: headInput().trim(),
        projectId,
        scenario: scenarioInput().trim(),
      });
      replayId.set(started.replayId);
      run.set(await replayStatus(runnerUrl, started.replayId));
    } catch (error) {
      fail(error);
    } finally {
      working.set(false);
    }
  }

  async function refresh(): Promise<void> {
    const id = replayId().trim();
    if (id === "") {
      return;
    }
    working.set(true);
    problem.set(null);
    try {
      run.set(await replayStatus(runnerUrl, id));
    } catch (error) {
      fail(error);
    } finally {
      working.set(false);
    }
  }

  async function loadDiff(): Promise<void> {
    const id = replayId().trim();
    if (id === "") {
      return;
    }
    working.set(true);
    problem.set(null);
    try {
      const [loaded, shown] = await Promise.all([
        replayDiff(runnerUrl, id),
        replayDisplay(runnerUrl, id),
      ]);
      diff.set(loaded);
      display.set(shown);
    } catch (error) {
      fail(error);
    } finally {
      working.set(false);
    }
  }

  async function cancel(): Promise<void> {
    const id = replayId().trim();
    if (id === "") {
      return;
    }
    working.set(true);
    problem.set(null);
    try {
      await cancelReplay(runnerUrl, id);
      run.set(await replayStatus(runnerUrl, id));
    } catch (error) {
      fail(error);
    } finally {
      working.set(false);
    }
  }

  async function loadSchema(): Promise<void> {
    const projectId = projectInput().trim();
    if (projectId === "") {
      problem.set("Enter a project id to dump its schema.");
      return;
    }
    working.set(true);
    problem.set(null);
    try {
      schema.set(await dumpSchema(runnerUrl, projectId));
    } catch (error) {
      fail(error);
    } finally {
      working.set(false);
    }
  }

  const canRun = hasScope("project:replay");
  const current = run();
  const compared = diff();
  const shown = display();
  const dumped = schema();
  return (
    <section aria-label="Replay" class={card()}>
      <div class={cardHeader()}>
        <h2 class={cardTitle()}>Replay a D1 regression</h2>
        <p class={cardDescription()}>
          Two pinned SHAs run in disposable fleets behind an egress fence. Live targets are never
          touched.
        </p>
      </div>
      <div class={cardContent()}>
        <div class={stylex.attrs(styles.stack).class}>
          {!canRun ? (
            <Note title="Missing scope">
              This grant has no `project:replay` scope. Pair again with the replay scope to start
              runs.
            </Note>
          ) : (
            <div class={stylex.attrs(styles.stack).class}>
              <label class={label()} for="replay-project">
                Project id
              </label>
              <input
                id="replay-project"
                class={input()}
                type="text"
                autocomplete="off"
                spellcheck={false}
                value={projectInput()}
                oninput={(event) => projectInput.set((event.target as HTMLInputElement).value)}
              />
              <label class={label()} for="replay-base">
                Base SHA
              </label>
              <input
                id="replay-base"
                class={input()}
                type="text"
                placeholder="40-char lowercase hex SHA"
                autocomplete="off"
                spellcheck={false}
                value={baseInput()}
                oninput={(event) => baseInput.set((event.target as HTMLInputElement).value)}
              />
              <label class={label()} for="replay-head">
                Head SHA
              </label>
              <input
                id="replay-head"
                class={input()}
                type="text"
                placeholder="40-char lowercase hex SHA"
                autocomplete="off"
                spellcheck={false}
                value={headInput()}
                oninput={(event) => headInput.set((event.target as HTMLInputElement).value)}
              />
              <label class={label()} for="replay-scenario">
                Scenario
              </label>
              <input
                id="replay-scenario"
                class={input()}
                type="text"
                placeholder="What the replay should do"
                autocomplete="off"
                spellcheck={false}
                value={scenarioInput()}
                oninput={(event) => scenarioInput.set((event.target as HTMLInputElement).value)}
              />
              <Row>
                <button
                  type="button"
                  class={button()}
                  disabled={working()}
                  onclick={() => void start()}
                >
                  {working() ? "Working…" : "Start replay"}
                </button>
                <button
                  type="button"
                  class={button({ variant: "outline" })}
                  disabled={working()}
                  onclick={() => void loadSchema()}
                >
                  Dump D1 schema
                </button>
              </Row>
            </div>
          )}
          {problem() === null ? null : (
            <Note tone="destructive" title="Replay failed">
              {problem()}
            </Note>
          )}
          {current === null ? null : (
            <div class={stylex.attrs(styles.stack).class}>
              <Row>
                <StatusBadge status={current.status} />
                <Subtle>
                  Run {current.replayId} · base {current.baseSha.slice(0, 12)} → head{" "}
                  {current.headSha.slice(0, 12)} · fence {current.fence}
                </Subtle>
              </Row>
              {current.sideError === undefined || current.sideError === null ? null : (
                <Note
                  tone="destructive"
                  title={`Error on ${current.sideError.side ?? "unknown side"} during ${current.sideError.stage}`}
                >
                  {current.sideError.message}
                </Note>
              )}
              <Row>
                <button
                  type="button"
                  class={button({ variant: "outline" })}
                  disabled={working()}
                  onclick={() => void refresh()}
                >
                  Refresh status
                </button>
                <button
                  type="button"
                  class={button({ variant: "outline" })}
                  disabled={working()}
                  onclick={() => void loadDiff()}
                >
                  Load diff
                </button>
                <button
                  type="button"
                  class={button({ variant: "outline" })}
                  disabled={working()}
                  onclick={() => void cancel()}
                >
                  Cancel run
                </button>
              </Row>
            </div>
          )}
          {compared === null ? null : (
            <div class={stylex.attrs(styles.stack).class}>
              <Row>
                <StatusBadge status={compared.verdict} />
                <Subtle>
                  {compared.matched
                    ? "Responses and rows matched."
                    : `${compared.stepDiffs.length} step diffs, ${compared.tableDiffs.length} table diffs.`}
                  {compared.truncated ? " (truncated)" : ""}
                </Subtle>
              </Row>
              {compared.tableDiffs.map((table) => (
                <Mono
                  key={table.name}
                  label={`Table diff ${table.name}`}
                  text={`${table.name} (${table.binding}): +${table.added} -${table.removed}, columns [${table.changed_columns.join(", ")}]`}
                />
              ))}
            </div>
          )}
          {shown === null ? null : (
            <div class={stylex.attrs(styles.stack).class}>
              <Subtle>
                Mode {shown.mode} · reviewed against prod:{" "}
                {shown.reviewedAgainstProd ? "yes" : "no"} · side effects +{shown.sideEffects.added}
                /-{shown.sideEffects.removed} (applied: {shown.sideEffects.applied ? "yes" : "no"})
              </Subtle>
              {shown.banners.map((banner) => (
                <Note key={banner.message} title={banner.kind}>
                  {banner.message}
                </Note>
              ))}
              {shown.stubs.map((stub) => (
                <Subtle key={`${stub.method}${stub.name}`}>
                  Stub {stub.method} {stub.name} — {stub.url}
                </Subtle>
              ))}
            </div>
          )}
          {dumped === null ? null : (
            <Mono
              label="D1 schema"
              text={`-- ${dumped.projectId}/${dumped.database}: ${dumped.tables} tables, ${dumped.migrationsApplied} migrations\n${dumped.schema}`}
            />
          )}
        </div>
      </div>
    </section>
  );
}

export default function Replay() {
  const session = readSession();
  const active = readActiveProject();
  if (session === null) {
    return (
      <div class={stylex.attrs(styles.stack).class}>
        <PageHeader title="Replay" description="Reproduce D1 regressions between two SHAs." />
        <Unpaired what="Replay runs" />
      </div>
    );
  }
  return (
    <div class={stylex.attrs(styles.stack).class}>
      <ProjectWorkspaceHeader activeHref="/replay" />
      {active !== null ? null : (
        <PageHeader
          title="Replay"
          description={`Runner ${session.runnerUrl} · ${sessionGrantLabel(session)}`}
        />
      )}
      <ReplayPanel
        key={`${session.runnerUrl}:${active?.id ?? ""}`}
        runnerUrl={session.runnerUrl}
        initialProjectId={active?.id ?? ""}
      />
    </div>
  );
}
