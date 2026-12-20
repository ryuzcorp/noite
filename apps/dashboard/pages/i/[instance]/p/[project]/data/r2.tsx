// R2 object browser: bucket list, prefix breadcrumbs, cursor pages, text and
// image previews, bearer-header downloads, streamed upload with a client
// size guard, and single/multi delete behind a confirm dialog. Reads need
// `project:data:read`; every mutation needs `project:data:write`.

import {
  Dialog,
  DialogBackdrop,
  DialogContent,
  DialogDescription,
  DialogTitle,
} from "@ilha/ui-sdk/dialog";
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import {
  dialogBackdrop,
  dialogContent,
  dialogDescription,
  dialogFooter,
  dialogTitle,
} from "coatx/dialog";
import { input } from "coatx/input";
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
  UploadFlow,
  uploadFailed,
  uploadStarted,
  uploadSucceeded,
  type OpsConfirm,
} from "../../../../../_project/machines.ts";
import {
  R2_MULTI_DELETE_MAX,
  R2_UPLOAD_CAP_BYTES,
  uploadSizeError,
} from "../../../../../_data/model.ts";
import { bytes, timeAgo } from "../../../../../_shared/runner/format.ts";
import {
  deleteManyObjects,
  deleteObject,
  downloadObject,
  listBuckets,
  listObjects,
  objectPreview,
  uploadObject,
} from "../../../../../_data/client.ts";
import { RunnerError } from "../../../../../_shared/runner/transport.ts";
import { hasScope, readSession } from "../../../../../_console/console.ts";
import type { R2File, R2Preview } from "../../../../../_shared/runner/api.ts";
import {
  ConfirmDialog,
  FailureNote,
  failureOf,
  type Failure,
} from "../../../../../_shared/ui/feedback.tsx";
import {
  DataNav,
  Field,
  MonoHint,
  MonoText,
  Pad,
  PaneButton,
  PaneList,
  PreBlock,
  Stack,
  TargetSelect,
  Toolbar,
  TwoPane,
  useDataTargets,
} from "../../../../../_data/ui.tsx";
import {
  Blank,
  Muted,
  Panel,
  Section,
  TableActionsHead,
  LoadingRows,
  Note,
} from "../../../../../_shared/ui/ui.tsx";
import { useConsoleRoute } from "../../../../../_console/route.ts";

const styles = stylex.create({
  check: {
    height: "1rem",
    width: "1rem",
  },
  img: {
    display: "block",
    maxWidth: "100%",
    maxHeight: "28rem",
    borderRadius: "0.375rem",
    borderWidth: 1,
    borderStyle: "solid",
    borderColor: "var(--border)",
  },
  breadcrumb: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    gap: "0.25rem",
  },
  fileName: {
    border: "none",
    background: "none",
    padding: 0,
    color: "inherit",
    font: "inherit",
    cursor: "pointer",
    textAlign: "start",
    maxWidth: "32rem",
  },
});

const LIST_LIMIT = 50;

function fileNameOf(key: string): string {
  return key.includes("/") ? (key.split("/").pop() ?? key) : key;
}

export default function R2Page() {
  const { instanceId, projectRef, runnerUrl } = useConsoleRoute();
  const buckets = atom<string[]>([]);
  const bucket = atom("");
  const prefix = atom("");
  const cursors = atom<string[]>([]);
  const listing = atom<R2Preview | null>(null);
  const selected = atom<Record<string, boolean>>({});
  const preview = atom<R2File | null>(null);
  const previewKey = atom("");
  const previewUrl = atom<string | null>(null);
  const previewLoading = atom(false);
  const downloadUrl = atom<string | null>(null);
  const uploadOpen = atom(false);
  const pickedFile = atom<File | null>(null);
  const uploadKey = atom("");
  const uploadName = atom("");
  const upload = atom<UploadFlow>(UploadFlow.Idle());
  const confirm = atom<OpsConfirm>({ _tag: "Idle" });
  const pendingKeys = atom<string[]>([]);
  const failure = atom<Failure | null>(null);
  const notice = atom<string | null>(null);
  const working = atom(false);
  const loading = atom(true);
  const { targets, targetId, choose } = useDataTargets(runnerUrl, projectRef, (next) => {
    void loadBuckets(next);
  });

  watch.once(() => {
    void loadBuckets("");
    return () => {
      const pUrl = previewUrl();
      if (pUrl !== null) {
        URL.revokeObjectURL(pUrl);
      }
      const dUrl = downloadUrl();
      if (dUrl !== null) {
        URL.revokeObjectURL(dUrl);
      }
    };
  });

  const session = readSession();
  const canWrite = session !== null && hasScope("project:data:write");

  function clearPreviewUrl(): void {
    const previous = previewUrl();
    if (previous !== null) {
      URL.revokeObjectURL(previous);
      previewUrl.set(null);
    }
  }

  function closePreview(): void {
    clearPreviewUrl();
    preview.set(null);
    previewKey.set("");
    previewLoading.set(false);
  }

  function targetFor(targetOverride?: string): string | undefined {
    const value = targetOverride ?? targetId();
    return value === "" ? undefined : value;
  }

  async function loadBuckets(target: string): Promise<void> {
    loading.set(true);
    failure.set(null);
    notice.set(null);
    listing.set(null);
    bucket.set("");
    prefix.set("");
    cursors.set([]);
    selected.set({});
    closePreview();
    const targetValue = targetFor(target);
    try {
      const next = await listBuckets(runnerUrl, projectRef, targetValue);
      buckets.set(next.buckets);
      if (next.buckets.length > 0) {
        const first = next.buckets[0] ?? "";
        bucket.set(first);
        await loadPage(first, "", [], target);
      }
    } catch (error) {
      buckets.set([]);
      failure.set(failureOf(error));
    } finally {
      loading.set(false);
    }
  }

  async function loadPage(
    bkt: string,
    nextPrefix: string,
    nextCursors: string[],
    targetOverride?: string,
  ): Promise<void> {
    if (bkt === "") {
      failure.set({
        code: "input",
        message: "Pick a bucket.",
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
          projectRef,
          bkt,
          {
            cursor,
            limit: LIST_LIMIT,
            prefix: nextPrefix === "" ? undefined : nextPrefix,
          },
          targetFor(targetOverride),
        ),
      );
      prefix.set(nextPrefix);
      cursors.set(nextCursors);
      selected.set({});
      closePreview();
    } catch (error) {
      failure.set(failureOf(error));
    } finally {
      working.set(false);
    }
  }

  async function openPreview(key: string): Promise<void> {
    clearPreviewUrl();
    preview.set(null);
    previewKey.set(key);
    previewLoading.set(true);
    failure.set(null);
    try {
      const next = await objectPreview(runnerUrl, projectRef, bucket().trim(), key, targetFor());
      preview.set(next);
      if ((next.contentType ?? "").toLowerCase().startsWith("image/")) {
        const blob = await downloadObject(
          runnerUrl,
          projectRef,
          bucket().trim(),
          key,
          undefined,
          targetFor(),
        );
        if (previewKey() === key) {
          previewUrl.set(URL.createObjectURL(blob));
        }
      }
    } catch (error) {
      failure.set(failureOf(error));
    } finally {
      if (previewKey() === key) {
        previewLoading.set(false);
      }
    }
  }

  async function download(key: string): Promise<void> {
    working.set(true);
    failure.set(null);
    try {
      const blob = await downloadObject(
        runnerUrl,
        projectRef,
        bucket().trim(),
        key,
        undefined,
        targetFor(),
      );
      const previous = downloadUrl();
      if (previous !== null) {
        URL.revokeObjectURL(previous);
      }
      const url = URL.createObjectURL(blob);
      downloadUrl.set(url);
      if (typeof document !== "undefined") {
        const anchor = document.createElement("a");
        anchor.href = url;
        anchor.download = fileNameOf(key);
        anchor.rel = "noopener";
        anchor.click();
      }
    } catch (error) {
      failure.set(failureOf(error));
    } finally {
      working.set(false);
    }
  }

  function openUpload(): void {
    pickedFile.set(null);
    uploadKey.set("");
    uploadName.set("");
    upload.set(UploadFlow.Idle());
    uploadOpen.set(true);
  }

  function closeUpload(): void {
    if (upload()._tag === "Uploading") {
      return;
    }
    uploadOpen.set(false);
    upload.set(UploadFlow.Idle());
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
      upload.set(uploadFailed(uploadStarted(key === "" ? "upload" : key, 0), "Pick a file."));
      return;
    }
    if (key === "") {
      upload.set(uploadFailed(uploadStarted("upload", file.size), "Enter an object key."));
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
      const result = await uploadObject(
        runnerUrl,
        projectRef,
        bucket().trim(),
        key,
        file,
        {},
        targetFor(),
      );
      upload.set(uploadSucceeded(started, result.bytes));
      pickedFile.set(null);
      uploadKey.set("");
      uploadName.set("");
      notice.set(`Uploaded ${fileNameOf(key)} (${bytes(result.bytes)}).`);
      await loadPage(bucket().trim(), prefix(), []);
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
        status: 0,
      });
      return;
    }
    pendingKeys.set(keys);
    confirm.set(
      opsStarted(
        action,
        `Delete ${keys.length} object${keys.length === 1 ? "" : "s"} from ${bucket().trim()}?`,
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
        await deleteManyObjects(runnerUrl, projectRef, bkt, { keys }, targetFor());
      } else {
        await deleteObject(runnerUrl, projectRef, bkt, keys[0] ?? "", targetFor());
      }
      confirm.set(opsDismissed(opsSucceeded(state)));
      pendingKeys.set([]);
      selected.set({});
      notice.set(`Deleted ${keys.length} object${keys.length === 1 ? "" : "s"}.`);
      await loadPage(bkt, prefix(), []);
    } catch (error) {
      confirm.set(
        opsFailed(
          state,
          error instanceof RunnerError ? `${error.code}: ${error.message}` : String(error),
        ),
      );
    }
  }

  const current = listing();
  const currentPreview = preview();
  const uploadState = upload();
  const confirmState = confirm();
  const failureSnapshot = failure();
  const checked = Object.entries(selected())
    .filter(([, on]) => on)
    .map(([key]) => key);
  const crumbs =
    prefix() === ""
      ? []
      : prefix()
          .split("/")
          .filter((part) => part !== "");
  const totalCursors = cursors().length;
  const confirmOpen =
    confirmState._tag === "Confirming" ||
    confirmState._tag === "Sending" ||
    confirmState._tag === "Failed";
  const confirmSummary =
    confirmState._tag === "Idle" || confirmState._tag === "Done" ? "" : confirmState.summary;
  return (
    <Stack>
      <DataNav instanceId={instanceId} projectRef={projectRef} active="r2" />
      <Toolbar>
        <TargetSelect targets={targets()} value={targetId()} onChange={choose} />
        {canWrite ? null : <Muted>Read-only grant: upload and delete are hidden.</Muted>}
      </Toolbar>
      {failureSnapshot === null ? null : (
        <FailureNote error={failureSnapshot} scope="project:data:read" />
      )}
      {notice() === null ? null : (
        <Note tone="success" title="Done">
          {notice()}
        </Note>
      )}
      <TwoPane
        sidebar={
          <Section title="Buckets" aside={<Muted>{buckets().length}</Muted>}>
            <Panel>
              {loading() && buckets().length === 0 ? (
                <Pad>
                  <LoadingRows count={1} />
                </Pad>
              ) : buckets().length === 0 ? (
                <Pad>
                  <Blank text="No R2 buckets are bound in this target." cli="void deploy" />
                </Pad>
              ) : (
                <PaneList>
                  {buckets().map((name) => (
                    <PaneButton
                      key={`r2-bucket:${name}`}
                      selected={bucket() === name}
                      title={name}
                      onClick={() => {
                        bucket.set(name);
                        void loadPage(name, "", []);
                      }}
                    >
                      <MonoText wrap>{name}</MonoText>
                    </PaneButton>
                  ))}
                </PaneList>
              )}
            </Panel>
          </Section>
        }
      >
        <Section
          title="Objects"
          aside={
            <Muted>
              {current === null
                ? bucket() === ""
                  ? "No bucket selected"
                  : bucket()
                : `${current.objects.length} objects · page ${totalCursors + 1}`}
            </Muted>
          }
        >
          <Panel>
            {current === null ? (
              <Pad>
                {working() || loading() ? (
                  <LoadingRows count={3} />
                ) : buckets().length === 0 ? (
                  <Blank text="Bind an R2 bucket to browse its objects." cli="void deploy" />
                ) : (
                  <Muted>Pick a bucket to browse its objects.</Muted>
                )}
              </Pad>
            ) : (
              <Stack>
                <Pad>
                  <Toolbar>
                    <div class={stylex.attrs(styles.breadcrumb).class}>
                      <button
                        type="button"
                        class={button({ variant: "outline", size: "sm" })}
                        disabled={prefix() === "" || working()}
                        onclick={() => void loadPage(bucket().trim(), "", [])}
                      >
                        Root
                      </button>
                      {crumbs.map((part, index) => {
                        const nextPrefix = `${crumbs.slice(0, index + 1).join("/")}/`;
                        return (
                          <button
                            key={`r2-crumb:${nextPrefix}`}
                            type="button"
                            class={button({ variant: "outline", size: "sm" })}
                            onclick={() => void loadPage(bucket().trim(), nextPrefix, [])}
                          >
                            {part} /
                          </button>
                        );
                      })}
                    </div>
                    <span class={stylex.attrs(styles.breadcrumb).class}>
                      <MonoHint>
                        {current.bucket}/{current.prefix === "" ? "" : current.prefix}
                      </MonoHint>
                    </span>
                    {!canWrite ? null : (
                      <button type="button" class={button({ size: "sm" })} onclick={openUpload}>
                        Upload
                      </button>
                    )}
                    {!canWrite || checked.length === 0 ? null : (
                      <button
                        type="button"
                        class={button({ variant: "destructive", size: "sm" })}
                        onclick={() => reviewDelete(checked, "r2.deleteMany")}
                      >
                        Delete {checked.length} selected
                      </button>
                    )}
                  </Toolbar>
                </Pad>
                {current.folders.length === 0 && current.objects.length === 0 ? (
                  <Pad>
                    <Blank
                      text="This prefix is empty."
                      cli={`cello r2 put ${current.bucket} <key> <file>`}
                    />
                  </Pad>
                ) : (
                  <div class={tableContainer()}>
                    <table class={table()}>
                      <thead class={tableHeader()}>
                        <tr class={tableRow()}>
                          {!canWrite ? null : <th class={tableHead()}>Select</th>}
                          <th class={tableHead()}>Name</th>
                          <th class={tableHead()}>Size</th>
                          <th class={tableHead()}>Modified</th>
                          <TableActionsHead />
                        </tr>
                      </thead>
                      <tbody class={tableBody()}>
                        {current.folders.map((folder) => (
                          <tr key={`r2-folder:${folder.prefix}`} class={tableRow()}>
                            {!canWrite ? null : <td class={tableCell()}>—</td>}
                            <td class={tableCell()}>
                              <button
                                type="button"
                                class={stylex.attrs(styles.fileName).class}
                                onclick={() => void loadPage(bucket().trim(), folder.prefix, [])}
                              >
                                <MonoText wrap>{folder.name}/</MonoText>
                              </button>
                            </td>
                            <td class={tableCell()}>
                              <Muted>Folder</Muted>
                            </td>
                            <td class={tableCell()}>
                              <Muted>—</Muted>
                            </td>
                            <td class={tableCell()}>
                              <button
                                type="button"
                                class={button({ variant: "outline", size: "sm" })}
                                onclick={() => void loadPage(bucket().trim(), folder.prefix, [])}
                              >
                                Open
                              </button>
                            </td>
                          </tr>
                        ))}
                        {current.objects.map((object) => (
                          <tr key={`r2-object:${object.key}`} class={tableRow()}>
                            {!canWrite ? null : (
                              <td class={tableCell()}>
                                <input
                                  type="checkbox"
                                  class={stylex.attrs(styles.check).class}
                                  checked={selected()[object.key] === true}
                                  aria-label={`Select ${object.key}`}
                                  onchange={(event) =>
                                    selected.set({
                                      ...selected(),
                                      [object.key]: (event.target as HTMLInputElement).checked,
                                    })
                                  }
                                />
                              </td>
                            )}
                            <td class={tableCell()}>
                              <button
                                type="button"
                                class={stylex.attrs(styles.fileName).class}
                                title={object.key}
                                onclick={() => void openPreview(object.key)}
                              >
                                <MonoText wrap>{object.name}</MonoText>
                              </button>
                            </td>
                            <td class={tableCell()}>{bytes(object.size)}</td>
                            <td class={tableCell()} title={object.lastModified}>
                              {timeAgo(object.lastModified)}
                            </td>
                            <td class={tableCell()}>
                              <Toolbar>
                                <button
                                  type="button"
                                  class={button({ variant: "outline", size: "sm" })}
                                  disabled={working()}
                                  onclick={() => void download(object.key)}
                                >
                                  Download
                                </button>
                                {!canWrite ? null : (
                                  <button
                                    type="button"
                                    class={button({ variant: "outline", size: "sm" })}
                                    onclick={() => reviewDelete([object.key], "r2.delete")}
                                  >
                                    Delete
                                  </button>
                                )}
                              </Toolbar>
                            </td>
                          </tr>
                        ))}
                      </tbody>
                    </table>
                  </div>
                )}
                <Pad>
                  <Toolbar>
                    <button
                      type="button"
                      class={button({ variant: "outline", size: "sm" })}
                      disabled={working() || totalCursors === 0}
                      onclick={() =>
                        void loadPage(bucket().trim(), prefix(), cursors().slice(0, -1))
                      }
                    >
                      Previous
                    </button>
                    <button
                      type="button"
                      class={button({ variant: "outline", size: "sm" })}
                      disabled={
                        working() ||
                        current.nextCursor === null ||
                        current.nextCursor === undefined ||
                        current.nextCursor === ""
                      }
                      onclick={() =>
                        void loadPage(bucket().trim(), prefix(), [
                          ...cursors(),
                          current.nextCursor ?? "",
                        ])
                      }
                    >
                      Next
                    </button>
                    <Muted>
                      {current.folders.length + current.objects.length} entries on this page
                    </Muted>
                  </Toolbar>
                </Pad>
              </Stack>
            )}
          </Panel>
        </Section>
        {previewKey() === "" ? null : (
          <Section
            title={`Preview · ${previewKey()}`}
            aside={
              currentPreview === null ? (
                previewLoading() ? (
                  <Muted>Loading…</Muted>
                ) : undefined
              ) : (
                <Muted>
                  {bytes(currentPreview.size)}
                  {currentPreview.contentType === null || currentPreview.contentType === undefined
                    ? ""
                    : ` · ${currentPreview.contentType}`}
                </Muted>
              )
            }
          >
            <Panel>
              <Pad>
                {previewLoading() && currentPreview === null ? (
                  <LoadingRows count={3} />
                ) : currentPreview === null ? (
                  <Muted>Preview unavailable.</Muted>
                ) : (
                  <Stack>
                    {currentPreview.truncated ? (
                      <Note tone="warning" title="Preview truncated">
                        The runner's preview cap cut the tail. Download the object for the full
                        bytes.
                      </Note>
                    ) : null}
                    {previewUrl() !== null ? (
                      <img
                        src={previewUrl() ?? ""}
                        alt={previewKey()}
                        class={stylex.attrs(styles.img).class}
                      />
                    ) : currentPreview.text === null || currentPreview.text === undefined ? (
                      <Blank text="Binary object — no text preview. Download to inspect." />
                    ) : (
                      <PreBlock text={currentPreview.text} label={`Preview ${previewKey()}`} />
                    )}
                  </Stack>
                )}
              </Pad>
            </Panel>
          </Section>
        )}
      </TwoPane>
      <Dialog
        open={uploadOpen()}
        onOpenChange={(next) => {
          if (!next) {
            closeUpload();
          }
        }}
      >
        <DialogBackdrop class={dialogBackdrop()} />
        <DialogContent class={dialogContent()}>
          <DialogTitle class={dialogTitle()}>Upload object</DialogTitle>
          <DialogDescription class={dialogDescription()}>
            Streams straight to the runner. Files past {bytes(R2_UPLOAD_CAP_BYTES)} are refused
            before they move.
          </DialogDescription>
          <Stack>
            <Field id="r2-file" labelText="File">
              <input
                id="r2-file"
                class={input()}
                type="file"
                onchange={(event) => onFileInput((event.target as HTMLInputElement).files)}
              />
            </Field>
            <Field id="r2-key" labelText="Object key">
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
            </Field>
            {uploadState._tag === "Failed" ? (
              <Note tone="destructive" title="Upload failed">
                {uploadState.error}
              </Note>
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
            {uploadState._tag === "Done" ? (
              <Note tone="success" title="Stored">
                {uploadState.key} · {bytes(uploadState.bytes)}
              </Note>
            ) : null}
          </Stack>
          <div class={dialogFooter()}>
            <button
              type="button"
              class={button({ variant: "outline" })}
              disabled={uploadState._tag === "Uploading"}
              onclick={closeUpload}
            >
              Close
            </button>
            {uploadState._tag === "Done" ? null : (
              <button
                type="button"
                class={button()}
                disabled={uploadState._tag === "Uploading" || pickedFile() === null}
                onclick={() => void sendUpload()}
              >
                {uploadState._tag === "Uploading"
                  ? "Uploading…"
                  : uploadState._tag === "Failed"
                    ? "Retry upload"
                    : "Upload"}
              </button>
            )}
          </div>
        </DialogContent>
      </Dialog>
      <ConfirmDialog
        open={confirmOpen}
        title="Delete objects?"
        description={confirmSummary}
        confirmLabel="Delete"
        busy={confirmState._tag === "Sending"}
        error={confirmState._tag === "Failed" ? confirmState.error : null}
        onConfirm={() => void sendDelete()}
        onClose={() => {
          if (confirmState._tag !== "Sending") {
            confirm.set(opsCancelled(confirmState));
          }
        }}
      />
    </Stack>
  );
}
