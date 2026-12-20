// CI runs list: newest first, with queue-at-SHA, pagination, and links to the
// run detail page. Reads need `project:read`; queueing needs `project:deploy`.

import { Link, useRouter } from "@ilha/void";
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
import { atom, watch } from "ilha";

import { Actions, Field, MutedText, Stack, TightStack } from "../../../../_project/config-ui.tsx";
import { ErrorText, ModalDialog } from "../../../../_shared/ui/feedback.tsx";
import {
  Blank,
  Mono,
  Panel,
  Section,
  Status,
  CopyChip,
  LoadingRows,
  NeedsScope,
} from "../../../../_shared/ui/ui.tsx";
import type { CiRun } from "../../../../_shared/runner/api.ts";
import { hasScope, readSession } from "../../../../_console/console.ts";
import { absoluteTime, shortSha, timeAgo } from "../../../../_shared/runner/format.ts";
import { projectHref, useConsoleRoute } from "../../../../_console/route.ts";
import { listCiRuns, queueCiRun, shaError } from "../../../../_deployments/client.ts";
import { DeploymentsSubNav } from "../../../../_project/ui.tsx";
import { ciDuration, ciStatus } from "../../../../_deployments/ui.tsx";
import { failureOf, type Failure } from "../../../../_shared/ui/feedback.tsx";

function shortRunId(runId: string): string {
  return runId.length > 12 ? `${runId.slice(0, 12)}…` : runId;
}

export default function CiPage() {
  const route = useConsoleRoute();
  const router = useRouter();
  const runnerUrl = route.runnerUrl;
  const projectRef = route.projectRef;
  const session = readSession();
  const canMutate = session !== null && hasScope("project:deploy");

  const loading = atom(true);
  const loadingMore = atom(false);
  const failure = atom<Failure | null>(null);
  const runs = atom<CiRun[]>([]);
  const nextCursor = atom<string | null>(null);
  const queueOpen = atom(false);
  const queueSha = atom("");
  const queueBusy = atom(false);
  const queueFailure = atom<Failure | null>(null);

  watch.once(() => {
    if (typeof window === "undefined") {
      return;
    }
    void load();
  });

  async function load(cursor?: string): Promise<void> {
    if (cursor === undefined) {
      loading.set(true);
    } else {
      loadingMore.set(true);
    }
    failure.set(null);
    try {
      const page = await listCiRuns(runnerUrl, projectRef, cursor === undefined ? {} : { cursor });
      runs.set(cursor === undefined ? page.runs : [...runs(), ...page.runs]);
      nextCursor.set(page.nextCursor ?? null);
    } catch (error) {
      failure.set(failureOf(error));
    } finally {
      loading.set(false);
      loadingMore.set(false);
    }
  }

  function openQueue(): void {
    queueSha.set("");
    queueFailure.set(null);
    queueOpen.set(true);
  }

  async function queue(): Promise<void> {
    const bad = shaError(queueSha());
    if (bad !== null) {
      queueFailure.set({ code: "input", message: bad, status: 0 });
      return;
    }
    queueBusy.set(true);
    queueFailure.set(null);
    try {
      const run = await queueCiRun(runnerUrl, projectRef, { sha: queueSha().trim() });
      queueOpen.set(false);
      queueSha.set("");
      if (typeof window !== "undefined") {
        void router.visit(projectHref(route.instanceId, route.projectRef, `ci/${run.runId}`));
      }
    } catch (error) {
      queueFailure.set(failureOf(error));
    } finally {
      queueBusy.set(false);
    }
  }

  const failureSnapshot = failure();
  const queueFailureSnapshot = queueFailure();

  return (
    <Stack>
      <DeploymentsSubNav section="ci" instanceId={route.instanceId} projectRef={route.projectRef} />
      <Section
        title="CI runs"
        aside={
          <Actions>
            {canMutate ? (
              <button type="button" class={button()} onclick={openQueue}>
                Queue run
              </button>
            ) : null}
            {nextCursor() === null ? null : (
              <button
                type="button"
                class={button({ variant: "outline" })}
                disabled={loadingMore()}
                onclick={() => void load(nextCursor() ?? undefined)}
              >
                {loadingMore() ? "Loading…" : "More"}
              </button>
            )}
          </Actions>
        }
      >
        {failureSnapshot !== null ? (
          <NeedsScope
            status={failureSnapshot.status}
            code={failureSnapshot.code}
            message={failureSnapshot.message}
            scope="project:read"
          />
        ) : loading() ? (
          <LoadingRows count={5} />
        ) : (
          <Panel>
            {runs().length === 0 ? (
              <Blank text="No CI runs yet." cli="void deploy" />
            ) : (
              <div class={tableContainer()}>
                <table class={table()}>
                  <thead class={tableHeader()}>
                    <tr class={tableRow()}>
                      <th class={tableHead()}>Run</th>
                      <th class={tableHead()}>Status</th>
                      <th class={tableHead()}>SHA</th>
                      <th class={tableHead()}>Trigger</th>
                      <th class={tableHead()}>Duration</th>
                      <th class={tableHead()}>Started</th>
                    </tr>
                  </thead>
                  <tbody class={tableBody()}>
                    {runs().map((run) => (
                      <tr key={run.runId} class={tableRow()}>
                        <td class={tableCell()}>
                          <Link
                            href={projectHref(
                              route.instanceId,
                              route.projectRef,
                              `ci/${run.runId}`,
                            )}
                            class={button({ variant: "link" })}
                          >
                            <Mono title={run.runId}>{shortRunId(run.runId)}</Mono>
                          </Link>
                        </td>
                        <td class={tableCell()}>
                          <Status status={ciStatus(run)} />
                        </td>
                        <td class={tableCell()}>
                          <CopyChip value={run.sha} display={shortSha(run.sha)} />
                        </td>
                        <td class={tableCell()}>{run.trigger}</td>
                        <td class={tableCell()}>{ciDuration(run)}</td>
                        <td class={tableCell()} title={absoluteTime(run.createdAt)}>
                          {timeAgo(run.createdAt)}
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            )}
          </Panel>
        )}
        {canMutate ? null : <MutedText>Queueing runs needs the `project:deploy` scope.</MutedText>}
      </Section>

      <ModalDialog
        open={queueOpen()}
        title="Queue a CI run"
        description="Pin a full 40-char lowercase hex commit SHA."
        dismissible={!queueBusy()}
        onClose={() => {
          if (!queueBusy()) {
            queueOpen.set(false);
          }
        }}
      >
        <TightStack>
          <Field label="Commit SHA">
            <input
              class={input()}
              type="text"
              placeholder="40-char lowercase hex SHA"
              autocomplete="off"
              spellcheck={false}
              value={queueSha()}
              oninput={(event) => queueSha.set((event.target as HTMLInputElement).value)}
            />
          </Field>
          {queueFailureSnapshot === null ? null : queueFailureSnapshot.status === 0 ? (
            <ErrorText>{queueFailureSnapshot.message}</ErrorText>
          ) : (
            <NeedsScope
              status={queueFailureSnapshot.status}
              code={queueFailureSnapshot.code}
              message={queueFailureSnapshot.message}
              scope="project:deploy"
            />
          )}
          <Actions>
            <button
              type="button"
              class={button()}
              disabled={queueBusy()}
              onclick={() => void queue()}
            >
              {queueBusy() ? "Queueing…" : "Queue run"}
            </button>
            <button
              type="button"
              class={button({ variant: "outline" })}
              disabled={queueBusy()}
              onclick={() => queueOpen.set(false)}
            >
              Cancel
            </button>
          </Actions>
        </TightStack>
      </ModalDialog>
    </Stack>
  );
}
