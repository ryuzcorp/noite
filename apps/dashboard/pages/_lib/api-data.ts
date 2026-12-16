// Slice-local data endpoints: KV browse/write, D1 snapshots, plus the pure
// helpers behind the data console (SQL classification, KV paging, value
// rendering). Existing D1/R2/DO calls stay in runner.ts; every new endpoint
// lives here per the console build contract.

import { consoleFetch } from "./console.ts";
import { API_TIMEOUT_MS, proxyUrl, RunnerError, retryAfterMs } from "./runner.ts";
import type { OAuthError, RunnerErrorBody } from "./api.ts";

// --- HTTP plumbing ------------------------------------------------------------

async function readError(res: Response): Promise<RunnerError> {
  const text = await res.text().catch(() => "");
  const retryMs = retryAfterMs(res.headers.get("retry-after"));
  try {
    const body = JSON.parse(text) as Partial<RunnerErrorBody & OAuthError>;
    if (typeof body.error === "string") {
      return new RunnerError(
        res.status,
        body.error,
        typeof body.error_description === "string" ? body.error_description : body.error,
        retryMs,
      );
    }
    if (typeof body.code === "string" && typeof body.message === "string") {
      return new RunnerError(res.status, body.code, body.message, retryMs);
    }
  } catch {
    // Falls through to the generic mapping below.
  }
  if (res.status === 404 && text.trim() === "") {
    return new RunnerError(
      res.status,
      "not_found",
      "Not found — a preview target with no deploy yet reads as not found.",
      retryMs,
    );
  }
  return new RunnerError(res.status, "http_error", `Runner answered ${res.status}.`, retryMs);
}

async function request(runnerUrl: string, path: string, init: RequestInit = {}): Promise<Response> {
  try {
    return await consoleFetch(proxyUrl(runnerUrl, path), {
      ...init,
      signal: init.signal ?? AbortSignal.timeout(API_TIMEOUT_MS),
    });
  } catch (error) {
    throw new RunnerError(
      0,
      "network_error",
      error instanceof Error
        ? `Cannot reach the runner: ${error.message}`
        : "Cannot reach the runner.",
    );
  }
}

interface CallOptions {
  method?: string;
  body?: unknown;
}

async function callJson<T>(runnerUrl: string, path: string, options: CallOptions = {}): Promise<T> {
  const headers: Record<string, string> = {};
  if (options.body !== undefined) {
    headers["content-type"] = "application/json";
  }
  const res = await request(runnerUrl, path, {
    method: options.method ?? "GET",
    headers,
    body: options.body === undefined ? undefined : JSON.stringify(options.body),
  });
  if (!res.ok) {
    throw await readError(res);
  }
  if (res.status === 204) {
    return undefined as T;
  }
  const text = await res.text();
  if (text.trim() === "") {
    return undefined as T;
  }
  return JSON.parse(text) as T;
}

function withTarget(path: string, targetId?: string): string {
  if (targetId === undefined || targetId === "") {
    return path;
  }
  return `${path}${path.includes("?") ? "&" : "?"}target=${encodeURIComponent(targetId)}`;
}

function projectDataPath(projectId: string, suffix: string): string {
  return `/api/v1/projects/${encodeURIComponent(projectId)}/data${suffix}`;
}

// --- KV browse ---------------------------------------------------------------
//
// Contract (runner-observe): `GET .../data/kv` → `[{ binding, namespaceId }]`;
// `GET .../data/kv/{binding}?prefix=&cursor=&limit=` → `{ keys, nextCursor? }`;
// `GET .../data/kv/{binding}/value?key=` → raw bytes (1 MiB cap, content-type
// sniffed, `x-noite-truncated: 1` when capped); `PUT`/`DELETE` the same value
// route. Optional `?target=` like D1/R2.

export interface KvNamespace {
  binding: string;
  namespaceId: string;
}

export interface KvKey {
  name: string;
  expiration?: number | null;
  metadata?: unknown;
}

export interface KvListPage {
  keys: KvKey[];
  nextCursor?: string | null;
}

export interface KvListInput {
  prefix?: string;
  cursor?: string;
  limit?: number;
}

export interface KvValue {
  bytes: Uint8Array;
  contentType: string;
  truncated: boolean;
}

export function listKvNamespaces(
  runnerUrl: string,
  projectId: string,
  targetId?: string,
): Promise<KvNamespace[]> {
  return callJson<KvNamespace[]>(
    runnerUrl,
    withTarget(projectDataPath(projectId, "/kv"), targetId),
  );
}

export function listKvKeys(
  runnerUrl: string,
  projectId: string,
  binding: string,
  input: KvListInput = {},
  targetId?: string,
): Promise<KvListPage> {
  const params = new URLSearchParams();
  if (input.prefix !== undefined && input.prefix !== "") {
    params.set("prefix", input.prefix);
  }
  if (input.cursor !== undefined && input.cursor !== "") {
    params.set("cursor", input.cursor);
  }
  if (input.limit !== undefined) {
    params.set("limit", String(input.limit));
  }
  if (targetId !== undefined && targetId !== "") {
    params.set("target", targetId);
  }
  const query = params.size > 0 ? `?${params.toString()}` : "";
  return callJson<KvListPage>(
    runnerUrl,
    `${projectDataPath(projectId, `/kv/${encodeURIComponent(binding)}`)}${query}`,
  );
}

function kvValueQuery(key: string, targetId?: string): string {
  const params = new URLSearchParams({ key });
  if (targetId !== undefined && targetId !== "") {
    params.set("target", targetId);
  }
  return params.toString();
}

export async function getKvValue(
  runnerUrl: string,
  projectId: string,
  binding: string,
  key: string,
  targetId?: string,
): Promise<KvValue> {
  const res = await request(
    runnerUrl,
    `${projectDataPath(projectId, `/kv/${encodeURIComponent(binding)}/value`)}?${kvValueQuery(key, targetId)}`,
  );
  if (!res.ok) {
    throw await readError(res);
  }
  const bytes = new Uint8Array(await res.arrayBuffer());
  return {
    bytes,
    contentType: res.headers.get("content-type") ?? "",
    truncated: res.headers.get("x-noite-truncated") === "1",
  };
}

export async function putKvValue(
  runnerUrl: string,
  projectId: string,
  binding: string,
  key: string,
  value: string,
  targetId?: string,
  contentType = "text/plain; charset=utf-8",
): Promise<void> {
  const headers: Record<string, string> = {};
  if (contentType !== "") {
    headers["content-type"] = contentType;
  }
  const res = await request(
    runnerUrl,
    `${projectDataPath(projectId, `/kv/${encodeURIComponent(binding)}/value`)}?${kvValueQuery(key, targetId)}`,
    { method: "PUT", headers, body: value },
  );
  if (!res.ok) {
    throw await readError(res);
  }
}

export async function deleteKvValue(
  runnerUrl: string,
  projectId: string,
  binding: string,
  key: string,
  targetId?: string,
): Promise<void> {
  const res = await request(
    runnerUrl,
    `${projectDataPath(projectId, `/kv/${encodeURIComponent(binding)}/value`)}?${kvValueQuery(key, targetId)}`,
    { method: "DELETE" },
  );
  if (!res.ok) {
    throw await readError(res);
  }
}

// --- D1 snapshots ------------------------------------------------------------
//
// `GET/POST .../data/d1/{database}/snapshots`, `GET/DELETE .../{snapshot_id}`,
// `POST .../{snapshot_id}/restore`. Snapshots cover production storage only
// and carry no `?target=` parameter.

export interface SnapshotView {
  id: string;
  database: string;
  note: string;
  createdAt: string;
  sizeBytes: number;
}

export interface SnapshotPage {
  snapshots: SnapshotView[];
  nextCursor?: string | null;
}

export interface SnapshotDownload extends SnapshotView {
  downloadUrl: string;
  expiresAt: string;
}

export interface RestoreResult {
  restored: SnapshotView;
  preRestore: SnapshotView;
}

function snapshotPath(projectId: string, database: string, tail = ""): string {
  return `/api/v1/projects/${encodeURIComponent(projectId)}/data/d1/${encodeURIComponent(database)}/snapshots${tail}`;
}

export function listSnapshots(
  runnerUrl: string,
  projectId: string,
  database: string,
  input: { cursor?: string; limit?: number } = {},
): Promise<SnapshotPage> {
  const params = new URLSearchParams();
  if (input.cursor !== undefined && input.cursor !== "") {
    params.set("cursor", input.cursor);
  }
  if (input.limit !== undefined) {
    params.set("limit", String(input.limit));
  }
  const query = params.size > 0 ? `?${params.toString()}` : "";
  return callJson<SnapshotPage>(runnerUrl, `${snapshotPath(projectId, database)}${query}`);
}

export function createSnapshot(
  runnerUrl: string,
  projectId: string,
  database: string,
  note?: string,
): Promise<SnapshotView> {
  const trimmed = note?.trim() ?? "";
  return callJson<SnapshotView>(runnerUrl, snapshotPath(projectId, database), {
    method: "POST",
    body: trimmed === "" ? {} : { note: trimmed },
  });
}

export function getSnapshotDownload(
  runnerUrl: string,
  projectId: string,
  database: string,
  snapshotId: string,
): Promise<SnapshotDownload> {
  return callJson<SnapshotDownload>(
    runnerUrl,
    snapshotPath(projectId, database, `/${encodeURIComponent(snapshotId)}`),
  );
}

export async function deleteSnapshot(
  runnerUrl: string,
  projectId: string,
  database: string,
  snapshotId: string,
): Promise<void> {
  await callJson<void>(
    runnerUrl,
    snapshotPath(projectId, database, `/${encodeURIComponent(snapshotId)}`),
    { method: "DELETE" },
  );
}

export function restoreSnapshot(
  runnerUrl: string,
  projectId: string,
  database: string,
  snapshotId: string,
): Promise<RestoreResult> {
  return callJson<RestoreResult>(
    runnerUrl,
    snapshotPath(projectId, database, `/${encodeURIComponent(snapshotId)}/restore`),
    { method: "POST", body: {} },
  );
}

// --- Pure helpers: SQL classifier -------------------------------------------
//
// The SQL editor warns before a statement that may mutate data. Read-only
// forms are `SELECT`, `VALUES`, `EXPLAIN`, read `PRAGMA`, and a `WITH` CTE
// chain whose main statement is one of those. Comments and quoted literals
// are masked first so `SELECT 'DELETE'` stays read-only.

export type SqlClass = "empty" | "read" | "write";

/** Remove SQL comments and blank quoted bodies so keywords inside them
 * cannot classify a statement. Quoted identifiers/strings stay as empty
 * quote pairs; bracket identifiers keep their brackets. */
function maskSql(sql: string): string {
  let out = "";
  let i = 0;
  while (i < sql.length) {
    const ch = sql[i] ?? "";
    const next = sql[i + 1] ?? "";
    if (ch === "-" && next === "-") {
      i += 2;
      while (i < sql.length && sql[i] !== "\n") {
        i += 1;
      }
      out += " ";
      continue;
    }
    if (ch === "/" && next === "*") {
      i += 2;
      while (i < sql.length && !(sql[i] === "*" && sql[i + 1] === "/")) {
        i += 1;
      }
      i += 2;
      out += " ";
      continue;
    }
    if (ch === "'" || ch === '"' || ch === "`") {
      const quote = ch;
      i += 1;
      while (i < sql.length) {
        const cur = sql[i] ?? "";
        if (cur === quote) {
          if (sql[i + 1] === quote) {
            i += 2;
            continue;
          }
          i += 1;
          break;
        }
        i += 1;
      }
      out += `${quote}${quote}`;
      continue;
    }
    if (ch === "[") {
      i += 1;
      while (i < sql.length && sql[i] !== "]") {
        i += 1;
      }
      i += 1;
      out += "[]";
      continue;
    }
    out += ch;
    i += 1;
  }
  return out;
}

function classifyKeyword(keyword: string, masked: string): SqlClass {
  const word = keyword.toUpperCase();
  if (word === "SELECT" || word === "VALUES" || word === "EXPLAIN") {
    return "read";
  }
  if (word === "PRAGMA") {
    // `PRAGMA name = value` writes; the parenthesized form reads.
    return masked.includes("=") ? "write" : "read";
  }
  return "write";
}

function tokensOf(masked: string): string[] {
  return masked.match(/\(|\)|,|[A-Za-z_][A-Za-z0-9_]*/g) ?? [];
}

function skipBalanced(tokens: readonly string[], start: number): number {
  if (tokens[start] !== "(") {
    return -1;
  }
  let depth = 0;
  for (let i = start; i < tokens.length; i += 1) {
    const token = tokens[i];
    if (token === "(") {
      depth += 1;
    } else if (token === ")") {
      depth -= 1;
      if (depth === 0) {
        return i + 1;
      }
    }
  }
  return -1;
}

/** Find the main statement keyword after a `WITH [RECURSIVE]` CTE list. */
function withMainKeyword(tokens: readonly string[]): string | null {
  let i = 1;
  if ((tokens[i] ?? "").toUpperCase() === "RECURSIVE") {
    i += 1;
  }
  while (i < tokens.length) {
    // CTE name.
    i += 1;
    // Optional column list.
    if (tokens[i] === "(") {
      i = skipBalanced(tokens, i);
      if (i < 0) {
        return null;
      }
    }
    // AS [NOT] MATERIALIZED.
    if ((tokens[i] ?? "").toUpperCase() !== "AS") {
      return null;
    }
    i += 1;
    const maybeNot = (tokens[i] ?? "").toUpperCase();
    if (maybeNot === "NOT") {
      i += 1;
    }
    if ((tokens[i] ?? "").toUpperCase() === "MATERIALIZED") {
      i += 1;
    }
    if (tokens[i] !== "(") {
      return null;
    }
    i = skipBalanced(tokens, i);
    if (i < 0) {
      return null;
    }
    if (tokens[i] === ",") {
      i += 1;
      continue;
    }
    return tokens[i] ?? null;
  }
  return null;
}

/** Classify one SQL statement as read-only, mutating, or empty. Unknown
 * shapes default to write so the warning stays conservative. */
export function classifySql(statement: string): SqlClass {
  const masked = maskSql(statement).trim();
  if (masked === "") {
    return "empty";
  }
  if (/^[\s;]*$/.test(masked)) {
    return "empty";
  }
  const first = /^;*\s*([A-Za-z_][A-Za-z0-9_]*)/.exec(masked)?.[1];
  if (first === undefined) {
    return "write";
  }
  const keyword = first.toUpperCase();
  if (keyword !== "WITH") {
    return classifyKeyword(keyword, masked);
  }
  const main = withMainKeyword(tokensOf(masked));
  if (main === null) {
    return "write";
  }
  return classifyKeyword(main, masked);
}

// --- Pure helpers: KV paging model ------------------------------------------
//
// `cursors` is the stack of `nextCursor` values that opened later pages:
// page 1 starts empty; advancing pushes the previous page's `nextCursor`;
// retreating pops it. The current request cursor is the top of the stack.

export interface KvPaging {
  cursors: readonly string[];
}

export function kvResetPaging(): KvPaging {
  return { cursors: [] };
}

export function kvCurrentCursor(paging: KvPaging): string | undefined {
  return paging.cursors[paging.cursors.length - 1];
}

export function kvPageNumber(paging: KvPaging): number {
  return paging.cursors.length + 1;
}

export function kvHasNext(nextCursor: string | null | undefined): boolean {
  return typeof nextCursor === "string" && nextCursor !== "";
}

export function kvCanPrev(paging: KvPaging): boolean {
  return paging.cursors.length > 0;
}

export function kvAdvance(paging: KvPaging, nextCursor: string | null | undefined): KvPaging {
  if (!kvHasNext(nextCursor)) {
    return paging;
  }
  return { cursors: [...paging.cursors, nextCursor as string] };
}

export function kvRetreat(paging: KvPaging): KvPaging {
  if (paging.cursors.length === 0) {
    return paging;
  }
  return { cursors: paging.cursors.slice(0, -1) };
}

// --- Pure helpers: KV value rendering choice --------------------------------
//
// JSON pretty-prints when the sniffed type is JSON and the bytes parse; text
// renders decoded UTF-8; everything else (or undecodable bytes) gets a hex
// dump. Empty/octet-stream bodies sniff as text so hand-written plain values
// keep reading naturally.

export type KvRenderMode = "json" | "text" | "binary";

export interface KvRenderResult {
  mode: KvRenderMode;
  display: string;
  contentType: string;
  size: number;
  truncated: boolean;
}

/** Cap the rendered hex dump so a 1 MiB binary value cannot freeze the page;
 * the full size and truncated flag stay visible beside it. */
export const KV_HEX_DISPLAY_MAX_BYTES = 64 * 1024;

export function formatHexDump(bytes: Uint8Array, maxBytes = KV_HEX_DISPLAY_MAX_BYTES): string {
  const limit = Math.min(bytes.length, Math.max(0, maxBytes));
  const lines: string[] = [];
  for (let offset = 0; offset < limit; offset += 16) {
    const end = Math.min(offset + 16, limit);
    const chunk = bytes.subarray(offset, end);
    const hex = Array.from(chunk, (byte) => byte.toString(16).padStart(2, "0")).join(" ");
    const ascii = Array.from(chunk, (byte) =>
      byte >= 0x20 && byte < 0x7f ? String.fromCharCode(byte) : ".",
    ).join("");
    lines.push(`${offset.toString(16).padStart(8, "0")}  ${hex.padEnd(47)}  ${ascii}`);
  }
  if (bytes.length > limit) {
    lines.push(`… ${limit} of ${bytes.length} bytes shown`);
  }
  return lines.join("\n");
}

function baseMime(contentType: string | null | undefined): string {
  return (contentType ?? "").split(";")[0]?.trim().toLowerCase() ?? "";
}

function isJsonMime(mime: string): boolean {
  return mime === "application/json" || mime === "text/json" || mime.endsWith("+json");
}

function isTextMime(mime: string): boolean {
  return (
    mime.startsWith("text/") ||
    mime === "application/xml" ||
    mime.endsWith("+xml") ||
    mime === "application/javascript" ||
    mime === "application/x-javascript" ||
    mime === "application/x-www-form-urlencoded" ||
    mime === "application/yaml" ||
    mime === "application/x-yaml"
  );
}

function decodeUtf8(bytes: Uint8Array): string | null {
  try {
    return new TextDecoder("utf-8", { fatal: true }).decode(bytes);
  } catch {
    return null;
  }
}

function looksPrintableText(text: string): boolean {
  for (const ch of text) {
    const code = ch.codePointAt(0) ?? 0;
    if (code === 0 || code === 0x7f) {
      return false;
    }
    if (code < 0x20 && ch !== "\n" && ch !== "\r" && ch !== "\t") {
      return false;
    }
  }
  return true;
}

export function kvValueRender(input: {
  contentType?: string | null;
  bytes: Uint8Array;
  truncated?: boolean;
}): KvRenderResult {
  const mime = baseMime(input.contentType);
  const base = {
    contentType: input.contentType ?? "",
    size: input.bytes.byteLength,
    truncated: input.truncated === true,
  };
  const decoded = decodeUtf8(input.bytes);

  if (decoded !== null) {
    if (isJsonMime(mime)) {
      try {
        const parsed: unknown = JSON.parse(decoded);
        return { mode: "json", display: JSON.stringify(parsed, null, 2), ...base };
      } catch {
        if (looksPrintableText(decoded)) {
          return { mode: "text", display: decoded, ...base };
        }
      }
    }
    if (isTextMime(mime)) {
      return { mode: "text", display: decoded, ...base };
    }
    if (mime === "" || mime === "application/octet-stream") {
      if (looksPrintableText(decoded)) {
        return { mode: "text", display: decoded, ...base };
      }
    }
  }

  return { mode: "binary", display: formatHexDump(input.bytes), ...base };
}
