// Observe slice shared pieces: log parsing/filtering, chart geometry and
// inline-SVG chart components, request status badges and the 403/404 note.
// Pure helpers are exported for tests; the page components compose them.

import * as stylex from "@stylexjs/stylex";
import { badge, type BadgeVariant } from "coatx/badge";
import {
  chartTooltip,
  chartTooltipIndicator,
  chartTooltipItem,
  chartTooltipLabel,
} from "coatx/chart";
import { colors } from "coatx/tokens.stylex";
import { atom } from "ilha";

import type { LogEntry } from "./_lib/api-observe.ts";
import { compact } from "./_lib/format.ts";
import { Note, NeedsScope } from "./_ui.tsx";

// --- Failures & scope notes ---------------------------------------------------

export interface Failure {
  status: number;
  code: string;
  message: string;
}

export function failureOf(error: unknown): Failure {
  if (typeof error === "object" && error !== null) {
    const record = error as Record<string, unknown>;
    const status = typeof record["status"] === "number" ? record["status"] : 0;
    const code = typeof record["code"] === "string" ? record["code"] : "error";
    const message =
      error instanceof Error
        ? error.message
        : typeof record["message"] === "string"
          ? record["message"]
          : String(error);
    return { status, code, message };
  }
  return { status: 0, code: "error", message: String(error) };
}

/** 403 names the missing scope; a 404 says the observe endpoint is not served
 * by this instance yet (runner-observe lands per instance). */
export function ObserveDenied({
  failure,
  scope,
  what = "This view",
}: {
  failure: Failure;
  scope: string;
  what?: string;
}) {
  if (failure.status === 404) {
    return (
      <Note tone="warning" title="Not available on this instance">
        {what} is not available on this instance yet. The runner answered 404 ({failure.code}).
      </Note>
    );
  }
  return (
    <NeedsScope
      status={failure.status}
      code={failure.code}
      message={failure.message}
      scope={scope}
    />
  );
}

// --- Log parsing and filtering ------------------------------------------------

export type LogLevel = "error" | "warn" | "info";
export type LogLevelFilter = "all" | LogLevel;

export interface ParsedLogLine {
  ts: string | null;
  tsMs: number | null;
  level: LogLevel;
  stream?: string;
  seq?: number;
  /** Display text (ANSI stripped, leading timestamp removed). */
  message: string;
  /** Original line body, preserved for search and titles. */
  raw: string;
}

export interface ParseLogOptions {
  tsMs?: number;
  stream?: string;
  seq?: number;
}

export interface LogFilter {
  level: LogLevelFilter;
  query: string;
}

export type LogFrameData = { kind: "snapshot"; lines: string[] } | { kind: "line"; line: string };

const ESC = String.fromCharCode(27);
const ANSI_CSI = new RegExp(`${ESC}\\[[0-9;?]*[ -/]*[@-~]`, "g");
const ISO_PREFIX =
  /^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2}))(?:\s+|$)/;

export function stripAnsi(text: string): string {
  return text.replace(ANSI_CSI, "");
}

function levelOfWord(word: string): LogLevel {
  if (word === "ERROR") {
    return "error";
  }
  if (word === "WARN") {
    return "warn";
  }
  return "info";
}

/** Mirrors the runner's fleet-line level classification: an embedded uppercase
 * level word (after an optional ISO timestamp), with `cell_console`'s console
 * method overriding the tracing level; everything else is info. */
function classifyLevel(text: string): LogLevel {
  let rest = text.trimStart();
  const stamp = ISO_PREFIX.exec(rest);
  if (stamp !== null) {
    rest = rest.slice(stamp[0].length).trimStart();
  }
  for (const word of ["TRACE", "DEBUG", "INFO", "WARN", "ERROR"]) {
    if (!rest.startsWith(word)) {
      continue;
    }
    const after = rest.slice(word.length);
    if (after !== "" && !/^\s/.test(after)) {
      continue;
    }
    let message = after.trimStart();
    const separator = message.indexOf(": ");
    if (separator !== -1) {
      const target = message.slice(0, separator);
      if (!/\s/.test(target) && target === "cell_console") {
        message = message.slice(separator + 2).trimStart();
        for (const consoleWord of ["ERROR", "WARN", "INFO", "LOG", "DEBUG"]) {
          if (!message.startsWith(consoleWord)) {
            continue;
          }
          const tail = message.slice(consoleWord.length);
          if (tail === "" || /^\s/.test(tail)) {
            return levelOfWord(consoleWord);
          }
        }
      }
    }
    return levelOfWord(word);
  }
  return "info";
}

export function parseLogLine(raw: string, options: ParseLogOptions = {}): ParsedLogLine {
  const clean = stripAnsi(raw);
  let message = clean;
  let ts: string | null = null;
  let tsMs = options.tsMs ?? null;

  if (tsMs !== null && !Number.isFinite(tsMs)) {
    tsMs = null;
  }
  const stamp = ISO_PREFIX.exec(clean);
  if (stamp !== null) {
    const embedded = Date.parse(stamp[1] ?? "");
    if (tsMs === null && Number.isFinite(embedded)) {
      tsMs = embedded;
    }
    message = clean.slice(stamp[0].length);
  }
  if (tsMs !== null) {
    ts = new Date(tsMs).toISOString();
  }
  return {
    level: classifyLevel(message),
    message,
    raw,
    stream: options.stream,
    seq: options.seq,
    ts,
    tsMs,
  };
}

export function parseLogEntry(entry: LogEntry): ParsedLogLine {
  return parseLogLine(entry.body, {
    seq: entry.seq,
    stream: entry.stream,
    tsMs: Math.round(entry.tsUs / 1000),
  });
}

export function parseLogLines(lines: readonly string[]): ParsedLogLine[] {
  return lines.map((line) => parseLogLine(line));
}

/** One SSE frame's data: the runner's log tail snapshots are a JSON array of
 * strings; a non-JSON frame falls back to one raw line. */
export function parseLogFrameData(data: string): LogFrameData {
  try {
    const parsed: unknown = JSON.parse(data);
    if (Array.isArray(parsed) && parsed.every((item) => typeof item === "string")) {
      return { kind: "snapshot", lines: parsed };
    }
  } catch {
    // Not a JSON snapshot: treat the frame as one raw line.
  }
  return { kind: "line", line: data };
}

export function filterLogs<T extends ParsedLogLine>(rows: readonly T[], filter: LogFilter): T[] {
  const needle = filter.query.trim().toLowerCase();
  return rows.filter((row) => {
    if (filter.level !== "all" && row.level !== filter.level) {
      return false;
    }
    if (needle === "") {
      return true;
    }
    return row.message.toLowerCase().includes(needle) || row.raw.toLowerCase().includes(needle);
  });
}

export function microsecondsToMs(tsUs: number): number {
  return Math.round(tsUs / 1000);
}

export function microsecondsToIso(tsUs: number): string {
  const ms = microsecondsToMs(tsUs);
  return Number.isFinite(ms) ? new Date(ms).toISOString() : "";
}

export function clockFromMs(ms: number): string {
  if (!Number.isFinite(ms)) {
    return "";
  }
  return new Date(ms).toISOString().slice(11, 19);
}

export function clockFromTimestamp(ts: string | number): string {
  const ms = typeof ts === "number" ? ts : Date.parse(ts);
  return Number.isFinite(ms) ? clockFromMs(ms) : String(ts);
}

// --- Request status classes ---------------------------------------------------

export type HttpStatusClass = "2xx" | "3xx" | "4xx" | "5xx" | "other";

export function statusClass(status: number): HttpStatusClass {
  if (!Number.isFinite(status)) {
    return "other";
  }
  const bucket = Math.trunc(status / 100);
  if (bucket === 2) {
    return "2xx";
  }
  if (bucket === 3) {
    return "3xx";
  }
  if (bucket === 4) {
    return "4xx";
  }
  if (bucket === 5) {
    return "5xx";
  }
  return "other";
}

const STATUS_VARIANT: Record<HttpStatusClass, BadgeVariant> = {
  "2xx": "success",
  "3xx": "info",
  "4xx": "warning",
  "5xx": "destructive",
  other: "secondary",
};

/** HTTP status chip colored by its class (2xx success, 3xx info, 4xx warning,
 * 5xx destructive). */
export function StatusClassBadge({ status }: { status: number }) {
  const cls = statusClass(status);
  return (
    <span class={badge({ variant: STATUS_VARIANT[cls] })} title={cls}>
      {Number.isFinite(status) ? status : "n/a"}
    </span>
  );
}

// --- Chart geometry and SVG components ---------------------------------------

export type ChartTone = "chart1" | "chart2" | "chart3" | "chart4" | "chart5" | "destructive";

export interface ChartSeries {
  name: string;
  values: readonly number[];
  tone: ChartTone;
}

export interface ChartLayer {
  area: string;
  line: string;
}

export interface ChartGeometry {
  width: number;
  height: number;
  max: number;
  layers: ChartLayer[];
}

export interface AreaGeometryOptions {
  width?: number;
  height?: number;
  stacked?: boolean;
  padY?: number;
}

function finiteNonNegative(value: number | undefined): number {
  return value !== undefined && Number.isFinite(value) ? Math.max(0, value) : 0;
}

/** Round a series maximum up to 1, 2 or 5 times a power of ten (at least 1),
 * so chart scaling has stable headroom and zero series stay on the baseline. */
export function niceMax(values: readonly number[]): number {
  let max = 0;
  for (const value of values) {
    if (Number.isFinite(value) && value > max) {
      max = value;
    }
  }
  if (max <= 0) {
    return 1;
  }
  const magnitude = 10 ** Math.floor(Math.log10(max));
  const fraction = max / magnitude;
  const nice = fraction <= 1 ? 1 : fraction <= 2 ? 2 : fraction <= 5 ? 5 : 10;
  return nice * magnitude;
}

/** Validate and stack (or overlay) chart series into SVG polygon/polyline point
 * strings. Coordinates stay within [0, width] × [padY, height - padY]. */
export function areaGeometry(
  series: readonly ChartSeries[],
  options: AreaGeometryOptions = {},
): ChartGeometry {
  const width = options.width ?? 600;
  const height = options.height ?? 180;
  const stacked = options.stacked ?? true;
  const padY = options.padY ?? 4;
  const count = series.reduce((max, item) => Math.max(max, item.values.length), 0);
  if (count === 0 || series.length === 0) {
    return {
      height,
      layers: series.map(() => ({ area: "", line: "" })),
      max: 1,
      width,
    };
  }

  const normalized = series.map((item) =>
    Array.from({ length: count }, (_, i) => finiteNonNegative(item.values[i])),
  );
  const bottoms: number[][] = [];
  const tops: number[][] = [];
  const cumulative = Array.from({ length: count }, () => 0);
  for (const values of normalized) {
    const bottom = stacked ? [...cumulative] : Array.from({ length: count }, () => 0);
    const top = values.map((value, i) => (stacked ? bottom[i]! + value : value));
    bottoms.push(bottom);
    tops.push(top);
    if (stacked) {
      for (let i = 0; i < count; i += 1) {
        cumulative[i] = top[i]!;
      }
    }
  }
  const max = niceMax(tops.flat());
  const topY = padY;
  const bottomY = Math.max(padY, height - padY);
  const span = bottomY - topY;
  const xAt = (index: number): number => (count <= 1 ? 0 : (index / (count - 1)) * width);
  const yAt = (value: number): number => bottomY - (value / max) * span;

  const layers = normalized.map((_, layerIndex) => {
    const upper = tops[layerIndex]!;
    const lower = bottoms[layerIndex]!;
    const upperPoints: string[] = [];
    const lowerPoints: string[] = [];
    if (count === 1) {
      const high = yAt(upper[0]!).toFixed(2);
      const low = yAt(lower[0]!).toFixed(2);
      upperPoints.push(`0.00,${high}`, `${width.toFixed(2)},${high}`);
      lowerPoints.push(`0.00,${low}`, `${width.toFixed(2)},${low}`);
    } else {
      for (let i = 0; i < count; i += 1) {
        const x = xAt(i).toFixed(2);
        upperPoints.push(`${x},${yAt(upper[i]!).toFixed(2)}`);
        lowerPoints.push(`${x},${yAt(lower[i]!).toFixed(2)}`);
      }
    }
    const area = [...upperPoints, ...lowerPoints.reverse()].join(" ");
    return { area, line: upperPoints.join(" ") };
  });

  return { height, layers, max, width };
}

const HOUR_MS = 60 * 60 * 1000;
const DAY_MS = 24 * HOUR_MS;
const SHORT_MONTHS = [
  "Jan",
  "Feb",
  "Mar",
  "Apr",
  "May",
  "Jun",
  "Jul",
  "Aug",
  "Sep",
  "Oct",
  "Nov",
  "Dec",
] as const;

/** Map a pointer's clientX to a bucket index across `count` bucket slots, or
 * null when the chart has no buckets or measurable width. */
export function bucketIndexForPointer(
  clientX: number,
  left: number,
  width: number,
  count: number,
): number | null {
  if (count <= 0 || width <= 0) {
    return null;
  }
  const index = Math.floor(((clientX - left) / width) * count);
  return Math.min(count - 1, Math.max(0, index));
}

/** Local bucket time: HH:mm for spans up to 24h, otherwise "MMM d, HH:mm". */
export function formatBucketTime(tsMs: number, spanMs: number): string {
  if (!Number.isFinite(tsMs) || !Number.isFinite(spanMs)) {
    return "";
  }
  const date = new Date(tsMs);
  if (Number.isNaN(date.getTime())) {
    return "";
  }
  const hours = String(date.getHours()).padStart(2, "0");
  const minutes = String(date.getMinutes()).padStart(2, "0");
  if (spanMs <= DAY_MS) {
    return `${hours}:${minutes}`;
  }
  return `${SHORT_MONTHS[date.getMonth()]} ${date.getDate()}, ${hours}:${minutes}`;
}

/** Format a chart value: `valueFormat` wins; otherwise compact number with an
 * optional unit suffix. */
export function formatTickValue(
  value: number,
  unit?: string,
  valueFormat?: (n: number) => string,
): string {
  if (valueFormat !== undefined) {
    return valueFormat(value);
  }
  const formatted = compact(value);
  return unit !== undefined && unit !== "" ? `${formatted} ${unit}` : formatted;
}

/** Y-axis tick values for a zero-based chart max. */
export function yTicks(max: number): readonly number[] {
  return [0, max / 2, max];
}

const TONE_COLOR: Record<ChartTone, string> = {
  chart1: colors.chart1,
  chart2: colors.chart2,
  chart3: colors.chart3,
  chart4: colors.chart4,
  chart5: colors.chart5,
  destructive: colors.destructive,
};

const chartStyles = stylex.create({
  wrap: {
    display: "flex",
    flexDirection: "column",
    gap: "0.5rem",
    width: "100%",
    minWidth: 0,
  },
  svg: {
    display: "block",
    width: "100%",
    overflow: "visible",
  },
  legend: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    gap: "0.75rem",
    fontSize: "0.75rem",
    color: colors.mutedForeground,
  },
  legendItem: {
    display: "inline-flex",
    alignItems: "center",
    gap: "0.375rem",
  },
  swatch: {
    display: "inline-block",
    width: "0.5rem",
    height: "0.5rem",
    borderRadius: "2px",
    flexShrink: 0,
  },
  axis: {
    display: "flex",
    justifyContent: "space-between",
    gap: "0.75rem",
    fontSize: "0.75rem",
    color: colors.mutedForeground,
    fontVariantNumeric: "tabular-nums",
  },
  chartRow: {
    display: "flex",
    alignItems: "stretch",
    gap: "0.5rem",
    width: "100%",
    minWidth: 0,
  },
  yAxis: {
    position: "relative",
    flexShrink: 0,
    minWidth: "2.25rem",
    fontSize: "0.6875rem",
    lineHeight: 1,
    color: colors.mutedForeground,
    fontVariantNumeric: "tabular-nums",
  },
  yTick: {
    position: "absolute",
    right: 0,
    transform: "translateY(-50%)",
    whiteSpace: "nowrap",
  },
  plot: {
    position: "relative",
    flex: 1,
    minWidth: 0,
  },
  tooltipName: {
    display: "inline-flex",
    alignItems: "center",
    gap: "0.375rem",
  },
  tooltipExtra: {
    color: colors.mutedForeground,
    lineHeight: 1.25,
  },
});

const PAD_Y = 4;

function toneSeriesNumber(tone: ChartTone): 1 | 2 | 3 | 4 | 5 {
  switch (tone) {
    case "chart1":
      return 1;
    case "chart2":
      return 2;
    case "chart3":
      return 3;
    case "chart4":
      return 4;
    case "chart5":
      return 5;
    case "destructive":
      return 5;
  }
}

/** Inline SVG area/line chart. Stacked series share the total scale; unstacked
 * series overlay on the shared max. */
export function AreaChart({
  series,
  label,
  height = 160,
  width = 600,
  stacked = true,
  legend = true,
  xStart,
  xEnd,
  timestamps,
  labels,
  unit,
  valueFormat,
  tooltipExtra,
}: {
  series: readonly ChartSeries[];
  label: string;
  height?: number;
  width?: number;
  stacked?: boolean;
  legend?: boolean;
  xStart?: string;
  xEnd?: string;
  timestamps?: readonly number[];
  labels?: readonly string[];
  unit?: string;
  valueFormat?: (n: number) => string;
  tooltipExtra?: (index: number) => string | null;
}) {
  const hoveredIndex = atom<number | null>(null);
  const geometry = areaGeometry(series, { height, stacked, width });
  const hasData = series.some((item) => item.values.length > 0);
  const count = series.reduce((max, item) => Math.max(max, item.values.length), 0);
  const hovered = hoveredIndex();
  const activeIndex = hovered !== null && hovered >= 0 && hovered < count ? hovered : null;
  const ticks = yTicks(geometry.max);
  const topY = PAD_Y;
  const bottomY = Math.max(PAD_Y, height - PAD_Y);
  const plotSpan = bottomY - topY;
  const yAt = (value: number): number => bottomY - (value / geometry.max) * plotSpan;
  const xAt = (index: number): number => (count <= 1 ? width / 2 : (index / (count - 1)) * width);

  const firstTimestamp = timestamps?.[0];
  const lastTimestamp = timestamps?.[timestamps.length - 1];
  const spanMs =
    firstTimestamp !== undefined && lastTimestamp !== undefined
      ? lastTimestamp - firstTimestamp
      : 0;
  const labelAt = (index: number, fallbackToIndex: boolean): string => {
    const custom = labels?.[index];
    if (custom !== undefined) {
      return custom;
    }
    const timestamp = timestamps?.[index];
    if (timestamp !== undefined) {
      const formatted = formatBucketTime(timestamp, spanMs);
      if (formatted !== "") {
        return formatted;
      }
    }
    return fallbackToIndex ? `#${index + 1}` : "";
  };

  const hasBucketAxis = labels !== undefined || timestamps !== undefined;
  const axisIndices: number[] = [];
  if (count === 1) {
    axisIndices.push(0);
  } else if (count === 2) {
    axisIndices.push(0, 1);
  } else if (count > 2) {
    axisIndices.push(0, Math.floor((count - 1) / 2), count - 1);
  }

  const activeX = activeIndex === null ? 0 : xAt(activeIndex);
  const activeFraction = width > 0 ? activeX / width : 0;
  const activeTops: number[] = [];
  if (activeIndex !== null) {
    let cumulative = 0;
    for (const item of series) {
      const value = finiteNonNegative(item.values[activeIndex]);
      const top = stacked ? cumulative + value : value;
      if (stacked) {
        cumulative = top;
      }
      activeTops.push(top);
    }
  }
  const activeLabel = activeIndex === null ? "" : labelAt(activeIndex, true);
  const extra =
    activeIndex !== null && tooltipExtra !== undefined ? tooltipExtra(activeIndex) : null;
  const tooltipRows =
    activeIndex === null
      ? []
      : series.map((item, index) => ({
          color: TONE_COLOR[item.tone],
          key: `${item.name}:${index}`,
          name: item.name,
          seriesNumber: toneSeriesNumber(item.tone),
          value: formatTickValue(finiteNonNegative(item.values[activeIndex]), unit, valueFormat),
        }));

  return (
    <div class={stylex.attrs(chartStyles.wrap).class}>
      <div class={stylex.attrs(chartStyles.chartRow).class}>
        {hasData ? (
          <div class={stylex.attrs(chartStyles.yAxis).class} aria-hidden="true">
            {ticks.map((tick, tickIndex) => (
              <span
                key={`ytick:${tickIndex}`}
                class={stylex.attrs(chartStyles.yTick).class}
                style={{
                  top: height > 0 ? `${((yAt(tick) / height) * 100).toFixed(2)}%` : "0%",
                }}
              >
                {formatTickValue(tick, unit, valueFormat)}
              </span>
            ))}
          </div>
        ) : null}
        <div
          role="group"
          tabindex={0}
          aria-label={`${label}. Use arrow keys to inspect values, Escape to clear.`}
          class={stylex.attrs(chartStyles.plot).class}
          onpointermove={(event) => {
            if (count <= 0) {
              hoveredIndex.set(null);
              return;
            }
            const rect = event.currentTarget.getBoundingClientRect();
            hoveredIndex.set(bucketIndexForPointer(event.clientX, rect.left, rect.width, count));
          }}
          onpointerleave={() => hoveredIndex.set(null)}
          onkeydown={(event) => {
            if (count <= 0) {
              return;
            }
            const current = hoveredIndex();
            if (event.key === "ArrowRight") {
              event.preventDefault();
              hoveredIndex.set(current === null ? 0 : Math.min(count - 1, current + 1));
            } else if (event.key === "ArrowLeft") {
              event.preventDefault();
              hoveredIndex.set(current === null ? count - 1 : Math.max(0, current - 1));
            } else if (event.key === "Home") {
              event.preventDefault();
              hoveredIndex.set(0);
            } else if (event.key === "End") {
              event.preventDefault();
              hoveredIndex.set(count - 1);
            } else if (event.key === "Escape") {
              event.preventDefault();
              hoveredIndex.set(null);
            }
          }}
        >
          <svg
            role="img"
            aria-label={label}
            viewBox={`0 0 ${width} ${height}`}
            {...{ preserveAspectRatio: "none" }}
            width="100%"
            height={String(height)}
            class={stylex.attrs(chartStyles.svg).class}
          >
            {hasData
              ? ticks.map((tick, tickIndex) => {
                  const y = yAt(tick).toFixed(2);
                  return (
                    <line
                      key={`grid:${tickIndex}`}
                      x1="0"
                      x2={String(width)}
                      y1={y}
                      y2={y}
                      style={`stroke:${colors.border}`}
                      stroke-width="1"
                      stroke-dasharray="3 3"
                      vector-effect="non-scaling-stroke"
                    />
                  );
                })
              : null}
            {hasData
              ? geometry.layers.map((layer, index) => {
                  const item = series[index];
                  if (item === undefined || layer.area === "") {
                    return null;
                  }
                  const color = TONE_COLOR[item.tone];
                  const opacity = stacked ? 0.2 : 0.1;
                  return (
                    <g key={`${item.name}:${index}`}>
                      <polygon
                        points={layer.area}
                        style={`fill:${color};fill-opacity:${opacity}`}
                      />
                      <polyline
                        points={layer.line}
                        fill="none"
                        style={`stroke:${color}`}
                        stroke-width="1.5"
                        vector-effect="non-scaling-stroke"
                      />
                    </g>
                  );
                })
              : null}
            {activeIndex !== null ? (
              <line
                x1={activeX.toFixed(2)}
                x2={activeX.toFixed(2)}
                y1={String(topY)}
                y2={String(bottomY)}
                style={`stroke:${colors.mutedForeground}`}
                stroke-width="1"
                stroke-opacity="0.6"
                stroke-dasharray="3 3"
                vector-effect="non-scaling-stroke"
              />
            ) : null}
            {activeIndex !== null
              ? series.map((item, index) => (
                  <circle
                    key={`dot:${item.name}:${index}`}
                    cx={activeX.toFixed(2)}
                    cy={yAt(activeTops[index] ?? 0).toFixed(2)}
                    r="3"
                    style={`fill:${TONE_COLOR[item.tone]};stroke:${colors.background}`}
                    stroke-width="1.5"
                    vector-effect="non-scaling-stroke"
                  />
                ))
              : null}
          </svg>
          {activeIndex !== null ? (
            <div
              role="tooltip"
              class={chartTooltip()}
              style={{
                position: "absolute",
                top: "0.25rem",
                left: `${(activeFraction * 100).toFixed(2)}%`,
                transform: activeFraction > 0.6 ? "translateX(-100%)" : "translateX(0)",
                pointerEvents: "none",
                zIndex: 10,
              }}
            >
              <div class={chartTooltipLabel()}>{activeLabel}</div>
              {tooltipRows.map((row) => (
                <div key={row.key} class={chartTooltipItem()}>
                  <span class={stylex.attrs(chartStyles.tooltipName).class}>
                    <span
                      aria-hidden="true"
                      class={chartTooltipIndicator({
                        indicator: "dot",
                        series: row.seriesNumber,
                      })}
                      style={`background-color:${row.color}`}
                    />
                    {row.name}
                  </span>
                  <span>{row.value}</span>
                </div>
              ))}
              {extra === null ? null : (
                <div class={stylex.attrs(chartStyles.tooltipExtra).class}>{extra}</div>
              )}
            </div>
          ) : null}
        </div>
      </div>
      {legend && series.length > 0 ? (
        <div class={stylex.attrs(chartStyles.legend).class}>
          {series.map((item, index) => (
            <span key={`${item.name}:${index}`} class={stylex.attrs(chartStyles.legendItem).class}>
              <span
                aria-hidden="true"
                class={stylex.attrs(chartStyles.swatch).class}
                style={`background-color:${TONE_COLOR[item.tone]}`}
              />
              {item.name}
            </span>
          ))}
        </div>
      ) : null}
      {hasBucketAxis ? (
        count > 0 ? (
          <div class={stylex.attrs(chartStyles.axis).class}>
            {axisIndices.map((index) => (
              <span key={`xaxis:${index}`}>{labelAt(index, false)}</span>
            ))}
          </div>
        ) : null
      ) : xStart !== undefined || xEnd !== undefined ? (
        <div class={stylex.attrs(chartStyles.axis).class}>
          <span>{xStart ?? ""}</span>
          <span>{xEnd ?? ""}</span>
        </div>
      ) : null}
    </div>
  );
}
