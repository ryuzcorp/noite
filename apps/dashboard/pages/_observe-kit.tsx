// Observe slice shared pieces: log parsing/filtering, chart geometry and
// inline-SVG chart components, request status badges and the 403/404 note.
// Pure helpers are exported for tests; the page components compose them.

import * as stylex from "@stylexjs/stylex";
import { badge, type BadgeVariant } from "coatx/badge";
import { colors } from "coatx/tokens.stylex";

import type { LogEntry } from "./_lib/api-observe.ts";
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
});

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
}: {
  series: readonly ChartSeries[];
  label: string;
  height?: number;
  width?: number;
  stacked?: boolean;
  legend?: boolean;
  xStart?: string;
  xEnd?: string;
}) {
  const geometry = areaGeometry(series, { height, stacked, width });
  const hasData = series.some((item) => item.values.length > 0);
  return (
    <div class={stylex.attrs(chartStyles.wrap).class}>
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
          ? geometry.layers.map((layer, index) => {
              const item = series[index];
              if (item === undefined || layer.area === "") {
                return null;
              }
              const color = TONE_COLOR[item.tone];
              const opacity = stacked ? 0.2 : 0.1;
              return (
                <g key={`${item.name}:${index}`}>
                  <polygon points={layer.area} style={`fill:${color};fill-opacity:${opacity}`} />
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
      </svg>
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
      {xStart !== undefined || xEnd !== undefined ? (
        <div class={stylex.attrs(chartStyles.axis).class}>
          <span>{xStart ?? ""}</span>
          <span>{xEnd ?? ""}</span>
        </div>
      ) : null}
    </div>
  );
}
