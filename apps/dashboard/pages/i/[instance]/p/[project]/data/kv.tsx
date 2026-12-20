// KV browser: namespace picker, prefix-filtered key list with cursor paging,
// and a value viewer (JSON pretty-print, text, hex dump) with truncation
// notice. Inline edit and confirmed delete need `project:data:write`.

import * as stylex from "@stylexjs/stylex";
import { badge } from "coatx/badge";
import { button } from "coatx/button";
import { input } from "coatx/input";
import { label } from "coatx/label";
import { nativeSelect } from "coatx/native-select";
import { textarea } from "coatx/textarea";
import { atom, watch } from "ilha";

import {
  deleteKvValue,
  getKvValue,
  kvAdvance,
  kvCanPrev,
  kvCurrentCursor,
  kvHasNext,
  kvPageNumber,
  kvResetPaging,
  kvRetreat,
  kvValueRender,
  listKvKeys,
  listKvNamespaces,
  putKvValue,
  type KvKey,
  type KvNamespace,
  type KvPaging,
  type KvRenderResult,
  type KvValue,
} from "../../../../../_data/api-data.ts";
import { hasScope, readSession } from "../../../../../_console/console.ts";
import { bytes } from "../../../../../_shared/runner/format.ts";
import {
  opsCancelled,
  opsConfirmed,
  opsDismissed,
  opsFailed,
  opsStarted,
  opsSucceeded,
  type OpsConfirm,
} from "../../../../../_project/machines.ts";
import { RunnerError } from "../../../../../_shared/runner/transport.ts";
import { useConsoleRoute } from "../../../../../_console/route.ts";
import {
  ConfirmDialog,
  FailureNote,
  failureOf,
  type Failure,
} from "../../../../../_shared/ui/feedback.tsx";
import {
  DataNav,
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
import { Blank, Muted, Panel, Section, LoadingRows, Note } from "../../../../../_shared/ui/ui.tsx";

const styles = stylex.create({
  namespaceBox: {
    display: "flex",
    flexDirection: "column",
    gap: "0.25rem",
    paddingBlock: "0.75rem",
    paddingInline: "0.75rem",
    borderBottomWidth: 1,
    borderBottomStyle: "solid",
    borderBottomColor: "var(--border)",
  },
  filterRow: {
    display: "flex",
    alignItems: "center",
    gap: "0.375rem",
    paddingBlock: "0.5rem",
    paddingInline: "0.75rem",
  },
  filterInput: {
    minWidth: 0,
    flexGrow: 1,
  },
  pager: {
    display: "flex",
    alignItems: "center",
    gap: "0.375rem",
    padding: "0.5rem 0.75rem",
    borderTopWidth: 1,
    borderTopStyle: "solid",
    borderTopColor: "var(--border)",
  },
  keyRow: {
    minWidth: 0,
  },
  editArea: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.8125rem",
    lineHeight: 1.5,
    minHeight: "14rem",
    width: "100%",
  },
  toolbarWrap: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    gap: "0.5rem",
  },
  valueMeta: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    gap: "0.5rem",
    fontSize: "0.8125rem",
  },
});

const KEY_PAGE_LIMIT = 100;

export default function KvPage() {
  const { instanceId, projectRef, runnerUrl } = useConsoleRoute();
  const namespaces = atom<KvNamespace[]>([]);
  const binding = atom("");
  const keys = atom<KvKey[]>([]);
  const nextCursor = atom<string | null | undefined>(null);
  const paging = atom<KvPaging>(kvResetPaging());
  const prefixDraft = atom("");
  const activePrefix = atom("");
  const selectedKey = atom<string | null>(null);
  const value = atom<KvValue | null>(null);
  const rendered = atom<KvRenderResult | null>(null);
  const valueKey = atom("");
  const valueLoading = atom(false);
  const editing = atom(false);
  const editText = atom("");
  const editError = atom<string | null>(null);
  const saving = atom(false);
  const confirm = atom<OpsConfirm>({ _tag: "Idle" });
  const pendingDeleteKey = atom<string | null>(null);
  const failure = atom<Failure | null>(null);
  const notice = atom<string | null>(null);
  const loadingNamespaces = atom(true);
  const loadingKeys = atom(false);
  const { targets, targetId, choose } = useDataTargets(runnerUrl, projectRef, (next) => {
    void loadNamespaces(next);
  });

  watch.once(() => {
    void loadNamespaces("");
  });

  const session = readSession();
  const canWrite = session !== null && hasScope("project:data:write");

  function targetFor(targetOverride?: string): string | undefined {
    const value = targetOverride ?? targetId();
    return value === "" ? undefined : value;
  }

  function clearValue(): void {
    value.set(null);
    rendered.set(null);
    valueKey.set("");
    selectedKey.set(null);
    editing.set(false);
    editText.set("");
    editError.set(null);
  }

  async function loadNamespaces(target: string): Promise<void> {
    loadingNamespaces.set(true);
    failure.set(null);
    notice.set(null);
    namespaces.set([]);
    binding.set("");
    keys.set([]);
    nextCursor.set(null);
    paging.set(kvResetPaging());
    prefixDraft.set("");
    activePrefix.set("");
    clearValue();
    const targetValue = targetFor(target);
    try {
      const next = await listKvNamespaces(runnerUrl, projectRef, targetValue);
      namespaces.set(next);
      if (next.length > 0) {
        const first = next[0]?.binding ?? "";
        binding.set(first);
        await loadKeys(first, "", kvResetPaging(), target);
      }
    } catch (error) {
      failure.set(failureOf(error));
    } finally {
      loadingNamespaces.set(false);
    }
  }

  async function loadKeys(
    bkt: string,
    prefixValue: string,
    nextPaging: KvPaging,
    targetOverride?: string,
  ): Promise<void> {
    if (bkt === "") {
      return;
    }
    loadingKeys.set(true);
    failure.set(null);
    try {
      const page = await listKvKeys(
        runnerUrl,
        projectRef,
        bkt,
        {
          cursor: kvCurrentCursor(nextPaging),
          limit: KEY_PAGE_LIMIT,
          prefix: prefixValue === "" ? undefined : prefixValue,
        },
        targetFor(targetOverride),
      );
      keys.set(page.keys);
      nextCursor.set(page.nextCursor ?? null);
      paging.set(nextPaging);
      activePrefix.set(prefixValue);
    } catch (error) {
      keys.set([]);
      nextCursor.set(null);
      failure.set(failureOf(error));
    } finally {
      loadingKeys.set(false);
    }
  }

  function searchPrefix(nextPrefix: string): void {
    const trimmed = nextPrefix.trim();
    prefixDraft.set(trimmed);
    clearValue();
    void loadKeys(binding(), trimmed, kvResetPaging());
  }

  function chooseNamespace(next: string): void {
    binding.set(next);
    prefixDraft.set("");
    activePrefix.set("");
    clearValue();
    notice.set(null);
    void loadKeys(next, "", kvResetPaging());
  }

  async function selectKey(key: string): Promise<void> {
    selectedKey.set(key);
    valueKey.set(key);
    value.set(null);
    rendered.set(null);
    valueLoading.set(true);
    editing.set(false);
    editText.set("");
    editError.set(null);
    failure.set(null);
    try {
      const next = await getKvValue(runnerUrl, projectRef, binding(), key, targetFor());
      if (valueKey() !== key) {
        return;
      }
      value.set(next);
      rendered.set(
        kvValueRender({
          contentType: next.contentType,
          bytes: next.bytes,
          truncated: next.truncated,
        }),
      );
    } catch (error) {
      if (valueKey() === key) {
        failure.set(failureOf(error));
      }
    } finally {
      if (valueKey() === key) {
        valueLoading.set(false);
      }
    }
  }

  function startEdit(): void {
    const current = rendered();
    if (current === null || current.mode === "binary") {
      return;
    }
    editText.set(current.display);
    editError.set(null);
    editing.set(true);
  }

  async function saveEdit(): Promise<void> {
    const key = valueKey();
    if (key === "" || saving()) {
      return;
    }
    saving.set(true);
    editError.set(null);
    try {
      const original = value();
      const contentType =
        original !== null && original.contentType !== ""
          ? original.contentType
          : "text/plain; charset=utf-8";
      await putKvValue(runnerUrl, projectRef, binding(), key, editText(), targetFor(), contentType);
      editing.set(false);
      notice.set(`Saved ${key}.`);
      await selectKey(key);
    } catch (error) {
      editError.set(
        error instanceof RunnerError ? `${error.code}: ${error.message}` : String(error),
      );
    } finally {
      saving.set(false);
    }
  }

  function reviewDelete(key: string): void {
    pendingDeleteKey.set(key);
    confirm.set(opsStarted("kv.delete", `Delete key ${key} from ${binding()}?`));
  }

  async function sendDelete(): Promise<void> {
    const key = pendingDeleteKey();
    const state = opsConfirmed(confirm());
    confirm.set(state);
    if (state._tag !== "Sending" || key === null) {
      return;
    }
    try {
      await deleteKvValue(runnerUrl, projectRef, binding(), key, targetFor());
      confirm.set(opsDismissed(opsSucceeded(state)));
      pendingDeleteKey.set(null);
      notice.set(`Deleted ${key}.`);
      const nextPaging = keys().length <= 1 && kvCanPrev(paging()) ? kvRetreat(paging()) : paging();
      clearValue();
      await loadKeys(binding(), activePrefix(), nextPaging);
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
  const confirmState = confirm();
  const confirmOpen =
    confirmState._tag === "Confirming" ||
    confirmState._tag === "Sending" ||
    confirmState._tag === "Failed";
  const confirmSummary =
    confirmState._tag === "Idle" || confirmState._tag === "Done" ? "" : confirmState.summary;
  const currentRendered = rendered();
  const currentValue = value();
  return (
    <Stack>
      <DataNav instanceId={instanceId} projectRef={projectRef} active="kv" />
      <Toolbar>
        <TargetSelect targets={targets()} value={targetId()} onChange={choose} />
        {canWrite ? null : <Muted>Read-only grant: edit and delete are hidden.</Muted>}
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
          <Section title="Keys" aside={<Muted>{keys().length}</Muted>}>
            <Panel>
              {loadingNamespaces() && namespaces().length === 0 ? (
                <Pad>
                  <LoadingRows count={2} />
                </Pad>
              ) : namespaces().length === 0 ? (
                <Pad>
                  <Blank text="No KV namespaces are bound in this target." cli="void deploy" />
                </Pad>
              ) : (
                <div>
                  <div class={stylex.attrs(styles.namespaceBox).class}>
                    <label class={label()} for="kv-binding">
                      Namespace
                    </label>
                    <select
                      id="kv-binding"
                      class={nativeSelect()}
                      value={binding()}
                      onchange={(event) =>
                        chooseNamespace((event.target as HTMLSelectElement).value)
                      }
                    >
                      {namespaces().map((namespace) => (
                        <option key={`kv-ns:${namespace.binding}`} value={namespace.binding}>
                          {namespace.binding}
                        </option>
                      ))}
                    </select>
                    <MonoHint>
                      {namespaces().find((namespace) => namespace.binding === binding())
                        ?.namespaceId ?? ""}
                    </MonoHint>
                  </div>
                  <div class={stylex.attrs(styles.filterRow).class}>
                    <input
                      id="kv-prefix"
                      class={`${input()} ${stylex.attrs(styles.filterInput).class}`}
                      type="text"
                      placeholder="prefix"
                      aria-label="Key prefix"
                      autocomplete="off"
                      spellcheck={false}
                      value={prefixDraft()}
                      oninput={(event) => prefixDraft.set((event.target as HTMLInputElement).value)}
                      onkeydown={(event) => {
                        if (event.key === "Enter") {
                          event.preventDefault();
                          searchPrefix(prefixDraft());
                        }
                      }}
                    />
                    <button
                      type="button"
                      class={button({ variant: "outline", size: "sm" })}
                      disabled={loadingKeys()}
                      onclick={() => searchPrefix(prefixDraft())}
                    >
                      Search
                    </button>
                    {activePrefix() === "" ? null : (
                      <button
                        type="button"
                        class={button({ variant: "ghost", size: "sm" })}
                        disabled={loadingKeys()}
                        onclick={() => searchPrefix("")}
                      >
                        Clear
                      </button>
                    )}
                  </div>
                  {loadingKeys() && keys().length === 0 ? (
                    <Pad>
                      <LoadingRows count={3} />
                    </Pad>
                  ) : keys().length === 0 ? (
                    <Pad>
                      <Blank
                        text={
                          activePrefix() === ""
                            ? "No keys in this namespace."
                            : "No keys match this prefix."
                        }
                        cli={`cello kv put ${binding()} <key> <value>`}
                      />
                    </Pad>
                  ) : (
                    <PaneList>
                      {keys().map((key) => (
                        <PaneButton
                          key={`kv-key:${key.name}`}
                          selected={selectedKey() === key.name}
                          title={key.name}
                          onClick={() => void selectKey(key.name)}
                        >
                          <span class={stylex.attrs(styles.keyRow).class}>
                            <MonoText wrap>{key.name}</MonoText>
                          </span>
                        </PaneButton>
                      ))}
                    </PaneList>
                  )}
                  <div class={stylex.attrs(styles.pager).class}>
                    <button
                      type="button"
                      class={button({ variant: "outline", size: "sm" })}
                      disabled={loadingKeys() || !kvCanPrev(paging())}
                      onclick={() => void loadKeys(binding(), activePrefix(), kvRetreat(paging()))}
                    >
                      Previous
                    </button>
                    <button
                      type="button"
                      class={button({ variant: "outline", size: "sm" })}
                      disabled={loadingKeys() || !kvHasNext(nextCursor())}
                      onclick={() =>
                        void loadKeys(binding(), activePrefix(), kvAdvance(paging(), nextCursor()))
                      }
                    >
                      Next
                    </button>
                    <Muted>Page {kvPageNumber(paging())}</Muted>
                  </div>
                </div>
              )}
            </Panel>
          </Section>
        }
      >
        <Section
          title={valueKey() === "" ? "Value" : valueKey()}
          aside={
            valueLoading() ? (
              <Muted>Loading…</Muted>
            ) : currentRendered === null ? undefined : (
              <Muted>
                {bytes(currentRendered.size)}
                {currentRendered.contentType === "" ? "" : ` · ${currentRendered.contentType}`}
              </Muted>
            )
          }
        >
          <Panel>
            {valueKey() === "" ? (
              <Pad>
                <Muted>Select a key to view its value.</Muted>
              </Pad>
            ) : valueLoading() && currentRendered === null ? (
              <Pad>
                <LoadingRows count={3} />
              </Pad>
            ) : currentRendered === null || currentValue === null ? (
              <Pad>
                <Muted>Value unavailable.</Muted>
              </Pad>
            ) : (
              <Pad>
                <Stack>
                  <div class={stylex.attrs(styles.toolbarWrap).class}>
                    <span class={stylex.attrs(styles.valueMeta).class}>
                      <span class={badge({ variant: "outline" })}>
                        {currentRendered.mode === "json"
                          ? "JSON"
                          : currentRendered.mode === "text"
                            ? "Text"
                            : "Binary"}
                      </span>
                      {currentRendered.mode === "json" ? <Muted>Pretty-printed</Muted> : null}
                    </span>
                    {!canWrite ? null : (
                      <Toolbar>
                        {currentRendered.mode === "binary" ||
                        editing() ||
                        currentValue.truncated ? null : (
                          <button
                            type="button"
                            class={button({ variant: "outline", size: "sm" })}
                            onclick={startEdit}
                          >
                            Edit
                          </button>
                        )}
                        {editing() ? null : (
                          <button
                            type="button"
                            class={button({ variant: "outline", size: "sm" })}
                            onclick={() => reviewDelete(valueKey())}
                          >
                            Delete
                          </button>
                        )}
                      </Toolbar>
                    )}
                    {canWrite && currentRendered.mode === "binary" ? (
                      <Muted>Binary values are read-only in the console.</Muted>
                    ) : null}
                    {canWrite && currentRendered.mode !== "binary" && currentValue.truncated ? (
                      <Muted>Truncated values are read-only in the console.</Muted>
                    ) : null}
                  </div>
                  {currentValue.truncated ? (
                    <Note tone="warning" title="Value truncated">
                      The runner's 1 MiB cap cut the value. Editing here would overwrite only the
                      fetched prefix.
                    </Note>
                  ) : null}
                  {editing() ? (
                    <Stack>
                      <label class={label()} for="kv-edit">
                        Value
                      </label>
                      <textarea
                        id="kv-edit"
                        class={`${textarea()} ${stylex.attrs(styles.editArea).class}`}
                        autocomplete="off"
                        spellcheck={false}
                        value={editText()}
                        oninput={(event) =>
                          editText.set((event.target as HTMLTextAreaElement).value)
                        }
                      />
                      {editError() === null ? null : (
                        <Note tone="destructive" title="Save failed">
                          {editError()}
                        </Note>
                      )}
                      <Toolbar>
                        <button
                          type="button"
                          class={button({ size: "sm" })}
                          disabled={saving()}
                          onclick={() => void saveEdit()}
                        >
                          {saving() ? "Saving…" : "Save"}
                        </button>
                        <button
                          type="button"
                          class={button({ variant: "outline", size: "sm" })}
                          disabled={saving()}
                          onclick={() => {
                            editing.set(false);
                            editError.set(null);
                          }}
                        >
                          Cancel
                        </button>
                      </Toolbar>
                    </Stack>
                  ) : currentRendered.display === "" ? (
                    <Blank text="Empty value." />
                  ) : (
                    <PreBlock
                      text={currentRendered.display}
                      label={`Value ${valueKey()}`}
                      fixed={currentRendered.mode === "binary"}
                    />
                  )}
                </Stack>
              </Pad>
            )}
          </Panel>
        </Section>
      </TwoPane>
      <ConfirmDialog
        open={confirmOpen}
        title="Delete key?"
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
