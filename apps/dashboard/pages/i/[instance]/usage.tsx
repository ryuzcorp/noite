// Usage: per-project metering from GET /api/v1/usage plus the project's
// effective limits from GET .../limits. Totals cover the selected window.

import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { input } from "coatx/input";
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

import { DetailGrid, ensureConsole, FormField, type DetailItem } from "../../_instance/ui.tsx";
import { FailureNote } from "../../_shared/ui/feedback.tsx";
import {
  Blank,
  Kpi,
  KpiStrip,
  Mono,
  Muted,
  Panel,
  Section,
  LoadingRows,
  PageHeader,
  Row,
  Unpaired,
} from "../../_shared/ui/ui.tsx";
import { AreaChart, type ChartSeries } from "../../_observability/ui.tsx";
import type { SettingsLimits } from "../../_shared/runner/api.ts";
import {
  listAllProjects,
  listUsage,
  type ProjectView,
  type UsageRecord,
} from "../../_instance/client.ts";
import { readConsoleState, type InstanceSummary } from "../../_console/console.ts";
import { bytes, compact, duration } from "../../_shared/runner/format.ts";
import { useConsoleRoute } from "../../_console/route.ts";
import { getLimits } from "../../_project/client.ts";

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
  },
  select: {
    width: "auto",
    minWidth: "11rem",
  },
  cellMono: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.75rem",
    color: colors.foreground,
    overflowWrap: "anywhere",
  },
  footer: {
    padding: "0.75rem 1rem",
    display: "flex",
    alignItems: "center",
    gap: "0.5rem",
  },
  sectionBody: {
    display: "flex",
    flexDirection: "column",
    gap: "0.75rem",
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
    color: colors.foreground,
  },
  chartNote: {
    fontSize: "0.75rem",
    color: colors.mutedForeground,
  },
});

const RANGES = [
  { value: "24h", label: "24 h", hours: 24 },
  { value: "7d", label: "7 days", hours: 24 * 7 },
  { value: "30d", label: "30 days", hours: 24 * 30 },
] as const;

type UsageRange = (typeof RANGES)[number]["value"];

function sinceFor(range: UsageRange, now = Date.now()): string {
  const entry = RANGES.find((item) => item.value === range) ?? RANGES[0];
  return new Date(now - entry.hours * 3600 * 1000).toISOString();
}

function formatUsageValue(kind: string, value: number): string {
  if (kind.endsWith("_ms")) {
    return duration(value);
  }
  if (kind.endsWith("_bytes")) {
    return bytes(value);
  }
  if (kind.endsWith("_blobs")) {
    return compact(value);
  }
  return compact(value);
}

function sumKind(records: readonly UsageRecord[], kind: string): number {
  return records
    .filter((record) => record.kind === kind)
    .reduce((sum, record) => sum + record.value, 0);
}

function maxKind(records: readonly UsageRecord[], kind: string): number | null {
  const values = records.filter((record) => record.kind === kind).map((record) => record.value);
  return values.length === 0 ? null : Math.max(...values);
}

function windowPoints(
  records: readonly UsageRecord[],
  kind: string,
): { timestamps: number[]; values: number[] } {
  const byWindow = new Map<string, number>();
  for (const record of records) {
    if (record.kind !== kind) {
      continue;
    }
    byWindow.set(record.window, (byWindow.get(record.window) ?? 0) + record.value);
  }
  const ordered = [...byWindow.entries()]
    .map(([window, value]) => ({ at: Date.parse(window), value }))
    .filter((point) => Number.isFinite(point.at))
    .sort((left, right) => left.at - right.at);
  return {
    timestamps: ordered.map((point) => point.at),
    values: ordered.map((point) => point.value),
  };
}

function latestKind(records: readonly UsageRecord[], kind: string): number | null {
  const matching = records
    .filter((record) => record.kind === kind)
    .sort((a, b) => Date.parse(b.window) - Date.parse(a.window));
  return matching.length === 0 ? null : matching[0].value;
}

function UsageBody({ instance, runnerUrl }: { instance: InstanceSummary; runnerUrl: string }) {
  const projects = atom<ProjectView[]>([]);
  const projectsLoading = atom(true);
  const projectsError = atom<unknown | null>(null);
  const selectedProject = atom("");
  const range = atom<UsageRange>("24h");
  const kind = atom("requests");
  const activeSince = atom("");
  const records = atom<UsageRecord[]>([]);
  const nextCursor = atom<string | null>(null);
  const usageLoading = atom(true);
  const loadingMore = atom(false);
  const usageError = atom<unknown | null>(null);
  const limits = atom<SettingsLimits | null>(null);
  const limitsLoading = atom(true);
  const limitsError = atom<unknown | null>(null);
  let usageSequence = 0;

  async function loadUsage(projectId: string, mode: "fresh" | "more"): Promise<void> {
    if (projectId === "") {
      records.set([]);
      nextCursor.set(null);
      usageLoading.set(false);
      loadingMore.set(false);
      return;
    }
    if (mode === "fresh") {
      const current = ++usageSequence;
      const since = sinceFor(range());
      activeSince.set(since);
      usageLoading.set(true);
      usageError.set(null);
      records.set([]);
      nextCursor.set(null);
      try {
        const page = await listUsage(runnerUrl, {
          project: projectId,
          since,
          limit: 200,
        });
        if (current !== usageSequence) {
          return;
        }
        records.set(page.records);
        nextCursor.set(page.nextCursor ?? null);
      } catch (loadError) {
        if (current === usageSequence) {
          usageError.set(loadError);
        }
      } finally {
        if (current === usageSequence) {
          usageLoading.set(false);
        }
      }
      return;
    }
    const cursor = nextCursor();
    if (cursor === null || loadingMore()) {
      return;
    }
    const current = usageSequence;
    loadingMore.set(true);
    usageError.set(null);
    try {
      const page = await listUsage(runnerUrl, {
        project: projectId,
        since: activeSince(),
        cursor,
        limit: 200,
      });
      if (current !== usageSequence) {
        return;
      }
      records.set([...records(), ...page.records]);
      nextCursor.set(page.nextCursor ?? null);
    } catch (loadError) {
      if (current === usageSequence) {
        usageError.set(loadError);
      }
    } finally {
      loadingMore.set(false);
    }
  }

  async function loadLimits(projectId: string): Promise<void> {
    if (projectId === "") {
      limits.set(null);
      limitsLoading.set(false);
      return;
    }
    limitsLoading.set(true);
    limitsError.set(null);
    try {
      limits.set(await getLimits(runnerUrl, projectId));
    } catch (loadError) {
      limitsError.set(loadError);
    } finally {
      limitsLoading.set(false);
    }
  }

  async function selectProject(projectId: string): Promise<void> {
    selectedProject.set(projectId);
    await Promise.all([loadUsage(projectId, "fresh"), loadLimits(projectId)]);
  }

  async function loadProjects(): Promise<void> {
    projectsLoading.set(true);
    projectsError.set(null);
    try {
      const list = await listAllProjects(runnerUrl);
      projects.set(list);
      if (list.length > 0) {
        await selectProject(list[0].id);
      } else {
        usageLoading.set(false);
        limitsLoading.set(false);
      }
    } catch (loadError) {
      projectsError.set(loadError);
      usageLoading.set(false);
      limitsLoading.set(false);
    } finally {
      projectsLoading.set(false);
    }
  }

  watch.once(() => {
    void loadProjects();
  });

  const rows = records();
  const projectId = selectedProject();
  const kindValue = kind();
  const loadedKinds = [...new Set(rows.map((record) => record.kind))].sort();
  const kindOptions = loadedKinds.includes(kindValue) ? loadedKinds : [kindValue, ...loadedKinds];
  const chartPoints = windowPoints(rows, kindValue);
  const chartSeries: ChartSeries[] = [
    { name: kindValue, values: chartPoints.values, tone: "chart1" },
  ];
  const limitValues = limits();
  const limitItems: DetailItem[] =
    limitValues === null
      ? []
      : [
          { label: "App requests/min", value: String(limitValues.appRpm ?? "default") },
          { label: "Client requests/min", value: String(limitValues.clientRpm ?? "default") },
          {
            label: "Memory",
            value:
              limitValues.memoryMb === null || limitValues.memoryMb === undefined
                ? "default"
                : `${limitValues.memoryMb} MB`,
          },
          {
            label: "CPU percent",
            value:
              limitValues.cpuMaxPercent === null || limitValues.cpuMaxPercent === undefined
                ? "default"
                : `${limitValues.cpuMaxPercent}%`,
          },
          { label: "Max processes", value: String(limitValues.pidsMax ?? "default") },
          {
            label: "Sleep after",
            value:
              limitValues.sleepAfterS === null || limitValues.sleepAfterS === undefined
                ? "default"
                : duration(limitValues.sleepAfterS * 1000),
          },
          { label: "Monthly cap", value: String(limitValues.monthlyCap ?? "default") },
          { label: "Index policy", value: limitValues.indexPolicy ?? "default" },
          {
            label: "Log retention",
            value:
              limitValues.logRetentionDays === null || limitValues.logRetentionDays === undefined
                ? "default"
                : `${limitValues.logRetentionDays} days`,
          },
          { label: "Backups kept", value: String(limitValues.backupsKeep ?? "default") },
        ];

  return (
    <div class={stylex.attrs(styles.stack).class}>
      <PageHeader
        title="Usage"
        description={`Metering and limits per project on ${instance.displayName}.`}
      />

      <FailureNote error={projectsError()} scope="project:read" />

      {projectsLoading() ? (
        <LoadingRows count={4} />
      ) : projects().length === 0 ? (
        <Panel>
          <Blank text="No projects yet." cli="void connect <instance>" />
        </Panel>
      ) : (
        <>
          <div class={stylex.attrs(styles.toolbar).class}>
            <FormField id="usage-project" labelText="Project">
              <select
                id="usage-project"
                class={`${input()} ${stylex.attrs(styles.select).class}`}
                value={projectId}
                onchange={(event) => void selectProject((event.target as HTMLSelectElement).value)}
              >
                {projects().map((project) => (
                  <option key={project.id} value={project.id}>
                    {project.name.trim() === "" ? project.slug : project.name}
                  </option>
                ))}
              </select>
            </FormField>
            <FormField id="usage-range" labelText="Window">
              <select
                id="usage-range"
                class={`${input()} ${stylex.attrs(styles.select).class}`}
                value={range()}
                onchange={(event) => {
                  range.set((event.target as HTMLSelectElement).value as UsageRange);
                  void loadUsage(projectId, "fresh");
                }}
              >
                {RANGES.map((entry) => (
                  <option key={entry.value} value={entry.value}>
                    {entry.label}
                  </option>
                ))}
              </select>
            </FormField>
            <FormField id="usage-kind" labelText="Chart kind">
              <select
                id="usage-kind"
                class={`${input()} ${stylex.attrs(styles.select).class}`}
                value={kindValue}
                onchange={(event) => kind.set((event.target as HTMLSelectElement).value)}
              >
                {kindOptions.map((option) => (
                  <option key={option} value={option}>
                    {option}
                  </option>
                ))}
              </select>
            </FormField>
            <Row>
              <button
                type="button"
                class={button({ variant: "outline", size: "sm" })}
                disabled={usageLoading() || limitsLoading()}
                onclick={() => void selectProject(projectId)}
              >
                {usageLoading() || limitsLoading() ? "Refreshing…" : "Refresh"}
              </button>
            </Row>
          </div>

          <FailureNote error={usageError()} scope="instance:usage" />

          <Section title="Usage summary">
            {usageLoading() ? (
              <LoadingRows count={2} />
            ) : (
              <KpiStrip>
                <Kpi label="Requests" value={compact(sumKind(rows, "requests"))} />
                <Kpi label="Build time" value={duration(sumKind(rows, "build_ms"))} />
                <Kpi label="CPU time" value={duration(sumKind(rows, "cpu_ms"))} />
                <Kpi label="Memory peak" value={bytes(maxKind(rows, "memory_bytes"))} />
                <Kpi label="D1 storage" value={bytes(latestKind(rows, "d1_bytes"))} />
                <Kpi label="R2 storage" value={bytes(latestKind(rows, "r2_bytes"))} />
                <Kpi label="Durable storage" value={bytes(latestKind(rows, "durable_bytes"))} />
                <Kpi label="Void CAS storage" value={bytes(latestKind(rows, "void_cas_bytes"))} />
                <Kpi label="Log bytes" value={bytes(sumKind(rows, "log_bytes"))} />
              </KpiStrip>
            )}
          </Section>

          <Section
            title="Metering records"
            aside={
              <span>
                {nextCursor() === null ? `${rows.length} records` : `${rows.length} loaded`}
              </span>
            }
          >
            {usageLoading() ? (
              <LoadingRows count={4} />
            ) : rows.length === 0 && usageError() === null ? (
              <Panel>
                <Blank text="No usage recorded in this window." />
              </Panel>
            ) : (
              <div class={stylex.attrs(styles.sectionBody).class}>
                <Panel>
                  <div class={stylex.attrs(styles.chartPanel).class}>
                    <div class={stylex.attrs(styles.chartHead).class}>
                      <h3 class={stylex.attrs(styles.chartTitle).class}>{kindValue} over time</h3>
                      <span class={stylex.attrs(styles.chartNote).class}>
                        {chartPoints.values.length === 0
                          ? "No points for this kind in the loaded records."
                          : `${chartPoints.values.length} windows`}
                      </span>
                    </div>
                    <AreaChart
                      series={chartSeries}
                      label={`${kindValue} over time`}
                      height={180}
                      stacked={false}
                      timestamps={chartPoints.timestamps}
                      valueFormat={(value) => formatUsageValue(kindValue, value)}
                    />
                  </div>
                </Panel>
                <Panel>
                  <div class={tableContainer()}>
                    <table class={table()}>
                      <thead class={tableHeader()}>
                        <tr class={tableRow()}>
                          <th class={tableHead()}>Window</th>
                          <th class={tableHead()}>Kind</th>
                          <th class={tableHead()}>Value</th>
                          <th class={tableHead()}>Record</th>
                        </tr>
                      </thead>
                      <tbody class={tableBody()}>
                        {rows.map((record, index) => (
                          <tr key={`${record.recordId}:${index}`} class={tableRow()}>
                            <td class={tableCell()}>
                              <Muted title={record.window}>{record.window}</Muted>
                            </td>
                            <td class={tableCell()}>
                              <Mono>{record.kind}</Mono>
                            </td>
                            <td class={tableCell()}>
                              <span class={stylex.attrs(styles.cellMono).class}>
                                {formatUsageValue(record.kind, record.value)}
                              </span>
                            </td>
                            <td class={tableCell()}>
                              <span
                                class={stylex.attrs(styles.cellMono).class}
                                title={record.recordId}
                              >
                                {record.recordId}
                              </span>
                            </td>
                          </tr>
                        ))}
                      </tbody>
                    </table>
                  </div>
                  {nextCursor() === null ? null : (
                    <div class={stylex.attrs(styles.footer).class}>
                      <button
                        type="button"
                        class={button({ variant: "outline", size: "sm" })}
                        disabled={loadingMore()}
                        onclick={() => void loadUsage(projectId, "more")}
                      >
                        {loadingMore() ? "Loading…" : "Load more"}
                      </button>
                      <Muted>cursor-paged</Muted>
                    </div>
                  )}
                </Panel>
              </div>
            )}
          </Section>

          <Section title="Limits">
            <FailureNote error={limitsError()} scope="project:read" />
            {limitsLoading() ? (
              <LoadingRows count={2} />
            ) : limitItems.length === 0 ? (
              <Panel>
                <Blank text="No limits reported for this project." />
              </Panel>
            ) : (
              <Panel>
                <DetailGrid items={limitItems} />
              </Panel>
            )}
          </Section>
        </>
      )}
    </div>
  );
}

export default function InstanceUsage() {
  ensureConsole();
  const route = useConsoleRoute();
  const state = readConsoleState();
  const instance = state.instances.find((item) => item.id === route.instanceId) ?? null;

  if (instance === null) {
    return (
      <div class={stylex.attrs(styles.stack).class}>
        <PageHeader title="Usage" description="Per-project metering and limits." />
        {state.status === "ready" ? <Unpaired what="Instance usage" /> : <LoadingRows count={4} />}
      </div>
    );
  }

  return (
    <UsageBody
      key={`${instance.id}:${route.instanceId}`}
      instance={instance}
      runnerUrl={route.runnerUrl}
    />
  );
}
