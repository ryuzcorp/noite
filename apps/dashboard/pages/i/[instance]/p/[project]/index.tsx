// Project Overview tab: repository origin and service shortcuts, production
// actions, 24 h KPI strip from metrics, recent deployments, previews and a
// resource count summary. The project header/tabs come from the scoped layout.

import { Link, useRouter } from "@ilha/void";
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { label } from "coatx/label";
import { nativeSelect } from "coatx/native-select";
import { colors } from "coatx/tokens.stylex";
import { atom, watch } from "ilha";

import {
  Blank,
  Kpi,
  KpiStrip,
  Mono,
  Muted,
  Panel,
  Section,
  Status,
  LoadingRows,
} from "../../../../_shared/ui/ui.tsx";
import { CodeBlock } from "../../../../_instance/ui.tsx";
import type { WorkloadIdentity } from "../../../../_shared/runner/api.ts";
import {
  deploymentRow,
  deploymentTarget,
  getPreviewDetail,
  getProjectDeploys,
  isReady,
  listKvBindings,
  metricKpis,
  promoteDeployment,
  type DeploymentAttempt,
  type DeploymentRow,
  type PreviewDetail,
  type ProjectDeployView,
} from "../../../../_deployments/api-deploys.ts";
import { hasScope, readSession } from "../../../../_console/console.ts";
import {
  absoluteTime,
  compact,
  duration,
  percent,
  shortSha,
  timeAgo,
} from "../../../../_shared/runner/format.ts";
import { getMetrics, listTargets } from "../../../../_observability/client.ts";
import {
  listDeployments,
  newIdempotencyKey,
  rollbackTarget,
  triggerDeployment,
} from "../../../../_deployments/client.ts";
import { listBuckets, listDatabases, listDoClasses } from "../../../../_data/client.ts";
import { projectHref, useConsoleRoute } from "../../../../_console/route.ts";
import {
  opsCancelled,
  opsConfirmed,
  opsDismissed,
  opsFailed,
  opsStarted,
  opsSucceeded,
  OpsConfirm,
} from "../../../../_project/machines.ts";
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
import type { AppMetric, TargetSummary } from "../../../../_shared/runner/api.ts";
import { RepoOriginBar } from "../../../../_project/ui.tsx";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "1.25rem",
  },
  prodPanel: {
    display: "flex",
    flexDirection: "column",
    gap: "1rem",
    padding: "1rem 1.25rem",
    borderRadius: "0.625rem",
    borderWidth: 1,
    borderStyle: "solid",
    borderColor: colors.border,
    backgroundColor: colors.muted,
  },
  prodTop: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    justifyContent: "flex-end",
    gap: "0.75rem",
  },
  actions: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    gap: "0.5rem",
  },
  prodGrid: {
    display: "grid",
    gap: "0.75rem",
    gridTemplateColumns: "repeat(auto-fit, minmax(12rem, 1fr))",
  },
  metaCell: {
    display: "flex",
    flexDirection: "column",
    gap: "0.25rem",
    minWidth: 0,
  },
  metaLabel: {
    fontSize: "0.75rem",
    color: colors.mutedForeground,
  },
  metaValue: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    gap: "0.4rem",
    fontSize: "0.875rem",
    color: colors.foreground,
    minWidth: 0,
  },
  message: {
    fontSize: "0.8125rem",
    color: colors.mutedForeground,
    overflow: "hidden",
    textOverflow: "ellipsis",
    whiteSpace: "nowrap",
    minWidth: 0,
    maxWidth: "100%",
  },
  domains: {
    display: "flex",
    flexWrap: "wrap",
    gap: "0.35rem",
  },
  domain: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.75rem",
    paddingBlock: "0.1rem",
    paddingInline: "0.4rem",
    borderRadius: "0.35rem",
    borderWidth: 1,
    borderStyle: "solid",
    borderColor: colors.border,
    backgroundColor: colors.card,
    color: colors.foreground,
    textDecoration: "none",
  },
  twoCol: {
    display: "grid",
    gap: "1.25rem",
    gridTemplateColumns: "repeat(auto-fit, minmax(20rem, 1fr))",
    alignItems: "start",
  },
  previewList: {
    listStyle: "none",
    margin: 0,
    padding: 0,
  },
  previewRow: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    justifyContent: "space-between",
    gap: "0.5rem",
    paddingBlock: "0.625rem",
    paddingInline: "1rem",
    borderTopWidth: 1,
    borderTopStyle: "solid",
    borderTopColor: { default: colors.border, ":first-child": "transparent" },
    fontSize: "0.875rem",
  },
  previewLink: {
    color: { default: colors.foreground, ":hover": colors.primary },
    fontWeight: 500,
    textDecoration: { default: "none", ":hover": "underline" },
    fontFamily: "var(--font-mono)",
    fontSize: "0.8125rem",
  },
  previewSide: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    gap: "0.625rem",
    fontSize: "0.8125rem",
  },
  previewUrl: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.75rem",
    color: { default: colors.mutedForeground, ":hover": colors.primary },
    textDecoration: { default: "none", ":hover": "underline" },
  },
  resources: {
    display: "grid",
    gridTemplateColumns: "repeat(auto-fit, minmax(9rem, 1fr))",
  },
  resourceCell: {
    display: "flex",
    flexDirection: "column",
    gap: "0.25rem",
    padding: "0.75rem 1rem",
    color: colors.foreground,
    textDecoration: "none",
    fontSize: "0.8125rem",
    minWidth: 0,
    backgroundColor: { default: "transparent", ":hover": colors.muted },
  },
  resourceLabel: {
    fontSize: "0.75rem",
    color: colors.mutedForeground,
  },
  resourceCount: {
    fontSize: "1.125rem",
    fontWeight: 600,
    fontVariantNumeric: "tabular-nums",
    color: colors.foreground,
  },
  asideLink: {
    color: { default: colors.mutedForeground, ":hover": colors.foreground },
    fontSize: "0.8125rem",
    textDecoration: { default: "none", ":hover": "underline" },
  },
  serviceBar: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    gap: "0.5rem",
  },
  servicePill: {
    display: "inline-flex",
    alignItems: "center",
    paddingBlock: "0.3rem",
    paddingInline: "0.7rem",
    borderRadius: "999px",
    borderWidth: 1,
    borderStyle: "solid",
    borderColor: colors.border,
    backgroundColor: colors.card,
    color: { default: colors.foreground, ":hover": colors.primary },
    fontSize: "0.8125rem",
    textDecoration: { default: "none", ":hover": "underline" },
  },
  field: {
    display: "flex",
    flexDirection: "column",
    gap: "0.35rem",
  },
  emptyPanel: {
    padding: "0.25rem 0",
  },
  resourceMessage: {
    padding: "0.875rem 1rem",
  },
});

interface PreviewView {
  target: TargetSummary;
  url: string | null;
}

interface ResourceState {
  state: "loading" | "ready" | "scope";
  d1: number | null;
  r2: number | null;
  do: number | null;
  kv: number | null;
}

interface PendingAction {
  kind: "redeploy" | "rollback" | "promote";
  sha: string;
  commitMessage: string;
  targetLabel: string;
  idempotencyKey: string;
}

const SERVICE_LINKS: readonly { label: string; tab: string }[] = [
  { label: "Data", tab: "data" },
  { label: "Project sign-in", tab: "access" },
  { label: "Email", tab: "email" },
  { label: "Triggers", tab: "triggers" },
  { label: "CI", tab: "ci" },
];

const RESOURCE_LINKS: readonly {
  key: keyof Pick<ResourceState, "d1" | "r2" | "do" | "kv">;
  label: string;
  tab: string;
}[] = [
  { key: "d1", label: "D1 databases", tab: "data/d1" },
  { key: "r2", label: "R2 buckets", tab: "data/r2" },
  { key: "kv", label: "KV namespaces", tab: "data/kv" },
  { key: "do", label: "Durable Objects", tab: "data/do" },
];

function actionCopy(action: PendingAction): {
  title: string;
  description: string;
  confirmLabel: string;
} {
  const sha = shortSha(action.sha);
  if (action.kind === "redeploy") {
    return {
      title: "Redeploy production",
      description: `Queue another production deploy of ${sha}${action.commitMessage === "" ? "" : ` (${action.commitMessage})`}.`,
      confirmLabel: "Redeploy",
    };
  }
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

export default function ProjectOverviewPage() {
  const route = useConsoleRoute();
  const router = useRouter();
  const { instanceId, projectRef, runnerUrl } = route;
  const canDeploy = hasScope("project:deploy");
  const apiOrigin = readSession()?.apiOrigin ?? "";
  const canReadData = hasScope("project:data:read");

  const project = atom<ProjectDeployView | null>(null);
  const previewViews = atom<PreviewView[]>([]);
  const recent = atom<DeploymentAttempt[]>([]);
  const metrics = atom<AppMetric[]>([]);
  const resources = atom<ResourceState>({
    state: "loading",
    d1: null,
    do: null,
    kv: null,
    r2: null,
  });
  const loading = atom(true);
  const failure = atom<Failure | null>(null);
  const pending = atom<PendingAction | null>(null);
  const confirm = atom<OpsConfirm>(OpsConfirm.Idle());
  const rollbackOpen = atom(false);
  const rollbackSha = atom("");
  const rollbackBusy = atom(false);
  const rollbackError = atom<string | null>(null);
  const notifier = createNotifier();

  let loadToken = 0;

  async function loadPreviews(targetList: readonly TargetSummary[]): Promise<void> {
    const previews = targetList.filter((target) => target.kind === "preview");
    const views = await Promise.all(
      previews.map(async (target): Promise<PreviewView> => {
        try {
          const detail: PreviewDetail = await getPreviewDetail(runnerUrl, projectRef, target.id);
          return { target, url: detail.url };
        } catch {
          return { target, url: null };
        }
      }),
    );
    previewViews.set(views);
  }

  async function loadResources(): Promise<void> {
    if (!canReadData) {
      resources.set({ state: "scope", d1: null, do: null, kv: null, r2: null });
      return;
    }
    resources.set({ state: "loading", d1: null, do: null, kv: null, r2: null });
    const [d1, r2, doResult, kv] = await Promise.allSettled([
      listDatabases(runnerUrl, projectRef),
      listBuckets(runnerUrl, projectRef),
      listDoClasses(runnerUrl, projectRef),
      listKvBindings(runnerUrl, projectRef),
    ]);
    resources.set({
      state: "ready",
      d1: d1.status === "fulfilled" ? d1.value.databases.length : null,
      r2: r2.status === "fulfilled" ? r2.value.buckets.length : null,
      do: doResult.status === "fulfilled" ? doResult.value.classes.length : null,
      kv: kv.status === "fulfilled" ? kv.value.length : null,
    });
  }

  async function load(): Promise<void> {
    const token = (loadToken += 1);
    loading.set(true);
    failure.set(null);
    try {
      const [detail, targetList, page, metricRows] = await Promise.all([
        getProjectDeploys(runnerUrl, projectRef),
        listTargets(runnerUrl, projectRef).catch((): TargetSummary[] => []),
        listDeployments(runnerUrl, projectRef, { limit: 10 }).catch(() => ({
          deployments: [] as DeploymentAttempt[],
        })),
        getMetrics(runnerUrl, projectRef, { hours: 24 }).catch((): AppMetric[] => []),
      ]);
      if (token !== loadToken) {
        return;
      }
      project.set(detail);
      recent.set(page.deployments as DeploymentAttempt[]);
      metrics.set(metricRows);
      void loadPreviews(targetList);
      void loadResources();
    } catch (error) {
      if (token !== loadToken) {
        return;
      }
      failure.set(failureOf(error));
    } finally {
      if (token === loadToken) {
        loading.set(false);
      }
    }
  }

  watch.once(() => {
    void load();
  });

  const detail = project();
  const lastDeployment = detail?.lastDeployment ?? null;
  const servingSha = detail?.servingSha ?? lastDeployment?.sha ?? "";
  const productionAttempts = recent().filter(
    (attempt) => deploymentTarget(attempt.sourceRef).kind === "production",
  );
  const servingAttempt = productionAttempts.find((attempt) => attempt.sha === servingSha);
  const commitMessage =
    (servingAttempt?.commitMessage ?? lastDeployment?.commitMessage ?? "")
      .trim()
      .split(/\r?\n/, 1)[0]
      ?.trim() ?? "";
  const deployedAt =
    lastDeployment?.updatedAt ??
    lastDeployment?.createdAt ??
    servingAttempt?.updatedAt ??
    servingAttempt?.createdAt ??
    "";
  const productionStatus =
    lastDeployment?.status !== undefined && lastDeployment.status !== ""
      ? lastDeployment.status
      : servingAttempt?.status !== undefined && servingAttempt.status !== ""
        ? servingAttempt.status
        : (detail?.status ?? "");
  const domains = detail?.domains ?? [];
  const kpis = metricKpis(metrics());
  const hasMetrics = metrics().length > 0;
  const recentRows: DeploymentRow[] = recent()
    .slice(0, 5)
    .map((attempt) => deploymentRow(attempt));
  const previews = previewViews();
  const resourceState = resources();
  const activeAction = pending();
  const confirmState = confirm();
  const dialogOpen =
    activeAction !== null &&
    (confirmState._tag === "Confirming" ||
      confirmState._tag === "Sending" ||
      confirmState._tag === "Failed");
  const dialogCopy = activeAction === null ? null : actionCopy(activeAction);
  const dialogBusy = confirmState._tag === "Sending";
  const dialogError = confirmState._tag === "Failed" ? confirmState.error : null;

  const rollbackCandidates: { sha: string; label: string }[] = [];
  const seenShas = new Set<string>();
  for (const attempt of productionAttempts) {
    const sha = attempt.sha ?? "";
    if (sha === "" || sha === servingSha || seenShas.has(sha)) {
      continue;
    }
    seenShas.add(sha);
    const message = (attempt.commitMessage ?? "").trim();
    rollbackCandidates.push({
      sha,
      label: `${shortSha(sha)}${message === "" ? "" : ` ${message}`}`,
    });
  }

  function deploymentsHref(targetId?: string): string {
    const base = projectHref(instanceId, projectRef, "deployments");
    return targetId === undefined ? base : `${base}?target=${encodeURIComponent(targetId)}`;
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

  function openRedeploy(): void {
    if (servingSha === "") {
      return;
    }
    pending.set({
      kind: "redeploy",
      sha: servingSha,
      commitMessage,
      targetLabel: "Production",
      idempotencyKey: newIdempotencyKey(),
    });
    confirm.set(opsStarted("project.redeploy", `Redeploy ${shortSha(servingSha)} to production.`));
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
      if (action.kind === "redeploy") {
        await triggerDeployment(runnerUrl, projectRef, {
          idempotencyKey: action.idempotencyKey,
          intent: "redeploy",
          sha: action.sha,
        });
        notifier.notify("Redeploy queued.");
      } else if (action.kind === "rollback") {
        await rollbackTarget(runnerUrl, projectRef, { sha: action.sha });
        notifier.notify(`Rollback to ${shortSha(action.sha)} queued.`);
      } else {
        await promoteDeployment(runnerUrl, projectRef, action.sha, action.idempotencyKey);
        notifier.notify(`Promotion of ${shortSha(action.sha)} queued.`);
      }
      confirm.set(opsSucceeded(sending));
      confirm.set(opsDismissed(confirm()));
      pending.set(null);
      void load();
    } catch (error) {
      const problem = failureOf(error) ?? { status: 0, code: "error", message: String(error) };
      confirm.set(opsFailed(sending, `${problem.code}: ${problem.message}`));
    }
  }

  function openRollbackPicker(): void {
    const first = rollbackCandidates[0];
    rollbackSha.set(first?.sha ?? "");
    rollbackError.set(null);
    rollbackOpen.set(true);
  }

  function closeRollbackPicker(): void {
    if (rollbackBusy()) {
      return;
    }
    rollbackOpen.set(false);
  }

  async function confirmRollbackPicker(): Promise<void> {
    const sha = rollbackSha();
    if (sha === "") {
      return;
    }
    rollbackBusy.set(true);
    rollbackError.set(null);
    try {
      await rollbackTarget(runnerUrl, projectRef, { sha });
      rollbackOpen.set(false);
      notifier.notify(`Rollback to ${shortSha(sha)} queued.`);
      void load();
    } catch (error) {
      const problem = failureOf(error) ?? { status: 0, code: "error", message: String(error) };
      rollbackError.set(`${problem.code}: ${problem.message}`);
    } finally {
      rollbackBusy.set(false);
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

  const previewItems = previews;

  return (
    <div class={stylex.attrs(styles.stack).class}>
      <FailureNote error={failure()} scope="project:read" title="Project read failed" />

      {loading() && detail === null ? (
        <LoadingRows count={3} />
      ) : detail === null ? null : (
        <div class={stylex.attrs(styles.stack).class}>
          <Section title="Repository">
            <RepoOriginBar
              project={detail}
              apiOrigin={apiOrigin}
              variant="card"
              instanceId={instanceId}
              projectRef={projectRef}
            />
            <div class={stylex.attrs(styles.serviceBar).class}>
              {SERVICE_LINKS.map((item) => (
                <Link
                  key={item.tab}
                  href={projectHref(instanceId, projectRef, item.tab)}
                  class={stylex.attrs(styles.servicePill).class}
                >
                  {item.label}
                </Link>
              ))}
            </div>
          </Section>

          <Section title="Production" aside={<Status status={productionStatus} />}>
            <div class={stylex.attrs(styles.prodPanel).class}>
              <div class={stylex.attrs(styles.prodTop).class}>
                <div class={stylex.attrs(styles.actions).class}>
                  {canDeploy ? (
                    <button
                      type="button"
                      class={button({ variant: "outline", size: "sm" })}
                      disabled={servingSha === ""}
                      onclick={openRedeploy}
                    >
                      Redeploy
                    </button>
                  ) : null}
                  {canDeploy ? (
                    <button
                      type="button"
                      class={button({ variant: "outline", size: "sm" })}
                      disabled={rollbackCandidates.length === 0}
                      onclick={openRollbackPicker}
                    >
                      Rollback…
                    </button>
                  ) : null}
                </div>
              </div>
              <div class={stylex.attrs(styles.prodGrid).class}>
                <div class={stylex.attrs(styles.metaCell).class}>
                  <span class={stylex.attrs(styles.metaLabel).class}>Latest commit</span>
                  <div class={stylex.attrs(styles.metaValue).class}>
                    {commitMessage === "" ? (
                      <Muted>{servingSha === "" ? "Nothing deployed" : "No commit message"}</Muted>
                    ) : (
                      <span class={stylex.attrs(styles.message).class} title={commitMessage}>
                        {commitMessage}
                      </span>
                    )}
                  </div>
                </div>
                <div class={stylex.attrs(styles.metaCell).class}>
                  <span class={stylex.attrs(styles.metaLabel).class}>Deployed</span>
                  <span
                    class={stylex.attrs(styles.metaValue).class}
                    title={absoluteTime(deployedAt)}
                  >
                    {deployedAt === ""
                      ? servingSha === ""
                        ? "Never"
                        : "Unknown"
                      : timeAgo(deployedAt)}
                  </span>
                </div>
                <div class={stylex.attrs(styles.metaCell).class}>
                  <span class={stylex.attrs(styles.metaLabel).class}>Domains</span>
                  {domains.length === 0 ? (
                    <span class={stylex.attrs(styles.metaValue).class}>
                      <Muted>No custom domains</Muted>
                      <Link
                        href={projectHref(instanceId, projectRef, "domains")}
                        class={stylex.attrs(styles.asideLink).class}
                      >
                        Add domain
                      </Link>
                    </span>
                  ) : (
                    <span class={stylex.attrs(styles.domains).class}>
                      {domains.map((domain) => (
                        <a
                          key={`domain:${domain}`}
                          href={`https://${domain}`}
                          target="_blank"
                          rel="noreferrer"
                          class={stylex.attrs(styles.domain).class}
                        >
                          {domain}
                        </a>
                      ))}
                    </span>
                  )}
                </div>
              </div>
            </div>
          </Section>

          <WorkloadIdentitySection identity={servingAttempt?.workloadIdentity ?? null} />

          <Section title="Last 24 hours">
            <KpiStrip>
              <Kpi
                label="Requests"
                value={hasMetrics ? compact(kpis.requests.total) : "—"}
                series={kpis.requests.series}
              />
              <Kpi
                label="Error rate"
                value={hasMetrics ? percent(kpis.errorRate.total) : "—"}
                series={kpis.errorRate.series}
              />
              <Kpi
                label="p95 latency"
                value={hasMetrics ? duration(kpis.p95.total) : "—"}
                series={kpis.p95.series}
              />
              <Kpi
                label="CPU"
                value={hasMetrics ? String(Math.round(kpis.cpu.total)) : "—"}
                unit="ms/req"
                series={kpis.cpu.series}
              />
            </KpiStrip>
          </Section>

          <div class={stylex.attrs(styles.twoCol).class}>
            <Section
              title="Recent deployments"
              aside={
                <Link href={deploymentsHref()} class={stylex.attrs(styles.asideLink).class}>
                  View all
                </Link>
              }
            >
              <Panel>
                {recentRows.length === 0 ? (
                  <Blank text="No deployments yet." cli="void deploy" />
                ) : (
                  <DeploymentList
                    rows={recentRows}
                    hrefFor={(row) => deploymentHref(row.id)}
                    menuActions={rowActions}
                  />
                )}
              </Panel>
            </Section>

            <Section title="Previews">
              <Panel>
                {previewItems.length === 0 ? (
                  <Blank text="No preview deployments yet." cli="void deploy --preview <branch>" />
                ) : (
                  <ul class={stylex.attrs(styles.previewList).class}>
                    {previewItems.map((preview) => {
                      const target = preview.target;
                      const previewStatus =
                        target.lastStatus !== undefined && target.lastStatus !== ""
                          ? target.lastStatus
                          : target.servingSha !== undefined
                            ? "serving"
                            : "queued";
                      return (
                        <li key={target.id} class={stylex.attrs(styles.previewRow).class}>
                          <Link
                            href={deploymentsHref(target.id)}
                            class={stylex.attrs(styles.previewLink).class}
                          >
                            {deploymentTarget(target.sourceRef).label}
                          </Link>
                          <span class={stylex.attrs(styles.previewSide).class}>
                            {preview.url === null ? null : (
                              <a
                                href={preview.url}
                                target="_blank"
                                rel="noreferrer"
                                class={stylex.attrs(styles.previewUrl).class}
                              >
                                {preview.url}
                              </a>
                            )}
                            <Status status={previewStatus} />
                          </span>
                        </li>
                      );
                    })}
                  </ul>
                )}
              </Panel>
            </Section>
          </div>

          <Section
            title="Resources"
            aside={
              <Link
                href={projectHref(instanceId, projectRef, "data")}
                class={stylex.attrs(styles.asideLink).class}
              >
                Open Data
              </Link>
            }
          >
            <Panel>
              {resourceState.state === "scope" ? (
                <div class={stylex.attrs(styles.resourceMessage).class}>
                  <Muted>Reading resource counts needs project:data:read.</Muted>
                </div>
              ) : resourceState.state === "loading" ? (
                <div class={stylex.attrs(styles.resourceMessage).class}>
                  <Muted>Reading resources…</Muted>
                </div>
              ) : (
                <div class={stylex.attrs(styles.resources).class}>
                  {RESOURCE_LINKS.map((item) => {
                    const count = resourceState[item.key];
                    return (
                      <Link
                        key={item.key}
                        href={projectHref(instanceId, projectRef, item.tab)}
                        class={stylex.attrs(styles.resourceCell).class}
                      >
                        <span class={stylex.attrs(styles.resourceLabel).class}>{item.label}</span>
                        <span class={stylex.attrs(styles.resourceCount).class}>
                          {count === null ? "—" : String(count)}
                        </span>
                      </Link>
                    );
                  })}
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
        onConfirm={() => void runConfirmed()}
        onClose={closeConfirm}
      />

      <ConfirmDialog
        open={rollbackOpen()}
        title="Roll back production"
        description={
          rollbackCandidates.length === 0
            ? "No other production deployment is available to roll back to."
            : "Pick a previous production deployment to serve again. The current tip is pinned first."
        }
        confirmLabel="Roll back"
        busy={rollbackBusy()}
        error={rollbackError()}
        confirmDisabled={rollbackCandidates.length === 0 || rollbackSha() === ""}
        onConfirm={() => void confirmRollbackPicker()}
        onClose={closeRollbackPicker}
      >
        {rollbackCandidates.length === 0 ? null : (
          <div class={stylex.attrs(styles.field).class}>
            <label class={label()} for="overview-rollback-sha">
              Deployment
            </label>
            <select
              id="overview-rollback-sha"
              class={nativeSelect()}
              value={rollbackSha()}
              onchange={(event) => rollbackSha.set((event.target as HTMLSelectElement).value)}
            >
              {rollbackCandidates.map((candidate) => (
                <option key={candidate.sha} value={candidate.sha}>
                  {candidate.label}
                </option>
              ))}
            </select>
          </div>
        )}
      </ConfirmDialog>

      <ToastRegion message={notifier.message()} />
    </div>
  );
}

function awsSnippet(issuer: string, subject: string): string {
  const provider = issuer.replace(/^https:\/\//, "");
  return `{
  "Version": "2012-10-17",
  "Statement": [{
    "Effect": "Allow",
    "Principal": { "Federated": "arn:aws:iam::<account-id>:oidc-provider/${provider}" },
    "Action": "sts:AssumeRoleWithWebIdentity",
    "Condition": { "StringEquals": {
      "${provider}:aud": "sts.amazonaws.com",
      "${provider}:sub": "${subject}"
    } }
  }]
}`;
}

function gcpSnippet(federatedIssuer: string, subject: string): string {
  return `gcloud iam workload-identity-pools providers create-oidc wl-provider \\
  --workload-identity-pool=projects/<number>/locations/global/workloadIdentityPools/<pool> \\
  --issuer-uri="${federatedIssuer}" \\
  --attribute-mapping="google.subject=assertion.sub" \\
  --attribute-condition="assertion.sub == '${subject}'"`;
}

function anthropicSnippet(subject: string): string {
  return `{
  "organization_id": "<org-uuid>",
  "federation_rule_id": "<rule-uuid>",
  "rules": [{ "claim": "sub", "values": ["${subject}"] }]
}`;
}

function openaiSnippet(subject: string): string {
  return `{
  "identity": "<identity-id>",
  "service_account_id": "sa_<id>",
  "rules": [{ "claim": "sub", "values": ["${subject}"] }]
}`;
}

function WorkloadIdentitySection({ identity }: { identity?: WorkloadIdentity | null }) {
  if (!identity) {
    return (
      <Section title="Workload identity">
        <Panel>
          <Blank
            text="No OIDC bindings on the serving deployment. Declare oidc_tokens to mint worker JWTs."
            cli="oidc_tokens"
          />
        </Panel>
      </Section>
    );
  }
  return (
    <Section title="Workload identity">
      <Panel>
        <div class={stylex.attrs(styles.prodGrid).class}>
          {identity.issuer === undefined ? null : (
            <div class={stylex.attrs(styles.metaCell).class}>
              <span class={stylex.attrs(styles.metaLabel).class}>Issuer</span>
              <span class={stylex.attrs(styles.metaValue).class}>
                <Mono title={identity.issuer}>{identity.issuer}</Mono>
              </span>
            </div>
          )}
          {identity.federatedIssuer === undefined ? null : (
            <div class={stylex.attrs(styles.metaCell).class}>
              <span class={stylex.attrs(styles.metaLabel).class}>Federated issuer</span>
              <span class={stylex.attrs(styles.metaValue).class}>
                <Mono title={identity.federatedIssuer}>{identity.federatedIssuer}</Mono>
              </span>
            </div>
          )}
          <div class={stylex.attrs(styles.metaCell).class}>
            <span class={stylex.attrs(styles.metaLabel).class}>Subject</span>
            <span class={stylex.attrs(styles.metaValue).class}>
              <Mono title={identity.subject}>{identity.subject}</Mono>
            </span>
          </div>
        </div>
        <div class={stylex.attrs(styles.prodGrid).class}>
          {identity.issuer === undefined ? null : (
            <div class={stylex.attrs(styles.metaCell).class}>
              <span class={stylex.attrs(styles.metaLabel).class}>AWS trust policy</span>
              <CodeBlock
                label="AWS IAM trust policy"
                text={awsSnippet(identity.issuer, identity.subject)}
              />
            </div>
          )}
          {identity.federatedIssuer === undefined ? null : (
            <div class={stylex.attrs(styles.metaCell).class}>
              <span class={stylex.attrs(styles.metaLabel).class}>GCP provider</span>
              <CodeBlock
                label="GCP workload identity provider"
                text={gcpSnippet(identity.federatedIssuer, identity.subject)}
              />
            </div>
          )}
          <div class={stylex.attrs(styles.metaCell).class}>
            <span class={stylex.attrs(styles.metaLabel).class}>Anthropic federation rule</span>
            <CodeBlock
              label="Anthropic federation rule"
              text={anthropicSnippet(identity.subject)}
            />
          </div>
          <div class={stylex.attrs(styles.metaCell).class}>
            <span class={stylex.attrs(styles.metaLabel).class}>OpenAI identity</span>
            <CodeBlock label="OpenAI identity" text={openaiSnippet(identity.subject)} />
          </div>
        </div>
        <Muted>Templates: replace the bracketed ids with your own.</Muted>
      </Panel>
    </Section>
  );
}
