// Project settings: read-only identity plus editable labels, running state
// (stop/start via quiesce/resume and edge state), limit overrides, deploy
// tokens, and the typed-confirmation danger zone.

import { useRouter } from "@ilha/void";
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { input } from "coatx/input";
import { nativeSelect } from "coatx/native-select";
import {
  table,
  tableBody,
  tableCell,
  tableContainer,
  tableHead,
  tableHeader,
  tableRow,
} from "coatx/table";
import { colors } from "coatx/tokens.stylex";
import { atom, watch } from "ilha";
import type { View } from "ilha";

import {
  Actions,
  DangerPanel,
  Field,
  FormGrid,
  MutedText,
  Pad,
  Stack,
  TightStack,
  TokenBox,
} from "../../../../_project/config-ui.tsx";
import { ConfirmDialog, ErrorText, ModalDialog } from "../../../../_shared/ui/feedback.tsx";
import {
  Blank,
  Mono,
  Panel,
  Section,
  Status,
  TableActionsHead,
  CopyChip,
  LoadingRows,
  NeedsScope,
  Note,
} from "../../../../_shared/ui/ui.tsx";
import type { ProjectSettings, SettingsLimits } from "../../../../_shared/runner/api.ts";
import {
  createProjectToken,
  deleteProject,
  getProjectState,
  listProjectTokens,
  patchProjectLabels,
  putProjectState,
  quiesceProject,
  resumeProject,
  revokeProjectToken,
  type ProjectStateView,
  type ProjectTokenCreated,
  type ProjectTokenSummary,
  type QuiesceResult,
} from "../../../../_project/api-config.ts";
import { hasScope, readSession } from "../../../../_console/console.ts";
import { absoluteTime, timeAgo } from "../../../../_shared/runner/format.ts";
import { instanceHref, useConsoleRoute } from "../../../../_console/route.ts";
import { getSettings, patchSettings, putLimits } from "../../../../_project/client.ts";
import { newIdempotencyKey } from "../../../../_deployments/client.ts";
import { RunnerError } from "../../../../_shared/runner/transport.ts";
import { clearActiveProject } from "../../../../_console/store.ts";
import { RepoOriginBar, SettingsSubNav } from "../../../../_project/ui.tsx";

const styles = stylex.create({
  infoGrid: {
    display: "grid",
    gap: "0.75rem 1.5rem",
    gridTemplateColumns: "repeat(auto-fit, minmax(12rem, 1fr))",
  },
  infoItem: {
    display: "flex",
    flexDirection: "column",
    gap: "0.25rem",
    minWidth: 0,
  },
  infoValue: {
    fontSize: "0.875rem",
    overflowWrap: "anywhere",
  },
  stateLine: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    gap: "0.75rem",
  },
  labelGrid: {
    display: "grid",
    gap: "0.75rem",
    gridTemplateColumns: "repeat(auto-fit, minmax(12rem, 1fr))",
    alignItems: "end",
  },
  logWrap: {
    padding: "0.75rem 1rem",
  },
  repoLink: {
    color: { default: colors.mutedForeground, ":hover": colors.foreground },
    fontSize: "0.8125rem",
    textDecoration: { default: "none", ":hover": "underline" },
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

const LIMIT_FIELDS = [
  { key: "clientRpm", label: "Client requests per minute" },
  { key: "appRpm", label: "Project requests per minute" },
  { key: "memoryMb", label: "Memory limit (MB)" },
  { key: "cpuMaxPercent", label: "CPU quota (% of one core)" },
  { key: "pidsMax", label: "Max processes and threads" },
  { key: "sleepAfterS", label: "Sleep after (seconds, 0 never)" },
  { key: "monthlyCap", label: "Monthly requests cap" },
  { key: "logRetentionDays", label: "Log retention (days)" },
  { key: "backupsKeep", label: "D1 snapshots kept per database" },
] as const;

type NumericLimitKey = (typeof LIMIT_FIELDS)[number]["key"];
type LimitDrafts = Record<NumericLimitKey, string> & { indexPolicy: string };

function limitDraftsFrom(limits: SettingsLimits): LimitDrafts {
  return {
    appRpm: limits.appRpm?.toString() ?? "",
    backupsKeep: limits.backupsKeep?.toString() ?? "",
    clientRpm: limits.clientRpm?.toString() ?? "",
    cpuMaxPercent: limits.cpuMaxPercent?.toString() ?? "",
    indexPolicy: limits.indexPolicy ?? "",
    logRetentionDays: limits.logRetentionDays?.toString() ?? "",
    memoryMb: limits.memoryMb?.toString() ?? "",
    monthlyCap: limits.monthlyCap?.toString() ?? "",
    pidsMax: limits.pidsMax?.toString() ?? "",
    sleepAfterS: limits.sleepAfterS?.toString() ?? "",
  };
}

function draftNumber(raw: string | undefined): number | null | "invalid" {
  const trimmed = (raw ?? "").trim();
  if (trimmed === "") {
    return null;
  }
  if (!/^\d+$/.test(trimmed)) {
    return "invalid";
  }
  return Number(trimmed);
}

function labelRows(
  labels: Record<string, string> | undefined,
): Array<{ key: string; value: string }> {
  if (labels === undefined) {
    return [];
  }
  return Object.keys(labels)
    .sort()
    .map((key) => ({ key, value: labels[key] ?? "" }));
}

function shortDate(iso: string | null | undefined): string {
  if (iso === null || iso === undefined || iso === "") {
    return "Never";
  }
  const at = Date.parse(iso);
  if (!Number.isFinite(at)) {
    return "Unknown";
  }
  return new Date(at).toLocaleDateString(undefined, {
    day: "numeric",
    month: "short",
    year: "numeric",
  });
}

function quiesceNotice(result: QuiesceResult): string {
  const receipt = result.receipt;
  if (result.status === 200) {
    return "Stopped and fenced.";
  }
  if (result.status === 202) {
    return `Fence applied; the stop is still converging: ${receipt.detail}`;
  }
  if (receipt.code === "fence_conflict") {
    return `Another fence is active: ${receipt.detail}`;
  }
  return `Fence applied but not certified: ${receipt.detail}`;
}

function fenceKey(instanceId: string, projectRef: string): string {
  return `noite.console.fence.${instanceId}:${projectRef}`;
}

function readStoredFence(instanceId: string, projectRef: string): string | null {
  try {
    return window.sessionStorage.getItem(fenceKey(instanceId, projectRef));
  } catch {
    return null;
  }
}

function storeFence(instanceId: string, projectRef: string, fenceId: string): void {
  try {
    window.sessionStorage.setItem(fenceKey(instanceId, projectRef), fenceId);
  } catch {
    // Session storage unavailable; the in-memory fence still works.
  }
}

function clearStoredFence(instanceId: string, projectRef: string): void {
  try {
    window.sessionStorage.removeItem(fenceKey(instanceId, projectRef));
  } catch {
    // Session storage unavailable.
  }
}

function InfoItem({ label, children }: { label: string; children?: View }) {
  return (
    <div class={stylex.attrs(styles.infoItem).class}>
      <MutedText>{label}</MutedText>
      <span class={stylex.attrs(styles.infoValue).class}>{children}</span>
    </div>
  );
}

export default function SettingsPage() {
  const route = useConsoleRoute();
  const router = useRouter();
  const runnerUrl = route.runnerUrl;
  const projectRef = route.projectRef;
  const session = readSession();
  const canDeploy = session !== null && hasScope("project:deploy");
  const canLimits = session !== null && (hasScope("instance:admin") || hasScope("instance:limits"));
  const canState = session !== null && (hasScope("instance:admin") || hasScope("instance:state"));
  const canManageProjects =
    session !== null && (hasScope("instance:admin") || hasScope("instance:projects"));
  const canTokens = session !== null && (hasScope("instance:admin") || hasScope("project:deploy"));

  const loading = atom(true);
  const settings = atom<ProjectSettings | null>(null);
  const settingsFailure = atom<Failure | null>(null);
  const labels = atom<Array<{ key: string; value: string }>>([]);
  const labelKey = atom("");
  const labelValue = atom("");
  const labelBusy = atom(false);
  const labelFailure = atom<Failure | null>(null);
  const labelNotice = atom<string | null>(null);
  const limitDrafts = atom<LimitDrafts>(limitDraftsFrom({}));
  const limitsBusy = atom(false);
  const limitsFailure = atom<Failure | null>(null);
  const limitsNotice = atom<string | null>(null);
  const stateView = atom<ProjectStateView | null>(null);
  const stateFailure = atom<Failure | null>(null);
  const stateBusy = atom(false);
  const stateNotice = atom<string | null>(null);
  const stateActionFailure = atom<Failure | null>(null);
  const fenceId = atom<string | null>(null);
  const confirmAction = atom<"stop" | "start" | null>(null);
  const tokens = atom<ProjectTokenSummary[]>([]);
  const tokensLoading = atom(true);
  const tokensFailure = atom<Failure | null>(null);
  const tokenNotice = atom<string | null>(null);
  const createTokenOpen = atom(false);
  const tokenName = atom("ci");
  const tokenDays = atom("30");
  const tokenBusy = atom(false);
  const tokenCreateFailure = atom<Failure | null>(null);
  const createdToken = atom<ProjectTokenCreated | null>(null);
  const revokeTarget = atom<ProjectTokenSummary | null>(null);
  const revokeBusy = atom(false);
  const revokeFailure = atom<Failure | null>(null);
  const deleteOpen = atom(false);
  const deleteInput = atom("");
  const deleteBusy = atom(false);
  const deleteFailure = atom<Failure | null>(null);
  const deletionError = atom<string | null>(null);

  watch.once(() => {
    if (typeof window === "undefined") {
      return;
    }
    const stored = readStoredFence(route.instanceId, projectRef);
    if (stored !== null && stored !== "") {
      fenceId.set(stored);
    }
    void loadSettings();
    void reloadState();
    void loadTokens();
  });

  async function loadSettings(): Promise<void> {
    loading.set(true);
    settingsFailure.set(null);
    try {
      const next = await getSettings(runnerUrl, projectRef);
      settings.set(next);
      const project = next.project as ProjectSettings["project"] & {
        labels?: Record<string, string>;
      };
      labels.set(labelRows(project.labels));
      limitDrafts.set(limitDraftsFrom(next.limits));
    } catch (error) {
      settingsFailure.set(failureOf(error));
    } finally {
      loading.set(false);
    }
  }

  async function reloadState(): Promise<void> {
    stateFailure.set(null);
    try {
      stateView.set(await getProjectState(runnerUrl, projectRef));
    } catch (error) {
      stateFailure.set(failureOf(error));
    }
  }

  async function loadTokens(silent = false): Promise<void> {
    if (!silent) {
      tokensLoading.set(true);
    }
    tokensFailure.set(null);
    try {
      tokens.set(await listProjectTokens(runnerUrl, projectRef));
    } catch (error) {
      tokensFailure.set(failureOf(error));
    } finally {
      tokensLoading.set(false);
    }
  }

  async function saveLabel(key: string, value: string): Promise<void> {
    labelBusy.set(true);
    labelFailure.set(null);
    labelNotice.set(null);
    try {
      const result = await patchProjectLabels(runnerUrl, projectRef, { set: { [key]: value } });
      labels.set(labelRows(result.labels));
      labelKey.set("");
      labelValue.set("");
      labelNotice.set(`Saved label ${key}.`);
    } catch (error) {
      labelFailure.set(failureOf(error));
    } finally {
      labelBusy.set(false);
    }
  }

  async function addLabel(): Promise<void> {
    const key = labelKey().trim();
    if (key === "") {
      labelFailure.set({ code: "input", message: "Enter a label key.", status: 0 });
      return;
    }
    await saveLabel(key, labelValue().trim());
  }

  async function removeLabel(key: string): Promise<void> {
    labelBusy.set(true);
    labelFailure.set(null);
    labelNotice.set(null);
    try {
      const result = await patchProjectLabels(runnerUrl, projectRef, { unset: [key] });
      labels.set(labelRows(result.labels));
      labelNotice.set(`Removed label ${key}.`);
    } catch (error) {
      labelFailure.set(failureOf(error));
    } finally {
      labelBusy.set(false);
    }
  }

  function setDraft(key: NumericLimitKey | "indexPolicy", value: string): void {
    limitDrafts.update((current) => ({ ...current, [key]: value }));
  }

  async function saveLimits(): Promise<void> {
    const drafts = limitDrafts();
    const parsed = {
      appRpm: draftNumber(drafts.appRpm),
      backupsKeep: draftNumber(drafts.backupsKeep),
      clientRpm: draftNumber(drafts.clientRpm),
      cpuMaxPercent: draftNumber(drafts.cpuMaxPercent),
      logRetentionDays: draftNumber(drafts.logRetentionDays),
      memoryMb: draftNumber(drafts.memoryMb),
      monthlyCap: draftNumber(drafts.monthlyCap),
      pidsMax: draftNumber(drafts.pidsMax),
      sleepAfterS: draftNumber(drafts.sleepAfterS),
    };
    if (Object.values(parsed).some((value) => value === "invalid")) {
      limitsFailure.set({
        code: "input",
        message: "Limit fields must be whole numbers, or empty for the platform default.",
        status: 0,
      });
      return;
    }
    limitsBusy.set(true);
    limitsFailure.set(null);
    limitsNotice.set(null);
    try {
      const updated = await putLimits(runnerUrl, projectRef, {
        appRpm: parsed.appRpm === "invalid" ? null : parsed.appRpm,
        backupsKeep: parsed.backupsKeep === "invalid" ? null : parsed.backupsKeep,
        clientRpm: parsed.clientRpm === "invalid" ? null : parsed.clientRpm,
        cpuMaxPercent: parsed.cpuMaxPercent === "invalid" ? null : parsed.cpuMaxPercent,
        indexPolicy: drafts.indexPolicy.trim() === "" ? null : drafts.indexPolicy.trim(),
        logRetentionDays: parsed.logRetentionDays === "invalid" ? null : parsed.logRetentionDays,
        memoryMb: parsed.memoryMb === "invalid" ? null : parsed.memoryMb,
        monthlyCap: parsed.monthlyCap === "invalid" ? null : parsed.monthlyCap,
        pidsMax: parsed.pidsMax === "invalid" ? null : parsed.pidsMax,
        sleepAfterS: parsed.sleepAfterS === "invalid" ? null : parsed.sleepAfterS,
      });
      const current = settings();
      if (current !== null) {
        settings.set({ ...current, limits: updated });
      }
      limitDrafts.set(limitDraftsFrom(updated));
      limitsNotice.set("Limits saved.");
    } catch (error) {
      limitsFailure.set(failureOf(error));
    } finally {
      limitsBusy.set(false);
    }
  }

  async function stopProject(): Promise<void> {
    stateBusy.set(true);
    stateActionFailure.set(null);
    stateNotice.set(null);
    try {
      const result = await quiesceProject(runnerUrl, projectRef, {
        idempotencyKey: newIdempotencyKey(),
      });
      if (result.receipt.code !== "fence_conflict") {
        fenceId.set(result.receipt.fenceId);
        storeFence(route.instanceId, projectRef, result.receipt.fenceId);
      }
      stateNotice.set(quiesceNotice(result));
      confirmAction.set(null);
      await Promise.all([reloadState(), loadSettings()]);
    } catch (error) {
      stateActionFailure.set(failureOf(error));
    } finally {
      stateBusy.set(false);
    }
  }

  async function startProject(): Promise<void> {
    stateBusy.set(true);
    stateActionFailure.set(null);
    stateNotice.set(null);
    try {
      const fence = fenceId();
      if (fence !== null) {
        const receipt = await resumeProject(runnerUrl, projectRef, { fenceId: fence });
        fenceId.set(null);
        clearStoredFence(route.instanceId, projectRef);
        if (receipt.restoredDesired !== "running" && canDeploy) {
          await patchSettings(runnerUrl, projectRef, { desiredState: "running" });
        }
        stateNotice.set(`Resumed ${projectRef} (${receipt.restoredState}).`);
      } else {
        await putProjectState(runnerUrl, projectRef, "active");
        if (canDeploy) {
          await patchSettings(runnerUrl, projectRef, { desiredState: "running" });
        }
        stateNotice.set("Set active and running.");
      }
      confirmAction.set(null);
      await Promise.all([reloadState(), loadSettings()]);
    } catch (error) {
      stateActionFailure.set(failureOf(error));
    } finally {
      stateBusy.set(false);
    }
  }

  function openCreateToken(): void {
    tokenName.set("ci");
    tokenDays.set("30");
    tokenCreateFailure.set(null);
    createdToken.set(null);
    createTokenOpen.set(true);
  }

  function closeCreateToken(): void {
    if (tokenBusy()) {
      return;
    }
    createTokenOpen.set(false);
    createdToken.set(null);
    tokenCreateFailure.set(null);
  }

  async function createToken(): Promise<void> {
    const name = tokenName().trim();
    if (name === "") {
      tokenCreateFailure.set({ code: "input", message: "Enter a token name.", status: 0 });
      return;
    }
    const days = Number(tokenDays().trim());
    if (!Number.isInteger(days) || days < 1 || days > 90) {
      tokenCreateFailure.set({
        code: "input",
        message: "Expiry must be a whole number of days from 1 to 90.",
        status: 0,
      });
      return;
    }
    tokenBusy.set(true);
    tokenCreateFailure.set(null);
    try {
      const created = await createProjectToken(runnerUrl, projectRef, {
        expiresInDays: days,
        name,
      });
      createdToken.set(created);
      tokenNotice.set(`Created token ${created.name}.`);
      await loadTokens(true);
    } catch (error) {
      tokenCreateFailure.set(failureOf(error));
    } finally {
      tokenBusy.set(false);
    }
  }

  function askRevoke(token: ProjectTokenSummary): void {
    revokeTarget.set(token);
    revokeFailure.set(null);
  }

  async function confirmRevoke(): Promise<void> {
    const target = revokeTarget();
    if (target === null) {
      return;
    }
    revokeBusy.set(true);
    revokeFailure.set(null);
    try {
      await revokeProjectToken(runnerUrl, projectRef, target.id);
      revokeTarget.set(null);
      tokenNotice.set(`Revoked token ${target.name}.`);
      await loadTokens(true);
    } catch (error) {
      revokeFailure.set(failureOf(error));
    } finally {
      revokeBusy.set(false);
    }
  }

  function openDelete(): void {
    deleteInput.set("");
    deleteFailure.set(null);
    deleteOpen.set(true);
  }

  async function confirmDelete(): Promise<void> {
    const current = settings();
    const slug = current?.project.slug ?? "";
    if (slug === "" || deleteInput().trim() !== slug) {
      deletionError.set("Type the project slug exactly to delete it.");
      return;
    }
    deletionError.set(null);
    deleteBusy.set(true);
    deleteFailure.set(null);
    try {
      await deleteProject(runnerUrl, projectRef);
      deleteOpen.set(false);
      clearActiveProject();
      if (typeof window !== "undefined") {
        void router.visit(instanceHref(route.instanceId, "projects"));
      }
    } catch (error) {
      deleteFailure.set(failureOf(error));
    } finally {
      deleteBusy.set(false);
    }
  }

  const settingsFailureSnapshot = settingsFailure();
  const project = settings()?.project ?? null;
  const edgeState = stateView()?.state ?? project?.status ?? "unknown";
  const desiredState = project?.desiredState ?? "unknown";
  const shouldStart =
    desiredState === "stopped" ||
    project?.status === "stopped" ||
    edgeState === "held" ||
    edgeState === "suspended" ||
    edgeState === "expired";
  const stateActionFailureSnapshot = stateActionFailure();
  const tokenFailureSnapshot = tokensFailure();
  const tokenCreateFailureSnapshot = tokenCreateFailure();
  const action = confirmAction();
  const revoking = revokeTarget();
  const created = createdToken();

  return (
    <Stack>
      <SettingsSubNav section="settings" instanceId={route.instanceId} projectRef={projectRef} />
      <Section title="General">
        {settingsFailureSnapshot !== null ? (
          <NeedsScope
            status={settingsFailureSnapshot.status}
            code={settingsFailureSnapshot.code}
            message={settingsFailureSnapshot.message}
            scope="project:read"
          />
        ) : loading() ? (
          <LoadingRows count={2} />
        ) : project === null ? (
          <MutedText>Settings are unavailable.</MutedText>
        ) : (
          <TightStack>
            <Panel>
              <div class={stylex.attrs(styles.logWrap).class}>
                <div class={stylex.attrs(styles.infoGrid).class}>
                  <InfoItem label="Name">{project.name}</InfoItem>
                  <InfoItem label="Slug">
                    <Mono>{project.slug}</Mono>
                  </InfoItem>
                  <InfoItem label="Project id">
                    <Mono>{project.id}</Mono>
                  </InfoItem>
                </div>
              </div>
            </Panel>
            <Panel>
              <div class={stylex.attrs(styles.logWrap).class}>
                <TightStack>
                  <Actions>
                    <span>Labels</span>
                    <MutedText>Up to 16 external-owner labels.</MutedText>
                  </Actions>
                  {labelNotice() === null ? null : (
                    <Note tone="success" title="Saved">
                      {labelNotice()}
                    </Note>
                  )}
                  {labelFailure() === null ? null : (
                    <NeedsScope
                      status={labelFailure()?.status ?? 0}
                      code={labelFailure()?.code ?? "error"}
                      message={labelFailure()?.message ?? ""}
                      scope="instance:projects"
                    />
                  )}
                  {labels().length === 0 ? (
                    <Blank text="No labels." />
                  ) : (
                    <div class={tableContainer()}>
                      <table class={table()}>
                        <thead class={tableHeader()}>
                          <tr class={tableRow()}>
                            <th class={tableHead()}>Key</th>
                            <th class={tableHead()}>Value</th>
                            {canManageProjects ? <TableActionsHead /> : null}
                          </tr>
                        </thead>
                        <tbody class={tableBody()}>
                          {labels().map((label) => (
                            <tr key={label.key} class={tableRow()}>
                              <td class={tableCell()}>
                                <Mono>{label.key}</Mono>
                              </td>
                              <td class={tableCell()}>{label.value}</td>
                              {canManageProjects ? (
                                <td class={tableCell()}>
                                  <button
                                    type="button"
                                    class={button({ variant: "ghost", size: "sm" })}
                                    disabled={labelBusy()}
                                    onclick={() => void removeLabel(label.key)}
                                  >
                                    Remove
                                  </button>
                                </td>
                              ) : null}
                            </tr>
                          ))}
                        </tbody>
                      </table>
                    </div>
                  )}
                  {canManageProjects ? (
                    <div class={stylex.attrs(styles.labelGrid).class}>
                      <Field label="Key">
                        <input
                          class={input()}
                          type="text"
                          placeholder="outer.owner"
                          autocomplete="off"
                          spellcheck={false}
                          value={labelKey()}
                          oninput={(event) =>
                            labelKey.set((event.target as HTMLInputElement).value)
                          }
                        />
                      </Field>
                      <Field label="Value">
                        <input
                          class={input()}
                          type="text"
                          placeholder="team"
                          autocomplete="off"
                          spellcheck={false}
                          value={labelValue()}
                          oninput={(event) =>
                            labelValue.set((event.target as HTMLInputElement).value)
                          }
                        />
                      </Field>
                      <Actions>
                        <button
                          type="button"
                          class={button({ variant: "outline" })}
                          disabled={labelBusy()}
                          onclick={() => void addLabel()}
                        >
                          {labelBusy() ? "Saving…" : "Save label"}
                        </button>
                      </Actions>
                    </div>
                  ) : (
                    <MutedText>Label changes need `instance:projects`.</MutedText>
                  )}
                </TightStack>
              </div>
            </Panel>
          </TightStack>
        )}
      </Section>

      <Section
        title="Repository"
        aside={
          <a href="#deploy-tokens" class={stylex.attrs(styles.repoLink).class}>
            Deploy tokens
          </a>
        }
      >
        {project === null ? (
          loading() ? (
            <LoadingRows count={1} />
          ) : null
        ) : (
          <RepoOriginBar
            project={project}
            apiOrigin={session?.apiOrigin ?? ""}
            variant="card"
            instanceId={route.instanceId}
            projectRef={projectRef}
          />
        )}
      </Section>

      <Section title="Running state">
        {stateFailure() === null ? null : (
          <NeedsScope
            status={stateFailure()?.status ?? 0}
            code={stateFailure()?.code ?? "error"}
            message={stateFailure()?.message ?? ""}
            scope="project:read"
          />
        )}
        <Panel>
          <div class={stylex.attrs(styles.logWrap).class}>
            <TightStack>
              <div class={stylex.attrs(styles.stateLine).class}>
                <Status status={edgeState} />
                <MutedText>
                  desired {desiredState}
                  {stateView() === null ? "" : ` · edge updated ${timeAgo(stateView()?.updatedAt)}`}
                </MutedText>
                {fenceId() === null ? null : (
                  <MutedText>
                    fence <Mono title={fenceId() ?? ""}>{fenceId() ?? ""}</Mono>
                  </MutedText>
                )}
              </div>
              {stateNotice() === null ? null : (
                <Note tone="success" title="Running state">
                  {stateNotice()}
                </Note>
              )}
              {stateActionFailureSnapshot !== null && action === null ? (
                <NeedsScope
                  status={stateActionFailureSnapshot.status}
                  code={stateActionFailureSnapshot.code}
                  message={stateActionFailureSnapshot.message}
                  scope="instance:state"
                />
              ) : null}
              {canState ? (
                <Actions>
                  <button
                    type="button"
                    class={button()}
                    disabled={stateBusy() || project === null || !shouldStart}
                    onclick={() => {
                      stateActionFailure.set(null);
                      confirmAction.set("start");
                    }}
                  >
                    Start
                  </button>
                  <button
                    type="button"
                    class={button({ variant: "outline" })}
                    disabled={stateBusy() || project === null || shouldStart}
                    onclick={() => {
                      stateActionFailure.set(null);
                      confirmAction.set("stop");
                    }}
                  >
                    Stop
                  </button>
                </Actions>
              ) : (
                <Note title="Read-only">Changing running state needs `instance:state`.</Note>
              )}
              <MutedText>
                Stop fences writes with a quiesce receipt; Start resumes the fence or sets the edge
                state active.
              </MutedText>
            </TightStack>
          </div>
        </Panel>
      </Section>

      <Section title="Limits" aside={<MutedText>Empty uses the platform default</MutedText>}>
        {project === null ? (
          loading() ? (
            <LoadingRows count={2} />
          ) : null
        ) : (
          <Panel>
            <Pad>
              <TightStack>
                {limitsNotice() === null ? null : (
                  <Note tone="success" title="Audited">
                    {limitsNotice()}
                  </Note>
                )}
                {limitsFailure() === null ? null : (
                  <NeedsScope
                    status={limitsFailure()?.status ?? 0}
                    code={limitsFailure()?.code ?? "error"}
                    message={limitsFailure()?.message ?? ""}
                    scope="instance:limits"
                  />
                )}
                <FormGrid>
                  {LIMIT_FIELDS.map((field) => (
                    <Field key={field.key} label={field.label}>
                      <input
                        class={input()}
                        type="text"
                        placeholder="default"
                        autocomplete="off"
                        spellcheck={false}
                        disabled={!canLimits}
                        value={limitDrafts()[field.key] ?? ""}
                        oninput={(event) =>
                          setDraft(field.key, (event.target as HTMLInputElement).value)
                        }
                      />
                    </Field>
                  ))}
                  <Field label="Index policy">
                    <select
                      class={nativeSelect()}
                      disabled={!canLimits}
                      value={limitDrafts().indexPolicy}
                      onchange={(event) =>
                        setDraft("indexPolicy", (event.target as HTMLSelectElement).value)
                      }
                    >
                      <option value="">default</option>
                      <option value="index">index</option>
                      <option value="noindex">noindex</option>
                    </select>
                  </Field>
                </FormGrid>
                {canLimits ? (
                  <Actions>
                    <button
                      type="button"
                      class={button()}
                      disabled={limitsBusy()}
                      onclick={() => void saveLimits()}
                    >
                      {limitsBusy() ? "Saving…" : "Save limits"}
                    </button>
                  </Actions>
                ) : (
                  <MutedText>Limit changes need `instance:limits`.</MutedText>
                )}
              </TightStack>
            </Pad>
          </Panel>
        )}
      </Section>

      <div id="deploy-tokens">
        <Section
          title="Deploy tokens"
          aside={
            canTokens ? (
              <button type="button" class={button()} onclick={openCreateToken}>
                Create token
              </button>
            ) : undefined
          }
        >
          {tokenNotice() === null ? null : (
            <Note tone="success" title="Deploy tokens">
              {tokenNotice()}
            </Note>
          )}
          {tokenFailureSnapshot !== null ? (
            <NeedsScope
              status={tokenFailureSnapshot.status}
              code={tokenFailureSnapshot.code}
              message={tokenFailureSnapshot.message}
              scope="instance:admin"
            />
          ) : tokensLoading() ? (
            <LoadingRows count={2} />
          ) : (
            <Panel>
              {tokens().length === 0 ? (
                <Blank text="No deploy tokens yet." cli="void project token create" />
              ) : (
                <div class={tableContainer()}>
                  <table class={table()}>
                    <thead class={tableHeader()}>
                      <tr class={tableRow()}>
                        <th class={tableHead()}>Name</th>
                        <th class={tableHead()}>Scopes</th>
                        <th class={tableHead()}>Created</th>
                        <th class={tableHead()}>Expires</th>
                        <th class={tableHead()}>Last used</th>
                        {canTokens ? <TableActionsHead /> : null}
                      </tr>
                    </thead>
                    <tbody class={tableBody()}>
                      {tokens().map((token) => {
                        const revoked = token.revokedAt !== null && token.revokedAt !== undefined;
                        return (
                          <tr key={token.id} class={tableRow()}>
                            <td class={tableCell()}>
                              <Mono title={token.id}>{token.name}</Mono>
                            </td>
                            <td class={tableCell()}>
                              <Mono title={token.scopes.join(" ")}>
                                {token.scopes.length === 0 ? "—" : token.scopes.join(", ")}
                              </Mono>
                            </td>
                            <td class={tableCell()} title={absoluteTime(token.createdAt)}>
                              {timeAgo(token.createdAt)}
                            </td>
                            <td class={tableCell()} title={absoluteTime(token.expiresAt)}>
                              {revoked ? "Revoked" : shortDate(token.expiresAt)}
                            </td>
                            <td class={tableCell()} title={absoluteTime(token.lastUsedAt)}>
                              {token.lastUsedAt === null || token.lastUsedAt === undefined
                                ? "Never"
                                : timeAgo(token.lastUsedAt)}
                            </td>
                            {canTokens ? (
                              <td class={tableCell()}>
                                {revoked ? (
                                  <MutedText>Revoked</MutedText>
                                ) : (
                                  <button
                                    type="button"
                                    class={button({ variant: "ghost", size: "sm" })}
                                    onclick={() => askRevoke(token)}
                                  >
                                    Revoke
                                  </button>
                                )}
                              </td>
                            ) : null}
                          </tr>
                        );
                      })}
                    </tbody>
                  </table>
                </div>
              )}
            </Panel>
          )}
          {canTokens ? null : <MutedText>Deploy token changes need `project:deploy`.</MutedText>}
        </Section>
      </div>

      <Section title="Danger zone">
        <DangerPanel>
          <Pad>
            <TightStack>
              <span>Delete this project</span>
              <MutedText>
                Stops the project and removes deployments, data, tokens, and domain claims. This
                cannot be undone.
              </MutedText>
              {canManageProjects && project !== null ? (
                <Actions>
                  <button
                    type="button"
                    class={button({ variant: "destructive" })}
                    onclick={openDelete}
                  >
                    Delete project
                  </button>
                </Actions>
              ) : (
                <MutedText>
                  Deleting a project needs `instance:projects` (or `instance:admin`).
                </MutedText>
              )}
            </TightStack>
          </Pad>
        </DangerPanel>
      </Section>

      <ConfirmDialog
        open={action !== null}
        title={action === "start" ? "Start project" : "Stop project"}
        description={
          action === "start"
            ? `Resume ${projectRef} from its fence or set the edge state active.`
            : `Quiesce ${projectRef}: fence writes and stop serving.`
        }
        confirmLabel={action === "start" ? "Start" : "Stop"}
        destructive={action === "stop"}
        busy={stateBusy()}
        onConfirm={() => {
          if (action === null) {
            return;
          }
          if (action === "start") {
            void startProject();
          } else {
            void stopProject();
          }
        }}
        onClose={() => {
          if (!stateBusy()) {
            confirmAction.set(null);
            stateActionFailure.set(null);
          }
        }}
      >
        {stateActionFailureSnapshot === null ? null : (
          <NeedsScope
            status={stateActionFailureSnapshot.status}
            code={stateActionFailureSnapshot.code}
            message={stateActionFailureSnapshot.message}
            scope="instance:state"
          />
        )}
      </ConfirmDialog>

      <ModalDialog
        open={createTokenOpen()}
        title="Create deploy token"
        description={
          created === null
            ? "The token is shown once, with the project's deploy scopes."
            : "Copy the token now; it will not be shown again."
        }
        size="lg"
        dismissible={!tokenBusy()}
        onClose={closeCreateToken}
      >
        {created === null ? (
          <TightStack>
            <Field label="Name">
              <input
                class={input()}
                type="text"
                placeholder="ci"
                autocomplete="off"
                spellcheck={false}
                value={tokenName()}
                oninput={(event) => tokenName.set((event.target as HTMLInputElement).value)}
              />
            </Field>
            <Field label="Expires in days">
              <input
                class={input()}
                type="text"
                placeholder="30"
                autocomplete="off"
                spellcheck={false}
                value={tokenDays()}
                oninput={(event) => tokenDays.set((event.target as HTMLInputElement).value)}
              />
            </Field>
            {tokenCreateFailureSnapshot === null ? null : tokenCreateFailureSnapshot.status ===
              0 ? (
              <ErrorText>{tokenCreateFailureSnapshot.message}</ErrorText>
            ) : (
              <NeedsScope
                status={tokenCreateFailureSnapshot.status}
                code={tokenCreateFailureSnapshot.code}
                message={tokenCreateFailureSnapshot.message}
                scope="project:deploy"
              />
            )}
            <Actions>
              <button
                type="button"
                class={button()}
                disabled={tokenBusy()}
                onclick={() => void createToken()}
              >
                {tokenBusy() ? "Creating…" : "Create token"}
              </button>
              <button
                type="button"
                class={button({ variant: "outline" })}
                disabled={tokenBusy()}
                onclick={closeCreateToken}
              >
                Cancel
              </button>
            </Actions>
          </TightStack>
        ) : (
          <TightStack>
            <TokenBox>{created.token}</TokenBox>
            <Actions>
              <CopyChip value={created.token} display="Copy token" title="Copy deploy token" />
              <button type="button" class={button()} onclick={closeCreateToken}>
                Done
              </button>
            </Actions>
          </TightStack>
        )}
      </ModalDialog>

      <ConfirmDialog
        open={revoking !== null}
        title={revoking === null ? "Revoke token" : `Revoke ${revoking.name}`}
        description="Requests using this token will fail immediately."
        confirmLabel="Revoke"
        destructive
        busy={revokeBusy()}
        onConfirm={() => void confirmRevoke()}
        onClose={() => {
          if (!revokeBusy()) {
            revokeTarget.set(null);
            revokeFailure.set(null);
          }
        }}
      >
        {revokeFailure() === null ? null : (
          <NeedsScope
            status={revokeFailure()?.status ?? 0}
            code={revokeFailure()?.code ?? "error"}
            message={revokeFailure()?.message ?? ""}
            scope="project:deploy"
          />
        )}
      </ConfirmDialog>

      <ConfirmDialog
        open={deleteOpen()}
        title={project === null ? "Delete project" : `Delete ${project.slug}`}
        description="This stops the project and permanently removes its deployments, data, tokens, and domains."
        confirmLabel="Delete project"
        destructive
        busy={deleteBusy()}
        confirmDisabled={project === null || deleteInput().trim() !== project.slug}
        onConfirm={() => void confirmDelete()}
        onClose={() => {
          if (!deleteBusy()) {
            deleteOpen.set(false);
            deleteFailure.set(null);
            deletionError.set(null);
          }
        }}
      >
        <TightStack>
          <Field label={`Type ${project?.slug ?? "the slug"} to confirm`}>
            <input
              class={input()}
              type="text"
              autocomplete="off"
              spellcheck={false}
              placeholder={project?.slug ?? ""}
              value={deleteInput()}
              oninput={(event) => {
                deleteInput.set((event.target as HTMLInputElement).value);
                deletionError.set(null);
              }}
            />
          </Field>
          {deletionError() === null ? null : <ErrorText>{deletionError()}</ErrorText>}
          {deleteFailure() === null ? null : (
            <NeedsScope
              status={deleteFailure()?.status ?? 0}
              code={deleteFailure()?.code ?? "error"}
              message={deleteFailure()?.message ?? ""}
              scope="instance:projects"
            />
          )}
        </TightStack>
      </ConfirmDialog>
    </Stack>
  );
}
