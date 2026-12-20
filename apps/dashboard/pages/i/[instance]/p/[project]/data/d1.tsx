// D1 workbench: table sidebar, sortable/searchable row grid with inline
// insert/edit and confirmed delete, schema view, SQL editor with Cmd/Ctrl+Enter
// and read/write classification, and snapshots (list/create/download/restore).
// Reads need `project:data:read`; every write and raw query needs
// `project:data:write`.

import * as stylex from "@stylexjs/stylex";
import { badge } from "coatx/badge";
import { button } from "coatx/button";
import { input } from "coatx/input";
import { label } from "coatx/label";
import {
  table,
  tableBody,
  tableCell,
  tableContainer,
  tableHead,
  tableHeader,
  tableRow,
} from "coatx/table";
import { colors } from "coatx/tokens.stylex";
import { tabsList, tabsTab } from "coatx/tabs";
import { textarea } from "coatx/textarea";
import { atom, watch, type View } from "ilha";

import {
  createSnapshot,
  deleteSnapshot,
  getSnapshotDownload,
  listSnapshots,
  restoreSnapshot,
  classifySql,
  type RestoreResult,
  type SnapshotView,
} from "../../../../../_data/api-data.ts";
import {
  formatCell,
  insertDrafts,
  insertValues,
  isBlobText,
  rowKey,
  type FieldDraft,
} from "../../../../../_data/model.ts";
import {
  opsCancelled,
  opsConfirmed,
  opsDismissed,
  opsFailed,
  opsStarted,
  opsSucceeded,
  rowEditCancelled,
  rowEditConfirmed,
  rowEditDismissed,
  rowEditFailed,
  rowEditStarted,
  rowEditSucceeded,
  type OpsConfirm,
  type RowEdit,
} from "../../../../../_project/machines.ts";
import { hasScope, readSession } from "../../../../../_console/console.ts";
import { absoluteTime, bytes, timeAgo } from "../../../../../_shared/runner/format.ts";
import { useConsoleRoute } from "../../../../../_console/route.ts";
import {
  d1DeleteRows,
  d1Query,
  d1Write,
  listDatabases,
  listTables,
  tableRows,
  tableSchema,
} from "../../../../../_data/client.ts";
import { RunnerError } from "../../../../../_shared/runner/transport.ts";
import type {
  D1Column,
  D1Rows,
  D1TableInfo,
  D1TableSchema,
  RawQueryResult,
} from "../../../../../_shared/runner/api.ts";
import {
  ConfirmDialog,
  FailureNote,
  failureOf,
  type Failure,
} from "../../../../../_shared/ui/feedback.tsx";
import {
  DataNav,
  Field,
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

const styles = stylex.create({
  monoArea: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.8125rem",
    lineHeight: 1.5,
    minHeight: "10rem",
    width: "100%",
  },
  searchWrap: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    gap: "0.375rem",
    flexGrow: 1,
    minWidth: 0,
  },
  searchInput: {
    minWidth: "10rem",
    flexGrow: 1,
    maxWidth: "22rem",
  },
  maxRowsInput: {
    width: "5rem",
  },
  viewTabs: {
    display: "flex",
    overflowX: "auto",
    maxWidth: "100%",
  },
  groupTitle: {
    margin: 0,
    fontSize: "0.875rem",
    fontWeight: 600,
    color: colors.foreground,
  },
  nullCell: {
    fontFamily: "var(--font-mono)",
    fontSize: "0.75rem",
  },
  inlineField: {
    display: "flex",
    alignItems: "center",
    gap: "0.375rem",
  },
});

type D1View = "rows" | "schema" | "sql" | "snapshots";
type SnapshotActionKind = "restore" | "delete";

interface SnapshotAction {
  kind: SnapshotActionKind;
  snapshot: SnapshotView;
}

const VIEWS: readonly { id: D1View; label: string }[] = [
  { id: "rows", label: "Rows" },
  { id: "schema", label: "Schema" },
  { id: "sql", label: "SQL" },
  { id: "snapshots", label: "Snapshots" },
];

const PAGE_SIZE = 25;
const SNAPSHOT_PAGE_LIMIT = 50;

function emptyDrafts(
  columns: readonly D1Column[],
  row?: Record<string, string | null>,
): Record<string, FieldDraft> {
  if (row === undefined) {
    return insertDrafts(columns);
  }
  const drafts: Record<string, FieldDraft> = {};
  for (const column of columns) {
    const cell = row[column.name] ?? null;
    drafts[column.name] =
      cell === null
        ? { isNull: true, text: "", touched: false }
        : { isNull: false, text: cell, touched: false };
  }
  return drafts;
}

function RowEditor({
  columns,
  op,
  drafts,
  saving,
  error,
  onChangeText,
  onToggleNull,
  onSave,
  onCancel,
}: {
  columns: readonly D1Column[];
  op: "insert" | "update";
  drafts: Record<string, FieldDraft>;
  saving: boolean;
  error: string | null;
  onChangeText: (name: string, text: string) => void;
  onToggleNull: (name: string) => void;
  onSave: () => void;
  onCancel: () => void;
}) {
  return (
    <Stack>
      {columns.map((column) => {
        const draft = drafts[column.name] ?? { isNull: false, text: "", touched: false };
        const readOnly =
          (op === "update" && column.pk > 0) || (!draft.isNull && isBlobText(draft.text));
        return (
          <div key={`editor-field:${column.name}`}>
            <Field
              id={`d1-field-${column.name}`}
              labelText={column.pk > 0 ? `${column.name} (key)` : column.name}
            >
              <Toolbar>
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
                    onChangeText(column.name, (event.target as HTMLInputElement).value)
                  }
                />
                <button
                  type="button"
                  class={button({ variant: "outline", size: "sm" })}
                  disabled={readOnly}
                  onclick={() => onToggleNull(column.name)}
                >
                  {draft.isNull ? "Not NULL" : "NULL"}
                </button>
              </Toolbar>
            </Field>
            {readOnly && op === "update" && column.pk > 0 ? (
              <Muted>Key column identifies this row.</Muted>
            ) : null}
            {readOnly && !(op === "update" && column.pk > 0) ? (
              <Muted>Blob hex is read-only in the editor.</Muted>
            ) : null}
          </div>
        );
      })}
      {error === null ? null : (
        <Note tone="destructive" title="Write failed">
          {error}
        </Note>
      )}
      <Toolbar>
        <button type="button" class={button({ size: "sm" })} disabled={saving} onclick={onSave}>
          {saving ? "Saving…" : error === null ? (op === "insert" ? "Insert" : "Save") : "Retry"}
        </button>
        <button
          type="button"
          class={button({ variant: "outline", size: "sm" })}
          disabled={saving}
          onclick={onCancel}
        >
          Cancel
        </button>
      </Toolbar>
    </Stack>
  );
}

function SchemaBlock({ title, children }: { title: string; children?: View }) {
  return (
    <Panel>
      <Pad>
        <Stack>
          <h3 class={stylex.attrs(styles.groupTitle).class}>{title}</h3>
          {children}
        </Stack>
      </Pad>
    </Panel>
  );
}

export default function D1Page() {
  const { instanceId, projectRef, runnerUrl } = useConsoleRoute();
  const databases = atom<string[]>([]);
  const database = atom("");
  const tables = atom<D1TableInfo[]>([]);
  const tableName = atom("");
  const schema = atom<D1TableSchema | null>(null);
  const rows = atom<D1Rows | null>(null);
  const page = atom(0);
  const searchDraft = atom("");
  const search = atom("");
  const sortColumn = atom("");
  const sortDesc = atom(false);
  const view = atom<D1View>("rows");
  const drafts = atom<Record<string, FieldDraft>>({});
  const editOriginal = atom<Record<string, string | null> | null>(null);
  const editIndex = atom<number | null>(null);
  const edit = atom<RowEdit>({ _tag: "Idle" });
  const confirm = atom<OpsConfirm>({ _tag: "Idle" });
  const pendingDeleteKey = atom<Record<string, string | null> | null>(null);
  const sql = atom("");
  const maxRows = atom("100");
  const queryResult = atom<RawQueryResult | null>(null);
  const queryFailure = atom<Failure | null>(null);
  const queryRunning = atom(false);
  const snapshots = atom<SnapshotView[]>([]);
  const snapshotNextCursor = atom<string | null | undefined>(null);
  const snapshotCursors = atom<string[]>([]);
  const snapshotNote = atom("");
  const snapshotCreating = atom(false);
  const snapshotFormError = atom<string | null>(null);
  const snapshotAction = atom<SnapshotAction | null>(null);
  const snapshotWorking = atom(false);
  const snapshotError = atom<string | null>(null);
  const snapshotFailure = atom<Failure | null>(null);
  const snapshotDownloadingId = atom<string | null>(null);
  const lastRestore = atom<RestoreResult | null>(null);
  const failure = atom<Failure | null>(null);
  const notice = atom<string | null>(null);
  const loadingDatabases = atom(true);
  const loadingTables = atom(false);
  const rowsLoading = atom(false);
  const snapshotsLoading = atom(false);
  const { targets, targetId, choose } = useDataTargets(runnerUrl, projectRef, (next) => {
    void loadDatabases(next);
  });

  watch.once(() => {
    void loadDatabases("");
  });

  const session = readSession();
  const canWrite = session !== null && hasScope("project:data:write");

  function targetFor(targetOverride?: string): string | undefined {
    const value = targetOverride ?? targetId();
    return value === "" ? undefined : value;
  }

  function resetEditor(): void {
    edit.set({ _tag: "Idle" });
    editIndex.set(null);
    drafts.set({});
    editOriginal.set(null);
  }

  async function loadDatabases(target: string): Promise<void> {
    loadingDatabases.set(true);
    failure.set(null);
    notice.set(null);
    queryFailure.set(null);
    queryResult.set(null);
    databases.set([]);
    database.set("");
    tables.set([]);
    tableName.set("");
    schema.set(null);
    rows.set(null);
    snapshots.set([]);
    snapshotCursors.set([]);
    snapshotNextCursor.set(null);
    snapshotFailure.set(null);
    snapshotFormError.set(null);
    lastRestore.set(null);
    resetEditor();
    confirm.set({ _tag: "Idle" });
    snapshotAction.set(null);
    snapshotError.set(null);
    const targetValue = targetFor(target);
    try {
      const next = await listDatabases(runnerUrl, projectRef, targetValue);
      databases.set(next.databases);
      loadingDatabases.set(false);
      if (next.databases.length > 0) {
        const first = next.databases[0] ?? "";
        database.set(first);
        await loadTables(first, target);
        if (view() === "snapshots" && target === "") {
          await loadSnapshots(first, []);
        }
      }
    } catch (error) {
      failure.set(failureOf(error));
    } finally {
      loadingDatabases.set(false);
    }
  }

  async function loadTables(db: string, targetOverride?: string): Promise<void> {
    if (db === "") {
      return;
    }
    loadingTables.set(true);
    failure.set(null);
    tables.set([]);
    tableName.set("");
    schema.set(null);
    rows.set(null);
    snapshots.set([]);
    snapshotCursors.set([]);
    snapshotNextCursor.set(null);
    resetEditor();
    try {
      const next = await listTables(runnerUrl, projectRef, db, targetFor(targetOverride));
      tables.set(next.tables);
      if (next.tables.length > 0) {
        const first = next.tables[0]?.name ?? "";
        tableName.set(first);
        page.set(0);
        search.set("");
        searchDraft.set("");
        sortColumn.set("");
        sortDesc.set(false);
        await loadRows(0, targetOverride);
      }
    } catch (error) {
      failure.set(failureOf(error));
    } finally {
      loadingTables.set(false);
    }
  }

  async function selectDatabase(db: string): Promise<void> {
    if (db === database()) {
      return;
    }
    database.set(db);
    notice.set(null);
    queryFailure.set(null);
    queryResult.set(null);
    resetEditor();
    confirm.set({ _tag: "Idle" });
    snapshotAction.set(null);
    snapshotError.set(null);
    await loadTables(db);
    if (view() === "snapshots") {
      await loadSnapshots(db, []);
    }
  }

  async function loadRows(nextPage: number, targetOverride?: string): Promise<void> {
    const db = database().trim();
    const tbl = tableName().trim();
    if (db === "" || tbl === "") {
      return;
    }
    rowsLoading.set(true);
    failure.set(null);
    try {
      const [nextSchema, nextRows] = await Promise.all([
        tableSchema(runnerUrl, projectRef, db, tbl, targetFor(targetOverride)),
        tableRows(
          runnerUrl,
          projectRef,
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
          targetFor(targetOverride),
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
      failure.set(failureOf(error));
    } finally {
      rowsLoading.set(false);
    }
  }

  function selectTable(name: string): void {
    if (name === tableName()) {
      return;
    }
    tableName.set(name);
    page.set(0);
    search.set("");
    searchDraft.set("");
    sortColumn.set("");
    sortDesc.set(false);
    resetEditor();
    void loadRows(0);
  }

  function applySearch(next: string): void {
    searchDraft.set(next);
    search.set(next.trim());
    page.set(0);
    void loadRows(0);
  }

  function sortBy(column: string): void {
    if (sortColumn() === column) {
      sortDesc.set(!sortDesc());
    } else {
      sortColumn.set(column);
      sortDesc.set(false);
    }
    page.set(0);
    void loadRows(0);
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
    drafts.set(insertDrafts(current.columns));
    editOriginal.set(null);
    editIndex.set(-1);
    edit.set(rowEditStarted(current.table, "insert"));
  }

  function openEdit(index: number): void {
    const current = schema();
    if (current === null) {
      return;
    }
    const record = recordFor(index);
    drafts.set(emptyDrafts(current.columns, record));
    editOriginal.set(record);
    editIndex.set(index);
    edit.set(rowEditStarted(current.table, "update"));
  }

  function cancelEdit(): void {
    edit.set(rowEditCancelled(edit()));
    editIndex.set(null);
    drafts.set({});
    editOriginal.set(null);
  }

  function onChangeDraft(name: string, text: string): void {
    drafts.set({
      ...drafts(),
      [name]: { isNull: false, text, touched: true },
    });
  }

  function onToggleNull(name: string): void {
    const current = drafts()[name] ?? { isNull: false, text: "", touched: false };
    drafts.set({
      ...drafts(),
      [name]: { isNull: !current.isNull, text: current.text, touched: true },
    });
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
      return insertValues(current.columns, currentDrafts);
    }
    const values: Record<string, string | null> = {};
    for (const column of current.columns) {
      const draft = currentDrafts[column.name];
      if (draft === undefined || pk.has(column.name)) {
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
          projectRef,
          db,
          { op: "insert", table: state.table, values },
          targetFor(),
        );
      } else {
        const original = editOriginal();
        const keyColumns = schema()?.columns ?? [];
        await d1Write(
          runnerUrl,
          projectRef,
          db,
          {
            key: original === null ? {} : rowKey(keyColumns, original),
            op: "update",
            table: state.table,
            values,
          },
          targetFor(),
        );
      }
      edit.set(rowEditDismissed(rowEditSucceeded(state)));
      editIndex.set(null);
      drafts.set({});
      editOriginal.set(null);
      notice.set(state.op === "insert" ? "Row inserted." : "Row updated.");
      await refreshAfterWrite(0);
    } catch (error) {
      edit.set(
        rowEditFailed(
          state,
          error instanceof RunnerError ? `${error.code}: ${error.message}` : String(error),
        ),
      );
    }
  }

  async function refreshAfterWrite(rowPage: number): Promise<void> {
    const db = database().trim();
    const tbl = tableName().trim();
    if (db === "" || tbl === "") {
      return;
    }
    try {
      const next = await listTables(runnerUrl, projectRef, db, targetFor());
      tables.set(next.tables);
      if (!next.tables.some((entry) => entry.name === tbl)) {
        tableName.set("");
        schema.set(null);
        rows.set(null);
        return;
      }
      await loadRows(rowPage);
    } catch (error) {
      failure.set(failureOf(error));
    }
  }

  function reviewDelete(index: number): void {
    const key = recordFor(index);
    pendingDeleteKey.set(key);
    confirm.set(opsStarted("d1.delete", `Delete one row from ${tableName().trim()}?`));
  }

  async function sendDelete(): Promise<void> {
    const db = database().trim();
    const tbl = tableName().trim();
    const key = pendingDeleteKey();
    const state = opsConfirmed(confirm());
    confirm.set(state);
    if (state._tag !== "Sending" || key === null) {
      return;
    }
    try {
      const keyColumns = schema()?.columns ?? [];
      await d1DeleteRows(
        runnerUrl,
        projectRef,
        db,
        { keys: [rowKey(keyColumns, key)], table: tbl },
        targetFor(),
      );
      confirm.set(opsDismissed(opsSucceeded(state)));
      pendingDeleteKey.set(null);
      notice.set("Row deleted.");
      const currentRows = rows();
      const nextPage =
        currentRows !== null && currentRows.rows.length <= 1 && page() > 0 ? page() - 1 : page();
      await refreshAfterWrite(nextPage);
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
    queryFailure.set(null);
    if (db === "") {
      queryFailure.set({
        code: "input",
        message: "Pick a database.",
        status: 0,
      });
      return;
    }
    if (statement === "") {
      queryFailure.set({
        code: "input",
        message: "Enter one SQL statement.",
        status: 0,
      });
      return;
    }
    queryRunning.set(true);
    try {
      const parsed = Number.parseInt(maxRows().trim(), 10);
      queryResult.set(
        await d1Query(
          runnerUrl,
          projectRef,
          db,
          {
            maxRows: maxRows().trim() === "" || Number.isNaN(parsed) ? undefined : parsed,
            sql: statement,
          },
          targetFor(),
        ),
      );
    } catch (error) {
      queryFailure.set(failureOf(error));
    } finally {
      queryRunning.set(false);
    }
  }

  function chooseView(next: D1View): void {
    view.set(next);
    if (next === "snapshots") {
      void loadSnapshots(database().trim(), snapshotCursors());
    }
  }

  async function loadSnapshots(db: string, nextCursors: string[]): Promise<void> {
    if (db === "" || targetId() !== "") {
      snapshots.set([]);
      snapshotNextCursor.set(null);
      snapshotCursors.set([]);
      return;
    }
    snapshotsLoading.set(true);
    snapshotFailure.set(null);
    try {
      const cursor = nextCursors.length > 0 ? nextCursors[nextCursors.length - 1] : undefined;
      const next = await listSnapshots(runnerUrl, projectRef, db, {
        cursor,
        limit: SNAPSHOT_PAGE_LIMIT,
      });
      snapshots.set(next.snapshots);
      snapshotNextCursor.set(next.nextCursor ?? null);
      snapshotCursors.set(nextCursors);
    } catch (error) {
      snapshots.set([]);
      snapshotNextCursor.set(null);
      snapshotFailure.set(failureOf(error));
    } finally {
      snapshotsLoading.set(false);
    }
  }

  async function createNewSnapshot(): Promise<void> {
    const db = database().trim();
    if (db === "") {
      return;
    }
    snapshotCreating.set(true);
    snapshotFormError.set(null);
    snapshotFailure.set(null);
    try {
      const snap = await createSnapshot(runnerUrl, projectRef, db, snapshotNote());
      snapshotNote.set("");
      notice.set(`Snapshot ${snap.id} created.`);
      await loadSnapshots(db, []);
    } catch (error) {
      snapshotFormError.set(
        error instanceof RunnerError ? `${error.code}: ${error.message}` : String(error),
      );
    } finally {
      snapshotCreating.set(false);
    }
  }

  async function downloadSnapshot(snap: SnapshotView): Promise<void> {
    snapshotDownloadingId.set(snap.id);
    snapshotFailure.set(null);
    try {
      const result = await getSnapshotDownload(runnerUrl, projectRef, database().trim(), snap.id);
      if (typeof document !== "undefined") {
        const anchor = document.createElement("a");
        anchor.href = result.downloadUrl;
        anchor.download = `${snap.database}-${snap.id}.sql`;
        anchor.rel = "noopener";
        anchor.click();
      }
      notice.set(`Download opened for snapshot ${snap.id}; the link expires in one hour.`);
    } catch (error) {
      snapshotFailure.set(failureOf(error));
    } finally {
      snapshotDownloadingId.set(null);
    }
  }

  function reviewSnapshot(kind: SnapshotActionKind, snap: SnapshotView): void {
    snapshotError.set(null);
    snapshotAction.set({ kind, snapshot: snap });
  }

  async function runSnapshotAction(): Promise<void> {
    const action = snapshotAction();
    if (action === null || snapshotWorking()) {
      return;
    }
    const db = database().trim();
    snapshotWorking.set(true);
    snapshotError.set(null);
    try {
      if (action.kind === "restore") {
        const result = await restoreSnapshot(runnerUrl, projectRef, db, action.snapshot.id);
        lastRestore.set(result);
        notice.set(`Restored snapshot ${action.snapshot.id}; a pre-restore snapshot was saved.`);
        snapshotAction.set(null);
        tableName.set("");
        schema.set(null);
        rows.set(null);
        resetEditor();
        await loadTables(db);
        await loadSnapshots(db, []);
      } else {
        await deleteSnapshot(runnerUrl, projectRef, db, action.snapshot.id);
        notice.set(`Snapshot ${action.snapshot.id} deleted.`);
        snapshotAction.set(null);
        await loadSnapshots(db, snapshotCursors());
      }
    } catch (error) {
      snapshotError.set(
        error instanceof RunnerError ? `${error.code}: ${error.message}` : String(error),
      );
    } finally {
      snapshotWorking.set(false);
    }
  }

  const failureSnapshot = failure();
  const noticeSnapshot = notice();
  const viewState = view();
  const currentSchema = schema();
  const currentRows = rows();
  const currentQuery = queryResult();
  const editState = edit();
  const confirmState = confirm();
  const snapshotList = snapshots();
  const action = snapshotAction();
  const sqlClass = classifySql(sql());
  const editorOp = editState._tag === "Idle" ? null : editState.op;
  const editorSaving = editState._tag === "Saving";
  const editorError = editState._tag === "Failed" ? editState.error : null;
  const insertActive = editorOp === "insert";
  const columnCount = (currentRows?.columns.length ?? 0) + (canWrite ? 1 : 0);
  const totalPages =
    currentRows === null
      ? 1
      : Math.max(1, Math.ceil(currentRows.total / (currentRows.pageSize || PAGE_SIZE)));
  const confirmOpen =
    confirmState._tag === "Confirming" ||
    confirmState._tag === "Sending" ||
    confirmState._tag === "Failed";
  const confirmSummary =
    confirmState._tag === "Idle" || confirmState._tag === "Done" ? "" : confirmState.summary;
  const snapshotCursorsCount = snapshotCursors().length;
  const sectionTitle =
    viewState === "sql"
      ? "SQL console"
      : viewState === "snapshots"
        ? "Snapshots"
        : tableName() === ""
          ? "Table"
          : tableName();
  return (
    <Stack>
      <DataNav instanceId={instanceId} projectRef={projectRef} active="d1" />
      <Toolbar>
        <TargetSelect targets={targets()} value={targetId()} onChange={choose} />
        {canWrite ? null : <Muted>Read-only grant: writes and raw SQL are hidden.</Muted>}
      </Toolbar>
      {failureSnapshot === null ? null : (
        <FailureNote error={failureSnapshot} scope="project:data:read" />
      )}
      {noticeSnapshot === null ? null : (
        <Note tone="success" title="Done">
          {noticeSnapshot}
        </Note>
      )}
      <TwoPane
        wide
        sidebar={
          <Stack>
            <Section title="Databases" aside={<Muted>{databases().length}</Muted>}>
              <Panel>
                {loadingDatabases() && databases().length === 0 ? (
                  <Pad>
                    <LoadingRows count={1} />
                  </Pad>
                ) : databases().length === 0 ? (
                  <Pad>
                    {failureSnapshot !== null ? (
                      <Muted>Databases unavailable.</Muted>
                    ) : (
                      <Blank text="No D1 databases are bound in this target." cli="void deploy" />
                    )}
                  </Pad>
                ) : (
                  <PaneList>
                    {databases().map((name) => (
                      <PaneButton
                        key={`d1-db:${name}`}
                        selected={database() === name}
                        title={name}
                        onClick={() => void selectDatabase(name)}
                      >
                        <MonoText wrap>{name}</MonoText>
                      </PaneButton>
                    ))}
                  </PaneList>
                )}
              </Panel>
            </Section>
            <Section title="Tables" aside={<Muted>{tables().length}</Muted>}>
              <Panel>
                {database() === "" ? (
                  <Pad>
                    <Muted>Pick a database.</Muted>
                  </Pad>
                ) : loadingTables() && tables().length === 0 ? (
                  <Pad>
                    <LoadingRows count={3} />
                  </Pad>
                ) : tables().length === 0 ? (
                  <Pad>
                    <Blank
                      text="No tables in this database."
                      cli={`cello d1 execute ${database()}`}
                    />
                  </Pad>
                ) : (
                  <PaneList>
                    {tables().map((entry) => (
                      <PaneButton
                        key={`d1-table:${entry.name}`}
                        selected={tableName() === entry.name}
                        title={entry.name}
                        onClick={() => selectTable(entry.name)}
                      >
                        <MonoText wrap>{entry.name}</MonoText>
                        <Muted>
                          {entry.rowCount} {entry.rowCount === 1 ? "row" : "rows"}
                        </Muted>
                      </PaneButton>
                    ))}
                  </PaneList>
                )}
              </Panel>
            </Section>
          </Stack>
        }
      >
        <nav aria-label="Table views" class={stylex.attrs(styles.viewTabs).class}>
          <div class={tabsList({ variant: "line" })}>
            {VIEWS.map((item) => (
              <button
                key={`d1-view:${item.id}`}
                type="button"
                role="tab"
                aria-selected={viewState === item.id}
                class={tabsTab({ selected: viewState === item.id, variant: "line" })}
                onclick={() => chooseView(item.id)}
              >
                {item.label}
              </button>
            ))}
          </div>
        </nav>
        <Section title={sectionTitle} aside={<Muted>{database()}</Muted>}>
          {databases().length === 0 ? (
            <Panel>
              <Pad>
                {loadingDatabases() ? (
                  <LoadingRows count={3} />
                ) : (
                  <Blank
                    text="Bind a D1 database and deploy to browse rows, schema, SQL and snapshots."
                    cli="void deploy"
                  />
                )}
              </Pad>
            </Panel>
          ) : viewState === "sql" ? (
            <Stack>
              {!canWrite ? (
                <Panel>
                  <Pad>
                    <Note tone="warning" title="Needs scope">
                      Raw SQL needs `project:data:write`. Pair again with the write scope to run
                      queries.
                    </Note>
                  </Pad>
                </Panel>
              ) : (
                <Panel>
                  <Pad>
                    <Stack>
                      <Field id="d1-sql" labelText="SQL statement">
                        <textarea
                          id="d1-sql"
                          class={`${textarea()} ${stylex.attrs(styles.monoArea).class}`}
                          rows={8}
                          autocomplete="off"
                          spellcheck={false}
                          placeholder="SELECT * FROM users LIMIT 10"
                          value={sql()}
                          oninput={(event) => sql.set((event.target as HTMLTextAreaElement).value)}
                          onkeydown={(event) => {
                            if ((event.metaKey || event.ctrlKey) && event.key === "Enter") {
                              event.preventDefault();
                              void runQuery();
                            }
                          }}
                        />
                      </Field>
                      <Toolbar>
                        <button
                          type="button"
                          class={button({ size: "sm" })}
                          disabled={queryRunning()}
                          onclick={() => void runQuery()}
                        >
                          {queryRunning() ? "Running…" : "Run"}
                        </button>
                        <Muted>Ctrl/⌘ + Enter runs.</Muted>
                        {sqlClass === "empty" ? null : (
                          <span
                            class={badge({
                              variant: sqlClass === "write" ? "warning" : "outline",
                            })}
                          >
                            {sqlClass === "write" ? "Write" : "Read-only"}
                          </span>
                        )}
                        <div class={stylex.attrs(styles.inlineField).class}>
                          <label class={label()} for="d1-max-rows">
                            Max rows
                          </label>
                          <input
                            id="d1-max-rows"
                            class={`${input()} ${stylex.attrs(styles.maxRowsInput).class}`}
                            type="text"
                            autocomplete="off"
                            spellcheck={false}
                            value={maxRows()}
                            oninput={(event) =>
                              maxRows.set((event.target as HTMLInputElement).value)
                            }
                          />
                        </div>
                      </Toolbar>
                      {sqlClass === "write" ? (
                        <Note tone="warning" title="Write statement">
                          This statement can change data in {database()}. Raw queries are audited.
                        </Note>
                      ) : null}
                      {queryFailure() === null ? null : (
                        <FailureNote error={queryFailure()} scope="project:data:write" />
                      )}
                    </Stack>
                  </Pad>
                </Panel>
              )}
              {currentQuery === null ? null : currentQuery.columns.length === 0 ? (
                <Panel>
                  <Pad>
                    <Muted>Statement completed with no rows returned.</Muted>
                  </Pad>
                </Panel>
              ) : (
                <Stack>
                  {currentQuery.truncated ? (
                    <Note tone="warning" title="Results truncated">
                      The runner's row or byte cap cut the tail. Narrow the query or lower max rows.
                    </Note>
                  ) : null}
                  <Panel>
                    <div class={tableContainer()}>
                      <table class={table()}>
                        <thead class={tableHeader()}>
                          <tr class={tableRow()}>
                            {currentQuery.columns.map((name) => (
                              <th key={`qcol:${name}`} class={tableHead()}>
                                {name}
                              </th>
                            ))}
                          </tr>
                        </thead>
                        <tbody class={tableBody()}>
                          {currentQuery.rows.map((cells, rowIndex) => (
                            <tr key={`qrow:${rowIndex}`} class={tableRow()}>
                              {cells.map((cell, position) => {
                                const formatted = formatCell(cell);
                                return (
                                  <td key={`qcell:${rowIndex}:${position}`} class={tableCell()}>
                                    {formatted.isNull ? (
                                      <span class={stylex.attrs(styles.nullCell).class}>NULL</span>
                                    ) : formatted.isEmpty ? (
                                      <Muted>(empty)</Muted>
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
                  </Panel>
                  <Muted>
                    {currentQuery.rows.length} {currentQuery.rows.length === 1 ? "row" : "rows"}{" "}
                    returned
                  </Muted>
                </Stack>
              )}
            </Stack>
          ) : viewState === "snapshots" ? (
            <Stack>
              {targetId() !== "" ? (
                <Panel>
                  <Pad>
                    <Blank text="Snapshots cover production storage only. Switch the target to Production to browse dumps." />
                  </Pad>
                </Panel>
              ) : (
                <Stack>
                  {lastRestore() === null ? null : (
                    <Note tone="success" title="Restored">
                      {lastRestore()?.restored.id} restored; pre-restore snapshot{" "}
                      {lastRestore()?.preRestore.id} saved.
                    </Note>
                  )}
                  {!canWrite ? (
                    <Muted>Read-only grant: create, restore and delete are hidden.</Muted>
                  ) : (
                    <Panel>
                      <Pad>
                        <Stack>
                          <Toolbar>
                            <input
                              id="snapshot-note"
                              class={`${input()} ${stylex.attrs(styles.searchInput).class}`}
                              type="text"
                              placeholder="Optional note"
                              autocomplete="off"
                              spellcheck={false}
                              value={snapshotNote()}
                              oninput={(event) =>
                                snapshotNote.set((event.target as HTMLInputElement).value)
                              }
                            />
                            <button
                              type="button"
                              class={button({ size: "sm" })}
                              disabled={snapshotCreating()}
                              onclick={() => void createNewSnapshot()}
                            >
                              {snapshotCreating() ? "Creating…" : "Create snapshot"}
                            </button>
                          </Toolbar>
                          {snapshotFormError() === null ? null : (
                            <Note tone="destructive" title="Create failed">
                              {snapshotFormError()}
                            </Note>
                          )}
                        </Stack>
                      </Pad>
                    </Panel>
                  )}
                  {snapshotFailure() === null ? null : (
                    <FailureNote error={snapshotFailure()} scope="project:data:read" />
                  )}
                  {snapshotsLoading() && snapshotList.length === 0 ? (
                    <LoadingRows count={3} />
                  ) : snapshotList.length === 0 ? (
                    <Panel>
                      <Pad>
                        <Blank text="No snapshots for this database yet." />
                      </Pad>
                    </Panel>
                  ) : (
                    <Panel>
                      <div class={tableContainer()}>
                        <table class={table()}>
                          <thead class={tableHeader()}>
                            <tr class={tableRow()}>
                              <th class={tableHead()}>Created</th>
                              <th class={tableHead()}>Note</th>
                              <th class={tableHead()}>Size</th>
                              <TableActionsHead />
                            </tr>
                          </thead>
                          <tbody class={tableBody()}>
                            {snapshotList.map((snap) => (
                              <tr key={`snapshot:${snap.id}`} class={tableRow()}>
                                <td class={tableCell()} title={absoluteTime(snap.createdAt)}>
                                  {timeAgo(snap.createdAt)}
                                </td>
                                <td class={tableCell()}>
                                  {snap.note === "" ? <Muted>—</Muted> : snap.note}
                                </td>
                                <td class={tableCell()}>{bytes(snap.sizeBytes)}</td>
                                <td class={tableCell()}>
                                  <Toolbar>
                                    <button
                                      type="button"
                                      class={button({ variant: "outline", size: "sm" })}
                                      disabled={snapshotDownloadingId() === snap.id}
                                      onclick={() => void downloadSnapshot(snap)}
                                    >
                                      {snapshotDownloadingId() === snap.id
                                        ? "Preparing…"
                                        : "Download"}
                                    </button>
                                    {!canWrite ? null : (
                                      <button
                                        type="button"
                                        class={button({ variant: "outline", size: "sm" })}
                                        onclick={() => reviewSnapshot("restore", snap)}
                                      >
                                        Restore
                                      </button>
                                    )}
                                    {!canWrite ? null : (
                                      <button
                                        type="button"
                                        class={button({ variant: "outline", size: "sm" })}
                                        onclick={() => reviewSnapshot("delete", snap)}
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
                    </Panel>
                  )}
                  {snapshotList.length > 0 || snapshotCursorsCount > 0 ? (
                    <Toolbar>
                      <button
                        type="button"
                        class={button({ variant: "outline", size: "sm" })}
                        disabled={snapshotsLoading() || snapshotCursorsCount === 0}
                        onclick={() =>
                          void loadSnapshots(database().trim(), snapshotCursors().slice(0, -1))
                        }
                      >
                        Previous
                      </button>
                      <button
                        type="button"
                        class={button({ variant: "outline", size: "sm" })}
                        disabled={
                          snapshotsLoading() ||
                          snapshotNextCursor() === null ||
                          snapshotNextCursor() === undefined ||
                          snapshotNextCursor() === ""
                        }
                        onclick={() =>
                          void loadSnapshots(database().trim(), [
                            ...snapshotCursors(),
                            snapshotNextCursor() ?? "",
                          ])
                        }
                      >
                        Next
                      </button>
                      <Muted>Page {snapshotCursorsCount + 1}</Muted>
                    </Toolbar>
                  ) : null}
                </Stack>
              )}
            </Stack>
          ) : viewState === "schema" ? (
            currentSchema === null ? (
              <Panel>
                <Pad>
                  {loadingTables() || rowsLoading() ? (
                    <LoadingRows count={3} />
                  ) : (
                    <Muted>Pick a table to see its schema.</Muted>
                  )}
                </Pad>
              </Panel>
            ) : (
              <Stack>
                <SchemaBlock title="Columns">
                  <div class={tableContainer()}>
                    <table class={table()}>
                      <thead class={tableHeader()}>
                        <tr class={tableRow()}>
                          <th class={tableHead()}>Column</th>
                          <th class={tableHead()}>Type</th>
                          <th class={tableHead()}>Key</th>
                          <th class={tableHead()}>Null</th>
                          <th class={tableHead()}>Default</th>
                        </tr>
                      </thead>
                      <tbody class={tableBody()}>
                        {currentSchema.columns.map((column) => (
                          <tr key={`schema-col:${column.name}`} class={tableRow()}>
                            <td class={tableCell()}>
                              <MonoText>{column.name}</MonoText>
                            </td>
                            <td class={tableCell()}>{column.type === "" ? "—" : column.type}</td>
                            <td class={tableCell()}>{column.pk > 0 ? `PK ${column.pk}` : "—"}</td>
                            <td class={tableCell()}>{column.notNull ? "NOT NULL" : "NULL"}</td>
                            <td class={tableCell()}>
                              {column.defaultValue === null || column.defaultValue === undefined ? (
                                <Muted>—</Muted>
                              ) : (
                                <MonoText wrap>{column.defaultValue}</MonoText>
                              )}
                            </td>
                          </tr>
                        ))}
                      </tbody>
                    </table>
                  </div>
                </SchemaBlock>
                <SchemaBlock title="Indexes">
                  {currentSchema.indexes.length === 0 ? (
                    <Muted>No indexes.</Muted>
                  ) : (
                    <div class={tableContainer()}>
                      <table class={table()}>
                        <thead class={tableHeader()}>
                          <tr class={tableRow()}>
                            <th class={tableHead()}>Name</th>
                            <th class={tableHead()}>Unique</th>
                            <th class={tableHead()}>Columns</th>
                          </tr>
                        </thead>
                        <tbody class={tableBody()}>
                          {currentSchema.indexes.map((index) => (
                            <tr key={`schema-index:${index.name}`} class={tableRow()}>
                              <td class={tableCell()}>
                                <MonoText>{index.name}</MonoText>
                              </td>
                              <td class={tableCell()}>{index.unique ? "Yes" : "No"}</td>
                              <td class={tableCell()}>{index.columns.join(", ")}</td>
                            </tr>
                          ))}
                        </tbody>
                      </table>
                    </div>
                  )}
                </SchemaBlock>
                <SchemaBlock title="Foreign keys">
                  {currentSchema.foreignKeys.length === 0 ? (
                    <Muted>No foreign keys.</Muted>
                  ) : (
                    <div class={tableContainer()}>
                      <table class={table()}>
                        <thead class={tableHeader()}>
                          <tr class={tableRow()}>
                            <th class={tableHead()}>From</th>
                            <th class={tableHead()}>Table</th>
                            <th class={tableHead()}>To</th>
                          </tr>
                        </thead>
                        <tbody class={tableBody()}>
                          {currentSchema.foreignKeys.map((fk) => (
                            <tr
                              key={`schema-fk:${fk.from}:${fk.table}:${fk.to}`}
                              class={tableRow()}
                            >
                              <td class={tableCell()}>{fk.from}</td>
                              <td class={tableCell()}>{fk.table}</td>
                              <td class={tableCell()}>{fk.to}</td>
                            </tr>
                          ))}
                        </tbody>
                      </table>
                    </div>
                  )}
                </SchemaBlock>
                {currentSchema.sql === null || currentSchema.sql === undefined ? null : (
                  <SchemaBlock title="SQL">
                    <PreBlock text={currentSchema.sql} label="Schema SQL" />
                  </SchemaBlock>
                )}
              </Stack>
            )
          ) : (
            <Stack>
              {currentRows === null ? (
                <Panel>
                  <Pad>
                    {loadingTables() || rowsLoading() ? (
                      <LoadingRows count={4} />
                    ) : (
                      <Muted>Pick a table to browse rows.</Muted>
                    )}
                  </Pad>
                </Panel>
              ) : (
                <Stack>
                  <Panel>
                    <Pad>
                      <Toolbar>
                        <div class={stylex.attrs(styles.searchWrap).class}>
                          <input
                            id="d1-search"
                            class={`${input()} ${stylex.attrs(styles.searchInput).class}`}
                            type="text"
                            placeholder="Search all columns"
                            autocomplete="off"
                            spellcheck={false}
                            value={searchDraft()}
                            oninput={(event) =>
                              searchDraft.set((event.target as HTMLInputElement).value)
                            }
                            onkeydown={(event) => {
                              if (event.key === "Enter") {
                                event.preventDefault();
                                applySearch(searchDraft());
                              }
                            }}
                          />
                          <button
                            type="button"
                            class={button({ variant: "outline", size: "sm" })}
                            disabled={rowsLoading()}
                            onclick={() => applySearch(searchDraft())}
                          >
                            Search
                          </button>
                          {search() === "" ? null : (
                            <button
                              type="button"
                              class={button({ variant: "ghost", size: "sm" })}
                              disabled={rowsLoading()}
                              onclick={() => applySearch("")}
                            >
                              Clear
                            </button>
                          )}
                        </div>
                        <Muted>
                          {currentRows.total} rows · page {currentRows.page + 1} of {totalPages}
                        </Muted>
                        {!canWrite ? null : (
                          <button type="button" class={button({ size: "sm" })} onclick={openInsert}>
                            Insert row
                          </button>
                        )}
                      </Toolbar>
                    </Pad>
                  </Panel>
                  {currentRows.rows.length === 0 && !insertActive ? (
                    <Panel>
                      <Pad>
                        <Blank
                          text={
                            search().trim() === ""
                              ? "No rows in this table."
                              : "No rows match this search."
                          }
                          cli={
                            search().trim() === ""
                              ? `cello d1 execute ${database()} "INSERT ..."`
                              : undefined
                          }
                        />
                      </Pad>
                    </Panel>
                  ) : (
                    <Panel>
                      <div class={tableContainer()}>
                        <table class={table()}>
                          <thead class={tableHeader()}>
                            <tr class={tableRow()}>
                              {currentRows.columns.map((name) => (
                                <th key={`d1-col:${name}`} class={tableHead()}>
                                  <button
                                    type="button"
                                    class={button({ variant: "ghost", size: "sm" })}
                                    title={`Sort by ${name}`}
                                    onclick={() => sortBy(name)}
                                  >
                                    {name}
                                    {sortColumn() === name ? (sortDesc() ? " ↓" : " ↑") : ""}
                                  </button>
                                </th>
                              ))}
                              {!canWrite ? null : <TableActionsHead />}
                            </tr>
                          </thead>
                          <tbody class={tableBody()}>
                            {insertActive ? (
                              <tr class={tableRow()}>
                                <td class={tableCell()} colspan={columnCount}>
                                  <RowEditor
                                    columns={currentSchema?.columns ?? []}
                                    op="insert"
                                    drafts={drafts()}
                                    saving={editorSaving}
                                    error={editorError}
                                    onChangeText={onChangeDraft}
                                    onToggleNull={onToggleNull}
                                    onSave={() => void sendEdit()}
                                    onCancel={cancelEdit}
                                  />
                                </td>
                              </tr>
                            ) : null}
                            {currentRows.rows.flatMap((cells, index) => {
                              const editingThis = editorOp === "update" && editIndex() === index;
                              const row = (
                                <tr key={`d1-row:${currentRows.page}:${index}`} class={tableRow()}>
                                  {cells.map((cell, position) => {
                                    const formatted = formatCell(cell);
                                    return (
                                      <td key={`d1-cell:${index}:${position}`} class={tableCell()}>
                                        {formatted.isNull ? (
                                          <span class={stylex.attrs(styles.nullCell).class}>
                                            NULL
                                          </span>
                                        ) : formatted.isEmpty ? (
                                          <Muted>(empty)</Muted>
                                        ) : (
                                          formatted.text
                                        )}
                                      </td>
                                    );
                                  })}
                                  {!canWrite ? null : (
                                    <td class={tableCell()}>
                                      <Toolbar>
                                        <button
                                          type="button"
                                          class={button({ variant: "outline", size: "sm" })}
                                          onclick={() => openEdit(index)}
                                        >
                                          Edit
                                        </button>
                                        <button
                                          type="button"
                                          class={button({ variant: "outline", size: "sm" })}
                                          onclick={() => reviewDelete(index)}
                                        >
                                          Delete
                                        </button>
                                      </Toolbar>
                                    </td>
                                  )}
                                </tr>
                              );
                              if (!editingThis) {
                                return [row];
                              }
                              return [
                                row,
                                <tr key={`d1-edit:${currentRows.page}:${index}`} class={tableRow()}>
                                  <td class={tableCell()} colspan={columnCount}>
                                    <RowEditor
                                      columns={currentSchema?.columns ?? []}
                                      op="update"
                                      drafts={drafts()}
                                      saving={editorSaving}
                                      error={editorError}
                                      onChangeText={onChangeDraft}
                                      onToggleNull={onToggleNull}
                                      onSave={() => void sendEdit()}
                                      onCancel={cancelEdit}
                                    />
                                  </td>
                                </tr>,
                              ];
                            })}
                          </tbody>
                        </table>
                      </div>
                    </Panel>
                  )}
                  <Toolbar>
                    <button
                      type="button"
                      class={button({ variant: "outline", size: "sm" })}
                      disabled={rowsLoading() || currentRows.page === 0}
                      onclick={() => void loadRows(page() - 1)}
                    >
                      Previous
                    </button>
                    <button
                      type="button"
                      class={button({ variant: "outline", size: "sm" })}
                      disabled={rowsLoading() || page() + 1 >= totalPages}
                      onclick={() => void loadRows(page() + 1)}
                    >
                      Next
                    </button>
                    <Muted>
                      {currentRows.total} rows · page {currentRows.page + 1} of {totalPages}
                    </Muted>
                  </Toolbar>
                </Stack>
              )}
            </Stack>
          )}
        </Section>
      </TwoPane>
      <ConfirmDialog
        open={confirmOpen}
        title="Delete row?"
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
      <ConfirmDialog
        open={action !== null}
        title={action?.kind === "restore" ? "Restore snapshot?" : "Delete snapshot?"}
        description={
          action === null
            ? ""
            : action.kind === "restore"
              ? `Restore the snapshot from ${absoluteTime(action.snapshot.createdAt)} (${bytes(action.snapshot.sizeBytes)})? This replaces ${database()} with the dump and saves a pre-restore snapshot first.`
              : `Delete snapshot ${action.snapshot.id} from ${database()}?`
        }
        confirmLabel={action?.kind === "restore" ? "Restore snapshot" : "Delete snapshot"}
        busy={snapshotWorking()}
        error={snapshotError()}
        onConfirm={() => void runSnapshotAction()}
        onClose={() => {
          if (!snapshotWorking()) {
            snapshotAction.set(null);
            snapshotError.set(null);
          }
        }}
      />
    </Stack>
  );
}
