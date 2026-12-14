// Metrics: hourly request/latency/CPU counters over a window picker, the
// per-kind breakdown, and the app log history that complements the live
// tail on the projects page. Charts are plain div bars on coatx chart
// series colors — no chart library, no SVG attribute casing risk.

import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { card, cardContent, cardDescription, cardHeader, cardTitle } from "coatx/card";
import { chartContainer, chartLegend, chartLegendItem, chartLegendSwatch } from "coatx/chart";
import { input } from "coatx/input";
import { label } from "coatx/label";
import { colors } from "coatx/tokens.stylex";
import { atom, watch } from "ilha";

import {
  getBreakdown,
  getLogHistory,
  getMetrics,
  getMetricsVersion,
  RunnerError,
} from "./_lib/runner.ts";
import { readActiveProject, readSession } from "./_lib/store.ts";
import { ProjectWorkspaceHeader } from "./_project-chrome.tsx";
import { sessionGrantLabel } from "./_lib/session.ts";
import type { AppMetric, MetricsBreakdown } from "./_lib/api.ts";
import { Mono, NeedsScope, Note, PageHeader, Row, Subtle, Unpaired } from "./_ui.tsx";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "1rem",
  },
  statGrid: {
    display: "grid",
    gridTemplateColumns: "repeat(auto-fit, minmax(8rem, 1fr))",
    gap: "0.75rem",
  },
  stat: {
    display: "flex",
    flexDirection: "column",
    gap: "0.25rem",
  },
  statValue: {
    fontSize: "1.25rem",
    fontWeight: 600,
    fontVariantNumeric: "tabular-nums",
  },
  statLabel: {
    color: colors.mutedForeground,
    fontSize: "0.75rem",
  },
  bars: {
    alignItems: "flex-end",
    display: "flex",
    gap: "2px",
    height: "10rem",
  },
  barCol: {
    display: "flex",
    flexDirection: "column",
    flexGrow: 1,
    height: "100%",
    justifyContent: "flex-end",
  },
  barRequests: {
    backgroundColor: colors.chart1,
    minHeight: "2px",
    width: "100%",
  },
  barErrors: {
    backgroundColor: colors.chart5,
    minHeight: 0,
    width: "100%",
  },
  barLatency: {
    backgroundColor: colors.chart2,
    minHeight: "2px",
    width: "100%",
  },
  breakdownGrid: {
    display: "grid",
    gap: "0.75rem",
    gridTemplateColumns: "repeat(auto-fit, minmax(10rem, 1fr))",
  },
});

const HOUR_PRESETS = [1, 6, 24, 168];

interface Failure {
  status: number;
  code: string;
  message: string;
}

function MetricsPanel({
  runnerUrl,
  initialProjectId = "",
}: {
  runnerUrl: string;
  initialProjectId?: string;
}) {
  const projectInput = atom(initialProjectId);
  watch.once(() => {
    if (initialProjectId !== "") {
      void load();
    }
  });
  const hours = atom(24);
  const logLimit = atom("100");
  const data = atom<AppMetric[]>([]);
  const breakdown = atom<MetricsBreakdown | null>(null);
  const version = atom<number | null>(null);
  const lines = atom<string[]>([]);
  const working = atom(false);
  const failure = atom<Failure | null>(null);

  function fail(error: unknown): void {
    failure.set(
      error instanceof RunnerError
        ? { code: error.code, message: error.message, status: error.status }
        : { code: "error", message: String(error), status: 0 },
    );
  }

  async function load(): Promise<void> {
    const id = projectInput().trim();
    if (id === "") {
      failure.set({ code: "input", message: "Enter a project id.", status: 0 });
      return;
    }
    working.set(true);
    failure.set(null);
    try {
      const window = { hours: hours() };
      const [counters, kinds, stamp, history] = await Promise.all([
        getMetrics(runnerUrl, id, window),
        getBreakdown(runnerUrl, id, window),
        getMetricsVersion(runnerUrl, id),
        getLogHistory(runnerUrl, id, {
          hours: hours(),
          limit: Number.parseInt(logLimit(), 10) > 0 ? Number.parseInt(logLimit(), 10) : 100,
        }),
      ]);
      data.set(counters);
      breakdown.set(kinds);
      version.set(stamp.version);
      lines.set(history);
    } catch (error) {
      fail(error);
    } finally {
      working.set(false);
    }
  }

  const failureSnapshot = failure();
  const rows = data();
  const peakRequests = rows.reduce((peak, row) => Math.max(peak, row.requests), 0);
  const peakLatency = rows.reduce((peak, row) => Math.max(peak, row.p95Ms), 0);
  const totalRequests = rows.reduce((sum, row) => sum + row.requests, 0);
  const totalErrors = rows.reduce((sum, row) => sum + row.errors, 0);
  const totalCpu = rows.reduce((sum, row) => sum + row.cpuMs, 0);
  const peakMemory = rows.reduce((peak, row) => Math.max(peak, row.memoryMaxBytes), 0);
  const kinds = breakdown();
  return (
    <div class={stylex.attrs(styles.stack).class}>
      <section aria-label="Metrics window" class={card()}>
        <div class={cardHeader()}>
          <h2 class={cardTitle()}>Metrics</h2>
          <p class={cardDescription()}>
            Hourly counters over the window{version() === null ? "" : ` · metrics v${version()}`}.
          </p>
        </div>
        <div class={cardContent()}>
          <div class={stylex.attrs(styles.stack).class}>
            <label class={label()} for="metrics-project">
              Project id
            </label>
            <input
              id="metrics-project"
              class={input()}
              type="text"
              placeholder="project id"
              autocomplete="off"
              spellcheck={false}
              value={projectInput()}
              oninput={(event) => projectInput.set((event.target as HTMLInputElement).value)}
            />
            <Row>
              {HOUR_PRESETS.map((preset) => (
                <button
                  key={preset}
                  type="button"
                  class={button({ variant: hours() === preset ? "default" : "outline" })}
                  onclick={() => hours.set(preset)}
                >
                  {preset}h
                </button>
              ))}
              <button
                type="button"
                class={button()}
                disabled={working()}
                onclick={() => void load()}
              >
                {working() ? "Loading…" : "Load"}
              </button>
            </Row>
            {failureSnapshot === null ? null : (
              <NeedsScope
                status={failureSnapshot.status}
                code={failureSnapshot.code}
                message={failureSnapshot.message}
                scope="project:read"
              />
            )}
            {rows.length === 0 ? (
              <Subtle>No buckets in this window yet.</Subtle>
            ) : (
              <div class={stylex.attrs(styles.statGrid).class}>
                <div class={stylex.attrs(styles.stat).class}>
                  <span class={stylex.attrs(styles.statValue).class}>{totalRequests}</span>
                  <span class={stylex.attrs(styles.statLabel).class}>Requests</span>
                </div>
                <div class={stylex.attrs(styles.stat).class}>
                  <span class={stylex.attrs(styles.statValue).class}>{totalErrors}</span>
                  <span class={stylex.attrs(styles.statLabel).class}>Errors</span>
                </div>
                <div class={stylex.attrs(styles.stat).class}>
                  <span class={stylex.attrs(styles.statValue).class}>{peakLatency}ms</span>
                  <span class={stylex.attrs(styles.statLabel).class}>Peak p95</span>
                </div>
                <div class={stylex.attrs(styles.stat).class}>
                  <span class={stylex.attrs(styles.statValue).class}>{totalCpu}ms</span>
                  <span class={stylex.attrs(styles.statLabel).class}>CPU time</span>
                </div>
                <div class={stylex.attrs(styles.stat).class}>
                  <span class={stylex.attrs(styles.statValue).class}>
                    {(peakMemory / 1048576).toFixed(1)}MB
                  </span>
                  <span class={stylex.attrs(styles.statLabel).class}>Peak memory</span>
                </div>
              </div>
            )}
          </div>
        </div>
      </section>
      {rows.length === 0 ? null : (
        <section aria-label="Requests and errors" class={card()}>
          <div class={cardHeader()}>
            <h2 class={cardTitle()}>Requests and errors</h2>
            <p class={cardDescription()}>
              Per-bucket requests with the error share stacked on top — the status mix.
            </p>
          </div>
          <div class={cardContent()}>
            <div class={chartContainer()}>
              <div class={stylex.attrs(styles.bars).class}>
                {rows.map((row) => (
                  <div key={row.bucketTs} class={stylex.attrs(styles.barCol).class}>
                    <div
                      class={stylex.attrs(styles.barErrors).class}
                      style={`height:${peakRequests === 0 ? 0 : (row.errors / peakRequests) * 100}%`}
                    />
                    <div
                      class={stylex.attrs(styles.barRequests).class}
                      style={`height:${peakRequests === 0 ? 0 : (row.requests / peakRequests) * 100}%`}
                    />
                  </div>
                ))}
              </div>
              <div class={chartLegend()}>
                <span class={chartLegendItem()}>
                  <span class={chartLegendSwatch({ series: 1 })} />
                  Requests
                </span>
                <span class={chartLegendItem()}>
                  <span class={chartLegendSwatch({ series: 5 })} />
                  Errors
                </span>
              </div>
            </div>
          </div>
        </section>
      )}
      {rows.length === 0 ? null : (
        <section aria-label="Latency" class={card()}>
          <div class={cardHeader()}>
            <h2 class={cardTitle()}>Latency p95</h2>
            <p class={cardDescription()}>Per-bucket p95 in milliseconds, oldest first.</p>
          </div>
          <div class={cardContent()}>
            <div class={chartContainer()}>
              <div class={stylex.attrs(styles.bars).class}>
                {rows.map((row) => (
                  <div key={row.bucketTs} class={stylex.attrs(styles.barCol).class}>
                    <div
                      class={stylex.attrs(styles.barLatency).class}
                      style={`height:${peakLatency === 0 ? 0 : (row.p95Ms / peakLatency) * 100}%`}
                    />
                  </div>
                ))}
              </div>
              <div class={chartLegend()}>
                <span class={chartLegendItem()}>
                  <span class={chartLegendSwatch({ series: 2 })} />
                  p95 ms
                </span>
              </div>
            </div>
          </div>
        </section>
      )}
      {kinds === null ? null : (
        <section aria-label="Breakdown" class={card()}>
          <div class={cardHeader()}>
            <h2 class={cardTitle()}>Breakdown</h2>
            <p class={cardDescription()}>Top values per kind over the window.</p>
          </div>
          <div class={cardContent()}>
            <div class={stylex.attrs(styles.breakdownGrid).class}>
              {(
                [
                  ["Browsers", kinds.browsers],
                  ["Systems", kinds.os],
                  ["Paths", kinds.paths],
                  ["Referrers", kinds.referrers],
                ] as const
              ).map(([title, entries]) => (
                <div key={title}>
                  <h3>{title}</h3>
                  {entries.length === 0 ? (
                    <Subtle>Nothing recorded.</Subtle>
                  ) : (
                    <ul>
                      {entries.map((entry) => (
                        <li key={entry.value}>
                          {entry.value} · {entry.requests}
                        </li>
                      ))}
                    </ul>
                  )}
                </div>
              ))}
            </div>
          </div>
        </section>
      )}
      <section aria-label="App log history" class={card()}>
        <div class={cardHeader()}>
          <h2 class={cardTitle()}>App log history</h2>
          <p class={cardDescription()}>The capped history behind the live tail — oldest first.</p>
        </div>
        <div class={cardContent()}>
          <div class={stylex.attrs(styles.stack).class}>
            <label class={label()} for="metrics-log-limit">
              Line limit
            </label>
            <input
              id="metrics-log-limit"
              class={input()}
              type="text"
              autocomplete="off"
              spellcheck={false}
              value={logLimit()}
              oninput={(event) => logLimit.set((event.target as HTMLInputElement).value)}
            />
            {lines().length === 0 ? (
              <Note title="No log history">Load the window to read the recent lines.</Note>
            ) : (
              <Mono label="App log history" text={lines().join("\n")} />
            )}
          </div>
        </div>
      </section>
    </div>
  );
}

export default function Metrics() {
  const session = readSession();
  const active = readActiveProject();
  if (session === null) {
    return (
      <div class={stylex.attrs(styles.stack).class}>
        <PageHeader title="Metrics" description="Requests, latency, CPU, and log history." />
        <Unpaired what="Metrics" />
      </div>
    );
  }
  return (
    <div class={stylex.attrs(styles.stack).class}>
      <ProjectWorkspaceHeader activeHref="/metrics" />
      {active !== null ? null : (
        <PageHeader
          title="Metrics"
          description={`Runner ${session.runnerUrl} · ${sessionGrantLabel(session)}`}
        />
      )}
      <MetricsPanel
        key={`${session.runnerUrl}:${active?.id ?? ""}`}
        runnerUrl={session.runnerUrl}
        initialProjectId={active?.id ?? ""}
      />
    </div>
  );
}
