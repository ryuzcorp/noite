// Project environment variables: masked secrets, plaintext variables with an
// explicit reveal, per-target scope (production or a preview target), inline
// add/edit, confirm-guarded delete, and a bulk `.env` paste importer.

import { Switch, SwitchThumb } from "@ilha/ui-sdk/switch";
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { input } from "coatx/input";
import { nativeSelect } from "coatx/native-select";
import { switchRoot, switchThumb } from "coatx/switch";
import {
  table,
  tableBody,
  tableCell,
  tableContainer,
  tableHead,
  tableHeader,
  tableRow,
} from "coatx/table";
import { textarea } from "coatx/textarea";
import { atom, watch } from "ilha";

import { ENV_NAME, parseDotenv } from "../../../../_project/model.ts";

import {
  Actions,
  Field,
  FieldBox,
  FormGrid,
  MutedText,
  Pad,
  Stack,
  TightStack,
} from "../../../../_project/config-ui.tsx";
import { ConfirmDialog, ErrorText, ModalDialog } from "../../../../_shared/ui/feedback.tsx";
import {
  Blank,
  Mono,
  Panel,
  Section,
  TableActionsHead,
  LoadingRows,
  NeedsScope,
  Note,
} from "../../../../_shared/ui/ui.tsx";
import type { EnvVarView, TargetSummary } from "../../../../_shared/runner/api.ts";
import { hasScope, readSession } from "../../../../_console/console.ts";
import { absoluteTime, refLabel, timeAgo } from "../../../../_shared/runner/format.ts";
import { useConsoleRoute } from "../../../../_console/route.ts";
import { deleteEnv, listEnv } from "../../../../_project/client.ts";
import { listTargets } from "../../../../_observability/client.ts";
import { RunnerError } from "../../../../_shared/runner/transport.ts";
import { setProjectEnv } from "../../../../_project/api-config.ts";

const styles = stylex.create({
  scopeSelect: {
    width: "auto",
    minWidth: "10rem",
  },
  importGrid: {
    display: "grid",
    gap: "0.75rem",
    gridTemplateColumns: "repeat(auto-fit, minmax(12rem, 1fr))",
    alignItems: "end",
  },
  importPreview: {
    maxHeight: "16rem",
    overflowY: "auto",
  },
  switchRow: {
    display: "flex",
    alignItems: "center",
    gap: "0.5rem",
    minHeight: "2.25rem",
  },
  valueCell: {
    display: "flex",
    alignItems: "center",
    gap: "0.5rem",
    minWidth: 0,
  },
});

interface Failure {
  status: number;
  code: string;
  message: string;
}

function failureOf(error: unknown): Failure {
  return error instanceof RunnerError
    ? { code: error.code, message: error.message, status: error.status }
    : { code: "error", message: String(error), status: 0 };
}

function targetOptions(targets: TargetSummary[]): Array<{ id: string; label: string }> {
  const options = [{ id: "", label: "Production" }];
  for (const target of targets) {
    if (target.kind === "production") {
      continue;
    }
    options.push({ id: target.id, label: `Preview ${refLabel(target.sourceRef)}` });
  }
  return options;
}

function scopeLabel(targets: TargetSummary[], targetId: string): string {
  if (targetId === "") {
    return "Production";
  }
  const known = targets.find((target) => target.id === targetId);
  if (known === undefined) {
    return "Preview";
  }
  return known.kind === "production" ? "Production" : `Preview ${refLabel(known.sourceRef)}`;
}

export default function EnvPage() {
  const route = useConsoleRoute();
  const runnerUrl = route.runnerUrl;
  const projectRef = route.projectRef;
  const session = readSession();
  const canMutate = session !== null && hasScope("project:deploy");

  const loading = atom(true);
  const working = atom(false);
  const loadFailure = atom<Failure | null>(null);
  const actionFailure = atom<Failure | null>(null);
  const actionNotice = atom<string | null>(null);
  const rows = atom<EnvVarView[]>([]);
  const targets = atom<TargetSummary[]>([]);
  const targetId = atom("");
  const revealed = atom<Record<string, true>>({});
  const editingName = atom<string | null>(null);
  const formName = atom("");
  const formValue = atom("");
  const formSecret = atom(false);
  const formTarget = atom("");
  const deleteName = atom<string | null>(null);
  const deleteTarget = atom<string | undefined>(undefined);
  const deleteBusy = atom(false);
  const deleteFailure = atom<Failure | null>(null);
  const importOpen = atom(false);
  const importText = atom("");
  const importSecret = atom(true);
  const importTarget = atom("");
  const importBusy = atom(false);
  const importFailure = atom<string | null>(null);

  watch.once(() => {
    if (typeof window === "undefined") {
      return;
    }
    void loadInitial();
  });

  async function loadInitial(): Promise<void> {
    loading.set(true);
    loadFailure.set(null);
    try {
      const [vars, list] = await Promise.all([
        listEnv(runnerUrl, projectRef),
        listTargets(runnerUrl, projectRef).catch(() => [] as TargetSummary[]),
      ]);
      rows.set(vars);
      targets.set(list);
    } catch (error) {
      loadFailure.set(failureOf(error));
    } finally {
      loading.set(false);
    }
  }

  async function refreshRows(): Promise<void> {
    loadFailure.set(null);
    try {
      const vars = await listEnv(runnerUrl, projectRef, targetId() === "" ? undefined : targetId());
      rows.set(vars);
    } catch (error) {
      loadFailure.set(failureOf(error));
    }
  }

  function chooseTarget(next: string): void {
    targetId.set(next);
    formTarget.set(next);
    editingName.set(null);
    formName.set("");
    formValue.set("");
    formSecret.set(false);
    revealed.set({});
    actionFailure.set(null);
    actionNotice.set(null);
    working.set(true);
    void refreshRows().finally(() => working.set(false));
  }

  function toggleReveal(name: string): void {
    revealed.update((current) => {
      const next = { ...current };
      if (next[name] === true) {
        delete next[name];
      } else {
        next[name] = true;
      }
      return next;
    });
  }

  function beginEdit(row: EnvVarView): void {
    editingName.set(row.name);
    formName.set(row.name);
    formValue.set(row.secret ? "" : row.value);
    formSecret.set(row.secret);
    formTarget.set(targetId());
    actionFailure.set(null);
    actionNotice.set(null);
  }

  function cancelEdit(): void {
    editingName.set(null);
    formName.set("");
    formValue.set("");
    formSecret.set(false);
    formTarget.set(targetId());
    actionFailure.set(null);
  }

  async function saveVariable(): Promise<void> {
    actionFailure.set(null);
    actionNotice.set(null);
    const name = editingName() ?? formName().trim();
    if (name === "") {
      actionFailure.set({ code: "input", message: "Enter a variable name.", status: 0 });
      return;
    }
    if (!ENV_NAME.test(name)) {
      actionFailure.set({
        code: "input",
        message: "Names start with a letter or _ and use letters, numbers, and _.",
        status: 0,
      });
      return;
    }
    working.set(true);
    const target = formTarget();
    try {
      await setProjectEnv(
        runnerUrl,
        projectRef,
        { name, secret: formSecret(), value: formValue() },
        target === "" ? undefined : target,
      );
      actionNotice.set(editingName() === null ? `Saved ${name}.` : `Updated ${name}.`);
      editingName.set(null);
      formName.set("");
      formValue.set("");
      formSecret.set(false);
      if (target !== targetId()) {
        targetId.set(target);
        revealed.set({});
      }
      await refreshRows();
    } catch (error) {
      actionFailure.set(failureOf(error));
    } finally {
      working.set(false);
    }
  }

  function askDelete(name: string): void {
    deleteName.set(name);
    deleteTarget.set(targetId() === "" ? undefined : targetId());
    deleteFailure.set(null);
  }

  async function confirmDelete(): Promise<void> {
    const name = deleteName();
    if (name === null) {
      return;
    }
    deleteBusy.set(true);
    deleteFailure.set(null);
    try {
      await deleteEnv(runnerUrl, projectRef, name, deleteTarget());
      deleteName.set(null);
      if (editingName() === name) {
        cancelEdit();
      }
      await refreshRows();
      actionNotice.set(`Deleted ${name}.`);
    } catch (error) {
      deleteFailure.set(failureOf(error));
    } finally {
      deleteBusy.set(false);
    }
  }

  function openImport(): void {
    importText.set("");
    importFailure.set(null);
    importSecret.set(true);
    importTarget.set(targetId());
    importOpen.set(true);
  }

  async function applyImport(): Promise<void> {
    const parsed = parseDotenv(importText());
    if (parsed.entries.length === 0) {
      importFailure.set("No KEY=VALUE entries to import.");
      return;
    }
    importBusy.set(true);
    importFailure.set(null);
    const failures: string[] = [];
    const target = importTarget();
    for (const entry of parsed.entries) {
      try {
        await setProjectEnv(
          runnerUrl,
          projectRef,
          { name: entry.name, secret: importSecret(), value: entry.value },
          target === "" ? undefined : target,
        );
      } catch (error) {
        const failure = failureOf(error);
        failures.push(
          `${entry.name}: ${failure.code === "error" ? failure.message : `${failure.code}: ${failure.message}`}`,
        );
      }
    }
    if (failures.length > 0) {
      importFailure.set(`Some variables failed: ${failures.join("; ")}`);
      importBusy.set(false);
      await refreshRows();
      return;
    }
    importOpen.set(false);
    importText.set("");
    actionNotice.set(
      `Imported ${parsed.entries.length} variable${parsed.entries.length === 1 ? "" : "s"} into ${scopeLabel(targets(), target)}.`,
    );
    if (target !== targetId()) {
      targetId.set(target);
      formTarget.set(target);
      revealed.set({});
    }
    await refreshRows();
    importBusy.set(false);
  }

  const parsedImport = parseDotenv(importText());
  const scopes = targetOptions(targets());
  const loadedScope = scopeLabel(targets(), targetId());
  const failureSnapshot = loadFailure();
  const actionFailureSnapshot = actionFailure();
  const editing = editingName();
  const deleting = deleteName();

  return (
    <Stack>
      <Section
        title="Variables"
        aside={
          <Actions>
            <select
              class={`${nativeSelect()} ${stylex.attrs(styles.scopeSelect).class}`}
              aria-label="Environment scope"
              value={targetId()}
              onchange={(event) => chooseTarget((event.target as HTMLSelectElement).value)}
            >
              {scopes.map((option) => (
                <option key={option.id} value={option.id}>
                  {option.label}
                </option>
              ))}
            </select>
            {canMutate ? (
              <button type="button" class={button({ variant: "outline" })} onclick={openImport}>
                Paste .env
              </button>
            ) : null}
          </Actions>
        }
      >
        {actionNotice() === null ? null : (
          <Note tone="success" title="Saved">
            {actionNotice()}
          </Note>
        )}
        {actionFailureSnapshot === null ? null : (
          <NeedsScope
            status={actionFailureSnapshot.status}
            code={actionFailureSnapshot.code}
            message={actionFailureSnapshot.message}
            scope="project:deploy"
          />
        )}
        {failureSnapshot !== null ? (
          <NeedsScope
            status={failureSnapshot.status}
            code={failureSnapshot.code}
            message={failureSnapshot.message}
            scope="project:read"
          />
        ) : loading() ? (
          <LoadingRows count={4} />
        ) : (
          <Panel>
            {rows().length === 0 ? (
              <Blank
                text={`No variables in ${loadedScope.toLowerCase()}.`}
                cli="void secret put NAME"
              />
            ) : (
              <div class={tableContainer()}>
                <table class={table()}>
                  <thead class={tableHeader()}>
                    <tr class={tableRow()}>
                      <th class={tableHead()}>Name</th>
                      <th class={tableHead()}>Value</th>
                      <th class={tableHead()}>Scope</th>
                      <th class={tableHead()}>Updated</th>
                      {canMutate ? <TableActionsHead /> : null}
                    </tr>
                  </thead>
                  <tbody class={tableBody()}>
                    {rows().map((row) => {
                      const shown = revealed()[row.name] === true;
                      return (
                        <tr key={row.name} class={tableRow()}>
                          <td class={tableCell()}>
                            <Mono>{row.name}</Mono>
                          </td>
                          <td class={tableCell()}>
                            <div class={stylex.attrs(styles.valueCell).class}>
                              {row.secret ? (
                                <Mono title="Secret values are write-only">••••••••</Mono>
                              ) : shown ? (
                                <Mono title={row.value}>
                                  {row.value === "" ? "(empty)" : row.value}
                                </Mono>
                              ) : (
                                <>
                                  <Mono>••••••</Mono>
                                  <button
                                    type="button"
                                    class={button({ variant: "ghost", size: "xs" })}
                                    onclick={() => toggleReveal(row.name)}
                                  >
                                    Reveal
                                  </button>
                                </>
                              )}
                              {!row.secret && shown ? (
                                <button
                                  type="button"
                                  class={button({ variant: "ghost", size: "xs" })}
                                  onclick={() => toggleReveal(row.name)}
                                >
                                  Hide
                                </button>
                              ) : null}
                              {row.secret ? (
                                <span class={stylex.attrs(styles.switchRow).class}>
                                  <Mono>Secret</Mono>
                                </span>
                              ) : null}
                            </div>
                          </td>
                          <td class={tableCell()}>{loadedScope}</td>
                          <td class={tableCell()} title={absoluteTime(row.updatedAt)}>
                            {timeAgo(row.updatedAt)}
                          </td>
                          {canMutate ? (
                            <td class={tableCell()}>
                              <Actions>
                                <button
                                  type="button"
                                  class={button({ variant: "ghost", size: "sm" })}
                                  onclick={() => beginEdit(row)}
                                >
                                  Edit
                                </button>
                                <button
                                  type="button"
                                  class={button({ variant: "ghost", size: "sm" })}
                                  onclick={() => askDelete(row.name)}
                                >
                                  Delete
                                </button>
                              </Actions>
                            </td>
                          ) : null}
                        </tr>
                      );
                    })}
                  </tbody>
                </table>
              </div>
            )}
          </Panel>
        )}
        {canMutate ? (
          <Panel>
            <Pad>
              <TightStack>
                <FormGrid>
                  <Field label={editing === null ? "Name" : `Editing ${editing}`}>
                    <input
                      class={input()}
                      type="text"
                      placeholder="API_KEY"
                      autocomplete="off"
                      spellcheck={false}
                      disabled={editing !== null}
                      value={formName()}
                      oninput={(event) => formName.set((event.target as HTMLInputElement).value)}
                    />
                  </Field>
                  <Field label={editing === null ? "Value" : "New value"}>
                    <input
                      class={input()}
                      type={formSecret() ? "password" : "text"}
                      placeholder={editing === null ? "value" : "value (never shown after save)"}
                      autocomplete="off"
                      spellcheck={false}
                      value={formValue()}
                      oninput={(event) => formValue.set((event.target as HTMLInputElement).value)}
                    />
                  </Field>
                  <Field label="Target">
                    <select
                      class={nativeSelect()}
                      value={formTarget()}
                      onchange={(event) =>
                        formTarget.set((event.target as HTMLSelectElement).value)
                      }
                    >
                      {scopes.map((option) => (
                        <option key={option.id} value={option.id}>
                          {option.label}
                        </option>
                      ))}
                    </select>
                  </Field>
                  <FieldBox label="Secret">
                    <div class={stylex.attrs(styles.switchRow).class}>
                      <Switch
                        checked={formSecret()}
                        disabled={working()}
                        onCheckedChange={(next) => formSecret.set(next)}
                        class={(state) => switchRoot({ checked: state.checked })}
                      >
                        <SwitchThumb class={(state) => switchThumb({ checked: state.checked })} />
                      </Switch>
                      <MutedText>{formSecret() ? "Sealed value" : "Plaintext value"}</MutedText>
                    </div>
                  </FieldBox>
                </FormGrid>
                <Actions>
                  <button
                    type="button"
                    class={button()}
                    disabled={working()}
                    onclick={() => void saveVariable()}
                  >
                    {working() ? "Working…" : editing === null ? "Add variable" : "Update variable"}
                  </button>
                  {editing === null ? null : (
                    <button
                      type="button"
                      class={button({ variant: "outline" })}
                      disabled={working()}
                      onclick={cancelEdit}
                    >
                      Cancel edit
                    </button>
                  )}
                </Actions>
                <MutedText>
                  Values are write-only after save. Preview targets start with their own empty rows.
                </MutedText>
              </TightStack>
            </Pad>
          </Panel>
        ) : (
          <Note title="Read-only">
            This grant has no `project:deploy` scope, so variable changes hide.
          </Note>
        )}
      </Section>

      <ConfirmDialog
        open={deleting !== null}
        title={deleting === null ? "Delete variable" : `Delete ${deleting}`}
        description={`This removes the variable from ${scopeLabel(targets(), deleteTarget() ?? "")}.`}
        confirmLabel="Delete"
        destructive
        busy={deleteBusy()}
        onConfirm={() => void confirmDelete()}
        onClose={() => {
          if (!deleteBusy()) {
            deleteName.set(null);
            deleteFailure.set(null);
          }
        }}
      >
        {deleteFailure() === null ? null : (
          <NeedsScope
            status={deleteFailure()?.status ?? 0}
            code={deleteFailure()?.code ?? "error"}
            message={deleteFailure()?.message ?? ""}
            scope="project:deploy"
          />
        )}
      </ConfirmDialog>

      <ModalDialog
        open={importOpen()}
        title="Paste .env"
        description="Parses KEY=VALUE lines and writes every entry to the selected target."
        size="lg"
        dismissible={!importBusy()}
        onClose={() => {
          if (!importBusy()) {
            importOpen.set(false);
          }
        }}
      >
        <TightStack>
          <textarea
            class={textarea()}
            rows={8}
            placeholder={"API_KEY=secret\nMODE=production\n# comments are skipped"}
            spellcheck={false}
            value={importText()}
            oninput={(event) => importText.set((event.target as HTMLTextAreaElement).value)}
          />
          <div class={stylex.attrs(styles.importGrid).class}>
            <Field label="Target">
              <select
                class={nativeSelect()}
                value={importTarget()}
                onchange={(event) => importTarget.set((event.target as HTMLSelectElement).value)}
              >
                {scopes.map((option) => (
                  <option key={option.id} value={option.id}>
                    {option.label}
                  </option>
                ))}
              </select>
            </Field>
            <FieldBox label="Store as secrets">
              <div class={stylex.attrs(styles.switchRow).class}>
                <Switch
                  checked={importSecret()}
                  disabled={importBusy()}
                  onCheckedChange={(next) => importSecret.set(next)}
                  class={(state) => switchRoot({ checked: state.checked })}
                >
                  <SwitchThumb class={(state) => switchThumb({ checked: state.checked })} />
                </Switch>
                <MutedText>{importSecret() ? "Sealed values" : "Plaintext values"}</MutedText>
              </div>
            </FieldBox>
          </div>
          {parsedImport.errors.length > 0 ? (
            <Note
              tone="destructive"
              title={`${parsedImport.errors.length} line${parsedImport.errors.length === 1 ? "" : "s"} skipped`}
            >
              {parsedImport.errors.map((error) => `Line ${error.line}: ${error.message}`).join(" ")}
            </Note>
          ) : null}
          {parsedImport.duplicates.length > 0 ? (
            <MutedText>
              Duplicate keys use the last value: {parsedImport.duplicates.join(", ")}.
            </MutedText>
          ) : null}
          {parsedImport.entries.length > 0 ? (
            <div class={stylex.attrs(styles.importPreview).class}>
              <div class={tableContainer()}>
                <table class={table()}>
                  <thead class={tableHeader()}>
                    <tr class={tableRow()}>
                      <th class={tableHead()}>Name</th>
                      <th class={tableHead()}>Value</th>
                    </tr>
                  </thead>
                  <tbody class={tableBody()}>
                    {parsedImport.entries.map((entry) => (
                      <tr key={`${entry.line}:${entry.name}`} class={tableRow()}>
                        <td class={tableCell()}>
                          <Mono>{entry.name}</Mono>
                        </td>
                        <td class={tableCell()}>
                          <Mono title={entry.value}>
                            {entry.value === "" ? "(empty)" : entry.value}
                          </Mono>
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            </div>
          ) : (
            <MutedText>No entries parsed yet.</MutedText>
          )}
          {importFailure() === null ? null : <ErrorText>{importFailure()}</ErrorText>}
          <Actions>
            <button
              type="button"
              class={button()}
              disabled={importBusy() || parsedImport.entries.length === 0}
              onclick={() => void applyImport()}
            >
              {importBusy()
                ? "Importing…"
                : `Import ${parsedImport.entries.length} variable${parsedImport.entries.length === 1 ? "" : "s"}`}
            </button>
            <button
              type="button"
              class={button({ variant: "outline" })}
              disabled={importBusy()}
              onclick={() => importOpen.set(false)}
            >
              Cancel
            </button>
          </Actions>
        </TightStack>
      </ModalDialog>
    </Stack>
  );
}
