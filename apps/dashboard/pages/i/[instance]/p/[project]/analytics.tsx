// Analytics: traffic totals and a stacked humans/bots chart, top lists, the
// page-view recording toggle, and the Performance section fed by the hourly
// `/metrics` and `/metrics/breakdown` reads. Range picker drives both halves.

import { SegmentedControl, SegmentedControlItem } from "@ilha/ui-sdk/segmented-control";
import { Switch, SwitchThumb } from "@ilha/ui-sdk/switch";
import * as stylex from "@stylexjs/stylex";
import { segmentedControl, segmentedControlItem } from "coatx/segmented-control";
import { switchRoot, switchThumb } from "coatx/switch";
import { colors } from "coatx/tokens.stylex";
import { atom, watch } from "ilha";

import {
  getAnalytics,
  metricsHoursForRange,
  putAnalyticsSettings,
  type AnalyticsRange,
  type AnalyticsResponse,
  type AnalyticsTopEntry,
} from "../../../../_observability/api-observe.ts";
import type { AppMetric, MetricsBreakdown } from "../../../../_shared/runner/api.ts";
import { hasScope } from "../../../../_console/console.ts";
import { bytes, compact, duration, percent } from "../../../../_shared/runner/format.ts";
import { useConsoleRoute } from "../../../../_console/route.ts";
import { getBreakdown, getMetrics } from "../../../../_observability/client.ts";
import {
  Blank,
  Kpi,
  KpiStrip,
  Muted,
  Panel,
  Section,
  Truncate,
  LoadingRows,
  Unpaired,
} from "../../../../_shared/ui/ui.tsx";
import { AreaChart, ObserveDenied, type ChartSeries } from "../../../../_observability/ui.tsx";
import { failureOf, type Failure } from "../../../../_shared/ui/feedback.tsx";
import { ObservabilitySubNav } from "../../../../_project/ui.tsx";

const RANGES: readonly { value: AnalyticsRange; label: string }[] = [
  { value: "24h", label: "24h" },
  { value: "7d", label: "7d" },
  { value: "30d", label: "30d" },
  { value: "90d", label: "90d" },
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
  recording: {
    display: "flex",
    alignItems: "center",
    gap: "0.5rem",
    fontSize: "0.8125rem",
    color: colors.mutedForeground,
  },
  chartPanel: {
    padding: "0.875rem 1rem",
  },
  chartHead: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "baseline",
    justifyContent: "space-between",
    gap: "0.5rem",
    marginBottom: "0.5rem",
  },
  chartTitle: {
    margin: 0,
    fontSize: "0.875rem",
    fontWeight: 600,
    letterSpacing: "-0.01em",
    color: colors.foreground,
  },
  chartNote: {
    fontSize: "0.75rem",
    color: colors.mutedForeground,
  },
  topGrid: {
    display: "grid",
    gap: "0.75rem",
    gridTemplateColumns: "repeat(auto-fit, minmax(15rem, 1fr))",
  },
  topPanel: {
    display: "flex",
    flexDirection: "column",
    gap: "0.5rem",
    backgroundColor: colors.card,
    borderWidth: 1,
    borderStyle: "solid",
    borderColor: colors.border,
    borderRadius: "0.625rem",
    paddingBlock: "0.75rem",
    paddingInline: "0.875rem",
    minWidth: 0,
  },
  topTitle: {
    margin: 0,
    fontSize: "0.8125rem",
    fontWeight: 600,
    color: colors.foreground,
  },
  topList: {
    listStyle: "none",
    margin: 0,
    padding: 0,
    display: "flex",
    flexDirection: "column",
    gap: "0.375rem",
  },
  topRow: {
    display: "flex",
    alignItems: "center",
    justifyContent: "space-between",
    gap: "0.75rem",
    fontSize: "0.8125rem",
    minWidth: 0,
  },
  topValue: {
    display: "flex",
    alignItems: "center",
    gap: "0.5rem",
    minWidth: 0,
    color: colors.foreground,
  },
  topEmpty: {
    margin: 0,
    fontSize: "0.8125rem",
    color: colors.mutedForeground,
  },
  chartGrid: {
    display: "grid",
    gap: "0.75rem",
    gridTemplateColumns: "repeat(auto-fit, minmax(18rem, 1fr))",
  },
  breakdownGrid: {
    display: "grid",
    gap: "0.75rem",
    gridTemplateColumns: "repeat(auto-fit, minmax(15rem, 1fr))",
    marginTop: "0.25rem",
  },
});

function isAnalyticsRange(value: string | null): value is AnalyticsRange {
  return value === "24h" || value === "7d" || value === "30d" || value === "90d";
}

function sum(values: readonly number[]): number {
  let total = 0;
  for (const value of values) {
    if (Number.isFinite(value)) {
      total += value;
    }
  }
  return total;
}

function peak(values: readonly number[]): number {
  let max = 0;
  for (const value of values) {
    if (Number.isFinite(value) && value > max) {
      max = value;
    }
  }
  return max;
}

function TopListPanel({
  title,
  entries,
}: {
  title: string;
  entries: readonly AnalyticsTopEntry[];
}) {
  return (
    <div class={stylex.attrs(styles.topPanel).class}>
      <h3 class={stylex.attrs(styles.topTitle).class}>{title}</h3>
      {entries.length === 0 ? (
        <p class={stylex.attrs(styles.topEmpty).class}>No views yet.</p>
      ) : (
        <ul class={stylex.attrs(styles.topList).class}>
          {entries.map((entry, index) => (
            <li key={`${title}:${index}:${entry.value}`} class={stylex.attrs(styles.topRow).class}>
              <span class={stylex.attrs(styles.topValue).class}>
                <Truncate title={entry.value}>
                  {entry.value === "" ? "(not recorded)" : entry.value}
                </Truncate>
              </span>
              <Muted>{compact(entry.views)}</Muted>
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

export default function Analytics() {
  const route = useConsoleRoute();
  if (route.projectRef === "") {
    return (
      <div class={stylex.attrs(styles.pageStack).class}>
        <Unpaired what="Analytics" />
      </div>
    );
  }
  return (
    <AnalyticsPanel
      key={`${route.instanceId}:${route.projectRef}`}
      instanceId={route.instanceId}
      projectRef={route.projectRef}
      runnerUrl={route.runnerUrl}
    />
  );
}

function AnalyticsPanel({
  instanceId,
  projectRef,
  runnerUrl,
}: {
  instanceId: string;
  projectRef: string;
  runnerUrl: string;
}) {
  const range = atom<AnalyticsRange>("7d");
  const analytics = atom<AnalyticsResponse | null>(null);
  const analyticsLoading = atom(true);
  const analyticsFailure = atom<Failure | null>(null);

  const metrics = atom<AppMetric[]>([]);
  const breakdown = atom<MetricsBreakdown | null>(null);
  const metricsLoading = atom(true);
  const metricsFailure = atom<Failure | null>(null);

  const recording = atom(false);
  const recordingBusy = atom(false);
  const recordingFailure = atom<Failure | null>(null);

  const seq = atom(0);

  async function loadAnalytics(which: AnalyticsRange, token: number): Promise<void> {
    try {
      const response = await getAnalytics(runnerUrl, projectRef, { range: which });
      if (seq() !== token) {
        return;
      }
      analytics.set(response);
      recording.set(response.recording);
    } catch (error) {
      if (seq() !== token) {
        return;
      }
      analyticsFailure.set(failureOf(error));
    } finally {
      if (seq() === token) {
        analyticsLoading.set(false);
      }
    }
  }

  async function loadPerformance(which: AnalyticsRange, token: number): Promise<void> {
    const hours = metricsHoursForRange(which);
    try {
      const [rows, kinds] = await Promise.all([
        getMetrics(runnerUrl, projectRef, { hours }),
        getBreakdown(runnerUrl, projectRef, { hours }),
      ]);
      if (seq() !== token) {
        return;
      }
      metrics.set(rows);
      breakdown.set(kinds);
    } catch (error) {
      if (seq() !== token) {
        return;
      }
      metricsFailure.set(failureOf(error));
    } finally {
      if (seq() === token) {
        metricsLoading.set(false);
      }
    }
  }

  function loadAll(which: AnalyticsRange): void {
    const token = seq() + 1;
    seq.set(token);
    analyticsLoading.set(true);
    analyticsFailure.set(null);
    metricsLoading.set(true);
    metricsFailure.set(null);
    void loadAnalytics(which, token);
    void loadPerformance(which, token);
  }

  function chooseRange(next: string | null): void {
    if (!isAnalyticsRange(next) || next === range()) {
      return;
    }
    range.set(next);
    loadAll(next);
  }

  async function toggleRecording(next: boolean): Promise<void> {
    if (!hasScope("project:deploy") || recordingBusy()) {
      return;
    }
    const previous = recording();
    recording.set(next);
    recordingBusy.set(true);
    recordingFailure.set(null);
    try {
      const response = await putAnalyticsSettings(runnerUrl, projectRef, { recording: next });
      const stored = typeof response.recording === "boolean" ? response.recording : next;
      recording.set(stored);
      const current = analytics();
      if (current !== null) {
        analytics.set({ ...current, recording: stored });
      }
    } catch (error) {
      recording.set(previous);
      recordingFailure.set(failureOf(error));
    } finally {
      recordingBusy.set(false);
    }
  }

  watch.once(() => {
    loadAll(range());
  });

  const rangeValue = range();
  const analyticsValue = analytics();
  const analyticsFailureValue = analyticsFailure();
  const metricsValue = metrics();
  const breakdownValue = breakdown();
  const metricsFailureValue = metricsFailure();
  const recordingFailureValue = recordingFailure();
  const canMutate = hasScope("project:deploy");

  const seriesPoints = analyticsValue?.series ?? [];
  const trafficSeries: ChartSeries[] = [
    {
      name: "Humans",
      values: seriesPoints.map((point) => point.humans),
      tone: "chart1",
    },
    {
      name: "Bots",
      values: seriesPoints.map((point) => point.bots),
      tone: "chart2",
    },
  ];

  const requestsSeries: ChartSeries[] = [
    {
      name: "Requests",
      values: metricsValue.map((row) => row.requests),
      tone: "chart1",
    },
    {
      name: "Errors",
      values: metricsValue.map((row) => row.errors),
      tone: "destructive",
    },
  ];
  const latencySeries: ChartSeries[] = [
    {
      name: "p50",
      values: metricsValue.map((row) => row.p50Ms),
      tone: "chart2",
    },
    {
      name: "p95",
      values: metricsValue.map((row) => row.p95Ms),
      tone: "chart3",
    },
  ];
  const cpuSeries: ChartSeries[] = [
    {
      name: "CPU time",
      values: metricsValue.map((row) => row.cpuMs),
      tone: "chart4",
    },
  ];
  const memorySeries: ChartSeries[] = [
    {
      name: "Peak",
      values: metricsValue.map((row) => row.memoryMaxBytes),
      tone: "chart1",
    },
    {
      name: "Average",
      values: metricsValue.map((row) => row.memoryAvgBytes),
      tone: "chart2",
    },
  ];
  const seriesTimestamps = seriesPoints.map((point) => Date.parse(point.ts));
  const bucketTimestamps = metricsValue.map((row) => Date.parse(row.bucketTs));

  const totalRequests = sum(metricsValue.map((row) => row.requests));
  const totalErrors = sum(metricsValue.map((row) => row.errors));
  const totalCpu = sum(metricsValue.map((row) => row.cpuMs));
  const p50Peak = peak(metricsValue.map((row) => row.p50Ms));
  const p95Peak = peak(metricsValue.map((row) => row.p95Ms));
  const memoryPeak = peak(metricsValue.map((row) => row.memoryMaxBytes));

  return (
    <div class={stylex.attrs(styles.pageStack).class}>
      <ObservabilitySubNav section="analytics" instanceId={instanceId} projectRef={projectRef} />
      <div class={stylex.attrs(styles.toolbar).class}>
        <SegmentedControl
          aria-label="Traffic range"
          value={rangeValue}
          onValueChange={(next) => chooseRange(next)}
          class={segmentedControl()}
        >
          {RANGES.map((option) => (
            <SegmentedControlItem
              key={option.value}
              value={option.value}
              class={(state) => segmentedControlItem({ checked: state.checked })}
            >
              {option.label}
            </SegmentedControlItem>
          ))}
        </SegmentedControl>
        <div class={stylex.attrs(styles.recording).class}>
          <span>Page views</span>
          {canMutate ? (
            <Switch
              checked={recording()}
              disabled={recordingBusy() || analyticsLoading()}
              onCheckedChange={(checked) => void toggleRecording(checked)}
              class={(state) => switchRoot({ checked: state.checked })}
            >
              <SwitchThumb class={(state) => switchThumb({ checked: state.checked })} />
            </Switch>
          ) : null}
          <span>{recording() ? "Recording" : "Paused"}</span>
        </div>
      </div>

      {recordingFailureValue === null ? null : (
        <ObserveDenied
          failure={recordingFailureValue}
          scope="project:deploy"
          what="Recording settings"
        />
      )}

      <Section title="Traffic">
        {analyticsLoading() ? (
          <LoadingRows count={2} />
        ) : analyticsFailureValue !== null ? (
          <ObserveDenied failure={analyticsFailureValue} scope="project:read" what="Analytics" />
        ) : analyticsValue === null ? (
          <Panel>
            <Blank
              text="No analytics recorded yet."
              cli={`void project analytics --range ${rangeValue}`}
            />
          </Panel>
        ) : (
          <>
            <KpiStrip>
              <Kpi
                label="Views"
                value={compact(analyticsValue.totals.views)}
                series={seriesPoints.map((point) => point.humans + point.bots)}
                formatValue={compact}
                interactive
              />
              <Kpi
                label="Humans"
                value={compact(analyticsValue.totals.humans)}
                series={seriesPoints.map((point) => point.humans)}
                formatValue={compact}
                interactive
              />
              <Kpi
                label="Bots"
                value={compact(analyticsValue.totals.bots)}
                series={seriesPoints.map((point) => point.bots)}
                formatValue={compact}
                interactive
              />
            </KpiStrip>
            <Panel>
              <div class={stylex.attrs(styles.chartPanel).class}>
                <div class={stylex.attrs(styles.chartHead).class}>
                  <h3 class={stylex.attrs(styles.chartTitle).class}>Humans and bots over time</h3>
                  <span class={stylex.attrs(styles.chartNote).class}>
                    {seriesPoints.length === 0
                      ? "No series points in this range."
                      : `${seriesPoints.length} buckets`}
                  </span>
                </div>
                <AreaChart
                  series={trafficSeries}
                  label="Views over time: humans stacked below bots"
                  height={180}
                  stacked
                  timestamps={seriesTimestamps}
                  unit="views"
                />
              </div>
            </Panel>
            <div class={stylex.attrs(styles.topGrid).class}>
              <TopListPanel title="Pages" entries={analyticsValue.top.pages} />
              <TopListPanel title="Referrers" entries={analyticsValue.top.referrers} />
              <TopListPanel title="Countries" entries={analyticsValue.top.countries} />
              <TopListPanel title="Devices" entries={analyticsValue.top.devices} />
              <TopListPanel title="Browsers" entries={analyticsValue.top.browsers} />
            </div>
          </>
        )}
      </Section>

      <Section title="Performance">
        {metricsLoading() ? (
          <LoadingRows count={4} />
        ) : metricsFailureValue !== null ? (
          <ObserveDenied
            failure={metricsFailureValue}
            scope="project:read"
            what="Performance metrics"
          />
        ) : metricsValue.length === 0 ? (
          <Panel>
            <Blank
              text="No hourly metrics in this window yet."
              cli={`void project analytics --range ${rangeValue}`}
            />
          </Panel>
        ) : (
          <>
            <KpiStrip>
              <Kpi
                label="Requests"
                value={compact(totalRequests)}
                series={metricsValue.map((row) => row.requests)}
                formatValue={compact}
                interactive
              />
              <Kpi
                label="Errors"
                value={compact(totalErrors)}
                series={metricsValue.map((row) => row.errors)}
                formatValue={compact}
                interactive
              />
              <Kpi
                label="p50 latency"
                value={duration(p50Peak)}
                series={metricsValue.map((row) => row.p50Ms)}
                formatValue={duration}
                interactive
              />
              <Kpi
                label="p95 latency"
                value={duration(p95Peak)}
                series={metricsValue.map((row) => row.p95Ms)}
                formatValue={duration}
                interactive
              />
              <Kpi
                label="CPU"
                value={duration(totalCpu)}
                series={metricsValue.map((row) => row.cpuMs)}
                formatValue={duration}
                interactive
              />
              <Kpi
                label="Memory peak"
                value={bytes(memoryPeak)}
                series={metricsValue.map((row) => row.memoryMaxBytes)}
                formatValue={bytes}
                interactive
              />
            </KpiStrip>
            <div class={stylex.attrs(styles.chartGrid).class}>
              <Panel>
                <div class={stylex.attrs(styles.chartPanel).class}>
                  <div class={stylex.attrs(styles.chartHead).class}>
                    <h3 class={stylex.attrs(styles.chartTitle).class}>Requests and errors</h3>
                  </div>
                  <AreaChart
                    series={requestsSeries}
                    label="Requests and errors per hour"
                    height={150}
                    stacked={false}
                    timestamps={bucketTimestamps}
                    unit="req"
                    tooltipExtra={(index) => {
                      const row = metricsValue[index];
                      if (row === undefined || row.requests <= 0) {
                        return null;
                      }
                      return `Error rate ${percent(row.errors / row.requests)}`;
                    }}
                  />
                </div>
              </Panel>
              <Panel>
                <div class={stylex.attrs(styles.chartPanel).class}>
                  <div class={stylex.attrs(styles.chartHead).class}>
                    <h3 class={stylex.attrs(styles.chartTitle).class}>Latency p50 and p95</h3>
                  </div>
                  <AreaChart
                    series={latencySeries}
                    label="p50 and p95 latency per hour in milliseconds"
                    height={150}
                    stacked={false}
                    timestamps={bucketTimestamps}
                    unit="ms"
                  />
                </div>
              </Panel>
              <Panel>
                <div class={stylex.attrs(styles.chartPanel).class}>
                  <div class={stylex.attrs(styles.chartHead).class}>
                    <h3 class={stylex.attrs(styles.chartTitle).class}>CPU time</h3>
                  </div>
                  <AreaChart
                    series={cpuSeries}
                    label="CPU milliseconds per hour"
                    height={150}
                    stacked={false}
                    timestamps={bucketTimestamps}
                    unit="ms"
                  />
                </div>
              </Panel>
              <Panel>
                <div class={stylex.attrs(styles.chartPanel).class}>
                  <div class={stylex.attrs(styles.chartHead).class}>
                    <h3 class={stylex.attrs(styles.chartTitle).class}>Memory</h3>
                  </div>
                  <AreaChart
                    series={memorySeries}
                    label="Memory bytes per hour, peak and average"
                    height={150}
                    stacked={false}
                    timestamps={bucketTimestamps}
                    valueFormat={bytes}
                    unit="B"
                  />
                </div>
              </Panel>
            </div>
            {breakdownValue === null ? null : (
              <div class={stylex.attrs(styles.breakdownGrid).class}>
                <TopListPanel
                  title="Browsers"
                  entries={breakdownValue.browsers.map((entry) => ({
                    value: entry.value,
                    views: entry.requests,
                  }))}
                />
                <TopListPanel
                  title="Systems"
                  entries={breakdownValue.os.map((entry) => ({
                    value: entry.value,
                    views: entry.requests,
                  }))}
                />
                <TopListPanel
                  title="Paths"
                  entries={breakdownValue.paths.map((entry) => ({
                    value: entry.value,
                    views: entry.requests,
                  }))}
                />
                <TopListPanel
                  title="Referrers"
                  entries={breakdownValue.referrers.map((entry) => ({
                    value: entry.value,
                    views: entry.requests,
                  }))}
                />
              </div>
            )}
          </>
        )}
      </Section>
    </div>
  );
}
