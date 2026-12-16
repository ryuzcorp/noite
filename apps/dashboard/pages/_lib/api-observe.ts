// Observe slice API additions: analytics, requests, and structured log
// entries. Endpoint functions follow the same-origin console proxy rules as
// `pages/_lib/runner.ts` (cookies + CSRF header, never a bearer), and every
// query builder is pure so the wire names stay testable.

import { consoleFetch } from "./console.ts";
import { proxyUrl, retryAfterMs, RunnerError } from "./runner.ts";

const OBSERVE_TIMEOUT_MS = 30_000;

export type AnalyticsRange = "24h" | "7d" | "30d" | "90d";
export type AnalyticsTraffic = "all" | "human" | "bot";

export interface AnalyticsTopEntry {
  value: string;
  views: number;
}

export interface AnalyticsSeriesPoint {
  ts: string;
  humans: number;
  bots: number;
}

export interface AnalyticsTop {
  pages: AnalyticsTopEntry[];
  referrers: AnalyticsTopEntry[];
  countries: AnalyticsTopEntry[];
  devices: AnalyticsTopEntry[];
  browsers: AnalyticsTopEntry[];
}

export interface AnalyticsResponse {
  range: string;
  totals: { views: number; humans: number; bots: number };
  series: AnalyticsSeriesPoint[];
  top: AnalyticsTop;
  recording: boolean;
}

export interface AnalyticsSettingsBody {
  recording: boolean;
}

/** The settings write answers the stored state; older runners may answer `{}`. */
export interface AnalyticsSettingsResponse {
  recording?: boolean;
}

export interface AnalyticsQueryInput {
  range: AnalyticsRange;
  host?: string;
  traffic?: AnalyticsTraffic;
}

/** Query string for `GET .../analytics`. Includes the leading `?` when non-empty. */
export function analyticsQuery(input: AnalyticsQueryInput): string {
  const query = new URLSearchParams();
  query.set("range", input.range);
  const host = input.host?.trim() ?? "";
  if (host !== "") {
    query.set("host", host);
  }
  if (input.traffic !== undefined) {
    query.set("traffic", input.traffic);
  }
  return `?${query.toString()}`;
}

export type RequestRange = "1h" | "24h" | "7d";
export type RequestStatusClass = "2xx" | "3xx" | "4xx" | "5xx";

export interface RequestItem {
  ts: string;
  method: string;
  host: string;
  path: string;
  status: number;
  durationMs: number;
  country?: string;
  colo?: string;
  deploymentId?: string;
  kind: "worker" | "asset" | "edge";
}

export interface RequestsResponse {
  requests: RequestItem[];
  nextCursor?: string;
}

export interface RequestsQueryInput {
  range: RequestRange;
  status?: RequestStatusClass;
  path?: string;
  limit?: number;
  cursor?: string;
}

/** Query string for `GET .../requests`. Includes the leading `?`. */
export function requestsQuery(input: RequestsQueryInput): string {
  const query = new URLSearchParams();
  query.set("range", input.range);
  if (input.status !== undefined) {
    query.set("status", input.status);
  }
  const path = input.path?.trim() ?? "";
  if (path !== "") {
    query.set("path", path);
  }
  if (input.limit !== undefined) {
    query.set("limit", String(input.limit));
  }
  if (input.cursor !== undefined && input.cursor !== "") {
    query.set("cursor", input.cursor);
  }
  return `?${query.toString()}`;
}

export type LogStreamName = "stdout" | "stderr";
export type LogLevelName = "error" | "warn" | "info";

export interface LogEntry {
  seq: number;
  tsUs: number;
  stream: LogStreamName;
  body: string;
}

export interface LogEntriesQuery {
  environmentId?: string;
  sinceSeq?: number;
  beforeSeq?: number;
  q?: string;
  stream?: LogStreamName;
  level?: LogLevelName;
  fromMs?: number;
  toMs?: number;
  limit?: number;
}

/** Query string for `GET .../logs/entries`. Includes the leading `?`. */
export function logEntriesQuery(input: LogEntriesQuery): string {
  const query = new URLSearchParams();
  if (input.environmentId !== undefined && input.environmentId !== "") {
    query.set("environmentId", input.environmentId);
  }
  if (input.sinceSeq !== undefined) {
    query.set("sinceSeq", String(input.sinceSeq));
  }
  if (input.beforeSeq !== undefined) {
    query.set("beforeSeq", String(input.beforeSeq));
  }
  const text = input.q?.trim() ?? "";
  if (text !== "") {
    query.set("q", text);
  }
  if (input.stream !== undefined) {
    query.set("stream", input.stream);
  }
  if (input.level !== undefined) {
    query.set("level", input.level);
  }
  if (input.fromMs !== undefined) {
    query.set("fromMs", String(input.fromMs));
  }
  if (input.toMs !== undefined) {
    query.set("toMs", String(input.toMs));
  }
  if (input.limit !== undefined) {
    query.set("limit", String(input.limit));
  }
  return `?${query.toString()}`;
}

export type LogRange = "1h" | "24h" | "7d";

/** Lookback span in milliseconds for the history range picker. */
export function logRangeMs(range: LogRange): number {
  if (range === "1h") {
    return 3_600_000;
  }
  if (range === "24h") {
    return 86_400_000;
  }
  return 7 * 86_400_000;
}

/** Hourly metrics window matching one analytics range. */
export function metricsHoursForRange(range: AnalyticsRange): number {
  if (range === "24h") {
    return 24;
  }
  if (range === "7d") {
    return 168;
  }
  if (range === "30d") {
    return 720;
  }
  return 2160;
}

interface ObserveCallOptions {
  method?: string;
  body?: unknown;
  signal?: AbortSignal;
}

async function readError(res: Response): Promise<RunnerError> {
  const text = await res.text().catch(() => "");
  const retryMs = retryAfterMs(res.headers.get("retry-after"));
  try {
    const body = JSON.parse(text) as Record<string, unknown>;
    if (typeof body["code"] === "string" && typeof body["message"] === "string") {
      return new RunnerError(res.status, body["code"], body["message"], retryMs);
    }
    if (typeof body["error"] === "string") {
      const message =
        typeof body["error_description"] === "string" ? body["error_description"] : body["error"];
      return new RunnerError(res.status, body["error"], message, retryMs);
    }
  } catch {
    // Non-JSON error body: fall through to the status mapping.
  }
  if (res.status === 404 && text.trim() === "") {
    return new RunnerError(res.status, "not_found", "Not found on this instance.", retryMs);
  }
  return new RunnerError(res.status, "http_error", `Runner answered ${res.status}.`, retryMs);
}

async function observeCall<T>(
  runnerUrl: string,
  path: string,
  options: ObserveCallOptions = {},
): Promise<T> {
  const headers: Record<string, string> = {};
  if (options.body !== undefined) {
    headers["content-type"] = "application/json";
  }
  let res: Response;
  try {
    res = await consoleFetch(proxyUrl(runnerUrl, path), {
      method: options.method ?? "GET",
      headers,
      body: options.body === undefined ? undefined : JSON.stringify(options.body),
      signal: options.signal ?? AbortSignal.timeout(OBSERVE_TIMEOUT_MS),
    });
  } catch (error) {
    if (options.signal?.aborted === true) {
      throw new RunnerError(0, "aborted", "Request cancelled.");
    }
    throw new RunnerError(
      0,
      "network_error",
      error instanceof Error
        ? `Cannot reach the runner: ${error.message}`
        : "Cannot reach the runner.",
    );
  }
  if (!res.ok) {
    throw await readError(res);
  }
  return (await res.json()) as T;
}

export function getAnalytics(
  runnerUrl: string,
  projectId: string,
  input: AnalyticsQueryInput,
): Promise<AnalyticsResponse> {
  return observeCall<AnalyticsResponse>(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/analytics${analyticsQuery(input)}`,
  );
}

export function putAnalyticsSettings(
  runnerUrl: string,
  projectId: string,
  body: AnalyticsSettingsBody,
): Promise<AnalyticsSettingsResponse> {
  return observeCall<AnalyticsSettingsResponse>(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/analytics/settings`,
    { method: "PUT", body },
  );
}

export function listRequests(
  runnerUrl: string,
  projectId: string,
  input: RequestsQueryInput,
): Promise<RequestsResponse> {
  return observeCall<RequestsResponse>(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/requests${requestsQuery(input)}`,
  );
}

export function listLogEntries(
  runnerUrl: string,
  projectId: string,
  input: LogEntriesQuery = {},
): Promise<LogEntry[]> {
  return observeCall<LogEntry[]>(
    runnerUrl,
    `/api/v1/projects/${encodeURIComponent(projectId)}/logs/entries${logEntriesQuery(input)}`,
  );
}
