// Pure helpers for the data views (D1 / R2 / domains): no JSX, no ilha,
// no fetch — unit-tested in `data.test.ts` against the runner wire
// contract (`apps/runner/openapi/v1.json`).

import type { D1Column } from "../_shared/runner/api.ts";

/** Mirrors the runner's `RUNNER_FAROL_R2_UPLOAD_CAP` default (100 MiB).
 * The server stays authoritative (it answers 413 past its own configured
 * cap); this only refuses an obviously doomed file before bytes move. */
export const R2_UPLOAD_CAP_BYTES = 104_857_600;

/** `POST .../data/r2/{bucket}/delete` takes at most 100 keys per call. */
export const R2_MULTI_DELETE_MAX = 100;

/** The DNS name a pending domain claim must prove. */
export function challengeName(hostname: string): string {
  return `_noite-challenge.${hostname}`;
}

/** Refuse an upload the runner would 413 before any byte moves. */
export function uploadSizeError(size: number): string | null {
  if (size > R2_UPLOAD_CAP_BYTES) {
    return `File is ${size} bytes; the runner cap is ${R2_UPLOAD_CAP_BYTES} bytes.`;
  }
  return null;
}

/** A blob ships as `x'…'` hex and is read-only in the editor. */
export function isBlobText(value: string): boolean {
  return /^x'[0-9a-f]*'$/iu.test(value);
}

export interface FormattedCell {
  text: string;
  isNull: boolean;
  isEmpty: boolean;
}

/** One D1 cell's row rendering: NULL and `""` are different values and
 * must read differently (the legacy editor treated empty as NULL;
 * this renders them differently instead). Long text truncates with an
 * ellipsis; the full value travels in the row editor. */
export function formatCell(cell: string | null): FormattedCell {
  if (cell === null) {
    return { text: "NULL", isNull: true, isEmpty: false };
  }
  if (cell === "") {
    return { text: "(empty)", isNull: false, isEmpty: true };
  }
  if (cell.length > 160) {
    return { text: `${cell.slice(0, 160)}…`, isNull: false, isEmpty: false };
  }
  return { text: cell, isNull: false, isEmpty: false };
}

/** PK column names ordered by their 1-based `pk` slot. */
export function pkColumns(columns: readonly D1Column[]): string[] {
  return columns
    .filter((column) => column.pk > 0)
    .sort((a, b) => a.pk - b.pk)
    .map((column) => column.name);
}

/** Row identity per the contract: the PK columns' current values, or every
 * column's value when the table has no PK. NULL-aware. */
export function rowKey(
  columns: readonly D1Column[],
  row: Record<string, string | null>,
): Record<string, string | null> {
  const pks = pkColumns(columns);
  const names = pks.length > 0 ? pks : columns.map((column) => column.name);
  const key: Record<string, string | null> = {};
  for (const name of names) {
    key[name] = row[name] ?? null;
  }
  return key;
}

/** One editor field: NULL and `""` are different values, and an untouched
 * insert field is omitted so the DDL default applies. */
export interface FieldDraft {
  text: string;
  isNull: boolean;
  touched: boolean;
}

/** Fresh-insert defaults: every field starts editable and untouched, so
 * the form needs no toggle pass and untouched fields (including the
 * autoincrement PK) are omitted from the write. NULL stays opt-in per
 * field. */
export function insertDrafts(columns: readonly D1Column[]): Record<string, FieldDraft> {
  const drafts: Record<string, FieldDraft> = {};
  for (const column of columns) {
    drafts[column.name] = { isNull: false, text: "", touched: false };
  }
  return drafts;
}

/** Values for an insert write: only touched fields travel, and `""`
 * never goes out for a key column (SQLite rejects `''` for an integer
 * PK where omitting the field autoincrements). An explicit NULL still
 * sends, which also triggers autoincrement for integer PKs. */
export function insertValues(
  columns: readonly D1Column[],
  drafts: Record<string, FieldDraft>,
): Record<string, string | null> {
  const values: Record<string, string | null> = {};
  for (const column of columns) {
    const draft = drafts[column.name];
    if (draft === undefined || !draft.touched) {
      continue;
    }
    if (column.pk > 0 && !draft.isNull && draft.text === "") {
      continue;
    }
    values[column.name] = draft.isNull ? null : draft.text;
  }
  return values;
}
