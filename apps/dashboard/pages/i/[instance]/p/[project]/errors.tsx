// Errors: grouped issues by status with counts, title/count/users/first-last
// seen/status columns, and a link into the per-fingerprint detail. Reads need
// `project:read`; triage lives on the detail page behind `project:deploy`.

import { SegmentedControl, SegmentedControlItem } from "@ilha/ui-sdk/segmented-control";
import { Link } from "@ilha/void";
import * as stylex from "@stylexjs/stylex";
import { badge, type BadgeVariant } from "coatx/badge";
import { segmentedControl, segmentedControlItem } from "coatx/segmented-control";
import { colors } from "coatx/tokens.stylex";
import { atom, watch } from "ilha";

import type { ErrorIssueList, ErrorIssueView } from "../../../../_lib/api.ts";
import { absoluteTime, compact, timeAgo } from "../../../../_lib/format.ts";
import { projectHref, useConsoleRoute } from "../../../../_lib/route.ts";
import { listErrors } from "../../../../_lib/runner.ts";
import { Blank, Muted, Panel, Section, statusLabel, Truncate } from "../../../../_kit.tsx";
import {
  failureOf,
  microsecondsToIso,
  ObserveDenied,
  type Failure,
} from "../../../../_observe-kit.tsx";
import { LoadingRows, Unpaired } from "../../../../_ui.tsx";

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
    gridTemplateColumns: "minmax(0, 1fr) 4rem 4rem 6.5rem 6.5rem 5.5rem",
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
    gridTemplateColumns: "minmax(0, 1fr) 4rem 4rem 6.5rem 6.5rem 5.5rem",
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
  time: {
    color: colors.mutedForeground,
    whiteSpace: "nowrap",
    fontVariantNumeric: "tabular-nums",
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

  return (
    <div class={stylex.attrs(styles.pageStack).class}>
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
    </div>
  );
}
