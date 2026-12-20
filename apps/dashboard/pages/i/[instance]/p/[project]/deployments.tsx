// Deployments tab: full keyset-paginated deploy history with status and
// target filters, live row refresh from the project event stream, and row
// actions (inspect, rollback to this, promote preview to production).

import { useRouter } from "@ilha/void";
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { label } from "coatx/label";
import { nativeSelect } from "coatx/native-select";
import { colors } from "coatx/tokens.stylex";
import { atom, watch } from "ilha";

import { Blank, Panel, Section, Status, LoadingRows } from "../../../../_shared/ui/ui.tsx";
import {
  DEPLOYMENT_STATUS_FILTERS,
  deploymentFilters,
  deploymentRow,
  deploymentStatusLabel,
  isReady,
  mergeDeploymentRows,
  promoteDeployment,
  targetFilterChoices,
  type DeploymentAttempt,
  type DeploymentRow,
  type FilterChoice,
} from "../../../../_deployments/api-deploys.ts";
import { hasScope, readSession } from "../../../../_console/console.ts";
import { shortSha } from "../../../../_shared/runner/format.ts";
import {
  opsCancelled,
  opsConfirmed,
  opsDismissed,
  opsFailed,
  opsStarted,
  opsSucceeded,
  OpsConfirm,
} from "../../../../_project/machines.ts";
import { getProject } from "../../../../_instance/client.ts";
import {
  listDeployments,
  newIdempotencyKey,
  rollbackTarget,
} from "../../../../_deployments/client.ts";
import { listTargets } from "../../../../_observability/client.ts";
import { readStream } from "../../../../_shared/runner/stream.ts";
import { projectHref, useConsoleRoute } from "../../../../_console/route.ts";
import {
  ConfirmDialog,
  FailureNote,
  failureOf,
  type Failure,
} from "../../../../_shared/ui/feedback.tsx";
import {
  createNotifier,
  DeploymentList,
  ToastRegion,
  type RowMenuAction,
} from "../../../../_deployments/ui.tsx";
import type { Project, TargetSummary } from "../../../../_shared/runner/api.ts";
import {
  DeploymentsSubNav,
  deriveGitUrl,
  gitDeployCommands,
  voidDeployCommands,
} from "../../../../_project/ui.tsx";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "1rem",
  },
  toolbar: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "flex-end",
    gap: "0.75rem",
    padding: "0.75rem 1rem",
    borderRadius: "0.625rem",
    borderWidth: 1,
    borderStyle: "solid",
    borderColor: colors.border,
    backgroundColor: colors.card,
  },
  filterField: {
    display: "flex",
    flexDirection: "column",
    gap: "0.3rem",
    minWidth: "10rem",
  },
  live: {
    marginInlineStart: "auto",
    display: "flex",
    alignItems: "center",
    paddingBlock: "0.35rem",
  },
  loadMore: {
    display: "flex",
    justifyContent: "center",
    paddingBlock: "0.25rem",
  },
  emptyBody: {
    display: "flex",
    flexDirection: "column",
    gap: "0.75rem",
    padding: "1rem",
  },
  emptyTitle: {
    fontSize: "0.875rem",
    color: colors.foreground,
  },
  snippetGrid: {
    display: "grid",
    gap: "0.75rem",
    gridTemplateColumns: "repeat(auto-fit, minmax(16rem, 1fr))",
  },
  snippetCard: {
    display: "flex",
    flexDirection: "column",
    gap: "0.5rem",
    padding: "0.75rem 0.875rem",
    borderRadius: "0.5rem",
    borderWidth: 1,
    borderStyle: "solid",
    borderColor: colors.border,
    backgroundColor: colors.muted,
    minWidth: 0,
  },
  snippetTitle: {
    fontSize: "0.8125rem",
    fontWeight: 600,
    color: colors.foreground,
  },
  snippetNote: {
    fontSize: "0.75rem",
    color: colors.mutedForeground,
  },
  snippetCode: {
    margin: 0,
    fontFamily: "var(--font-mono)",
    fontSize: "0.75rem",
    lineHeight: 1.6,
    color: colors.mutedForeground,
    overflowX: "auto",
    whiteSpace: "pre",
  },
});

function projectSection(pathname: string): string {
  const parts = pathname.split("/").filter((part) => part !== "");
  if (parts[0] !== "i" || parts[2] !== "p" || parts[4] === undefined) {
    return "";
  }
  return parts.slice(4).join("/");
}

interface PendingAction {
  kind: "rollback" | "promote";
  sha: string;
  commitMessage: string;
  targetLabel: string;
  idempotencyKey: string;
}

function actionCopy(action: PendingAction): {
  title: string;
  description: string;
  confirmLabel: string;
} {
  const sha = shortSha(action.sha);
  if (action.kind === "promote") {
    return {
      title: "Promote to production",
      description: `Deploy ${sha} from ${action.targetLabel} to production${action.commitMessage === "" ? "" : ` (${action.commitMessage})`}.`,
      confirmLabel: "Promote",
    };
  }
  return {
    title: "Roll back production",
    description: `Serve ${sha} on production again${action.commitMessage === "" ? "" : ` (${action.commitMessage})`}. The current tip is pinned first.`,
    confirmLabel: "Roll back",
  };
}

export default function DeploymentsPage() {
  const route = useConsoleRoute();
  const router = useRouter();
  const { instanceId, projectRef, runnerUrl } = route;
  const canDeploy = hasScope("project:deploy");

  const initialStatusParam = router.query.get("status") ?? "";
  const initialStatus = DEPLOYMENT_STATUS_FILTERS.includes(initialStatusParam)
    ? initialStatusParam
    : "";
  const statusFilter = atom(initialStatus);
  const targetFilter = atom(router.query.get("target") ?? "");
  const targets = atom<TargetSummary[]>([]);
  const deployments = atom<DeploymentAttempt[]>([]);
  const project = atom<Project | null>(null);
  const nextCursor = atom<string | null>(null);
  const loading = atom(true);
  const loadingMore = atom(false);
  const failure = atom<Failure | null>(null);
  const live = atom(false);
  const pending = atom<PendingAction | null>(null);
  const confirm = atom<OpsConfirm>(OpsConfirm.Idle());
  const notifier = createNotifier();

  let loadToken = 0;

  async function loadFirst(): Promise<void> {
    const token = (loadToken += 1);
    loading.set(true);
    failure.set(null);
    try {
      const [page, targetList, projectRow] = await Promise.all([
        listDeployments(
          runnerUrl,
          projectRef,
          deploymentFilters({ status: statusFilter(), targetId: targetFilter() }),
        ),
        listTargets(runnerUrl, projectRef).catch((): TargetSummary[] => []),
        getProject(runnerUrl, projectRef).catch((): Project | null => null),
      ]);
      if (token !== loadToken) {
        return;
      }
      deployments.set(page.deployments as DeploymentAttempt[]);
      nextCursor.set(page.nextCursor ?? null);
      targets.set(targetList);
      project.set(projectRow);
    } catch (error) {
      if (token === loadToken) {
        failure.set(failureOf(error));
      }
    } finally {
      if (token === loadToken) {
        loading.set(false);
      }
    }
  }

  async function loadMore(): Promise<void> {
    const cursor = nextCursor();
    if (cursor === null || loadingMore()) {
      return;
    }
    const token = loadToken;
    loadingMore.set(true);
    try {
      const page = await listDeployments(
        runnerUrl,
        projectRef,
        deploymentFilters({
          cursor,
          status: statusFilter(),
          targetId: targetFilter(),
        }),
      );
      if (token !== loadToken) {
        return;
      }
      deployments.set(
        mergeDeploymentRows(deployments(), page.deployments as DeploymentAttempt[], statusFilter()),
      );
      nextCursor.set(page.nextCursor ?? null);
    } catch (error) {
      if (token === loadToken) {
        failure.set(failureOf(error));
      }
    } finally {
      loadingMore.set(false);
    }
  }

  async function refreshLive(): Promise<void> {
    const token = loadToken;
    try {
      const page = await listDeployments(
        runnerUrl,
        projectRef,
        deploymentFilters({ status: statusFilter(), targetId: targetFilter() }),
      );
      if (token !== loadToken) {
        return;
      }
      deployments.set(
        mergeDeploymentRows(deployments(), page.deployments as DeploymentAttempt[], statusFilter()),
      );
    } catch {
      // Live refresh stays quiet; explicit loads surface failures.
    }
  }

  watch.once(() => {
    void loadFirst();
    const controller = new AbortController();
    let refreshTimer: ReturnType<typeof setTimeout> | undefined;
    const scheduleRefresh = (): void => {
      clearTimeout(refreshTimer);
      refreshTimer = setTimeout(() => void refreshLive(), 300);
    };
    void (async () => {
      try {
        for await (const frame of readStream(
          runnerUrl,
          `/api/v1/events/stream?projectId=${encodeURIComponent(projectRef)}`,
          { signal: controller.signal },
        )) {
          if (frame.event === "" && frame.data === "") {
            continue;
          }
          live.set(true);
          scheduleRefresh();
        }
      } catch {
        if (!controller.signal.aborted) {
          live.set(false);
        }
      }
      if (!controller.signal.aborted) {
        live.set(false);
      }
    })();
    return () => {
      controller.abort();
      clearTimeout(refreshTimer);
    };
  });

  function changeStatus(value: string): void {
    statusFilter.set(value);
    void loadFirst();
  }

  function changeTarget(value: string): void {
    targetFilter.set(value);
    void loadFirst();
  }

  function clearFilters(): void {
    statusFilter.set("");
    targetFilter.set("");
    void loadFirst();
  }

  function deploymentHref(id: string): string {
    return projectHref(instanceId, projectRef, `deployments/${encodeURIComponent(id)}`);
  }

  function copySha(sha: string): void {
    if (sha === "") {
      return;
    }
    if (typeof navigator === "undefined" || navigator.clipboard === undefined) {
      notifier.notify("Clipboard unavailable.", "destructive");
      return;
    }
    void navigator.clipboard.writeText(sha).then(
      () => notifier.notify("SHA copied."),
      () => notifier.notify("Copy failed.", "destructive"),
    );
  }

  function startRollback(row: DeploymentRow): void {
    if (row.sha === "") {
      return;
    }
    pending.set({
      kind: "rollback",
      sha: row.sha,
      commitMessage: row.commitMessage,
      targetLabel: "Production",
      idempotencyKey: newIdempotencyKey(),
    });
    confirm.set(opsStarted("project.rollback", `Roll back production to ${row.shortSha}.`));
  }

  function startPromote(row: DeploymentRow): void {
    if (row.sha === "") {
      return;
    }
    pending.set({
      kind: "promote",
      sha: row.sha,
      commitMessage: row.commitMessage,
      targetLabel: row.targetLabel,
      idempotencyKey: newIdempotencyKey(),
    });
    confirm.set(opsStarted("project.promote", `Promote ${row.shortSha} to production.`));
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
      } else {
        await promoteDeployment(runnerUrl, projectRef, action.sha, action.idempotencyKey);
        notifier.notify(`Promotion of ${shortSha(action.sha)} queued.`);
      }
      confirm.set(opsSucceeded(sending));
      confirm.set(opsDismissed(confirm()));
      pending.set(null);
      void loadFirst();
    } catch (error) {
      const problem = failureOf(error) ?? { status: 0, code: "error", message: String(error) };
      confirm.set(opsFailed(sending, `${problem.code}: ${problem.message}`));
    }
  }

  function rowActions(row: DeploymentRow): RowMenuAction[] {
    const actions: RowMenuAction[] = [
      {
        key: "inspect",
        label: "Inspect",
        onSelect: () => void router.visit(deploymentHref(row.id)),
      },
    ];
    if (canDeploy && row.targetKind === "production" && row.sha !== "") {
      actions.push({
        key: "rollback",
        label: "Rollback to this",
        onSelect: () => startRollback(row),
      });
    }
    if (canDeploy && row.targetKind === "preview" && row.sha !== "" && isReady(row.status)) {
      actions.push({
        key: "promote",
        label: "Promote to production",
        onSelect: () => startPromote(row),
      });
    }
    actions.push({
      key: "copy",
      label: "Copy SHA",
      onSelect: () => copySha(row.sha),
    });
    return actions;
  }

  const attempts = deployments();
  const rowModels = attempts.map((attempt) => deploymentRow(attempt));
  const hasFilters = statusFilter() !== "" || targetFilter() !== "";
  const baseChoices = targetFilterChoices(targets());
  const targetChoices: FilterChoice[] =
    targetFilter() !== "" && !baseChoices.some((choice) => choice.value === targetFilter())
      ? [...baseChoices, { value: targetFilter(), label: `Target ${targetFilter()}` }]
      : baseChoices;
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
  const apiOrigin = readSession()?.apiOrigin ?? "";
  const projectRow = project();
  const gitUrl = deriveGitUrl(
    apiOrigin,
    projectRow?.slug ?? projectRef,
    projectRow?.gitUrl,
    projectRow?.sourceMode,
  );
  const gitCommands = gitDeployCommands(gitUrl);
  const voidCommands = voidDeployCommands(apiOrigin);

  return (
    <div class={stylex.attrs(styles.stack).class}>
      <DeploymentsSubNav
        section={projectSection(router.path)}
        instanceId={instanceId}
        projectRef={projectRef}
      />
      <Section
        title="Deployments"
        aside={<Status status={live() ? "ok" : "idle"} label={live() ? "Live" : "Connecting"} />}
      >
        <div class={stylex.attrs(styles.toolbar).class}>
          <div class={stylex.attrs(styles.filterField).class}>
            <label class={label()} for="deployments-status">
              Status
            </label>
            <select
              id="deployments-status"
              class={nativeSelect()}
              value={statusFilter()}
              onchange={(event) => changeStatus((event.target as HTMLSelectElement).value)}
            >
              {DEPLOYMENT_STATUS_FILTERS.map((statusValue) => (
                <option key={`status:${statusValue}`} value={statusValue}>
                  {statusValue === "" ? "All statuses" : deploymentStatusLabel(statusValue)}
                </option>
              ))}
            </select>
          </div>
          <div class={stylex.attrs(styles.filterField).class}>
            <label class={label()} for="deployments-target">
              Target
            </label>
            <select
              id="deployments-target"
              class={nativeSelect()}
              value={targetFilter()}
              onchange={(event) => changeTarget((event.target as HTMLSelectElement).value)}
            >
              {targetChoices.map((choice) => (
                <option key={`target:${choice.value}`} value={choice.value}>
                  {choice.label}
                </option>
              ))}
            </select>
          </div>
        </div>
      </Section>

      <FailureNote error={failure()} scope="project:read" title="Deployments failed" />

      {loading() && attempts.length === 0 ? (
        <LoadingRows count={4} />
      ) : attempts.length === 0 && failure() === null ? (
        <Panel>
          {hasFilters ? (
            <Blank
              text="No deployments match these filters."
              action={
                <button
                  type="button"
                  class={button({ variant: "outline", size: "sm" })}
                  onclick={clearFilters}
                >
                  Clear filters
                </button>
              }
            />
          ) : (
            <div class={stylex.attrs(styles.emptyBody).class}>
              <span class={stylex.attrs(styles.emptyTitle).class}>No deployments yet.</span>
              <div class={stylex.attrs(styles.snippetGrid).class}>
                <div class={stylex.attrs(styles.snippetCard).class}>
                  <span class={stylex.attrs(styles.snippetTitle).class}>Deploy with Git</span>
                  {gitUrl === null ? (
                    <span class={stylex.attrs(styles.snippetNote).class}>
                      Git push disabled on this instance
                    </span>
                  ) : (
                    <pre class={stylex.attrs(styles.snippetCode).class}>
                      {gitCommands.join("\n")}
                    </pre>
                  )}
                </div>
                <div class={stylex.attrs(styles.snippetCard).class}>
                  <span class={stylex.attrs(styles.snippetTitle).class}>Deploy with Void CLI</span>
                  <pre class={stylex.attrs(styles.snippetCode).class}>
                    {voidCommands.join("\n")}
                  </pre>
                </div>
              </div>
            </div>
          )}
        </Panel>
      ) : attempts.length === 0 ? null : (
        <Panel>
          <DeploymentList
            rows={rowModels}
            hrefFor={(row) => deploymentHref(row.id)}
            menuActions={rowActions}
          />
        </Panel>
      )}

      {nextCursor() === null ? null : (
        <div class={stylex.attrs(styles.loadMore).class}>
          <button
            type="button"
            class={button({ variant: "outline" })}
            disabled={loadingMore()}
            onclick={() => void loadMore()}
          >
            {loadingMore() ? "Loading…" : "Load more"}
          </button>
        </div>
      )}

      <ConfirmDialog
        open={dialogOpen && dialogCopy !== null}
        title={dialogCopy?.title ?? ""}
        description={dialogCopy?.description ?? ""}
        confirmLabel={dialogCopy?.confirmLabel ?? "Confirm"}
        busy={dialogBusy}
        error={dialogError}
        onConfirm={() => void runConfirmed()}
        onClose={closeConfirm}
      />

      <ToastRegion message={notifier.message()} />
    </div>
  );
}
