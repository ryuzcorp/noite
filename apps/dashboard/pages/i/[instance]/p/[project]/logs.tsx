// Logs: live log tail, retained history, and the requests table in one
// workspace tab. Live tails `/logs/stream` (SSE) and reconnects with the
// runner's snapshot; history reads `/logs/entries` over a time range; requests
// reads the observe endpoint with status/path filters. Level/search filtering
// is client-side over the parsed line model so all log modes share it.

import { SegmentedControl, SegmentedControlItem } from "@ilha/ui-sdk/segmented-control";
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { input } from "coatx/input";
import { segmentedControl, segmentedControlItem } from "coatx/segmented-control";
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

import {
  listLogEntries,
  listRequests,
  logRangeMs,
  type LogRange,
  type RequestItem,
  type RequestRange,
  type RequestStatusClass,
} from "../../../../_observability/api-observe.ts";
import { useConsoleRoute } from "../../../../_console/route.ts";
import { readStream } from "../../../../_shared/runner/stream.ts";
import { absoluteTime, duration } from "../../../../_shared/runner/format.ts";
import {
  Blank,
  Mono,
  Muted,
  Panel,
  Truncate,
  LoadingRows,
  Unpaired,
} from "../../../../_shared/ui/ui.tsx";
import {
  clockFromMs,
  clockFromTimestamp,
  filterLogs,
  ObserveDenied,
  parseLogEntry,
  parseLogFrameData,
  parseLogLine,
  StatusClassBadge,
  type LogLevelFilter,
  type ParsedLogLine,
} from "../../../../_observability/ui.tsx";
import { failureOf, type Failure } from "../../../../_shared/ui/feedback.tsx";
import { ObservabilitySubNav } from "../../../../_project/ui.tsx";

const LIVE_LIMIT = 1000;
const HISTORY_LIMIT = 500;
const REQUEST_LIMIT = 100;

type Mode = "live" | "history" | "requests";
type LiveStatus = "connecting" | "live" | "paused" | "stopped" | "ended";

const MODES: readonly { value: Mode; label: string }[] = [
  { value: "live", label: "Live" },
  { value: "history", label: "History" },
  { value: "requests", label: "Requests" },
];

const LEVEL_OPTIONS: readonly { value: LogLevelFilter; label: string }[] = [
  { value: "all", label: "All" },
  { value: "error", label: "Error" },
  { value: "warn", label: "Warn" },
  { value: "info", label: "Info" },
];

const HISTORY_RANGES: readonly { value: LogRange; label: string }[] = [
  { value: "1h", label: "1h" },
  { value: "24h", label: "24h" },
  { value: "7d", label: "7d" },
];

const REQUEST_RANGES: readonly { value: RequestRange; label: string }[] = [
  { value: "1h", label: "1h" },
  { value: "24h", label: "24h" },
  { value: "7d", label: "7d" },
];

const REQUEST_STATUSES: readonly { value: "all" | RequestStatusClass; label: string }[] = [
  { value: "all", label: "All" },
  { value: "2xx", label: "2xx" },
  { value: "3xx", label: "3xx" },
  { value: "4xx", label: "4xx" },
  { value: "5xx", label: "5xx" },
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
    gap: "0.5rem",
    paddingBlock: "0.625rem",
    paddingInline: "0.75rem",
    borderBottomWidth: 1,
    borderBottomStyle: "solid",
    borderBottomColor: colors.border,
    backgroundColor: colors.card,
    position: "sticky",
    top: 0,
    zIndex: 10,
  },
  toolbarGroup: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    gap: "0.5rem",
    minWidth: 0,
  },
  search: {
    width: "13rem",
    maxWidth: "100%",
  },
  pathSearch: {
    width: "15rem",
    maxWidth: "100%",
  },
  viewerWrap: {
    position: "relative",
    display: "flex",
    flexDirection: "column",
    minWidth: 0,
  },
  viewer: {
    maxHeight: "65vh",
    minHeight: "18rem",
    overflowY: "auto",
    overflowX: "auto",
    paddingBlock: "0.375rem",
    backgroundColor: colors.card,
    fontFamily: "var(--font-mono)",
    fontSize: "0.75rem",
    lineHeight: 1.5,
  },
  logRow: {
    display: "grid",
    alignItems: "stretch",
    gap: "0",
    gridTemplateColumns: "5.75rem minmax(0, 1fr)",
    minWidth: 0,
  },
  logTime: {
    color: colors.mutedForeground,
    paddingInline: "0.75rem",
    paddingBlock: "0.0625rem",
    whiteSpace: "nowrap",
    fontVariantNumeric: "tabular-nums",
    fontFamily: "var(--font-mono)",
    fontSize: "0.75rem",
    lineHeight: 1.5,
  },
  logMessage: {
    margin: 0,
    paddingInline: "0.75rem 1rem",
    paddingBlock: "0.0625rem",
    borderInlineStartWidth: 2,
    borderInlineStartStyle: "solid",
    whiteSpace: "pre-wrap",
    overflowWrap: "anywhere",
    color: colors.foreground,
    fontFamily: "var(--font-mono)",
    fontSize: "0.75rem",
    lineHeight: 1.5,
  },
  stripeError: {
    borderInlineStartColor: colors.destructive,
  },
  stripeWarn: {
    borderInlineStartColor: colors.warning,
  },
  stripeInfo: {
    borderInlineStartColor: colors.border,
  },
  viewerPad: {
    padding: "0.75rem",
  },
  jumpWrap: {
    position: "absolute",
    insetInlineEnd: "0.75rem",
    bottom: "0.75rem",
    zIndex: 5,
  },
  requestScroll: {
    overflowX: "auto",
    maxWidth: "100%",
  },
  footer: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    justifyContent: "space-between",
    gap: "0.75rem",
    paddingBlock: "0.625rem",
    paddingInline: "0.75rem",
    borderTopWidth: 1,
    borderTopStyle: "solid",
    borderTopColor: colors.border,
    fontSize: "0.8125rem",
    color: colors.mutedForeground,
  },
});

function isMode(value: string | null): value is Mode {
  return value === "live" || value === "history" || value === "requests";
}

function isLogRange(value: string | null): value is LogRange {
  return value === "1h" || value === "24h" || value === "7d";
}

function isRequestRange(value: string | null): value is RequestRange {
  return value === "1h" || value === "24h" || value === "7d";
}

function isLevelFilter(value: string | null): value is LogLevelFilter {
  return value === "all" || value === "error" || value === "warn" || value === "info";
}

function isRequestStatus(value: string | null): value is "all" | RequestStatusClass {
  return (
    value === "all" || value === "2xx" || value === "3xx" || value === "4xx" || value === "5xx"
  );
}

function logStripe(row: ParsedLogLine): string {
  const tone =
    row.level === "error"
      ? styles.stripeError
      : row.level === "warn"
        ? styles.stripeWarn
        : styles.stripeInfo;
  return stylex.attrs(styles.logMessage, tone).class ?? "";
}

export default function Logs() {
  const route = useConsoleRoute();
  if (route.projectRef === "") {
    return (
      <div class={stylex.attrs(styles.pageStack).class}>
        <Unpaired what="Logs" />
      </div>
    );
  }
  return (
    <LogsPanel
      key={`${route.instanceId}:${route.projectRef}`}
      instanceId={route.instanceId}
      projectRef={route.projectRef}
      runnerUrl={route.runnerUrl}
    />
  );
}

function LogsPanel({
  instanceId,
  projectRef,
  runnerUrl,
}: {
  instanceId: string;
  projectRef: string;
  runnerUrl: string;
}) {
  const mode = atom<Mode>("live");

  const liveLines = atom<string[]>([]);
  const liveStatus = atom<LiveStatus>("connecting");
  const liveFailure = atom<Failure | null>(null);
  const liveAbort = atom<AbortController | null>(null);

  const levelFilter = atom<LogLevelFilter>("all");
  const search = atom("");

  const historyRange = atom<LogRange>("1h");
  const historyRows = atom<ParsedLogLine[]>([]);
  const historyLoading = atom(true);
  const historyLoaded = atom(false);
  const historyFailure = atom<Failure | null>(null);
  const historySeq = atom(0);

  const reqStatus = atom<"all" | RequestStatusClass>("all");
  const reqPath = atom("");
  const reqRange = atom<RequestRange>("1h");
  const requests = atom<RequestItem[]>([]);
  const nextCursor = atom<string | null>(null);
  const requestsLoading = atom(true);
  const requestsLoaded = atom(false);
  const requestsLoadingMore = atom(false);
  const requestsFailure = atom<Failure | null>(null);
  const reqSeq = atom(0);
  const pathTimer = atom<number | null>(null);

  const scroller = atom<HTMLElement | null>(null);
  const pinned = atom(true);

  function stopLive(): void {
    liveAbort()?.abort();
    liveAbort.set(null);
  }

  function scrollToBottom(): void {
    const el = scroller();
    if (el !== null) {
      el.scrollTop = el.scrollHeight;
    }
  }

  function stick(): void {
    if (!pinned()) {
      return;
    }
    const scroll = (): void => {
      if (!pinned()) {
        return;
      }
      const el = scroller();
      if (el !== null) {
        el.scrollTop = el.scrollHeight;
      }
    };
    if (typeof requestAnimationFrame === "function") {
      requestAnimationFrame(scroll);
    } else {
      scroll();
    }
  }

  async function startLive(): Promise<void> {
    stopLive();
    const controller = new AbortController();
    liveAbort.set(controller);
    liveFailure.set(null);
    liveStatus.set("connecting");
    try {
      for await (const frame of readStream(
        runnerUrl,
        `/api/v1/projects/${encodeURIComponent(projectRef)}/logs/stream`,
        { signal: controller.signal },
      )) {
        if (controller.signal.aborted || liveAbort() !== controller) {
          return;
        }
        const parsed = parseLogFrameData(frame.data);
        if (parsed.kind === "snapshot") {
          liveLines.set(parsed.lines);
        } else {
          const next = [...liveLines(), parsed.line];
          liveLines.set(next.length > LIVE_LIMIT ? next.slice(next.length - LIVE_LIMIT) : next);
        }
        liveStatus.set("live");
        stick();
      }
      if (!controller.signal.aborted && liveAbort() === controller) {
        liveStatus.set("ended");
        liveAbort.set(null);
      }
    } catch (error) {
      if (controller.signal.aborted || liveAbort() !== controller) {
        return;
      }
      liveFailure.set(failureOf(error));
      liveStatus.set("stopped");
      liveAbort.set(null);
    }
  }

  function pauseLive(): void {
    stopLive();
    liveStatus.set("paused");
  }

  function toggleLive(): void {
    const state = liveStatus();
    if (state === "paused" || state === "stopped" || state === "ended") {
      void startLive();
      return;
    }
    pauseLive();
  }

  async function loadHistory(): Promise<void> {
    const token = historySeq() + 1;
    historySeq.set(token);
    historyLoading.set(true);
    historyFailure.set(null);
    try {
      const entries = await listLogEntries(runnerUrl, projectRef, {
        fromMs: Date.now() - logRangeMs(historyRange()),
        limit: HISTORY_LIMIT,
      });
      if (historySeq() !== token) {
        return;
      }
      historyRows.set(entries.map(parseLogEntry));
      historyLoaded.set(true);
      stick();
    } catch (error) {
      if (historySeq() !== token) {
        return;
      }
      historyFailure.set(failureOf(error));
      historyLoaded.set(true);
    } finally {
      if (historySeq() === token) {
        historyLoading.set(false);
      }
    }
  }

  async function loadRequests(more: boolean): Promise<void> {
    const token = reqSeq() + 1;
    reqSeq.set(token);
    const cursorValue = more ? nextCursor() : null;
    requestsFailure.set(null);
    if (more) {
      requestsLoadingMore.set(true);
    } else {
      requests.set([]);
      nextCursor.set(null);
      requestsLoading.set(true);
      requestsLoaded.set(false);
    }
    try {
      const statusValue = reqStatus();
      const pathValue = reqPath().trim();
      const response = await listRequests(runnerUrl, projectRef, {
        cursor: cursorValue ?? undefined,
        limit: REQUEST_LIMIT,
        path: pathValue === "" ? undefined : pathValue,
        range: reqRange(),
        status: statusValue === "all" ? undefined : statusValue,
      });
      if (reqSeq() !== token) {
        return;
      }
      requests.set(more ? [...requests(), ...response.requests] : response.requests);
      const next = response.nextCursor;
      nextCursor.set(next !== undefined && next !== "" ? next : null);
      requestsLoaded.set(true);
    } catch (error) {
      if (reqSeq() !== token) {
        return;
      }
      requestsFailure.set(failureOf(error));
      requestsLoaded.set(true);
    } finally {
      if (reqSeq() === token) {
        requestsLoading.set(false);
        requestsLoadingMore.set(false);
      }
    }
  }

  function chooseMode(next: string | null): void {
    if (!isMode(next) || next === mode()) {
      return;
    }
    mode.set(next);
    if (next === "live") {
      void startLive();
      return;
    }
    stopLive();
    if (next === "history") {
      void loadHistory();
    } else {
      void loadRequests(false);
    }
  }

  function chooseLevel(next: string | null): void {
    if (!isLevelFilter(next)) {
      return;
    }
    levelFilter.set(next);
    stick();
  }

  function updateSearch(value: string): void {
    search.set(value);
    stick();
  }

  function chooseHistoryRange(next: string | null): void {
    if (!isLogRange(next)) {
      return;
    }
    historyRange.set(next);
    if (mode() === "history") {
      void loadHistory();
    }
  }

  function chooseRequestStatus(next: string | null): void {
    if (!isRequestStatus(next)) {
      return;
    }
    reqStatus.set(next);
    if (mode() === "requests") {
      void loadRequests(false);
    }
  }

  function chooseRequestRange(next: string | null): void {
    if (!isRequestRange(next)) {
      return;
    }
    reqRange.set(next);
    if (mode() === "requests") {
      void loadRequests(false);
    }
  }

  function updateRequestPath(value: string): void {
    reqPath.set(value);
    clearTimeout(pathTimer() ?? undefined);
    const timer = window.setTimeout(() => {
      pathTimer.set(null);
      if (mode() === "requests") {
        void loadRequests(false);
      }
    }, 300);
    pathTimer.set(timer);
  }

  watch.once(() => {
    void startLive();
    return () => {
      stopLive();
      clearTimeout(pathTimer() ?? undefined);
    };
  });

  const currentMode = mode();
  const liveRows = liveLines().map((line) => parseLogLine(line));
  const historyRowsValue = historyRows();
  const rows =
    currentMode === "live"
      ? filterLogs(liveRows, { level: levelFilter(), query: search() })
      : filterLogs(historyRowsValue, { level: levelFilter(), query: search() });
  const liveFailureSnapshot = liveFailure();
  const historyFailureSnapshot = historyFailure();
  const requestsFailureSnapshot = requestsFailure();
  const liveStatusValue = liveStatus();
  const allRowsEmpty =
    currentMode === "live" ? liveLines().length === 0 : historyRowsValue.length === 0;
  const activeFailure =
    currentMode === "live"
      ? liveFailureSnapshot
      : currentMode === "history"
        ? historyFailureSnapshot
        : requestsFailureSnapshot;
  const activeScope = "project:read";

  return (
    <div class={stylex.attrs(styles.pageStack).class}>
      <ObservabilitySubNav section="logs" instanceId={instanceId} projectRef={projectRef} />
      <Panel>
        <div class={stylex.attrs(styles.toolbar).class}>
          <div class={stylex.attrs(styles.toolbarGroup).class}>
            <SegmentedControl
              aria-label="Log view"
              value={currentMode}
              onValueChange={(next) => chooseMode(next)}
              class={segmentedControl()}
            >
              {MODES.map((option) => (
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

          {currentMode === "requests" ? (
            <div class={stylex.attrs(styles.toolbarGroup).class}>
              <SegmentedControl
                aria-label="Status class"
                value={reqStatus()}
                onValueChange={(next) => chooseRequestStatus(next)}
                class={segmentedControl()}
              >
                {REQUEST_STATUSES.map((option) => (
                  <SegmentedControlItem
                    key={option.value}
                    value={option.value}
                    class={(state) => segmentedControlItem({ checked: state.checked })}
                  >
                    {option.label}
                  </SegmentedControlItem>
                ))}
              </SegmentedControl>
              <input
                class={input({ class: stylex.attrs(styles.pathSearch).class })}
                type="text"
                placeholder="Filter by path"
                aria-label="Filter requests by path"
                autocomplete="off"
                spellcheck={false}
                value={reqPath()}
                oninput={(event) => updateRequestPath((event.target as HTMLInputElement).value)}
              />
              <SegmentedControl
                aria-label="Request range"
                value={reqRange()}
                onValueChange={(next) => chooseRequestRange(next)}
                class={segmentedControl()}
              >
                {REQUEST_RANGES.map((option) => (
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
          ) : (
            <div class={stylex.attrs(styles.toolbarGroup).class}>
              <SegmentedControl
                aria-label="Level"
                value={levelFilter()}
                onValueChange={(next) => chooseLevel(next)}
                class={segmentedControl()}
              >
                {LEVEL_OPTIONS.map((option) => (
                  <SegmentedControlItem
                    key={option.value}
                    value={option.value}
                    class={(state) => segmentedControlItem({ checked: state.checked })}
                  >
                    {option.label}
                  </SegmentedControlItem>
                ))}
              </SegmentedControl>
              <input
                class={input({ class: stylex.attrs(styles.search).class })}
                type="text"
                placeholder="Search logs"
                aria-label="Search logs"
                autocomplete="off"
                spellcheck={false}
                value={search()}
                oninput={(event) => updateSearch((event.target as HTMLInputElement).value)}
              />
              {currentMode === "history" ? (
                <SegmentedControl
                  aria-label="History range"
                  value={historyRange()}
                  onValueChange={(next) => chooseHistoryRange(next)}
                  class={segmentedControl()}
                >
                  {HISTORY_RANGES.map((option) => (
                    <SegmentedControlItem
                      key={option.value}
                      value={option.value}
                      class={(state) => segmentedControlItem({ checked: state.checked })}
                    >
                      {option.label}
                    </SegmentedControlItem>
                  ))}
                </SegmentedControl>
              ) : (
                <button
                  type="button"
                  class={button({ size: "sm", variant: "outline" })}
                  onclick={() => toggleLive()}
                >
                  {liveStatusValue === "paused"
                    ? "Resume"
                    : liveStatusValue === "stopped" || liveStatusValue === "ended"
                      ? "Retry"
                      : "Pause"}
                </button>
              )}
            </div>
          )}
        </div>

        {currentMode === "requests" ? (
          activeFailure !== null ? (
            <div class={stylex.attrs(styles.viewerPad).class}>
              <ObserveDenied failure={activeFailure} scope={activeScope} what="Requests" />
            </div>
          ) : requestsLoading() ? (
            <div class={stylex.attrs(styles.viewerPad).class}>
              <LoadingRows count={6} />
            </div>
          ) : requests().length === 0 ? (
            <Blank
              text="No requests in this range."
              cli={`void project requests --range ${reqRange()}`}
            />
          ) : (
            <>
              <div class={`${tableContainer()} ${stylex.attrs(styles.requestScroll).class}`}>
                <table class={table()}>
                  <thead class={tableHeader()}>
                    <tr class={tableRow()}>
                      <th class={tableHead()}>Time</th>
                      <th class={tableHead()}>Method</th>
                      <th class={tableHead()}>Path</th>
                      <th class={tableHead()}>Status</th>
                      <th class={tableHead()}>Duration</th>
                      <th class={tableHead()}>Country</th>
                    </tr>
                  </thead>
                  <tbody class={tableBody()}>
                    {requests().map((request, index) => (
                      <tr
                        key={`${request.ts}:${request.method}:${request.path}:${index}`}
                        class={tableRow()}
                      >
                        <td class={tableCell()}>
                          <span title={absoluteTime(request.ts)}>
                            {clockFromTimestamp(request.ts)}
                          </span>
                        </td>
                        <td class={tableCell()}>
                          <Mono>{request.method}</Mono>
                        </td>
                        <td class={tableCell()}>
                          <Truncate title={`${request.host}${request.path}`}>
                            {request.path}
                          </Truncate>
                        </td>
                        <td class={tableCell()}>
                          <StatusClassBadge status={request.status} />
                        </td>
                        <td class={tableCell()}>{duration(request.durationMs)}</td>
                        <td class={tableCell()}>
                          <Muted>{request.country ?? "—"}</Muted>
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
              <div class={stylex.attrs(styles.footer).class}>
                <span>
                  {requests().length} request{requests().length === 1 ? "" : "s"}
                </span>
                {nextCursor() === null ? null : (
                  <button
                    type="button"
                    class={button({ size: "sm", variant: "outline" })}
                    disabled={requestsLoadingMore()}
                    onclick={() => void loadRequests(true)}
                  >
                    {requestsLoadingMore() ? "Loading…" : "More"}
                  </button>
                )}
              </div>
            </>
          )
        ) : (
          <div class={stylex.attrs(styles.viewerWrap).class}>
            {activeFailure !== null ? (
              <div class={stylex.attrs(styles.viewerPad).class}>
                <ObserveDenied
                  failure={activeFailure}
                  scope={activeScope}
                  what={currentMode === "live" ? "Live logs" : "Log history"}
                />
              </div>
            ) : currentMode === "history" && historyLoading() && !historyLoaded() ? (
              <div class={stylex.attrs(styles.viewerPad).class}>
                <LoadingRows count={8} />
              </div>
            ) : currentMode === "live" &&
              liveStatusValue === "connecting" &&
              liveLines().length === 0 ? (
              <div class={stylex.attrs(styles.viewerPad).class}>
                <LoadingRows count={8} />
              </div>
            ) : rows.length === 0 ? (
              <Blank
                text={
                  allRowsEmpty
                    ? currentMode === "live"
                      ? liveStatusValue === "paused"
                        ? "Live tail paused."
                        : "Waiting for live logs."
                      : "No log lines in this range."
                    : "No log lines match this filter."
                }
                cli={
                  allRowsEmpty
                    ? currentMode === "live"
                      ? "void project logs --range 1h"
                      : `void project logs --range ${historyRange()}`
                    : undefined
                }
              />
            ) : (
              <div
                ref={(el) => scroller.set(el)}
                class={stylex.attrs(styles.viewer).class}
                aria-label={currentMode === "live" ? "Live logs" : "Log history"}
                onscroll={(event) => {
                  const el = event.currentTarget as HTMLElement;
                  const atBottom = el.scrollHeight - el.scrollTop - el.clientHeight < 24;
                  pinned.set(atBottom);
                }}
              >
                {rows.map((row, index) => (
                  <div
                    key={
                      row.seq !== undefined
                        ? `seq:${row.seq}`
                        : `${index}:${row.ts ?? ""}:${row.message.slice(0, 24)}`
                    }
                    class={stylex.attrs(styles.logRow).class}
                  >
                    <span class={stylex.attrs(styles.logTime).class} title={row.ts ?? undefined}>
                      {row.tsMs === null ? "" : clockFromMs(row.tsMs)}
                    </span>
                    <span class={logStripe(row)} title={row.raw}>
                      {row.message}
                    </span>
                  </div>
                ))}
              </div>
            )}
            {currentMode === "live" ? (
              <div class={stylex.attrs(styles.footer).class}>
                <span>
                  {liveStatusValue === "live"
                    ? "Live"
                    : liveStatusValue === "connecting"
                      ? "Connecting"
                      : liveStatusValue === "paused"
                        ? "Paused"
                        : liveStatusValue === "ended"
                          ? "Stream ended"
                          : "Stopped"}
                </span>
                <Muted>{rows.length} lines</Muted>
              </div>
            ) : null}
            {pinned() || rows.length === 0 ? null : (
              <div class={stylex.attrs(styles.jumpWrap).class}>
                <button
                  type="button"
                  class={button({ size: "sm", variant: "outline" })}
                  onclick={() => {
                    pinned.set(true);
                    scrollToBottom();
                  }}
                >
                  Jump to latest
                </button>
              </div>
            )}
          </div>
        )}
      </Panel>
    </div>
  );
}
