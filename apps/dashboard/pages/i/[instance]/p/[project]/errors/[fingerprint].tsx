// Error issue detail: the grouped issue, its occurrences timeline, one
// occurrence's stack trace and logs, and resolve/ignore triage behind the
// shared confirm machine. Triage hides without `project:deploy`.

import { Link, useParams } from "@ilha/void";
import * as stylex from "@stylexjs/stylex";
import { badge, type BadgeVariant } from "coatx/badge";
import { button } from "coatx/button";
import { colors } from "coatx/tokens.stylex";
import { atom, watch } from "ilha";
import type { View } from "ilha";

import type {
  ErrorEventView,
  ErrorIssueDetail,
  ErrorIssueView,
} from "../../../../../_shared/runner/api.ts";
import { hasScope } from "../../../../../_console/console.ts";
import { absoluteTime, compact, timeAgo } from "../../../../../_shared/runner/format.ts";
import {
  opsCancelled,
  opsConfirmed,
  opsDismissed,
  opsFailed,
  opsStarted,
  opsSucceeded,
  type OpsConfirm,
} from "../../../../../_project/machines.ts";
import { projectHref, useConsoleRoute } from "../../../../../_console/route.ts";
import { getErrorDetail, triageError } from "../../../../../_observability/client.ts";
import { RunnerError } from "../../../../../_shared/runner/transport.ts";
import {
  Blank,
  Mono,
  Muted,
  Panel,
  Section,
  statusLabel,
  CopyChip,
  LoadingRows,
  Note,
  Row,
  Unpaired,
} from "../../../../../_shared/ui/ui.tsx";
import {
  AreaChart,
  microsecondsToIso,
  ObserveDenied,
  StatusClassBadge,
  type ChartSeries,
} from "../../../../../_observability/ui.tsx";
import { failureOf, type Failure } from "../../../../../_shared/ui/feedback.tsx";
import { MonoBlock } from "../../../../../_shared/ui/ui.tsx";

type IssueWithUsers = ErrorIssueView & { users?: number };
type TriageAction = "error.resolve" | "error.ignore";

const styles = stylex.create({
  pageStack: {
    display: "flex",
    flexDirection: "column",
    gap: "1rem",
  },
  backRow: {
    display: "flex",
    alignItems: "center",
    gap: "0.5rem",
  },
  body: {
    display: "flex",
    flexDirection: "column",
    gap: "0.875rem",
    padding: "1rem",
    minWidth: 0,
  },
  issueMessage: {
    margin: 0,
    fontSize: "1rem",
    fontWeight: 600,
    lineHeight: 1.4,
    letterSpacing: "-0.01em",
    color: colors.foreground,
    overflowWrap: "anywhere",
  },
  metaGrid: {
    display: "grid",
    gap: "0.75rem 1.25rem",
    gridTemplateColumns: "repeat(auto-fit, minmax(10rem, 1fr))",
    minWidth: 0,
  },
  metaItem: {
    display: "flex",
    flexDirection: "column",
    gap: "0.2rem",
    minWidth: 0,
  },
  metaLabel: {
    fontSize: "0.75rem",
    color: colors.mutedForeground,
  },
  metaValue: {
    fontSize: "0.8125rem",
    color: colors.foreground,
    overflowWrap: "anywhere",
    minWidth: 0,
  },
  eventList: {
    listStyle: "none",
    margin: 0,
    padding: 0,
  },
  eventItem: {
    borderTopWidth: 1,
    borderTopStyle: "solid",
    borderTopColor: { default: colors.border, ":first-child": "transparent" },
  },
  eventButton: {
    display: "grid",
    alignItems: "center",
    gap: "0.75rem",
    width: "100%",
    gridTemplateColumns: "6rem minmax(0, 1fr) minmax(0, 1fr) auto",
    paddingBlock: "0.5rem",
    paddingInline: "0.5rem",
    borderWidth: 0,
    borderInlineStartWidth: 2,
    borderInlineStartStyle: "solid",
    borderInlineStartColor: "transparent",
    borderRadius: "0.375rem",
    backgroundColor: { default: "transparent", ":hover": colors.muted },
    color: colors.foreground,
    fontFamily: "inherit",
    fontSize: "0.8125rem",
    textAlign: "start",
    cursor: "pointer",
    minWidth: 0,
    "@media (max-width: 47.99rem)": {
      gridTemplateColumns: "minmax(0, 1fr) auto",
    },
  },
  eventButtonSelected: {
    borderInlineStartColor: colors.primary,
    backgroundColor: colors.muted,
  },
  eventTime: {
    color: colors.mutedForeground,
    whiteSpace: "nowrap",
    fontVariantNumeric: "tabular-nums",
  },
  eventMeta: {
    minWidth: 0,
    "@media (max-width: 47.99rem)": {
      display: "none",
    },
  },
  eventTimeCell: {
    "@media (max-width: 47.99rem)": {
      display: "none",
    },
  },
  logsBlock: {
    display: "flex",
    flexDirection: "column",
    gap: "0.375rem",
    minWidth: 0,
  },
  confirmStack: {
    display: "flex",
    flexDirection: "column",
    gap: "0.5rem",
  },
});

function issueBadgeVariant(status: string): BadgeVariant {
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

function Meta({ label, children }: { label: string; children?: View }) {
  return (
    <div class={stylex.attrs(styles.metaItem).class}>
      <span class={stylex.attrs(styles.metaLabel).class}>{label}</span>
      <span class={stylex.attrs(styles.metaValue).class}>{children}</span>
    </div>
  );
}

function hourlyLabels(count: number): string[] {
  return Array.from({ length: count }, (_, index) => {
    if (index === 0) {
      return "24h ago";
    }
    if (index === count - 1) {
      return "now";
    }
    return `${count - 1 - index}h ago`;
  });
}

function frameLines(event: ErrorEventView): string {
  return event.frames
    .map((frame) => {
      const name =
        frame.function === undefined || frame.function === "" ? "<anonymous>" : frame.function;
      return `at ${name} (${frame.file}:${frame.line}:${frame.column})`;
    })
    .join("\n");
}

export default function ErrorDetail() {
  const route = useConsoleRoute();
  const params = useParams<{ fingerprint?: string }>();
  const fingerprint = params.fingerprint ?? "";
  if (route.projectRef === "" || fingerprint === "") {
    return (
      <div class={stylex.attrs(styles.pageStack).class}>
        <Unpaired what="Error issue detail" />
      </div>
    );
  }
  return (
    <ErrorDetailPanel
      key={`${route.instanceId}:${route.projectRef}:${fingerprint}`}
      fingerprint={fingerprint}
      instanceId={route.instanceId}
      projectRef={route.projectRef}
      runnerUrl={route.runnerUrl}
    />
  );
}

function ErrorDetailPanel({
  fingerprint,
  instanceId,
  projectRef,
  runnerUrl,
}: {
  fingerprint: string;
  instanceId: string;
  projectRef: string;
  runnerUrl: string;
}) {
  const detail = atom<ErrorIssueDetail | null>(null);
  const loading = atom(true);
  const failure = atom<Failure | null>(null);
  const selectedEvent = atom(0);
  const confirm = atom<OpsConfirm>({ _tag: "Idle" });

  async function load(showLoading: boolean): Promise<void> {
    if (showLoading) {
      loading.set(true);
    }
    failure.set(null);
    try {
      const result = await getErrorDetail(runnerUrl, projectRef, fingerprint);
      detail.set(result);
      selectedEvent.set(0);
    } catch (error) {
      failure.set(failureOf(error));
    } finally {
      loading.set(false);
    }
  }

  function review(action: TriageAction, issueMessage: string): void {
    const label = action === "error.resolve" ? "Resolve" : "Ignore";
    const summaryText = issueMessage.length > 80 ? `${issueMessage.slice(0, 77)}...` : issueMessage;
    confirm.set(opsStarted(action, `${label} ${summaryText}`));
  }

  async function confirmTriage(): Promise<void> {
    const state = confirm();
    if (state._tag !== "Confirming" && state._tag !== "Failed") {
      return;
    }
    const sending = opsConfirmed(state);
    confirm.set(sending);
    if (sending._tag !== "Sending") {
      return;
    }
    const status = sending.action === "error.resolve" ? "resolved" : "ignored";
    try {
      await triageError(runnerUrl, projectRef, fingerprint, { status });
      confirm.set(opsSucceeded(sending));
      await load(false);
    } catch (error) {
      const message =
        error instanceof RunnerError ? `${error.code}: ${error.message}` : String(error);
      confirm.set(opsFailed(sending, message));
    }
  }

  watch.once(() => {
    void load(true);
  });

  const backHref = projectHref(instanceId, projectRef, "errors");
  const replayHref = projectHref(
    instanceId,
    projectRef,
    `labs/replay?error=${encodeURIComponent(fingerprint)}`,
  );
  const loadingValue = loading();
  const failureValue = failure();
  const detailValue = detail();
  const confirmState = confirm();
  const canMutate = hasScope("project:deploy");

  const backLink = (
    <div class={stylex.attrs(styles.backRow).class}>
      <Link href={backHref} class={button({ variant: "ghost", size: "sm" })}>
        Back to errors
      </Link>
    </div>
  );

  if (loadingValue && detailValue === null) {
    return (
      <div class={stylex.attrs(styles.pageStack).class}>
        {backLink}
        <LoadingRows count={6} />
      </div>
    );
  }
  if (failureValue !== null) {
    return (
      <div class={stylex.attrs(styles.pageStack).class}>
        {backLink}
        <ObserveDenied failure={failureValue} scope="project:read" what="Error issue" />
      </div>
    );
  }
  if (detailValue === null) {
    return (
      <div class={stylex.attrs(styles.pageStack).class}>
        {backLink}
        <Panel>
          <Blank text="No issue loaded." />
        </Panel>
      </div>
    );
  }

  const issue = detailValue.issue;
  const issueUsers = (issue as IssueWithUsers).users;
  const firstSeen = microsecondsToIso(issue.firstSeenUs);
  const lastSeen = microsecondsToIso(issue.lastSeenUs);
  const events = [...detailValue.events].sort((left, right) => right.tsUs - left.tsUs);
  const selectedIndex = Math.min(selectedEvent(), Math.max(0, events.length - 1));
  const selected = events.length === 0 ? null : (events[selectedIndex] ?? null);
  const hourlySeries: ChartSeries[] = [
    { name: "Occurrences", values: issue.hourly, tone: "chart5" },
  ];

  return (
    <div class={stylex.attrs(styles.pageStack).class}>
      {backLink}

      <Section
        title="Issue"
        aside={
          <Row>
            <span class={badge({ variant: issueBadgeVariant(issue.status) })}>
              {statusLabel(issue.status)}
            </span>
            {issue.regressed ? <span class={badge({ variant: "warning" })}>Regressed</span> : null}
            <Link href={replayHref} class={button({ variant: "outline", size: "sm" })}>
              Reproduce in Replay
            </Link>
          </Row>
        }
      >
        <Panel>
          <div class={stylex.attrs(styles.body).class}>
            <p class={stylex.attrs(styles.issueMessage).class}>{issue.message}</p>
            <div class={stylex.attrs(styles.metaGrid).class}>
              <Meta label="Kind">{issue.kind}</Meta>
              <Meta label="Culprit">{issue.culprit === "" ? "(not recorded)" : issue.culprit}</Meta>
              <Meta label="Handler">{issue.handler === "" ? "(not recorded)" : issue.handler}</Meta>
              <Meta label="Source">{issue.source === "" ? "(not recorded)" : issue.source}</Meta>
              <Meta label="Occurrences">{compact(issue.count)}</Meta>
              <Meta label="Users">{issueUsers === undefined ? "—" : compact(issueUsers)}</Meta>
              <Meta label="First seen">
                <span title={absoluteTime(firstSeen)}>{timeAgo(firstSeen)}</span>
              </Meta>
              <Meta label="Last seen">
                <span title={absoluteTime(lastSeen)}>{timeAgo(lastSeen)}</span>
              </Meta>
              {issue.firstSha === undefined || issue.firstSha === "" ? null : (
                <Meta label="First SHA">
                  <CopyChip
                    value={issue.firstSha}
                    display={issue.firstSha.slice(0, 7)}
                    title={issue.firstSha}
                  />
                </Meta>
              )}
              {issue.lastSha === undefined || issue.lastSha === "" ? null : (
                <Meta label="Last SHA">
                  <CopyChip
                    value={issue.lastSha}
                    display={issue.lastSha.slice(0, 7)}
                    title={issue.lastSha}
                  />
                </Meta>
              )}
            </div>

            {!canMutate ? (
              <Note title="Missing scope">
                This grant has no `project:deploy` scope, so resolve and ignore hide. Pair again
                with the deploy scope to triage this issue.
              </Note>
            ) : confirmState._tag === "Idle" ? (
              <Row>
                <button
                  type="button"
                  class={button()}
                  disabled={issue.status === "resolved"}
                  onclick={() => review("error.resolve", issue.message)}
                >
                  Resolve
                </button>
                <button
                  type="button"
                  class={button({ variant: "outline" })}
                  disabled={issue.status === "ignored"}
                  onclick={() => review("error.ignore", issue.message)}
                >
                  Ignore
                </button>
              </Row>
            ) : confirmState._tag === "Done" ? (
              <div class={stylex.attrs(styles.confirmStack).class}>
                <Note tone="success" title="Triage applied">
                  {confirmState.summary}
                </Note>
                <Row>
                  <button
                    type="button"
                    class={button({ variant: "outline", size: "sm" })}
                    onclick={() => confirm.set(opsDismissed(confirmState))}
                  >
                    Done
                  </button>
                </Row>
              </div>
            ) : (
              <div class={stylex.attrs(styles.confirmStack).class}>
                <Note
                  tone={confirmState._tag === "Failed" ? "destructive" : "default"}
                  title={confirmState._tag === "Failed" ? "Triage failed" : "Confirm triage"}
                >
                  {confirmState.summary}
                  {confirmState._tag === "Failed" ? `: ${confirmState.error}` : ""}
                </Note>
                <Row>
                  {confirmState._tag === "Sending" ? (
                    <Muted>Sending…</Muted>
                  ) : (
                    <button type="button" class={button()} onclick={() => void confirmTriage()}>
                      {confirmState._tag === "Failed" ? "Retry" : "Confirm"}
                    </button>
                  )}
                  {confirmState._tag === "Confirming" || confirmState._tag === "Failed" ? (
                    <button
                      type="button"
                      class={button({ variant: "outline" })}
                      onclick={() => confirm.set(opsCancelled(confirmState))}
                    >
                      Cancel
                    </button>
                  ) : null}
                </Row>
              </div>
            )}
          </div>
        </Panel>
      </Section>

      <Section title="Occurrences timeline" aside={<Muted>{events.length} retained</Muted>}>
        <Panel>
          <div class={stylex.attrs(styles.body).class}>
            <AreaChart
              series={hourlySeries}
              label="Occurrences per hour over the last 24 hours"
              height={100}
              stacked={false}
              legend={false}
              labels={hourlyLabels(issue.hourly.length)}
              unit="events"
              xStart="24h ago"
              xEnd="now"
            />
            {events.length === 0 ? (
              <Blank text="No occurrences retained." />
            ) : (
              <ul class={stylex.attrs(styles.eventList).class}>
                {events.map((event, index) => {
                  const isSelected = index === selectedIndex;
                  const when = microsecondsToIso(event.tsUs);
                  return (
                    <li
                      key={`${event.tsUs}:${event.traceId}:${index}`}
                      class={stylex.attrs(styles.eventItem).class}
                    >
                      <button
                        type="button"
                        class={
                          isSelected
                            ? stylex.attrs(styles.eventButton, styles.eventButtonSelected).class
                            : stylex.attrs(styles.eventButton).class
                        }
                        aria-pressed={isSelected}
                        onclick={() => selectedEvent.set(index)}
                      >
                        <span
                          class={stylex.attrs(styles.eventTime, styles.eventTimeCell).class}
                          title={absoluteTime(when)}
                        >
                          {timeAgo(when)}
                        </span>
                        <Mono title={`${event.method} ${event.path}`}>
                          {event.method} {event.path}
                        </Mono>
                        <span class={stylex.attrs(styles.eventMeta).class}>
                          <Muted>
                            {event.browser === "" ? "(unknown browser)" : event.browser}
                            {" · "}
                            {event.os === "" ? "(unknown os)" : event.os}
                          </Muted>
                        </span>
                        <StatusClassBadge status={event.httpStatus} />
                      </button>
                    </li>
                  );
                })}
              </ul>
            )}
          </div>
        </Panel>
      </Section>

      <Section
        title="Stack trace"
        aside={
          selected === null ? undefined : (
            <Muted>
              {selected.method} {selected.path}
            </Muted>
          )
        }
      >
        <Panel>
          {selected === null ? (
            <Blank text="Select an occurrence to inspect its stack trace." />
          ) : (
            <div class={stylex.attrs(styles.body).class}>
              <div class={stylex.attrs(styles.metaGrid).class}>
                <Meta label="Request">
                  <Mono>
                    {selected.method} {selected.path}
                  </Mono>
                </Meta>
                <Meta label="Status">
                  <StatusClassBadge status={selected.httpStatus} />
                </Meta>
                <Meta label="Browser">
                  {selected.browser === "" ? "(not recorded)" : selected.browser}
                </Meta>
                <Meta label="OS">{selected.os === "" ? "(not recorded)" : selected.os}</Meta>
                <Meta label="Trace">
                  {selected.traceId === "" ? "(not recorded)" : selected.traceId}
                </Meta>
                <Meta label="Cell">{selected.cell === "" ? "(not recorded)" : selected.cell}</Meta>
                <Meta label="URL">{selected.url === "" ? "(not recorded)" : selected.url}</Meta>
                <Meta label="Release">
                  {selected.release === ""
                    ? "(not recorded)"
                    : selected.environment === ""
                      ? selected.release
                      : `${selected.release} · ${selected.environment}`}
                </Meta>
                {selected.sha === "" ? null : (
                  <Meta label="SHA">
                    <CopyChip
                      value={selected.sha}
                      display={selected.sha.slice(0, 7)}
                      title={selected.sha}
                    />
                  </Meta>
                )}
              </div>
              {selected.frames.length === 0 ? (
                <Muted>No stack frames recorded.</Muted>
              ) : (
                <MonoBlock label="Stack trace" text={frameLines(selected)} />
              )}
              {selected.logs.length === 0 ? null : (
                <div class={stylex.attrs(styles.logsBlock).class}>
                  <Muted>Occurrence logs</Muted>
                  <MonoBlock label="Occurrence logs" text={selected.logs.join("\n")} />
                </div>
              )}
              {selected.context === "" ? null : (
                <div class={stylex.attrs(styles.logsBlock).class}>
                  <Muted>Context</Muted>
                  <MonoBlock label="Occurrence context" text={selected.context} />
                </div>
              )}
            </div>
          )}
        </Panel>
      </Section>
    </div>
  );
}
