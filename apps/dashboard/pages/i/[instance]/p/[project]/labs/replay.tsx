// Replay lab: start a Replay between two pinned SHAs, follow its status, read
// the immutable redacted diff and display summary, cancel a queued run, and
// dump the live D1 schema. Needs `project:replay` to start runs.

import { useRouter } from "@ilha/void";
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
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
import { atom } from "ilha";

import {
  Actions,
  Field,
  FormGrid,
  MutedText,
  Pad,
  Stack,
  TightStack,
} from "../../../../../_config-kit.tsx";
import { Mono as KitMono, Panel, Section, Status } from "../../../../../_kit.tsx";
import type {
  ReplayDiff,
  ReplayDisplay,
  ReplayRunSummary,
  SchemaDump,
} from "../../../../../_lib/api.ts";
import { hasScope, readSession } from "../../../../../_lib/console.ts";
import { shortSha } from "../../../../../_lib/format.ts";
import { useConsoleRoute } from "../../../../../_lib/route.ts";
import {
  cancelReplay,
  dumpSchema,
  replayDiff,
  replayDisplay,
  replayStatus,
  RunnerError,
  shaError,
  startReplay,
} from "../../../../../_lib/runner.ts";
import { DeploymentsSubNav } from "../../../../../_project-kit.tsx";
import { Mono, NeedsScope, Note } from "../../../../../_ui.tsx";

const styles = stylex.create({
  cellMono: {
    overflowWrap: "anywhere",
  },
});

interface Failure {
  status: number;
  code: string;
  message: string;
}

function failureOf(error: unknown): Failure {
  return error instanceof RunnerError
    ? { code: error.code, message: error.message, status: error.status }
    : { code: "error", message: String(error), status: 0 };
}

const MAX_ERROR_HINT_LENGTH = 128;
const CONTROL_CHARS_GLOBAL = /[\u0000-\u001F\u007F]/g;

/** Sanitize an ?error= hint: trim, strip control chars, cap at 128 chars. */
export function sanitizeErrorHint(raw: string | null | undefined): string {
  return (raw ?? "").trim().replace(CONTROL_CHARS_GLOBAL, "").slice(0, MAX_ERROR_HINT_LENGTH);
}

export default function ReplayPage() {
  const route = useConsoleRoute();
  const router = useRouter();
  const runnerUrl = route.runnerUrl;
  const projectRef = route.projectRef;
  const errorHint = sanitizeErrorHint(router.query.get("error"));
  const session = readSession();
  const canRun = session !== null && (hasScope("project:replay") || hasScope("instance:admin"));

  const baseSha = atom("");
  const headSha = atom("");
  const scenario = atom(errorHint === "" ? "" : `Reproduce error ${errorHint}`);
  const replayId = atom("");
  const run = atom<ReplayRunSummary | null>(null);
  const diff = atom<ReplayDiff | null>(null);
  const display = atom<ReplayDisplay | null>(null);
  const schema = atom<SchemaDump | null>(null);
  const working = atom(false);
  const failure = atom<Failure | null>(null);

  async function start(): Promise<void> {
    failure.set(null);
    diff.set(null);
    display.set(null);
    const base = baseSha().trim();
    const head = headSha().trim();
    const badBase = shaError(base);
    if (badBase !== null) {
      failure.set({ code: "input", message: `Base SHA: ${badBase}`, status: 0 });
      return;
    }
    const badHead = shaError(head);
    if (badHead !== null) {
      failure.set({ code: "input", message: `Head SHA: ${badHead}`, status: 0 });
      return;
    }
    if (scenario().trim() === "") {
      failure.set({ code: "input", message: "Describe the scenario to reproduce.", status: 0 });
      return;
    }
    working.set(true);
    try {
      const started = await startReplay(runnerUrl, {
        baseSha: base,
        headSha: head,
        projectId: projectRef,
        scenario: scenario().trim(),
      });
      replayId.set(started.replayId);
      run.set(await replayStatus(runnerUrl, started.replayId));
    } catch (error) {
      failure.set(failureOf(error));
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
    failure.set(null);
    try {
      run.set(await replayStatus(runnerUrl, id));
    } catch (error) {
      failure.set(failureOf(error));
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
    failure.set(null);
    try {
      const [loaded, shown] = await Promise.all([
        replayDiff(runnerUrl, id),
        replayDisplay(runnerUrl, id),
      ]);
      diff.set(loaded);
      display.set(shown);
    } catch (error) {
      failure.set(failureOf(error));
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
    failure.set(null);
    try {
      await cancelReplay(runnerUrl, id);
      run.set(await replayStatus(runnerUrl, id));
    } catch (error) {
      failure.set(failureOf(error));
    } finally {
      working.set(false);
    }
  }

  async function loadSchema(): Promise<void> {
    working.set(true);
    failure.set(null);
    try {
      schema.set(await dumpSchema(runnerUrl, projectRef));
    } catch (error) {
      failure.set(failureOf(error));
    } finally {
      working.set(false);
    }
  }

  const current = run();
  const compared = diff();
  const shown = display();
  const dumped = schema();
  const failureSnapshot = failure();

  return (
    <Stack>
      <DeploymentsSubNav
        section="labs/replay"
        instanceId={route.instanceId}
        projectRef={route.projectRef}
      />
      {errorHint === "" ? null : (
        <Note tone="info" title="Error replay">
          Reproducing error <KitMono>{errorHint}</KitMono> from the Errors page.
        </Note>
      )}
      <Section title="Replay a D1 regression">
        {failureSnapshot === null ? null : failureSnapshot.status === 0 ? (
          <Note tone="destructive" title="Replay failed">
            {failureSnapshot.message}
          </Note>
        ) : (
          <NeedsScope
            status={failureSnapshot.status}
            code={failureSnapshot.code}
            message={failureSnapshot.message}
            scope="project:replay"
          />
        )}
        {!canRun ? (
          <Note tone="warning" title="Missing scope">
            This grant has no `project:replay` scope. Pair again with the replay scope to start
            runs.
          </Note>
        ) : (
          <Panel>
            <Pad>
              <TightStack>
                <MutedText>
                  Two pinned SHAs run in disposable fleets behind an egress fence. Live targets are
                  never touched.
                </MutedText>
                <FormGrid>
                  <Field label="Base SHA">
                    <input
                      class={input()}
                      type="text"
                      placeholder="40-char lowercase hex SHA"
                      autocomplete="off"
                      spellcheck={false}
                      value={baseSha()}
                      oninput={(event) => baseSha.set((event.target as HTMLInputElement).value)}
                    />
                  </Field>
                  <Field label="Head SHA">
                    <input
                      class={input()}
                      type="text"
                      placeholder="40-char lowercase hex SHA"
                      autocomplete="off"
                      spellcheck={false}
                      value={headSha()}
                      oninput={(event) => headSha.set((event.target as HTMLInputElement).value)}
                    />
                  </Field>
                  <Field label="Scenario">
                    <input
                      class={input()}
                      type="text"
                      placeholder="What the replay should do"
                      autocomplete="off"
                      spellcheck={false}
                      value={scenario()}
                      oninput={(event) => scenario.set((event.target as HTMLInputElement).value)}
                    />
                  </Field>
                </FormGrid>
                <Actions>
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
                </Actions>
                {dumped === null ? null : (
                  <Mono
                    label="D1 schema"
                    text={`-- ${dumped.projectId}/${dumped.database}: ${dumped.tables} tables, ${dumped.migrationsApplied} migrations\n${dumped.schema}`}
                  />
                )}
              </TightStack>
            </Pad>
          </Panel>
        )}
      </Section>

      {current === null ? null : (
        <Section title="Run" aside={<Status status={current.status} />}>
          <Panel>
            <Pad>
              <TightStack>
                <MutedText>
                  Run <KitMono>{current.replayId}</KitMono> · base {shortSha(current.baseSha)} →
                  head {shortSha(current.headSha)} · fence <KitMono>{current.fence}</KitMono>
                </MutedText>
                {current.sideError === undefined || current.sideError === null ? null : (
                  <Note
                    tone="destructive"
                    title={`Error on ${current.sideError.side ?? "unknown side"} during ${current.sideError.stage}`}
                  >
                    {current.sideError.message}
                  </Note>
                )}
                <Actions>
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
                </Actions>
              </TightStack>
            </Pad>
          </Panel>
        </Section>
      )}

      {compared === null && shown === null ? null : (
        <Section
          title="Comparison"
          aside={compared === null ? undefined : <Status status={compared.verdict} />}
        >
          <TightStack>
            {compared === null ? null : (
              <Panel>
                <Pad>
                  <TightStack>
                    <MutedText>
                      {compared.matched
                        ? "Responses and rows matched."
                        : `${compared.stepDiffs.length} step diffs, ${compared.tableDiffs.length} table diffs.`}
                      {compared.truncated ? " (truncated)" : ""}
                    </MutedText>
                    {compared.stepDiffs.length === 0 ? null : (
                      <div class={tableContainer()}>
                        <table class={table()}>
                          <thead class={tableHeader()}>
                            <tr class={tableRow()}>
                              <th class={tableHead()}>Step</th>
                              <th class={tableHead()}>Kind</th>
                              <th class={tableHead()}>Name</th>
                            </tr>
                          </thead>
                          <tbody class={tableBody()}>
                            {compared.stepDiffs.map((step) => (
                              <tr key={`${step.index}:${step.name}`} class={tableRow()}>
                                <td class={tableCell()}>{step.index}</td>
                                <td class={tableCell()}>{step.kind}</td>
                                <td class={tableCell()}>
                                  <span class={stylex.attrs(styles.cellMono).class}>
                                    <KitMono>{step.name}</KitMono>
                                  </span>
                                </td>
                              </tr>
                            ))}
                          </tbody>
                        </table>
                      </div>
                    )}
                    {compared.tableDiffs.length === 0 ? null : (
                      <div class={tableContainer()}>
                        <table class={table()}>
                          <thead class={tableHeader()}>
                            <tr class={tableRow()}>
                              <th class={tableHead()}>Table</th>
                              <th class={tableHead()}>Binding</th>
                              <th class={tableHead()}>Added</th>
                              <th class={tableHead()}>Removed</th>
                              <th class={tableHead()}>Base rows</th>
                              <th class={tableHead()}>Head rows</th>
                              <th class={tableHead()}>Changed columns</th>
                            </tr>
                          </thead>
                          <tbody class={tableBody()}>
                            {compared.tableDiffs.map((tableDiff) => (
                              <tr key={tableDiff.name} class={tableRow()}>
                                <td class={tableCell()}>
                                  <KitMono>{tableDiff.name}</KitMono>
                                </td>
                                <td class={tableCell()}>
                                  <KitMono>{tableDiff.binding}</KitMono>
                                </td>
                                <td class={tableCell()}>{tableDiff.added}</td>
                                <td class={tableCell()}>{tableDiff.removed}</td>
                                <td class={tableCell()}>{tableDiff.base_rows}</td>
                                <td class={tableCell()}>{tableDiff.head_rows}</td>
                                <td class={tableCell()}>
                                  {tableDiff.changed_columns.length === 0
                                    ? "—"
                                    : tableDiff.changed_columns.join(", ")}
                                </td>
                              </tr>
                            ))}
                          </tbody>
                        </table>
                      </div>
                    )}
                  </TightStack>
                </Pad>
              </Panel>
            )}
            {shown === null ? null : (
              <Panel>
                <Pad>
                  <TightStack>
                    <MutedText>
                      Mode {shown.mode} · reviewed against prod:{" "}
                      {shown.reviewedAgainstProd ? "yes" : "no"} · side effects +
                      {shown.sideEffects.added}/-{shown.sideEffects.removed} (recorded:{" "}
                      {shown.sideEffects.recorded}, applied:{" "}
                      {shown.sideEffects.applied ? "yes" : "no"})
                    </MutedText>
                    {shown.banners.map((banner) => (
                      <Note key={banner.message} title={banner.kind}>
                        {banner.message}
                      </Note>
                    ))}
                    {shown.stubs.length === 0 ? null : (
                      <div class={tableContainer()}>
                        <table class={table()}>
                          <thead class={tableHeader()}>
                            <tr class={tableRow()}>
                              <th class={tableHead()}>Method</th>
                              <th class={tableHead()}>Stub</th>
                              <th class={tableHead()}>URL</th>
                            </tr>
                          </thead>
                          <tbody class={tableBody()}>
                            {shown.stubs.map((stub) => (
                              <tr key={`${stub.method}:${stub.name}`} class={tableRow()}>
                                <td class={tableCell()}>
                                  <KitMono>{stub.method}</KitMono>
                                </td>
                                <td class={tableCell()}>{stub.name}</td>
                                <td class={tableCell()}>
                                  <KitMono>{stub.url}</KitMono>
                                </td>
                              </tr>
                            ))}
                          </tbody>
                        </table>
                      </div>
                    )}
                  </TightStack>
                </Pad>
              </Panel>
            )}
          </TightStack>
        </Section>
      )}
    </Stack>
  );
}
