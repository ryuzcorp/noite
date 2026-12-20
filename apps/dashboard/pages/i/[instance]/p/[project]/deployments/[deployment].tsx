// Deployment detail: lifecycle timeline, metadata, close/runtime log with
// live stream while in flight, and scope-aware rollback, promote and cancel
// mutations behind a confirm dialog.

import { Link, useParams } from "@ilha/void";
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { colors } from "coatx/tokens.stylex";
import { atom, watch } from "ilha";

import {
  Dot,
  Mono as KitMono,
  Muted,
  Panel,
  Section,
  Status,
  CopyChip,
  LoadingRows,
  Note,
  PageHeader,
  Row,
} from "../../../../../_shared/ui/ui.tsx";
import {
  cancelDeployment,
  deploymentRow,
  deploymentTarget,
  deploymentTimeline,
  getDeploymentAttempt,
  getProjectDeploys,
  isInFlight,
  isReady,
  promoteDeployment,
  type DeploymentAttempt,
  type ProjectDeployView,
} from "../../../../../_deployments/api-deploys.ts";
import { hasScope } from "../../../../../_console/console.ts";
import { absoluteTime, shortSha, timeAgo } from "../../../../../_shared/runner/format.ts";
import {
  opsCancelled,
  opsConfirmed,
  opsDismissed,
  opsFailed,
  opsStarted,
  opsSucceeded,
  OpsConfirm,
} from "../../../../../_project/machines.ts";
import {
  deploymentLog,
  newIdempotencyKey,
  rollbackTarget,
} from "../../../../../_deployments/client.ts";
import { readStream, type StreamFrame } from "../../../../../_shared/runner/stream.ts";
import { projectHref, useConsoleRoute } from "../../../../../_console/route.ts";
import {
  ConfirmDialog,
  FailureNote,
  failureOf,
  type Failure,
} from "../../../../../_shared/ui/feedback.tsx";
import { createNotifier, ToastRegion } from "../../../../../_deployments/ui.tsx";

const STREAM_TAIL = 300;

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "1rem",
  },
  backRow: {
    display: "flex",
    alignItems: "center",
    gap: "0.5rem",
  },
  backLink: {
    fontSize: "0.8125rem",
    color: colors.mutedForeground,
    textDecoration: "none",
    backgroundColor: { default: "transparent", ":hover": colors.foreground },
  },
  facts: {
    display: "grid",
    gap: "0.75rem",
    gridTemplateColumns: "repeat(auto-fit, minmax(11rem, 1fr))",
    padding: "0.875rem 1rem",
  },
  fact: {
    display: "flex",
    flexDirection: "column",
    gap: "0.25rem",
    minWidth: 0,
  },
  factLabel: {
    fontSize: "0.75rem",
    color: colors.mutedForeground,
  },
  factValue: {
    display: "flex",
    alignItems: "center",
    gap: "0.4rem",
    fontSize: "0.8125rem",
    color: colors.foreground,
    minWidth: 0,
    wordBreak: "break-word",
  },
  timeline: {
    listStyle: "none",
    margin: 0,
    padding: "0.875rem 1rem",
    display: "flex",
    flexWrap: "wrap",
    gap: "0.5rem 0.25rem",
  },
  stage: {
    display: "flex",
    alignItems: "center",
    gap: "0.375rem",
    paddingBlock: "0.25rem",
    paddingInline: "0.5rem",
    borderRadius: "0.375rem",
    borderWidth: 1,
    borderStyle: "solid",
    borderColor: colors.border,
    backgroundColor: colors.card,
    fontSize: "0.8125rem",
    color: colors.foreground,
    minWidth: 0,
  },
  stageTime: {
    fontSize: "0.75rem",
    color: colors.mutedForeground,
    whiteSpace: "nowrap",
  },
  timelineWrap: {
    display: "flex",
    flexDirection: "column",
    gap: "0.5rem",
    padding: "0.75rem 1rem",
  },
  logWrap: {
    padding: "0.75rem 1rem",
    maxHeight: "28rem",
    overflow: "auto",
  },
  logLine: {
    margin: 0,
    fontFamily: "var(--font-mono)",
    fontSize: "0.75rem",
    lineHeight: 1.5,
    color: colors.foreground,
    whiteSpace: "pre-wrap",
    overflowWrap: "anywhere",
  },
  logEmpty: {
    margin: 0,
    fontSize: "0.8125rem",
    color: colors.mutedForeground,
  },
});

interface PendingAction {
  kind: "rollback" | "promote" | "cancel";
  sha: string;
  commitMessage: string;
  targetLabel: string;
  deploymentId: string;
  idempotencyKey: string;
}

function actionCopy(action: PendingAction): {
  title: string;
  description: string;
  confirmLabel: string;
  destructive?: boolean;
} {
  const sha = shortSha(action.sha);
  const message = action.commitMessage === "" ? "" : ` (${action.commitMessage})`;
  if (action.kind === "promote") {
    return {
      title: "Promote to production",
      description: `Deploy ${sha} from ${action.targetLabel} to production${message}.`,
      confirmLabel: "Promote",
    };
  }
  if (action.kind === "cancel") {
    return {
      title: "Cancel deployment",
      description: `Stop the in-flight deployment of ${sha}${message}.`,
      confirmLabel: "Cancel deployment",
      destructive: true,
    };
  }
  return {
    title: "Roll back production",
    description: `Serve ${sha} on production again${message}. The current tip is pinned first.`,
    confirmLabel: "Roll back",
  };
}

function frameLine(frame: StreamFrame): string {
  const stamp = new Date().toISOString().slice(11, 19);
  try {
    const parsed = JSON.parse(frame.data) as Record<string, unknown>;
    const status = typeof parsed["status"] === "string" ? parsed["status"] : "";
    const sha = typeof parsed["sha"] === "string" ? shortSha(parsed["sha"]) : "";
    const error = typeof parsed["error"] === "string" ? parsed["error"] : "";
    if (status !== "") {
      return `[${stamp}] ${status}${sha === "" ? "" : ` ${sha}`}${error === "" ? "" : `: ${error}`}`;
    }
  } catch {
    // Not JSON: keep the raw frame text below.
  }
  return `[${stamp}] ${frame.event === "message" ? "stream" : frame.event} ${frame.data}`;
}

export default function DeploymentDetailPage() {
  const route = useConsoleRoute();
  const params = useParams<{ deployment?: string }>();
  const { instanceId, projectRef, runnerUrl } = route;
  const deploymentId = params.deployment ?? "";
  const canDeploy = hasScope("project:deploy");

  const attempt = atom<DeploymentAttempt | null>(null);
  const project = atom<ProjectDeployView | null>(null);
  const log = atom("");
  const streamLines = atom<string[]>([]);
  const loading = atom(true);
  const failure = atom<Failure | null>(null);
  const streaming = atom(false);
  const streamController = atom<AbortController | null>(null);
  const pending = atom<PendingAction | null>(null);
  const confirm = atom<OpsConfirm>(OpsConfirm.Idle());
  const notifier = createNotifier();

  async function load(): Promise<void> {
    loading.set(true);
    failure.set(null);
    try {
      const [detail, projectInfo, logInfo] = await Promise.all([
        getDeploymentAttempt(runnerUrl, projectRef, deploymentId),
        getProjectDeploys(runnerUrl, projectRef).catch(() => null),
        deploymentLog(runnerUrl, projectRef, deploymentId).catch(() => null),
      ]);
      attempt.set(detail);
      project.set(projectInfo);
      log.set(logInfo?.log ?? "");
    } catch (error) {
      failure.set(failureOf(error));
    } finally {
      loading.set(false);
    }
  }

  async function refreshAttempt(controller: AbortController): Promise<void> {
    try {
      const detail = await getDeploymentAttempt(runnerUrl, projectRef, deploymentId);
      attempt.set(detail);
      if (!isInFlight(detail.status)) {
        controller.abort();
        streaming.set(false);
        const logInfo = await deploymentLog(runnerUrl, projectRef, deploymentId).catch(() => null);
        if (logInfo !== null) {
          log.set(logInfo.log);
        }
      }
    } catch {
      // A transient poll failure leaves the last known state on screen.
    }
  }

  async function followStream(): Promise<void> {
    if (deploymentId === "") {
      return;
    }
    streamController()?.abort();
    const controller = new AbortController();
    streamController.set(controller);
    streaming.set(true);
    try {
      for await (const frame of readStream(
        runnerUrl,
        `/api/v1/projects/${encodeURIComponent(projectRef)}/deployments/${encodeURIComponent(deploymentId)}/stream`,
        { signal: controller.signal },
      )) {
        if (controller.signal.aborted) {
          return;
        }
        const next = [...streamLines(), frameLine(frame)];
        streamLines.set(next.length > STREAM_TAIL ? next.slice(next.length - STREAM_TAIL) : next);
        void refreshAttempt(controller);
      }
    } catch {
      if (!controller.signal.aborted) {
        await refreshAttempt(controller);
      }
    } finally {
      if (streamController() === controller) {
        streamController.set(null);
        streaming.set(false);
      }
    }
  }

  watch.once(() => {
    void (async () => {
      await load();
      const detail = attempt();
      if (detail !== null && isInFlight(detail.status)) {
        void followStream();
      }
    })();
    return () => {
      streamController()?.abort();
    };
  });

  function openPending(kind: PendingAction["kind"]): void {
    const detail = attempt();
    if (detail === null) {
      return;
    }
    const target = deploymentTarget(detail.sourceRef);
    const commitMessage = (detail.commitMessage ?? "").trim().split(/\r?\n/, 1)[0]?.trim() ?? "";
    pending.set({
      kind,
      sha: detail.sha ?? "",
      commitMessage,
      targetLabel: target.label,
      deploymentId: detail.id,
      idempotencyKey: newIdempotencyKey(),
    });
    confirm.set(opsStarted(`deployment.${kind}`, `${kind} ${shortSha(detail.sha)}`));
  }

  function closeConfirm(): void {
    if (confirm()._tag === "Sending") {
      return;
    }
    confirm.set(opsCancelled(confirm()));
    confirm.set(opsDismissed(confirm()));
    pending.set(null);
  }

  async function runConfirmed(): Promise<void> {
    const action = pending();
    const state = confirm();
    if (action === null || (state._tag !== "Confirming" && state._tag !== "Failed")) {
      return;
    }
    confirm.set(opsConfirmed(state));
    const sending = confirm();
    if (sending._tag !== "Sending") {
      return;
    }
    try {
      if (action.kind === "rollback") {
        await rollbackTarget(runnerUrl, projectRef, { sha: action.sha });
        notifier.notify(`Rollback to ${shortSha(action.sha)} queued.`);
      } else if (action.kind === "promote") {
        await promoteDeployment(runnerUrl, projectRef, action.sha, action.idempotencyKey);
        notifier.notify(`Promotion of ${shortSha(action.sha)} queued.`);
      } else {
        const updated = await cancelDeployment(runnerUrl, projectRef, action.deploymentId);
        attempt.set(updated);
        streamController()?.abort();
        streaming.set(false);
        notifier.notify("Deployment cancelled.");
        const logInfo = await deploymentLog(runnerUrl, projectRef, action.deploymentId).catch(
          () => null,
        );
        if (logInfo !== null) {
          log.set(logInfo.log);
        }
      }
      confirm.set(opsSucceeded(sending));
      confirm.set(opsDismissed(confirm()));
      pending.set(null);
      if (action.kind !== "cancel") {
        void load();
      }
    } catch (error) {
      const problem = failureOf(error) ?? { status: 0, code: "error", message: String(error) };
      confirm.set(opsFailed(sending, `${problem.code}: ${problem.message}`));
    }
  }

  const detail = attempt();
  const projectInfo = project();
  const timeline = detail === null ? null : deploymentTimeline(detail);
  const row = detail === null ? null : deploymentRow(detail);
  const target = detail === null ? null : deploymentTarget(detail.sourceRef);
  const inFlight = detail !== null && isInFlight(detail.status);
  const logText = [log(), ...streamLines()].filter((part) => part.trim() !== "").join("\n");
  const action = pending();
  const confirmState = confirm();
  const dialogOpen =
    action !== null &&
    (confirmState._tag === "Confirming" ||
      confirmState._tag === "Sending" ||
      confirmState._tag === "Failed");
  const dialogCopy = action === null ? null : actionCopy(action);
  const dialogBusy = confirmState._tag === "Sending";
  const dialogError = confirmState._tag === "Failed" ? confirmState.error : null;
  const servingSha = projectInfo?.servingSha ?? "";
  const alreadyServing = detail !== null && servingSha !== "" && servingSha === detail.sha;

  return (
    <div class={stylex.attrs(styles.stack).class}>
      <div class={stylex.attrs(styles.backRow).class}>
        <Link
          href={projectHref(instanceId, projectRef, "deployments")}
          class={stylex.attrs(styles.backLink).class}
        >
          Back to deployments
        </Link>
      </div>

      <FailureNote error={failure()} scope="project:read" title="Deployment read failed" />

      {loading() && detail === null ? (
        <LoadingRows count={3} />
      ) : detail === null ? null : (
        <div class={stylex.attrs(styles.stack).class}>
          <PageHeader
            title={`Deployment ${shortSha(detail.sha)}`}
            description={`${target?.label ?? "Unknown target"} · ${detail.intent || "deploy"}`}
            actions={
              <Row>
                <Status status={detail.status} />
                {detail.sha === "" ? null : <CopyChip value={detail.sha} display="Copy SHA" />}
                {canDeploy &&
                target?.kind === "production" &&
                detail.sha !== "" &&
                !inFlight &&
                !alreadyServing ? (
                  <button
                    type="button"
                    class={button({ variant: "outline", size: "sm" })}
                    onclick={() => openPending("rollback")}
                  >
                    Rollback to this
                  </button>
                ) : null}
                {canDeploy &&
                target?.kind === "preview" &&
                detail.sha !== "" &&
                !inFlight &&
                isReady(detail.status) ? (
                  <button
                    type="button"
                    class={button({ variant: "default", size: "sm" })}
                    onclick={() => openPending("promote")}
                  >
                    Promote to production
                  </button>
                ) : null}
                {canDeploy && inFlight ? (
                  <button
                    type="button"
                    class={button({ variant: "destructive", size: "sm" })}
                    onclick={() => openPending("cancel")}
                  >
                    Cancel
                  </button>
                ) : null}
              </Row>
            }
          />

          <Panel>
            <div class={stylex.attrs(styles.facts).class}>
              <div class={stylex.attrs(styles.fact).class}>
                <span class={stylex.attrs(styles.factLabel).class}>Commit</span>
                <span class={stylex.attrs(styles.factValue).class}>
                  {detail.sha === "" ? (
                    <Muted>No SHA recorded</Muted>
                  ) : (
                    <CopyChip value={detail.sha} display={shortSha(detail.sha)} />
                  )}
                  {row !== null && row.commitMessage !== "" ? (
                    <span title={row.commitMessage}>{row.commitMessage}</span>
                  ) : null}
                </span>
              </div>
              <div class={stylex.attrs(styles.fact).class}>
                <span class={stylex.attrs(styles.factLabel).class}>Target</span>
                <span class={stylex.attrs(styles.factValue).class}>{row?.targetLabel ?? "—"}</span>
              </div>
              <div class={stylex.attrs(styles.fact).class}>
                <span class={stylex.attrs(styles.factLabel).class}>Actor</span>
                <span class={stylex.attrs(styles.factValue).class}>{row?.actor ?? "—"}</span>
              </div>
              <div class={stylex.attrs(styles.fact).class}>
                <span class={stylex.attrs(styles.factLabel).class}>Started</span>
                <span
                  class={stylex.attrs(styles.factValue).class}
                  title={absoluteTime(detail.createdAt)}
                >
                  {detail.createdAt === "" ? "—" : timeAgo(detail.createdAt)}
                </span>
              </div>
              <div class={stylex.attrs(styles.fact).class}>
                <span class={stylex.attrs(styles.factLabel).class}>Duration</span>
                <span class={stylex.attrs(styles.factValue).class}>
                  {row?.durationLabel ?? "—"}
                </span>
              </div>
              <div class={stylex.attrs(styles.fact).class}>
                <span class={stylex.attrs(styles.factLabel).class}>Deployment</span>
                <span class={stylex.attrs(styles.factValue).class}>
                  <KitMono title={detail.id}>{detail.id}</KitMono>
                </span>
              </div>
            </div>
          </Panel>

          <Section title="Status">
            <Panel>
              <div class={stylex.attrs(styles.timelineWrap).class}>
                {timeline === null ? null : (
                  <ol class={stylex.attrs(styles.timeline).class}>
                    {timeline.stages.map((stage) => (
                      <li key={stage.key} class={stylex.attrs(styles.stage).class}>
                        <Dot
                          status={
                            stage.state === "done"
                              ? "serving"
                              : stage.state === "current"
                                ? "building"
                                : "idle"
                          }
                        />
                        <span>{stage.label}</span>
                        {stage.at === undefined ? null : (
                          <span
                            class={stylex.attrs(styles.stageTime).class}
                            title={absoluteTime(stage.at)}
                          >
                            {timeAgo(stage.at)}
                          </span>
                        )}
                      </li>
                    ))}
                    {timeline.outcome === null ? null : (
                      <li class={stylex.attrs(styles.stage).class}>
                        <Dot
                          status={
                            timeline.outcome.tone === "ok"
                              ? "serving"
                              : timeline.outcome.tone === "bad"
                                ? "failed"
                                : "idle"
                          }
                        />
                        <span>{timeline.outcome.label}</span>
                        {timeline.outcome.at === undefined ? null : (
                          <span
                            class={stylex.attrs(styles.stageTime).class}
                            title={absoluteTime(timeline.outcome.at)}
                          >
                            {timeAgo(timeline.outcome.at)}
                          </span>
                        )}
                      </li>
                    )}
                  </ol>
                )}
                {detail.error === undefined ||
                detail.error === null ||
                detail.error === "" ? null : (
                  <Note tone="destructive" title="Close reason">
                    {detail.error}
                  </Note>
                )}
              </div>
            </Panel>
          </Section>

          <Section
            title="Log"
            aside={streaming() ? <Status status="building" label="Streaming" /> : undefined}
          >
            <Panel>
              {logText === "" ? (
                <div class={stylex.attrs(styles.logWrap).class}>
                  <p class={stylex.attrs(styles.logEmpty).class}>
                    {inFlight
                      ? "Waiting for the first log lines."
                      : "No log recorded for this deployment."}
                  </p>
                </div>
              ) : (
                <div class={stylex.attrs(styles.logWrap).class}>
                  <pre class={stylex.attrs(styles.logLine).class}>{logText}</pre>
                </div>
              )}
            </Panel>
          </Section>
        </div>
      )}

      <ConfirmDialog
        open={dialogOpen && dialogCopy !== null}
        title={dialogCopy?.title ?? ""}
        description={dialogCopy?.description ?? ""}
        confirmLabel={dialogCopy?.confirmLabel ?? "Confirm"}
        busy={dialogBusy}
        error={dialogError}
        destructive={dialogCopy?.destructive === true}
        onConfirm={() => void runConfirmed()}
        onClose={closeConfirm}
      />

      <ToastRegion message={notifier.message()} />
    </div>
  );
}
