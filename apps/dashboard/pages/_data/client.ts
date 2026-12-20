// D1/KV/R2/DO data workbench calls.
import {
  API_TIMEOUT_MS,
  proxyUrl,
  RunnerError,
  readError,
  callRunner,
} from "../_shared/runner/transport.ts";
import type {
  D1Databases,
  DoClasses,
  R2Buckets,
  D1Tables,
  D1TableSchema,
  D1Rows,
  D1RowsBody,
  D1WriteBody,
  D1DeleteRowsBody,
  D1QueryBody,
  RawQueryResult,
  MutationResult,
  DoInspect,
  R2Preview,
  R2File,
  R2DeleteManyBody,
  UploadResult,
} from "../_shared/runner/api.ts";
import { consoleFetch } from "../_console/console.ts";
function dataPath(projectId: string, suffix: string, targetId?: string): string {
  const base = `/api/v1/projects/${encodeURIComponent(projectId)}/data${suffix}`;
  return targetId === undefined || targetId === ""
    ? base
    : `${base}?target=${encodeURIComponent(targetId)}`;
}

export function listDatabases(
  runnerUrl: string,
  projectId: string,
  targetId?: string,
): Promise<D1Databases> {
  return callRunner<D1Databases>(runnerUrl, dataPath(projectId, "/d1", targetId));
}

export function listTables(
  runnerUrl: string,
  projectId: string,
  database: string,
  targetId?: string,
): Promise<D1Tables> {
  return callRunner<D1Tables>(
    runnerUrl,
    dataPath(projectId, `/d1/${encodeURIComponent(database)}/tables`, targetId),
  );
}

export function tableSchema(
  runnerUrl: string,
  projectId: string,
  database: string,
  table: string,
  targetId?: string,
): Promise<D1TableSchema> {
  return callRunner<D1TableSchema>(
    runnerUrl,
    dataPath(
      projectId,
      `/d1/${encodeURIComponent(database)}/tables/${encodeURIComponent(table)}/schema`,
      targetId,
    ),
  );
}

export function tableRows(
  runnerUrl: string,
  projectId: string,
  database: string,
  table: string,
  body: D1RowsBody,
  targetId?: string,
): Promise<D1Rows> {
  return callRunner<D1Rows>(
    runnerUrl,
    dataPath(
      projectId,
      `/d1/${encodeURIComponent(database)}/tables/${encodeURIComponent(table)}/rows`,
      targetId,
    ),
    { body, method: "POST" },
  );
}

export function d1Write(
  runnerUrl: string,
  projectId: string,
  database: string,
  body: D1WriteBody,
  targetId?: string,
): Promise<MutationResult> {
  return callRunner<MutationResult>(
    runnerUrl,
    dataPath(projectId, `/d1/${encodeURIComponent(database)}/write`, targetId),
    {
      body,
      method: "POST",
    },
  );
}

export function d1DeleteRows(
  runnerUrl: string,
  projectId: string,
  database: string,
  body: D1DeleteRowsBody,
  targetId?: string,
): Promise<MutationResult> {
  return callRunner<MutationResult>(
    runnerUrl,
    dataPath(projectId, `/d1/${encodeURIComponent(database)}/delete-rows`, targetId),
    { body, method: "POST" },
  );
}

export function d1Query(
  runnerUrl: string,
  projectId: string,
  database: string,
  body: D1QueryBody,
  targetId?: string,
): Promise<RawQueryResult> {
  return callRunner<RawQueryResult>(
    runnerUrl,
    dataPath(projectId, `/d1/${encodeURIComponent(database)}/query`, targetId),
    {
      body,
      method: "POST",
    },
  );
}

export function listDoClasses(
  runnerUrl: string,
  projectId: string,
  targetId?: string,
): Promise<DoClasses> {
  return callRunner<DoClasses>(runnerUrl, dataPath(projectId, "/do", targetId));
}

export function inspectDoClass(
  runnerUrl: string,
  projectId: string,
  className: string,
  targetId?: string,
): Promise<DoInspect> {
  return callRunner<DoInspect>(
    runnerUrl,
    dataPath(projectId, `/do/${encodeURIComponent(className)}`, targetId),
  );
}

export function listBuckets(
  runnerUrl: string,
  projectId: string,
  targetId?: string,
): Promise<R2Buckets> {
  return callRunner<R2Buckets>(runnerUrl, dataPath(projectId, "/r2", targetId));
}

export interface ListObjectsInput {
  prefix?: string;
  cursor?: string;
  limit?: number;
}

export function listObjects(
  runnerUrl: string,
  projectId: string,
  bucket: string,
  input: ListObjectsInput = {},
  targetId?: string,
): Promise<R2Preview> {
  const params = new URLSearchParams();
  if (targetId !== undefined && targetId !== "") {
    params.set("target", targetId);
  }
  if (input.prefix !== undefined) {
    params.set("prefix", input.prefix);
  }
  if (input.cursor !== undefined) {
    params.set("cursor", input.cursor);
  }
  if (input.limit !== undefined) {
    params.set("limit", String(input.limit));
  }
  const query = params.size > 0 ? `?${params.toString()}` : "";
  return callRunner<R2Preview>(
    runnerUrl,
    `${dataPath(projectId, `/r2/${encodeURIComponent(bucket)}`)}${query}`,
  );
}

export function objectPreview(
  runnerUrl: string,
  projectId: string,
  bucket: string,
  key: string,
  targetId?: string,
): Promise<R2File> {
  const params = new URLSearchParams({ key });
  if (targetId !== undefined && targetId !== "") {
    params.set("target", targetId);
  }
  return callRunner<R2File>(
    runnerUrl,
    `${dataPath(projectId, `/r2/${encodeURIComponent(bucket)}/object`)}?${params.toString()}`,
  );
}

/** Raw bytes as an opaque `application/octet-stream` Blob: the bearer never
 * reaches the browser or the URL, and stored object types can never execute
 * on the console origin through a blob URL. */
export async function downloadObject(
  runnerUrl: string,
  projectId: string,
  bucket: string,
  key: string,
  signal?: AbortSignal,
  targetId?: string,
): Promise<Blob> {
  const params = new URLSearchParams({ key });
  if (targetId !== undefined && targetId !== "") {
    params.set("target", targetId);
  }
  let res: Response;
  try {
    res = await consoleFetch(
      proxyUrl(
        runnerUrl,
        `${dataPath(projectId, `/r2/${encodeURIComponent(bucket)}/object/raw`)}?${params.toString()}`,
      ),
      { signal: signal ?? AbortSignal.timeout(API_TIMEOUT_MS) },
    );
  } catch (error) {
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
  return new Blob([await res.arrayBuffer()], { type: "application/octet-stream" });
}

export interface UploadInput {
  /** MIME type for the stored object; defaults to the file's own type. */
  contentType?: string;
  signal?: AbortSignal;
}

/** Extra abort budget per completed 10 MiB past the base timeout, so a
 * healthy-but-slow uplink fails the lifecycle instead of hanging it. */
const UPLOAD_TIMEOUT_STEP_BYTES = 10 * 1024 * 1024;
const UPLOAD_TIMEOUT_STEP_MS = 30_000;
const UPLOAD_TIMEOUT_MAX_MS = 300_000;

/** Abort budget for one object PUT: the base transport timeout plus a
 * per-size allowance, capped so a stalled body still reaches Failed. */
export function uploadTimeoutMs(size: number): number {
  const steps = Math.floor(Math.max(0, size) / UPLOAD_TIMEOUT_STEP_BYTES);
  return Math.min(UPLOAD_TIMEOUT_MAX_MS, API_TIMEOUT_MS + steps * UPLOAD_TIMEOUT_STEP_MS);
}

/** One object PUT. The `File`/`Blob` itself is the body so the browser
 * streams it from disk natively: a hand-rolled `ReadableStream` wrapper
 * needs `duplex: "half"`, which only HTTP/2+ allows, so uploads broke on
 * every HTTP/1.1 runner (localhost dev, h1-terminated edges). Progress is
 * indeterminate by design — byte counters need that same wrapper — and
 * the runner still refuses past its cap with 413 (`body_too_large`). */
export async function uploadObject(
  runnerUrl: string,
  projectId: string,
  bucket: string,
  key: string,
  file: Blob,
  input: UploadInput = {},
  targetId?: string,
): Promise<UploadResult> {
  const params = new URLSearchParams({ key });
  if (targetId !== undefined && targetId !== "") {
    params.set("target", targetId);
  }
  const contentType = input.contentType ?? file.type;
  const headers: Record<string, string> = {};
  if (contentType !== "") {
    headers["content-type"] = contentType;
  }
  let res: Response;
  try {
    res = await consoleFetch(
      proxyUrl(
        runnerUrl,
        `${dataPath(projectId, `/r2/${encodeURIComponent(bucket)}/object`)}?${params.toString()}`,
      ),
      {
        method: "PUT",
        headers,
        body: file,
        signal: input.signal ?? AbortSignal.timeout(uploadTimeoutMs(file.size)),
      } as RequestInit,
    );
  } catch (error) {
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
  return (await res.json()) as UploadResult;
}

export function deleteObject(
  runnerUrl: string,
  projectId: string,
  bucket: string,
  key: string,
  targetId?: string,
): Promise<MutationResult> {
  const params = new URLSearchParams({ key });
  if (targetId !== undefined && targetId !== "") {
    params.set("target", targetId);
  }
  return callRunner<MutationResult>(
    runnerUrl,
    `${dataPath(projectId, `/r2/${encodeURIComponent(bucket)}/object`)}?${params.toString()}`,
    { method: "DELETE" },
  );
}

export function deleteManyObjects(
  runnerUrl: string,
  projectId: string,
  bucket: string,
  body: R2DeleteManyBody,
  targetId?: string,
): Promise<MutationResult> {
  return callRunner<MutationResult>(
    runnerUrl,
    dataPath(projectId, `/r2/${encodeURIComponent(bucket)}/delete`, targetId),
    {
      body,
      method: "POST",
    },
  );
}

// --- Fetch-based SSE ----------------------------------------------------------
//
// The runner's streams are authenticated by the console proxy injecting the
// bearer; the browser uses `fetch` (not EventSource) so the CSRF header and
// same-origin cookie travel with the request. This reader parses the SSE
// framing: resolves on each `data:` frame, reconnects with backoff on drops,
// and stops on abort (callers abort on unmount).
