// Errors: grouped issues by status with counts, title/count/users/first-last
// seen/status columns, a link into the per-fingerprint detail, and the
// project's error alert setting. Reads need `project:read`; triage and alert
// edits need `project:deploy`.

import { SegmentedControl, SegmentedControlItem } from "@ilha/ui-sdk/segmented-control";
import { Switch, SwitchThumb } from "@ilha/ui-sdk/switch";
import { Link } from "@ilha/void";
import * as stylex from "@stylexjs/stylex";
import { badge, type BadgeVariant } from "coatx/badge";
import { button } from "coatx/button";
import { input } from "coatx/input";
import { segmentedControl, segmentedControlItem } from "coatx/segmented-control";
import { switchRoot, switchThumb } from "coatx/switch";
import { colors } from "coatx/tokens.stylex";
import { atom, watch } from "ilha";

import { Actions, Field, MutedText } from "../../../../_project/config-ui.tsx";
import { ErrorText, failureOf, type Failure } from "../../../../_shared/ui/feedback.tsx";
import type { ErrorIssueList, ErrorIssueView } from "../../../../_shared/runner/api.ts";
import {
  getProjectAlerts,
  parseRecipients,
  putProjectAlerts,
  type ProjectAlerts,
} from "../../../../_project/alerts.ts";
import { hasScope } from "../../../../_console/console.ts";
import { absoluteTime, compact, timeAgo } from "../../../../_shared/runner/format.ts";
import { projectHref, useConsoleRoute } from "../../../../_console/route.ts";
import { listErrors } from "../../../../_observability/client.ts";
import {
  Blank,
  Muted,
  Panel,
  Section,
  Sparkline,
  statusLabel,
  Truncate,
  LoadingRows,
  Note,
  Unpaired,
} from "../../../../_shared/ui/ui.tsx";
import { microsecondsToIso, ObserveDenied } from "../../../../_observability/ui.tsx";
import { ObservabilitySubNav } from "../../../../_project/ui.tsx";

type IssueStatus = "open" | "resolved" | "ignored";
type IssueRow = ErrorIssueView & { users?: number };

const STATUS_OPTIONS: readonly { value: IssueStatus; label: string }[] = [
  { value: "open", label: "Open" },
  { value: "resolved", label: "Resolved" },
  { value: "ignored", label: "Ignored" },
];

const styles = stylex.create({
  pageStack: {
    display: "flex",
    flexDirection: "column",
    gap: "1rem",
  },
  toolbar: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    justifyContent: "space-between",
    gap: "0.75rem",
  },
  issueHead: {
    display: "grid",
    alignItems: "center",
    gap: "0.75rem",
    gridTemplateColumns: "minmax(0, 1fr) 4rem 4rem 5rem 6.5rem 6.5rem 5.5rem",
    paddingBlock: "0.5rem",
    paddingInline: "1rem",
    borderBottomWidth: 1,
    borderBottomStyle: "solid",
    borderBottomColor: colors.border,
    fontSize: "0.75rem",
    color: colors.mutedForeground,
    "@media (max-width: 47.99rem)": {
      gridTemplateColumns: "minmax(0, 1fr) 5.5rem",
    },
  },
  issueList: {
    listStyle: "none",
    margin: 0,
    padding: 0,
  },
  issueItem: {
    borderTopWidth: 1,
    borderTopStyle: "solid",
    borderTopColor: { default: colors.border, ":first-child": "transparent" },
  },
  issueRow: {
    display: "grid",
    alignItems: "center",
    gap: "0.75rem",
    gridTemplateColumns: "minmax(0, 1fr) 4rem 4rem 5rem 6.5rem 6.5rem 5.5rem",
    paddingBlock: "0.625rem",
    paddingInline: "1rem",
    color: colors.foreground,
    textDecoration: "none",
    fontSize: "0.8125rem",
    minWidth: 0,
    backgroundColor: { default: "transparent", ":hover": colors.muted },
    "@media (max-width: 47.99rem)": {
      gridTemplateColumns: "minmax(0, 1fr) 5.5rem",
    },
  },
  titleCell: {
    display: "flex",
    alignItems: "center",
    gap: "0.5rem",
    minWidth: 0,
  },
  titleText: {
    minWidth: 0,
    fontSize: "0.875rem",
    fontWeight: 500,
    color: colors.foreground,
  },
  hideMobile: {
    "@media (max-width: 47.99rem)": {
      display: "none",
    },
  },
  numeric: {
    fontVariantNumeric: "tabular-nums",
  },
  sparkCell: {
    display: "flex",
    alignItems: "center",
    minWidth: 0,
    color: colors.mutedForeground,
  },
  time: {
    color: colors.mutedForeground,
    whiteSpace: "nowrap",
    fontVariantNumeric: "tabular-nums",
  },
  alertsBody: {
    display: "flex",
    flexDirection: "column",
    gap: "0.75rem",
    padding: "1rem",
  },
  alertsStack: {
    display: "flex",
    flexDirection: "column",
    gap: "0.5rem",
  },
  alertsRow: {
    display: "flex",
    alignItems: "center",
    gap: "0.5rem",
    fontSize: "0.8125rem",
    color: colors.mutedForeground,
  },
});

function isIssueStatus(value: string | null): value is IssueStatus {
  return value === "open" || value === "resolved" || value === "ignored";
}

function statusVariant(status: string): BadgeVariant {
  if (status === "open") {
    return "warning";
  }
  if (status === "resolved") {
    return "success";
  }
  if (status === "ignored") {
    return "secondary";
  }
  return "outline";
}

export default function Errors() {
  const route = useConsoleRoute();
  if (route.projectRef === "") {
    return (
      <div class={stylex.attrs(styles.pageStack).class}>
        <Unpaired what="Error issues" />
      </div>
    );
  }
  return (
    <ErrorsPanel
      key={`${route.instanceId}:${route.projectRef}`}
      instanceId={route.instanceId}
      projectRef={route.projectRef}
      runnerUrl={route.runnerUrl}
    />
  );
}

function ErrorsPanel({
  instanceId,
  projectRef,
  runnerUrl,
}: {
  instanceId: string;
  projectRef: string;
  runnerUrl: string;
}) {
  const status = atom<IssueStatus>("open");
  const overview = atom<ErrorIssueList | null>(null);
  const loading = atom(true);
  const failure = atom<Failure | null>(null);
  const seq = atom(0);
  const alerts = atom<ProjectAlerts | null>(null);
  const alertsLoading = atom(true);
  const alertsFailure = atom<Failure | null>(null);
  const alertsSaveFailure = atom<Failure | null>(null);
  const alertRecipients = atom("");
  const alertBusy = atom(false);
  const alertNotice = atom<string | null>(null);
  const canDeploy = hasScope("project:deploy");

  async function loadAlerts(): Promise<void> {
    alertsLoading.set(true);
    alertsFailure.set(null);
    try {
      const view = await getProjectAlerts(runnerUrl, projectRef);
      alerts.set(view);
      alertRecipients.set(view.usesDefaultRecipients ? "" : view.recipients.join(", "));
    } catch (error) {
      alertsFailure.set(failureOf(error));
    } finally {
      alertsLoading.set(false);
    }
  }

  async function saveAlerts(nextEnabled: boolean): Promise<void> {
    if (!canDeploy || alertBusy()) {
      return;
    }
    alertBusy.set(true);
    alertsSaveFailure.set(null);
    alertNotice.set(null);
    try {
      const view = await putProjectAlerts(runnerUrl, projectRef, {
        enabled: nextEnabled,
        recipients: parseRecipients(alertRecipients()),
      });
      alerts.set(view);
      alertRecipients.set(view.usesDefaultRecipients ? "" : view.recipients.join(", "));
      alertNotice.set("Saved error alert settings.");
    } catch (error) {
      alertsSaveFailure.set(failureOf(error));
    } finally {
      alertBusy.set(false);
    }
  }

  async function load(which: IssueStatus): Promise<void> {
    const token = seq() + 1;
    seq.set(token);
    status.set(which);
    loading.set(true);
    failure.set(null);
    try {
      const list = await listErrors(runnerUrl, projectRef, which);
      if (seq() !== token) {
        return;
      }
      overview.set(list);
    } catch (error) {
      if (seq() !== token) {
        return;
      }
      failure.set(failureOf(error));
    } finally {
      if (seq() === token) {
        loading.set(false);
      }
    }
  }

  function chooseStatus(next: string | null): void {
    if (!isIssueStatus(next) || next === status()) {
      return;
    }
    void load(next);
  }

  watch.once(() => {
    void load(status());
    void loadAlerts();
  });

  const statusValue = status();
  const overviewValue = overview();
  const failureValue = failure();
  const counts = overviewValue?.counts;
  const issues: readonly IssueRow[] = overviewValue?.issues ?? [];
  const countsText =
    counts === undefined
      ? undefined
      : `${counts.open} open, ${counts.resolved} resolved, ${counts.ignored} ignored`;
  const alertsValue = alerts();
  const alertsFailureValue = alertsFailure();
  const alertSaveFailureValue = alertsSaveFailure();

  return (
    <div class={stylex.attrs(styles.pageStack).class}>
      <ObservabilitySubNav section="errors" instanceId={instanceId} projectRef={projectRef} />
      <div class={stylex.attrs(styles.toolbar).class}>
        <SegmentedControl
          aria-label="Issue status"
          value={statusValue}
          onValueChange={(next) => chooseStatus(next)}
          class={segmentedControl()}
        >
          {STATUS_OPTIONS.map((option) => (
            <SegmentedControlItem
              key={option.value}
              value={option.value}
              class={(state) => segmentedControlItem({ checked: state.checked })}
            >
              {option.label}
            </SegmentedControlItem>
          ))}
        </SegmentedControl>
      </div>

      <Section title="Issues" aside={countsText === undefined ? null : <Muted>{countsText}</Muted>}>
        {loading() ? (
          <LoadingRows count={5} />
        ) : failureValue !== null ? (
          <ObserveDenied failure={failureValue} scope="project:read" what="Error issues" />
        ) : issues.length === 0 ? (
          <Panel>
            <Blank
              text={`No ${statusValue} issues.`}
              cli={statusValue === "open" ? "void project logs --level error" : undefined}
            />
          </Panel>
        ) : (
          <Panel>
            <div class={stylex.attrs(styles.issueHead).class}>
              <span>Issue</span>
              <span class={stylex.attrs(styles.hideMobile).class}>Count</span>
              <span class={stylex.attrs(styles.hideMobile).class}>24h</span>
              <span class={stylex.attrs(styles.hideMobile).class}>Users</span>
              <span class={stylex.attrs(styles.hideMobile).class}>First seen</span>
              <span class={stylex.attrs(styles.hideMobile).class}>Last seen</span>
              <span>Status</span>
            </div>
            <ul class={stylex.attrs(styles.issueList).class}>
              {issues.map((issue) => {
                const users = issue.users;
                const firstSeen = microsecondsToIso(issue.firstSeenUs);
                const lastSeen = microsecondsToIso(issue.lastSeenUs);
                const href = projectHref(
                  instanceId,
                  projectRef,
                  `errors/${encodeURIComponent(issue.fingerprint)}`,
                );
                return (
                  <li key={issue.fingerprint} class={stylex.attrs(styles.issueItem).class}>
                    <Link href={href} class={stylex.attrs(styles.issueRow).class}>
                      <span class={stylex.attrs(styles.titleCell).class}>
                        <span class={stylex.attrs(styles.titleText).class}>
                          <Truncate title={`${issue.kind}: ${issue.message}`}>
                            {issue.kind}: {issue.message}
                          </Truncate>
                        </span>
                        {issue.regressed ? (
                          <span class={badge({ variant: "warning" })}>Regressed</span>
                        ) : null}
                      </span>
                      <span class={stylex.attrs(styles.numeric, styles.hideMobile).class}>
                        {compact(issue.count)}
                      </span>
                      <span class={stylex.attrs(styles.sparkCell, styles.hideMobile).class}>
                        {issue.hourly.length === 0 ? (
                          <Muted>—</Muted>
                        ) : (
                          <Sparkline
                            values={issue.hourly}
                            label={`${issue.kind}: ${issue.message} occurrences over the last 24 hours`}
                            formatValue={compact}
                          />
                        )}
                      </span>
                      <span class={stylex.attrs(styles.numeric, styles.hideMobile).class}>
                        {users === undefined ? "—" : compact(users)}
                      </span>
                      <span class={stylex.attrs(styles.time, styles.hideMobile).class}>
                        <span title={absoluteTime(firstSeen)}>{timeAgo(firstSeen)}</span>
                      </span>
                      <span class={stylex.attrs(styles.time, styles.hideMobile).class}>
                        <span title={absoluteTime(lastSeen)}>{timeAgo(lastSeen)}</span>
                      </span>
                      <span>
                        <span class={badge({ variant: statusVariant(issue.status) })}>
                          {statusLabel(issue.status)}
                        </span>
                      </span>
                    </Link>
                  </li>
                );
              })}
            </ul>
          </Panel>
        )}
      </Section>

      <Section title="Error alerts">
        <Panel>
          <div class={stylex.attrs(styles.alertsBody).class}>
            {alertsLoading() ? (
              <LoadingRows count={2} />
            ) : alertsFailureValue !== null ? (
              <ObserveDenied
                failure={alertsFailureValue}
                scope="project:read"
                what="Error alert settings"
              />
            ) : alertsValue === null ? (
              <Blank text="Error alert settings are unavailable." />
            ) : (
              <div class={stylex.attrs(styles.alertsStack).class}>
                <div class={stylex.attrs(styles.alertsRow).class}>
                  <Switch
                    checked={alertsValue.enabled}
                    disabled={alertBusy() || !canDeploy || !alertsValue.smtpConfigured}
                    onCheckedChange={(checked) => void saveAlerts(checked === true)}
                    class={(state) => switchRoot({ checked: state.checked })}
                  >
                    <SwitchThumb class={(state) => switchThumb({ checked: state.checked })} />
                  </Switch>
                  <span>{alertsValue.enabled ? "Enabled" : "Disabled"}</span>
                </div>
                <MutedText>
                  Email the recipients when errors spike. Alerts wait for errors to settle and
                  repeat at most once every 24 hours.
                </MutedText>
                {alertsValue.disabledReason === undefined ? null : (
                  <Note tone="warning" title="Alerts are off">
                    {alertsValue.disabledReason}
                  </Note>
                )}
                <Field label="Recipients">
                  <input
                    class={input()}
                    type="text"
                    placeholder={
                      alertsValue.defaultRecipients.length === 0
                        ? "admin@example.com"
                        : alertsValue.defaultRecipients.join(", ")
                    }
                    autocomplete="off"
                    spellcheck={false}
                    value={alertRecipients()}
                    disabled={!canDeploy || alertBusy()}
                    oninput={(event) =>
                      alertRecipients.set((event.target as HTMLInputElement).value)
                    }
                  />
                </Field>
                <MutedText>
                  Separate addresses with commas. Use verified email destinations or members' Noite
                  ID emails. Leave empty to email the instance admins.
                </MutedText>
                <Actions>
                  <button
                    type="button"
                    class={button()}
                    disabled={!canDeploy || alertBusy()}
                    onclick={() => void saveAlerts(alertsValue.enabled)}
                  >
                    {alertBusy() ? "Saving…" : "Save recipients"}
                  </button>
                </Actions>
                {alertNotice() === null ? null : (
                  <Note tone="success" title="Error alerts">
                    {alertNotice()}
                  </Note>
                )}
                {alertSaveFailureValue === null ? null : (
                  <ErrorText>{alertSaveFailureValue.message}</ErrorText>
                )}
              </div>
            )}
          </div>
        </Panel>
      </Section>
    </div>
  );
}
