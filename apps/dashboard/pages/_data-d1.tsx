// D1 data view: database/table browser, paginated rows with NULL-aware
// value rendering, curated insert/update/delete behind confirm machines,
// and the raw query console. Reads need `project:data:read`; every
// mutation — including every raw query — needs `project:data:write`.

import * as stylex from "@stylexjs/stylex";
import { badge } from "coatx/badge";
import { button } from "coatx/button";
import { card, cardContent, cardDescription, cardHeader, cardTitle } from "coatx/card";
import { input } from "coatx/input";
import { label } from "coatx/label";
import { nativeSelect } from "coatx/native-select";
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

import {
  rowEditCancelled,
  rowEditConfirmed,
  rowEditDismissed,
  rowEditFailed,
  rowEditStarted,
  rowEditSucceeded,
  opsCancelled,
  opsConfirmed,
  opsDismissed,
  opsFailed,
  opsStarted,
  opsSucceeded,
  type OpsConfirm,
  type RowEdit,
} from "./_lib/machines.ts";
import {
  formatCell,
  insertDrafts,
  insertValues,
  isBlobText,
  rowKey,
  type FieldDraft,
} from "./_lib/data.ts";
import {
  d1DeleteRows,
  d1Query,
  d1Write,
  listDatabases,
  listTables,
  RunnerError,
  tableRows,
  tableSchema,
} from "./_lib/runner.ts";
import { hasScope } from "./_lib/session.ts";
import type { D1Column, D1Rows, D1TableInfo, D1TableSchema, RawQueryResult } from "./_lib/api.ts";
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
  subtle: {
    color: "var(--muted-foreground, #6b7280)",
    fontSize: "0.8125rem",
  },
  nullCell: {
    fontFamily: "ui-monospace, monospace",
    fontSize: "0.75rem",
  },
  preview: {
    fontFamily: "ui-monospace, monospace",
    fontSize: "0.8125rem",
    whiteSpace: "pre-wrap",
    wordBreak: "break-word",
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

type Draft = FieldDraft;

const PAGE_SIZE = 25;

function emptyDrafts(
  columns: readonly D1Column[],
  row?: Record<string, string | null>,
): Record<string, Draft> {
  if (row === undefined) {
    // Fresh insert: shared defaults — every field starts editable and
    // untouched, so untouched fields (including the autoincrement PK)
    // are omitted and DDL defaults apply. NULL stays opt-in via the
    // toggle. Starting NULL would disable every input until toggled.
    return insertDrafts(columns);
  }
  const drafts: Record<string, Draft> = {};
  for (const column of columns) {
    const cell = row[column.name] ?? null;
    drafts[column.name] =
      cell === null
        ? { isNull: true, text: "", touched: false }
        : { isNull: false, text: cell, touched: false };
  }
  return drafts;
}

export function D1Panel({
  runnerUrl,
  projectId,
  targetId,
}: {
  runnerUrl: string;
  projectId: string;
  targetId?: string;
}) {
  const databases = atom<string[]>([]);
  const database = atom("");
  const tables = atom<D1TableInfo[]>([]);
  const tableName = atom("");
  const schema = atom<D1TableSchema | null>(null);
  const rows = atom<D1Rows | null>(null);
  const page = atom(0);
  const search = atom("");
  const sortColumn = atom("");
  const sortDesc = atom(false);
  const sql = atom("");
  const maxRows = atom("100");
  const queryResult = atom<RawQueryResult | null>(null);
  const drafts = atom<Record<string, Draft>>({});
  const editOriginal = atom<Record<string, string | null> | null>(null);
  const edit = atom<RowEdit>({ _tag: "Idle" });
  const confirm = atom<OpsConfirm>({ _tag: "Idle" });
  const pendingKey = atom<Record<string, string | null> | null>(null);
  const failure = atom<Failure | null>(null);
  const working = atom(false);
  // Set on the first successful list: an empty target then renders an
  // explicit empty state instead of the pristine Load button again.
  const loaded = atom(false);
  watch.once(() => {
    void loadDatabases();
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

  async function loadDatabases(): Promise<void> {
    working.set(true);
    failure.set(null);
    try {
      const next = await listDatabases(runnerUrl, projectId, targetId);
      databases.set(next.databases);
      loaded.set(true);
      if (next.databases.length === 1 && database() === "") {
        database.set(next.databases[0] ?? "");
        await loadTables();
      }
    } catch (error) {
      fail("project:data:read", error);
    } finally {
      working.set(false);
    }
  }

  async function loadTables(): Promise<void> {
    const db = database().trim();
    if (db === "") {
      failure.set({
        code: "input",
        message: "Pick a database.",
        scope: "project:data:read",
        status: 0,
      });
      return;
    }
    working.set(true);
    failure.set(null);
    try {
      const next = await listTables(runnerUrl, projectId, db, targetId);
      tables.set(next.tables);
      rows.set(null);
      schema.set(null);
    } catch (error) {
      fail("project:data:read", error);
    } finally {
      working.set(false);
    }
  }

  async function loadRows(nextPage: number): Promise<void> {
    const db = database().trim();
    const tbl = tableName().trim();
    if (db === "" || tbl === "") {
      return;
    }
    working.set(true);
    failure.set(null);
    try {
      const [nextSchema, nextRows] = await Promise.all([
        tableSchema(runnerUrl, projectId, db, tbl, targetId),
        tableRows(
          runnerUrl,
          projectId,
          db,
          tbl,
          {
            page: nextPage,
            pageSize: PAGE_SIZE,
            search: search().trim() === "" ? undefined : search().trim(),
            sort:
              sortColumn().trim() === ""
                ? undefined
                : { column: sortColumn().trim(), desc: sortDesc() },
          },
          targetId,
        ),
      ]);
      schema.set(nextSchema);
      rows.set(nextRows);
      page.set(nextPage);
      if (
        sortColumn().trim() !== "" &&
        !nextSchema.columns.some((column) => column.name === sortColumn().trim())
      ) {
        sortColumn.set("");
      }
    } catch (error) {
      fail("project:data:read", error);
    } finally {
      working.set(false);
    }
  }

  function recordFor(index: number): Record<string, string | null> {
    const current = rows();
    const record: Record<string, string | null> = {};
    if (current === null) {
      return record;
    }
    current.columns.forEach((name, position) => {
      record[name] = current.rows[index]?.[position] ?? null;
    });
    return record;
  }

  function openInsert(): void {
    const current = schema();
    if (current === null) {
      return;
    }
    drafts.set(emptyDrafts(current.columns));
    editOriginal.set(null);
    edit.set(rowEditStarted(current.table, "insert"));
  }

  function openEdit(index: number): void {
    const current = schema();
    if (current === null) {
      return;
    }
    drafts.set(emptyDrafts(current.columns, recordFor(index)));
    editOriginal.set(recordFor(index));
    edit.set(rowEditStarted(current.table, "update"));
  }

  function buildValues(op: "insert" | "update"): Record<string, string | null> | null {
    const current = schema();
    const original = editOriginal();
    const currentDrafts = drafts();
    if (current === null) {
      return null;
    }
    const pk = new Set(
      current.columns.filter((column) => column.pk > 0).map((column) => column.name),
    );
    if (op === "insert") {
      // Shared pure helper (table-tested in `_lib/data.test.ts`): only
      // touched fields travel, and `""` never goes out for a key column.
      return insertValues(current.columns, currentDrafts);
    }
    const values: Record<string, string | null> = {};
    for (const column of current.columns) {
      const draft = currentDrafts[column.name];
      if (draft === undefined) {
        continue;
      }
      if (pk.has(column.name)) {
        continue;
      }
      const value = draft.isNull ? null : draft.text;
      if ((original?.[column.name] ?? null) !== value) {
        values[column.name] = value;
      }
    }
    return values;
  }

  async function sendEdit(): Promise<void> {
    const db = database().trim();
    const state = rowEditConfirmed(edit());
    edit.set(state);
    if (state._tag !== "Saving") {
      return;
    }
    try {
      const values = buildValues(state.op);
      if (values === null) {
        throw new Error("Schema is gone; reload the table.");
      }
      if (Object.keys(values).length === 0) {
        edit.set(
          rowEditFailed(
            state,
            state.op === "insert"
              ? "Nothing to insert: fill a field."
              : "No changes: edit a field.",
          ),
        );
        return;
      }
      if (state.op === "insert") {
        await d1Write(
          runnerUrl,
          projectId,
          db,
          { op: "insert", table: state.table, values },
          targetId,
        );
      } else {
        const original = editOriginal();
        const keyColumns = schema()?.columns ?? [];
        await d1Write(
          runnerUrl,
          projectId,
          db,
          {
            key: original === null ? {} : rowKey(keyColumns, original),
            op: "update",
            table: state.table,
            values,
          },
          targetId,
        );
      }
      edit.set(rowEditSucceeded(state));
      await loadTables();
      await loadRows(0);
    } catch (error) {
      edit.set(
        rowEditFailed(
          state,
          error instanceof RunnerError ? `${error.code}: ${error.message}` : String(error),
        ),
      );
    }
  }

  function reviewDelete(index: number): void {
    pendingKey.set(recordFor(index));
    confirm.set(
      opsStarted("d1.delete", `Delete one row from ${tableName().trim()} on ${projectId}`),
    );
  }

  async function sendDelete(): Promise<void> {
    const db = database().trim();
    const tbl = tableName().trim();
    const key = pendingKey();
    const state = opsConfirmed(confirm());
    confirm.set(state);
    if (state._tag !== "Sending" || key === null) {
      return;
    }
    try {
      // The runner only accepts the PK columns as a delete key
      // (`key must match the primary key`); the full row 500s on any
      // table with non-key columns. Same `rowKey` reduction as updates.
      const keyColumns = schema()?.columns ?? [];
      await d1DeleteRows(
        runnerUrl,
        projectId,
        db,
        { keys: [rowKey(keyColumns, key)], table: tbl },
        targetId,
      );
      confirm.set(opsSucceeded(state));
      pendingKey.set(null);
      await loadTables();
      await loadRows(page());
    } catch (error) {
      confirm.set(
        opsFailed(
          state,
          error instanceof RunnerError ? `${error.code}: ${error.message}` : String(error),
        ),
      );
    }
  }

  async function runQuery(): Promise<void> {
    const db = database().trim();
    const statement = sql().trim();
    if (db === "") {
      failure.set({
        code: "input",
        message: "Pick a database.",
        scope: "project:data:write",
        status: 0,
      });
      return;
    }
    if (statement === "") {
      failure.set({
        code: "input",
        message: "Enter one SQL statement.",
        scope: "project:data:write",
        status: 0,
      });
      return;
    }
    working.set(true);
    failure.set(null);
    try {
      const parsed = Number.parseInt(maxRows().trim(), 10);
      queryResult.set(
        await d1Query(
          runnerUrl,
          projectId,
          db,
          {
            maxRows: maxRows().trim() === "" || Number.isNaN(parsed) ? undefined : parsed,
            sql: statement,
          },
          targetId,
        ),
      );
    } catch (error) {
      fail("project:data:write", error);
    } finally {
      working.set(false);
    }
  }

  const failureSnapshot = failure();
  const currentRows = rows();
  const currentSchema = schema();
  const editState = edit();
  const confirmState = confirm();
  const result = queryResult();
  const totalPages =
    currentRows === null ? 0 : Math.max(1, Math.ceil(currentRows.total / PAGE_SIZE));
  return (
    <div class={stylex.attrs(styles.stack).class}>
      <section aria-label="D1 databases" class={card()}>
        <div class={cardHeader()}>
          <h2 class={cardTitle()}>D1</h2>
          <p class={cardDescription()}>
            Browse tables, edit rows, run one raw statement at a time.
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
                  onclick={() => void loadDatabases()}
                >
                  {working() ? "Loading…" : "Load databases"}
                </button>
              </Row>
            ) : databases().length === 0 ? (
              <Row>
                <button
                  type="button"
                  class={button({ variant: "outline" })}
                  disabled={working()}
                  onclick={() => void loadDatabases()}
                >
                  {working() ? "Loading…" : "Reload databases"}
                </button>
                <Subtle>No D1 databases in this target's storage yet.</Subtle>
              </Row>
            ) : (
              <div class={stylex.attrs(styles.grid).class}>
                <div>
                  <label class={label()} for="d1-database">
                    Database
                  </label>
                  <select
                    id="d1-database"
                    class={nativeSelect()}
                    value={database()}
                    onchange={(event) => {
                      database.set((event.target as HTMLSelectElement).value);
                      tableName.set("");
                      rows.set(null);
                      schema.set(null);
                      void loadTables();
                    }}
                  >
                    {databases().map((name) => (
                      <option key={name} value={name}>
                        {name}
                      </option>
                    ))}
                  </select>
                </div>
                <div>
                  <label class={label()} for="d1-table">
                    Table
                  </label>
                  <select
                    id="d1-table"
                    class={nativeSelect()}
                    value={tableName()}
                    onchange={(event) => {
                      tableName.set((event.target as HTMLSelectElement).value);
                      page.set(0);
                      void loadRows(0);
                    }}
                  >
                    <option value="">Pick a table…</option>
                    {tables().map((entry) => (
                      <option key={entry.name} value={entry.name}>
                        {entry.name} ({entry.rowCount})
                      </option>
                    ))}
                  </select>
                </div>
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
            {currentSchema === null ? null : (
              <div class={tableContainer()}>
                <table class={table()}>
                  <thead class={tableHeader()}>
                    <tr class={tableRow()}>
                      <th class={tableHead()}>Column</th>
                      <th class={tableHead()}>Type</th>
                      <th class={tableHead()}>Key</th>
                    </tr>
                  </thead>
                  <tbody class={tableBody()}>
                    {currentSchema.columns.map((column) => (
                      <tr key={column.name} class={tableRow()}>
                        <td class={tableCell()}>{column.name}</td>
                        <td class={tableCell()}>
                          {column.type === "" ? "—" : column.type}
                          {column.notNull ? " NOT NULL" : ""}
                          {column.defaultValue === null || column.defaultValue === undefined
                            ? ""
                            : ` DEFAULT ${column.defaultValue}`}
                        </td>
                        <td class={tableCell()}>{column.pk > 0 ? `PK ${column.pk}` : "—"}</td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            )}
            {currentRows === null ? null : (
              <div class={stylex.attrs(styles.stack).class}>
                <div class={stylex.attrs(styles.grid).class}>
                  <div>
                    <label class={label()} for="d1-search">
                      Search
                    </label>
                    <input
                      id="d1-search"
                      class={input()}
                      type="text"
                      placeholder="substring over every column"
                      autocomplete="off"
                      spellcheck={false}
                      value={search()}
                      oninput={(event) => search.set((event.target as HTMLInputElement).value)}
                    />
                  </div>
                  <div>
                    <label class={label()} for="d1-sort">
                      Sort
                    </label>
                    <select
                      id="d1-sort"
                      class={nativeSelect()}
                      value={sortColumn()}
                      onchange={(event) =>
                        sortColumn.set((event.target as HTMLSelectElement).value)
                      }
                    >
                      <option value="">Unsorted</option>
                      {currentRows.columns.map((name) => (
                        <option key={name} value={name}>
                          {name}
                        </option>
                      ))}
                    </select>
                  </div>
                </div>
                <Row>
                  <button
                    type="button"
                    class={button({ variant: "outline" })}
                    disabled={working()}
                    onclick={() => void loadRows(0)}
                  >
                    Apply
                  </button>
                  <Subtle>
                    {currentRows.total} rows · page {currentRows.page + 1} of {totalPages}
                  </Subtle>
                </Row>
                {currentRows.rows.length === 0 ? (
                  <Subtle>No rows on this page.</Subtle>
                ) : (
                  <div class={tableContainer()}>
                    <table class={table()}>
                      <thead class={tableHeader()}>
                        <tr class={tableRow()}>
                          {currentRows.columns.map((name) => (
                            <th key={name} class={tableHead()}>
                              {name}
                            </th>
                          ))}
                          {!canWrite ? null : <th class={tableHead()}>Edit</th>}
                        </tr>
                      </thead>
                      <tbody class={tableBody()}>
                        {currentRows.rows.map((cells, index) => (
                          <tr key={index} class={tableRow()}>
                            {cells.map((cell, position) => {
                              const formatted = formatCell(cell);
                              return (
                                <td key={position} class={tableCell()}>
                                  {formatted.isNull ? (
                                    <span class={badge()}>
                                      <span class={stylex.attrs(styles.nullCell).class}>NULL</span>
                                    </span>
                                  ) : formatted.isEmpty ? (
                                    <span class={stylex.attrs(styles.subtle).class}>(empty)</span>
                                  ) : (
                                    formatted.text
                                  )}
                                </td>
                              );
                            })}
                            {!canWrite ? null : (
                              <td class={tableCell()}>
                                <Row>
                                  <button
                                    type="button"
                                    class={button({ variant: "outline" })}
                                    onclick={() => openEdit(index)}
                                  >
                                    Edit…
                                  </button>
                                  <button
                                    type="button"
                                    class={button({ variant: "outline" })}
                                    onclick={() => reviewDelete(index)}
                                  >
                                    Delete…
                                  </button>
                                </Row>
                              </td>
                            )}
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
                    disabled={working() || page() === 0}
                    onclick={() => void loadRows(page() - 1)}
                  >
                    Previous
                  </button>
                  <button
                    type="button"
                    class={button({ variant: "outline" })}
                    disabled={working() || page() + 1 >= totalPages}
                    onclick={() => void loadRows(page() + 1)}
                  >
                    Next
                  </button>
                  {!canWrite ? (
                    <Subtle>
                      This grant has no `project:data:write` scope, so insert, edit, and delete
                      hide.
                    </Subtle>
                  ) : (
                    <button type="button" class={button()} onclick={() => openInsert()}>
                      Insert row…
                    </button>
                  )}
                </Row>
              </div>
            )}
          </div>
        </div>
      </section>
      {currentRows === null || !canWrite || editState._tag === "Idle" ? null : (
        <section aria-label="Row editor" class={card()}>
          <div class={cardHeader()}>
            <h2 class={cardTitle()}>
              {editState.op === "insert" ? "Insert row" : `Edit row`} · {editState.table}
            </h2>
            <p class={cardDescription()}>
              {editState.op === "insert"
                ? "Untouched fields are omitted so the DDL default applies; NULL is a value, not an empty field."
                : "Primary-key columns identify the row and stay read-only; only changed fields are written."}
            </p>
          </div>
          <div class={cardContent()}>
            <div class={stylex.attrs(styles.stack).class}>
              {currentSchema?.columns.map((column) => {
                const draft = drafts()[column.name] ?? { isNull: false, text: "", touched: false };
                const readOnly =
                  (editState.op === "update" && column.pk > 0) ||
                  (!draft.isNull && isBlobText(draft.text));
                return (
                  <div key={column.name}>
                    <label class={label()} for={`d1-field-${column.name}`}>
                      {column.name}
                      {column.pk > 0 ? " (key)" : ""}
                    </label>
                    <Row>
                      <input
                        id={`d1-field-${column.name}`}
                        class={input()}
                        type="text"
                        autocomplete="off"
                        spellcheck={false}
                        disabled={draft.isNull || readOnly}
                        value={draft.isNull ? "" : draft.text}
                        placeholder={draft.isNull ? "NULL" : ""}
                        oninput={(event) =>
                          drafts.set({
                            ...drafts(),
                            [column.name]: {
                              isNull: false,
                              text: (event.target as HTMLInputElement).value,
                              touched: true,
                            },
                          })
                        }
                      />
                      <button
                        type="button"
                        class={button({ variant: "outline" })}
                        disabled={readOnly}
                        onclick={() =>
                          drafts.set({
                            ...drafts(),
                            [column.name]: {
                              isNull: !draft.isNull,
                              text: draft.text,
                              touched: true,
                            },
                          })
                        }
                      >
                        {draft.isNull ? "Not NULL" : "NULL"}
                      </button>
                    </Row>
                    {readOnly && editState.op === "update" && column.pk > 0 ? (
                      <p class={stylex.attrs(styles.subtle).class}>
                        Key column — identifies the row.
                      </p>
                    ) : null}
                    {readOnly && !(editState.op === "update" && column.pk > 0) ? (
                      <p class={stylex.attrs(styles.subtle).class}>
                        Blob hex — read-only in the editor.
                      </p>
                    ) : null}
                  </div>
                );
              })}
              {editState._tag === "Failed" ? (
                <Note title="Write failed">{editState.error}</Note>
              ) : null}
              <Row>
                {editState._tag === "Saving" ? (
                  <Subtle>Saving…</Subtle>
                ) : editState._tag === "Done" ? (
                  <button
                    type="button"
                    class={button({ variant: "outline" })}
                    onclick={() => edit.set(rowEditDismissed(editState))}
                  >
                    Done
                  </button>
                ) : (
                  <button type="button" class={button()} onclick={() => void sendEdit()}>
                    {editState._tag === "Failed"
                      ? "Retry"
                      : editState.op === "insert"
                        ? "Insert"
                        : "Save"}
                  </button>
                )}
                {editState._tag === "Done" ? null : (
                  <button
                    type="button"
                    class={button({ variant: "outline" })}
                    onclick={() => edit.set(rowEditCancelled(editState))}
                  >
                    Cancel
                  </button>
                )}
              </Row>
            </div>
          </div>
        </section>
      )}
      {currentRows === null || !canWrite || confirmState._tag === "Idle" ? null : (
        <section aria-label="Delete row" class={card()}>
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
      {!canWrite ? null : (
        <section aria-label="Raw query console" class={card()}>
          <div class={cardHeader()}>
            <h2 class={cardTitle()}>Query console</h2>
            <p class={cardDescription()}>
              One statement per call — raw queries always need `project:data:write` and are audited.
            </p>
          </div>
          <div class={cardContent()}>
            <div class={stylex.attrs(styles.stack).class}>
              <label class={label()} for="d1-sql">
                SQL (single statement, no semicolons)
              </label>
              <textarea
                id="d1-sql"
                class={textarea()}
                rows={4}
                autocomplete="off"
                spellcheck={false}
                placeholder="SELECT * FROM users LIMIT 10"
                value={sql()}
                oninput={(event) => sql.set((event.target as HTMLTextAreaElement).value)}
              />
              <div class={stylex.attrs(styles.grid).class}>
                <div>
                  <label class={label()} for="d1-max-rows">
                    Max rows (empty = runner default)
                  </label>
                  <input
                    id="d1-max-rows"
                    class={input()}
                    type="text"
                    autocomplete="off"
                    spellcheck={false}
                    value={maxRows()}
                    oninput={(event) => maxRows.set((event.target as HTMLInputElement).value)}
                  />
                </div>
              </div>
              <Row>
                <button
                  type="button"
                  class={button()}
                  disabled={working()}
                  onclick={() => void runQuery()}
                >
                  {working() ? "Running…" : "Run query"}
                </button>
              </Row>
              {result === null ? null : result.truncated ? (
                <Note title="Results truncated">
                  The runner's row or byte cap cut the tail — this page is not complete. Narrow the
                  query or lower max rows.
                </Note>
              ) : null}
              {result === null ? null : (
                <div class={tableContainer()}>
                  <table class={table()}>
                    <thead class={tableHeader()}>
                      <tr class={tableRow()}>
                        {result.columns.map((name) => (
                          <th key={name} class={tableHead()}>
                            {name}
                          </th>
                        ))}
                      </tr>
                    </thead>
                    <tbody class={tableBody()}>
                      {result.rows.map((cells, index) => (
                        <tr key={index} class={tableRow()}>
                          {cells.map((cell, position) => {
                            const formatted = formatCell(cell);
                            return (
                              <td key={position} class={tableCell()}>
                                {formatted.isNull ? (
                                  <span class={stylex.attrs(styles.nullCell).class}>NULL</span>
                                ) : formatted.isEmpty ? (
                                  <span class={stylex.attrs(styles.subtle).class}>(empty)</span>
                                ) : (
                                  formatted.text
                                )}
                              </td>
                            );
                          })}
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </div>
              )}
            </div>
          </div>
        </section>
      )}
    </div>
  );
}
