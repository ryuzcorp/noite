// One CI run: status, metadata, live log, rerun, and cancel. Reads need
// `project:read`; rerun and cancel need `project:deploy`.

import { Link, useParams, useRouter } from "@ilha/void";
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { colors } from "coatx/tokens.stylex";
import { atom, watch } from "ilha";
import type { View } from "ilha";

import { Actions, MutedText, Stack, TightStack } from "../../../../../_project/config-ui.tsx";
import {
  Panel,
  Section,
  Status,
  CopyChip,
  LoadingRows,
  NeedsScope,
} from "../../../../../_shared/ui/ui.tsx";
import type { CiRun, CiRunLog } from "../../../../../_shared/runner/api.ts";
import { hasScope, readSession } from "../../../../../_console/console.ts";
import { absoluteTime, shortSha, timeAgo } from "../../../../../_shared/runner/format.ts";
import { projectHref, useConsoleRoute } from "../../../../../_console/route.ts";
import { cancelCiRun, ciRunLog, ciRunStatus, rerunCi } from "../../../../../_deployments/client.ts";
import { RunnerError } from "../../../../../_shared/runner/transport.ts";
import { MonoBlock } from "../../../../../_shared/ui/ui.tsx";
import { ciDuration, ciIsTerminal, ciStatus } from "../../../../../_deployments/ui.tsx";

const trStyle = stylex.create({
  grid: {
    display: "grid",
    gap: "0.5rem 1.5rem",
    gridTemplateColumns: "repeat(auto-fit, minmax(14rem, 1fr))",
    padding: "0.75rem 1rem",
  },
  row: {
    display: "flex",
    alignItems: "baseline",
    gap: "0.5rem",
    minWidth: 0,
  },
  label: {
    fontSize: "0.75rem",
    color: colors.mutedForeground,
    minWidth: "5.5rem",
  },
  value: {
    fontSize: "0.875rem",
    minWidth: 0,
    overflowWrap: "anywhere",
  },
  logWrap: {
    padding: "0.75rem 1rem",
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

function DetailRow({ label, children }: { label: string; children?: View }) {
  return (
    <div class={stylex.attrs(trStyle.row).class}>
      <span class={stylex.attrs(trStyle.label).class}>{label}</span>
      <span class={stylex.attrs(trStyle.value).class}>{children}</span>
    </div>
  );
}

export default function CiRunPage() {
  const route = useConsoleRoute();
  const params = useParams<{ run?: string }>();
  const router = useRouter();
  const runnerUrl = route.runnerUrl;
  const projectRef = route.projectRef;
  const runId = params.run ?? "";
  const session = readSession();
  const canMutate = session !== null && hasScope("project:deploy");

  const loading = atom(true);
  const working = atom(false);
  const failure = atom<Failure | null>(null);
  const actionFailure = atom<Failure | null>(null);
  const run = atom<CiRun | null>(null);
  const entry = atom<CiRunLog | null>(null);

  watch.once(() => {
    if (typeof window === "undefined") {
      return;
    }
    void load();
  });

  watch.once(() => {
    if (typeof window === "undefined") {
      return;
    }
    const timer = setInterval(() => {
      const current = run();
      if (working() || current === null || ciIsTerminal(current)) {
        return;
      }
      void refresh(true);
    }, 3000);
    return () => clearInterval(timer);
  });

  async function load(): Promise<void> {
    if (runId === "") {
      loading.set(false);
      failure.set({ code: "missing_run", message: "No run id in the URL.", status: 0 });
      return;
    }
    loading.set(true);
    failure.set(null);
    try {
      const [status, log] = await Promise.all([
        ciRunStatus(runnerUrl, projectRef, runId),
        ciRunLog(runnerUrl, projectRef, runId),
      ]);
      run.set(status);
      entry.set(log);
    } catch (error) {
      failure.set(failureOf(error));
    } finally {
      loading.set(false);
    }
  }

  async function refresh(silent: boolean): Promise<void> {
    if (!silent) {
      working.set(true);
    }
    actionFailure.set(null);
    try {
      const [status, log] = await Promise.all([
        ciRunStatus(runnerUrl, projectRef, runId),
        ciRunLog(runnerUrl, projectRef, runId),
      ]);
      run.set(status);
      entry.set(log);
    } catch (error) {
      if (!silent) {
        actionFailure.set(failureOf(error));
      }
    } finally {
      if (!silent) {
        working.set(false);
      }
    }
  }

  async function rerun(): Promise<void> {
    working.set(true);
    actionFailure.set(null);
    try {
      const created = await rerunCi(runnerUrl, projectRef, runId);
      if (typeof window !== "undefined") {
        void router.visit(projectHref(route.instanceId, route.projectRef, `ci/${created.runId}`));
      }
    } catch (error) {
      actionFailure.set(failureOf(error));
    } finally {
      working.set(false);
    }
  }

  async function cancel(): Promise<void> {
    working.set(true);
    actionFailure.set(null);
    try {
      await cancelCiRun(runnerUrl, projectRef, runId);
      await refresh(false);
    } catch (error) {
      actionFailure.set(failureOf(error));
    } finally {
      working.set(false);
    }
  }

  const failureSnapshot = failure();
  const actionFailureSnapshot = actionFailure();
  const current = run();
  const log = entry();
  const backHref = projectHref(route.instanceId, route.projectRef, "ci");

  return (
    <Stack>
      <Actions>
        <Link href={backHref} class={button({ variant: "outline", size: "sm" })}>
          Back to CI runs
        </Link>
      </Actions>

      {failureSnapshot !== null ? (
        failureSnapshot.status === 0 ? (
          <MutedText>{failureSnapshot.message}</MutedText>
        ) : (
          <NeedsScope
            status={failureSnapshot.status}
            code={failureSnapshot.code}
            message={failureSnapshot.message}
            scope="project:read"
          />
        )
      ) : loading() ? (
        <LoadingRows count={4} />
      ) : current === null ? (
        <MutedText>Run not found.</MutedText>
      ) : (
        <>
          <Section title={`Run ${current.runId}`} aside={<Status status={ciStatus(current)} />}>
            <Panel>
              <div class={stylex.attrs(trStyle.grid).class}>
                <DetailRow label="Status">
                  <Status status={ciStatus(current)} />
                </DetailRow>
                <DetailRow label="SHA">
                  <CopyChip value={current.sha} display={shortSha(current.sha)} />
                </DetailRow>
                <DetailRow label="Trigger">{current.trigger}</DetailRow>
                <DetailRow label="Workflow">{current.workflowName ?? "—"}</DetailRow>
                <DetailRow label="Jobs">
                  {current.jobs.length === 0 ? "—" : current.jobs.join(", ")}
                </DetailRow>
                <DetailRow label="Duration">{ciDuration(current)}</DetailRow>
                <DetailRow label="Started">
                  <span title={absoluteTime(current.createdAt)}>{timeAgo(current.createdAt)}</span>
                </DetailRow>
                <DetailRow label="Updated">
                  <span title={absoluteTime(current.updatedAt)}>{timeAgo(current.updatedAt)}</span>
                </DetailRow>
              </div>
              <div class={stylex.attrs(trStyle.logWrap).class}>
                <TightStack>
                  {actionFailureSnapshot === null ? null : (
                    <NeedsScope
                      status={actionFailureSnapshot.status}
                      code={actionFailureSnapshot.code}
                      message={actionFailureSnapshot.message}
                      scope="project:deploy"
                    />
                  )}
                  {canMutate ? (
                    <Actions>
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
                        disabled={working() || ciIsTerminal(current)}
                        onclick={() => void cancel()}
                      >
                        Cancel
                      </button>
                    </Actions>
                  ) : null}
                </TightStack>
              </div>
            </Panel>
          </Section>

          <Section title="Log">
            {log === null ? (
              <MutedText>No log loaded.</MutedText>
            ) : (
              <MonoBlock label="Run log" text={log.log === "" ? "(empty log)" : log.log} />
            )}
          </Section>
        </>
      )}
    </Stack>
  );
}
