// R2 data view: bucket/object browser with prefix navigation and cursor
// pages, text preview, bearer-header download (the object URL carries no
// token), streaming upload with progress and a client-side size guard, and
// single + multi delete behind confirm machines. Reads need
// `project:data:read`; every mutation needs `project:data:write`.

import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { card, cardContent, cardDescription, cardHeader, cardTitle } from "coatx/card";
import { input } from "coatx/input";
import { label } from "coatx/label";
import { nativeSelect } from "coatx/native-select";
import { progress, progressIndicator, progressTrack } from "coatx/progress";
import {
  table,
  tableBody,
  tableCell,
  tableContainer,
  tableHead,
  tableHeader,
  tableRow,
} from "coatx/table";
import { atom, watch } from "ilha";

import {
  opsCancelled,
  opsConfirmed,
  opsDismissed,
  opsFailed,
  opsStarted,
  opsSucceeded,
  type OpsConfirm,
  UploadFlow,
  uploadDismissed,
  uploadFailed,
  uploadStarted,
  uploadSucceeded,
} from "./_lib/machines.ts";
import { R2_MULTI_DELETE_MAX, R2_UPLOAD_CAP_BYTES, uploadSizeError } from "./_lib/data.ts";
import {
  deleteManyObjects,
  deleteObject,
  downloadObject,
  listBuckets,
  listObjects,
  objectPreview,
  RunnerError,
  uploadObject,
} from "./_lib/runner.ts";
import { hasScope } from "./_lib/session.ts";
import type { R2File, R2Preview } from "./_lib/api.ts";
import { DataDenied, Note, Row, Subtle } from "./_ui.tsx";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "0.75rem",
  },
  grid: {
    display: "grid",
    gap: "0.75rem",
    gridTemplateColumns: "repeat(auto-fit, minmax(10rem, 1fr))",
  },
  preview: {
    fontFamily: "ui-monospace, monospace",
    fontSize: "0.8125rem",
    whiteSpace: "pre-wrap",
    wordBreak: "break-word",
  },
  check: {
    height: "1.1rem",
    width: "1.1rem",
  },
});

interface Failure {
  code: string;
  message: string;
  status: number;
  scope: string;
  /** Only transport failures carry this; local failures leave it unset. */
  retryAfterMs?: number | null;
}

const LIST_LIMIT = 50;

function formatBytes(size: number): string {
  if (size < 1024) {
    return `${size} B`;
  }
  if (size < 1024 * 1024) {
    return `${(size / 1024).toFixed(1)} KiB`;
  }
  return `${(size / (1024 * 1024)).toFixed(1)} MiB`;
}

export function R2Panel({
  runnerUrl,
  projectId,
  targetId,
}: {
  runnerUrl: string;
  projectId: string;
  targetId?: string;
}) {
  const buckets = atom<string[]>([]);
  const bucket = atom("");
  const prefix = atom("");
  const cursors = atom<string[]>([]);
  const listing = atom<R2Preview | null>(null);
  const selected = atom<Record<string, boolean>>({});
  const preview = atom<R2File | null>(null);
  const previewKey = atom("");
  const downloadUrl = atom<string | null>(null);
  const downloadName = atom("");
  const uploadName = atom("");
  const uploadKey = atom("");
  const pickedFile = atom<File | null>(null);
  const upload = atom<UploadFlow>(UploadFlow.Idle());
  const confirm = atom<OpsConfirm>({ _tag: "Idle" });
  const pendingKeys = atom<string[]>([]);
  const failure = atom<Failure | null>(null);
  const working = atom(false);
  // Set on the first successful list: an empty target then renders an
  // explicit empty state instead of the pristine Load button again.
  const loaded = atom(false);
  watch.once(() => {
    void loadBuckets();
  });

  const canWrite = hasScope("project:data:write");

  function fail(scope: string, error: unknown): void {
    failure.set(
      error instanceof RunnerError
        ? {
            code: error.code,
            message: error.message,
            scope,
            status: error.status,
            retryAfterMs: error.retryAfterMs,
          }
        : { code: "error", message: String(error), scope, status: 0, retryAfterMs: null },
    );
  }

  async function loadBuckets(): Promise<void> {
    working.set(true);
    failure.set(null);
    try {
      const next = await listBuckets(runnerUrl, projectId, targetId);
      buckets.set(next.buckets);
      loaded.set(true);
      if (next.buckets.length === 1 && bucket() === "") {
        bucket.set(next.buckets[0] ?? "");
        await loadPage("", []);
      }
    } catch (error) {
      fail("project:data:read", error);
    } finally {
      working.set(false);
    }
  }

  async function loadPage(nextPrefix: string, nextCursors: string[]): Promise<void> {
    const bkt = bucket().trim();
    if (bkt === "") {
      failure.set({
        code: "input",
        message: "Pick a bucket.",
        scope: "project:data:read",
        status: 0,
      });
      return;
    }
    working.set(true);
    failure.set(null);
    try {
      const cursor = nextCursors.length > 0 ? nextCursors[nextCursors.length - 1] : undefined;
      listing.set(
        await listObjects(
          runnerUrl,
          projectId,
          bkt,
          {
            cursor,
            limit: LIST_LIMIT,
            prefix: nextPrefix === "" ? undefined : nextPrefix,
          },
          targetId,
        ),
      );
      prefix.set(nextPrefix);
      cursors.set(nextCursors);
      selected.set({});
      preview.set(null);
      previewKey.set("");
    } catch (error) {
      fail("project:data:read", error);
    } finally {
      working.set(false);
    }
  }

  async function loadPreview(key: string): Promise<void> {
    working.set(true);
    failure.set(null);
    try {
      preview.set(await objectPreview(runnerUrl, projectId, bucket().trim(), key, targetId));
      previewKey.set(key);
    } catch (error) {
      fail("project:data:read", error);
    } finally {
      working.set(false);
    }
  }

  async function download(key: string): Promise<void> {
    working.set(true);
    failure.set(null);
    try {
      const blob = await downloadObject(
        runnerUrl,
        projectId,
        bucket().trim(),
        key,
        undefined,
        targetId,
      );
      const previous = downloadUrl();
      if (previous !== null) {
        URL.revokeObjectURL(previous);
      }
      downloadUrl.set(URL.createObjectURL(blob));
      downloadName.set(key.includes("/") ? (key.split("/").pop() ?? key) : key);
    } catch (error) {
      fail("project:data:read", error);
    } finally {
      working.set(false);
    }
  }

  function onFileInput(files: FileList | null): void {
    const file = files?.[0] ?? null;
    pickedFile.set(file);
    if (file !== null) {
      uploadName.set(file.name);
      if (uploadKey().trim() === "") {
        uploadKey.set(file.name);
      }
    }
  }

  async function sendUpload(): Promise<void> {
    const file = pickedFile();
    const key = uploadKey().trim();
    if (file === null) {
      failure.set({
        code: "input",
        message: "Pick a file.",
        scope: "project:data:write",
        status: 0,
      });
      return;
    }
    if (key === "") {
      failure.set({
        code: "input",
        message: "Enter an object key.",
        scope: "project:data:write",
        status: 0,
      });
      return;
    }
    const tooBig = uploadSizeError(file.size);
    if (tooBig !== null) {
      upload.set(uploadFailed(uploadStarted(key, file.size), `body_too_large: ${tooBig}`));
      return;
    }
    const started = uploadStarted(key, file.size);
    upload.set(started);
    try {
      // The `File` itself is the fetch body and the browser streams it
      // from disk; there are no byte events, so the bar stays
      // indeterminate until the runner answers.
      const result = await uploadObject(
        runnerUrl,
        projectId,
        bucket().trim(),
        key,
        file,
        {},
        targetId,
      );
      upload.set(uploadSucceeded(started, result.bytes));
      pickedFile.set(null);
      uploadKey.set("");
      uploadName.set("");
      await loadPage(prefix(), []);
    } catch (error) {
      upload.set(
        uploadFailed(
          upload(),
          error instanceof RunnerError ? `${error.code}: ${error.message}` : String(error),
        ),
      );
    }
  }

  function reviewDelete(keys: string[], action: "r2.delete" | "r2.deleteMany"): void {
    if (action === "r2.deleteMany" && keys.length > R2_MULTI_DELETE_MAX) {
      failure.set({
        code: "input",
        message: `Select at most ${R2_MULTI_DELETE_MAX} keys per call.`,
        scope: "project:data:write",
        status: 0,
      });
      return;
    }
    pendingKeys.set(keys);
    confirm.set(
      opsStarted(
        action,
        `Delete ${keys.length} object${keys.length === 1 ? "" : "s"} from ${bucket().trim()} on ${projectId}`,
      ),
    );
  }

  async function sendDelete(): Promise<void> {
    const bkt = bucket().trim();
    const keys = pendingKeys();
    const state = opsConfirmed(confirm());
    confirm.set(state);
    if (state._tag !== "Sending" || keys.length === 0) {
      return;
    }
    try {
      if (state.action === "r2.deleteMany") {
        await deleteManyObjects(runnerUrl, projectId, bkt, { keys }, targetId);
      } else {
        await deleteObject(runnerUrl, projectId, bkt, keys[0] ?? "", targetId);
      }
      confirm.set(opsSucceeded(state));
      pendingKeys.set([]);
      selected.set({});
      await loadPage(prefix(), []);
    } catch (error) {
      confirm.set(
        opsFailed(
          state,
          error instanceof RunnerError ? `${error.code}: ${error.message}` : String(error),
        ),
      );
    }
  }

  const failureSnapshot = failure();
  const current = listing();
  const currentPreview = preview();
  const uploadState = upload();
  const confirmState = confirm();
  const crumbs =
    prefix() === ""
      ? []
      : prefix()
          .split("/")
          .filter((part) => part !== "");
  const checked = Object.entries(selected())
    .filter(([, on]) => on)
    .map(([key]) => key);
  return (
    <div class={stylex.attrs(styles.stack).class}>
      <section aria-label="R2 buckets" class={card()}>
        <div class={cardHeader()}>
          <h2 class={cardTitle()}>R2</h2>
          <p class={cardDescription()}>
            Browse folders, preview text, download bytes, upload and delete.
          </p>
        </div>
        <div class={cardContent()}>
          <div class={stylex.attrs(styles.stack).class}>
            {!loaded() ? (
              <Row>
                <button
                  type="button"
                  class={button()}
                  disabled={working()}
                  onclick={() => void loadBuckets()}
                >
                  {working() ? "Loading…" : "Load buckets"}
                </button>
              </Row>
            ) : buckets().length === 0 ? (
              <Row>
                <button
                  type="button"
                  class={button({ variant: "outline" })}
                  disabled={working()}
                  onclick={() => void loadBuckets()}
                >
                  {working() ? "Loading…" : "Reload buckets"}
                </button>
                <Subtle>No R2 buckets in this target's storage yet.</Subtle>
              </Row>
            ) : (
              <div>
                <label class={label()} for="r2-bucket">
                  Bucket
                </label>
                <select
                  id="r2-bucket"
                  class={nativeSelect()}
                  value={bucket()}
                  onchange={(event) => {
                    bucket.set((event.target as HTMLSelectElement).value);
                    void loadPage("", []);
                  }}
                >
                  {buckets().map((name) => (
                    <option key={name} value={name}>
                      {name}
                    </option>
                  ))}
                </select>
              </div>
            )}
            {failureSnapshot === null ? null : (
              <DataDenied
                status={failureSnapshot.status}
                code={failureSnapshot.code}
                message={failureSnapshot.message}
                scope={failureSnapshot.scope}
                retryAfterMs={failureSnapshot.retryAfterMs}
              />
            )}
            {current === null ? null : (
              <div class={stylex.attrs(styles.stack).class}>
                <Row>
                  <button
                    type="button"
                    class={button({ variant: "outline" })}
                    disabled={prefix() === ""}
                    onclick={() => void loadPage("", [])}
                  >
                    Root
                  </button>
                  {crumbs.map((part, index) => (
                    <button
                      key={crumbs.slice(0, index + 1).join("/")}
                      type="button"
                      class={button({ variant: "outline" })}
                      onclick={() => void loadPage(`${crumbs.slice(0, index + 1).join("/")}/`, [])}
                    >
                      {part} /
                    </button>
                  ))}
                  <Subtle>
                    {current.prefix === "" ? "root" : current.prefix} · {current.objects.length}{" "}
                    objects
                  </Subtle>
                </Row>
                {current.folders.length === 0 && current.objects.length === 0 ? (
                  <Subtle>Empty folder.</Subtle>
                ) : (
                  <div class={tableContainer()}>
                    <table class={table()}>
                      <thead class={tableHeader()}>
                        <tr class={tableRow()}>
                          {!canWrite ? null : <th class={tableHead()}>Select</th>}
                          <th class={tableHead()}>Name</th>
                          <th class={tableHead()}>Size</th>
                          <th class={tableHead()}>Open</th>
                        </tr>
                      </thead>
                      <tbody class={tableBody()}>
                        {current.folders.map((folder) => (
                          <tr key={folder.prefix} class={tableRow()}>
                            {!canWrite ? null : <td class={tableCell()}>—</td>}
                            <td class={tableCell()}>📁 {folder.name}</td>
                            <td class={tableCell()}>—</td>
                            <td class={tableCell()}>
                              <button
                                type="button"
                                class={button({ variant: "outline" })}
                                onclick={() => void loadPage(folder.prefix, [])}
                              >
                                Open…
                              </button>
                            </td>
                          </tr>
                        ))}
                        {current.objects.map((object) => (
                          <tr key={object.key} class={tableRow()}>
                            {!canWrite ? null : (
                              <td class={tableCell()}>
                                <input
                                  type="checkbox"
                                  class={stylex.attrs(styles.check).class}
                                  checked={selected()[object.key] === true}
                                  onchange={(event) =>
                                    selected.set({
                                      ...selected(),
                                      [object.key]: (event.target as HTMLInputElement).checked,
                                    })
                                  }
                                  aria-label={`Select ${object.key}`}
                                />
                              </td>
                            )}
                            <td class={tableCell()}>{object.name}</td>
                            <td class={tableCell()}>{formatBytes(object.size)}</td>
                            <td class={tableCell()}>
                              <Row>
                                <button
                                  type="button"
                                  class={button({ variant: "outline" })}
                                  onclick={() => void loadPreview(object.key)}
                                >
                                  Preview…
                                </button>
                                <button
                                  type="button"
                                  class={button({ variant: "outline" })}
                                  onclick={() => void download(object.key)}
                                >
                                  Download…
                                </button>
                                {!canWrite ? null : (
                                  <button
                                    type="button"
                                    class={button({ variant: "outline" })}
                                    onclick={() => reviewDelete([object.key], "r2.delete")}
                                  >
                                    Delete…
                                  </button>
                                )}
                              </Row>
                            </td>
                          </tr>
                        ))}
                      </tbody>
                    </table>
                  </div>
                )}
                <Row>
                  <button
                    type="button"
                    class={button({ variant: "outline" })}
                    disabled={working() || cursors().length === 0}
                    onclick={() => void loadPage(prefix(), cursors().slice(0, -1))}
                  >
                    Back
                  </button>
                  <button
                    type="button"
                    class={button({ variant: "outline" })}
                    disabled={
                      working() || current.nextCursor === null || current.nextCursor === undefined
                    }
                    onclick={() =>
                      void loadPage(
                        prefix(),
                        current.nextCursor === null || current.nextCursor === undefined
                          ? cursors()
                          : [...cursors(), current.nextCursor],
                      )
                    }
                  >
                    Next page…
                  </button>
                  {!canWrite || checked.length === 0 ? null : (
                    <button
                      type="button"
                      class={button()}
                      onclick={() => reviewDelete(checked, "r2.deleteMany")}
                    >
                      Delete {checked.length} selected…
                    </button>
                  )}
                </Row>
              </div>
            )}
          </div>
        </div>
      </section>
      {currentPreview === null ? null : (
        <section aria-label="Object preview" class={card()}>
          <div class={cardHeader()}>
            <h2 class={cardTitle()}>Preview · {previewKey()}</h2>
            <p class={cardDescription()}>
              Bounded text preview — {formatBytes(currentPreview.size)}
              {currentPreview.contentType === null || currentPreview.contentType === undefined
                ? ""
                : ` · ${currentPreview.contentType}`}
            </p>
          </div>
          <div class={cardContent()}>
            <div class={stylex.attrs(styles.stack).class}>
              {currentPreview.truncated ? (
                <Note title="Preview truncated">
                  The runner's preview cap cut the tail — download the object for the full bytes.
                </Note>
              ) : null}
              {currentPreview.text === null || currentPreview.text === undefined ? (
                <Subtle>Binary object — no text preview. Download to inspect.</Subtle>
              ) : (
                <p class={stylex.attrs(styles.preview).class}>{currentPreview.text}</p>
              )}
            </div>
          </div>
        </section>
      )}
      {downloadUrl() === null ? null : (
        <section aria-label="Download ready" class={card()}>
          <div class={cardContent()}>
            <Row>
              <a href={downloadUrl() ?? ""} download={downloadName()}>
                Download {downloadName()}
              </a>
              <Subtle>The link carries no token — the bearer stayed in the request header.</Subtle>
            </Row>
          </div>
        </section>
      )}
      {!canWrite ? (
        current === null ? null : (
          <Note title="Missing scope">
            This grant has no `project:data:write` scope, so upload and delete hide. Pair again with
            the write scope to change objects.
          </Note>
        )
      ) : current === null ? null : (
        <section aria-label="Upload object" class={card()}>
          <div class={cardHeader()}>
            <h2 class={cardTitle()}>Upload</h2>
            <p class={cardDescription()}>
              Streams straight to the runner — files past {formatBytes(R2_UPLOAD_CAP_BYTES)} are
              refused before they move, the runner answers 413 past its own cap.
            </p>
          </div>
          <div class={cardContent()}>
            <div class={stylex.attrs(styles.stack).class}>
              <div class={stylex.attrs(styles.grid).class}>
                <div>
                  <label class={label()} for="r2-file">
                    File
                  </label>
                  <input
                    id="r2-file"
                    class={input()}
                    type="file"
                    onchange={(event) => onFileInput((event.target as HTMLInputElement).files)}
                  />
                </div>
                <div>
                  <label class={label()} for="r2-key">
                    Object key
                  </label>
                  <input
                    id="r2-key"
                    class={input()}
                    type="text"
                    placeholder={uploadName() === "" ? "path/name.ext" : uploadName()}
                    autocomplete="off"
                    spellcheck={false}
                    value={uploadKey()}
                    oninput={(event) => uploadKey.set((event.target as HTMLInputElement).value)}
                  />
                </div>
              </div>
              {uploadState._tag === "Failed" ? (
                <Note title="Upload failed">{uploadState.error}</Note>
              ) : null}
              {uploadState._tag === "Uploading" ? (
                <div
                  class={progress()}
                  role="progressbar"
                  aria-label={`Uploading ${uploadState.key}`}
                >
                  <div class={progressTrack()}>
                    <div class={progressIndicator()} style="width: 100%" />
                  </div>
                </div>
              ) : null}
              <Row>
                {uploadState._tag === "Uploading" ? (
                  <Subtle>
                    Uploading {uploadState.key}… {formatBytes(uploadState.total)} total
                  </Subtle>
                ) : uploadState._tag === "Done" ? (
                  <button
                    type="button"
                    class={button({ variant: "outline" })}
                    onclick={() => upload.set(uploadDismissed(uploadState))}
                  >
                    Done ({formatBytes(uploadState.bytes)} stored)
                  </button>
                ) : (
                  <button
                    type="button"
                    class={button()}
                    disabled={pickedFile() === null}
                    onclick={() => void sendUpload()}
                  >
                    {uploadState._tag === "Failed" ? "Retry upload" : "Upload…"}
                  </button>
                )}
              </Row>
            </div>
          </div>
        </section>
      )}
      {confirmState._tag === "Idle" ? null : (
        <section aria-label="Delete objects" class={card()}>
          <div class={cardContent()}>
            <div class={stylex.attrs(styles.stack).class}>
              <Note title={confirmState._tag === "Failed" ? "Delete failed" : "Confirm delete"}>
                {confirmState.summary}
                {confirmState._tag === "Failed" ? ` — ${confirmState.error}` : ""}
              </Note>
              <Row>
                {confirmState._tag === "Sending" ? (
                  <Subtle>Deleting…</Subtle>
                ) : confirmState._tag === "Done" ? (
                  <button
                    type="button"
                    class={button({ variant: "outline" })}
                    onclick={() => confirm.set(opsDismissed(confirmState))}
                  >
                    Done
                  </button>
                ) : (
                  <button type="button" class={button()} onclick={() => void sendDelete()}>
                    {confirmState._tag === "Failed" ? "Retry" : "Confirm"}
                  </button>
                )}
                {confirmState._tag === "Done" ? null : (
                  <button
                    type="button"
                    class={button({ variant: "outline" })}
                    onclick={() => confirm.set(opsCancelled(confirmState))}
                  >
                    Cancel
                  </button>
                )}
              </Row>
            </div>
          </div>
        </section>
      )}
    </div>
  );
}
