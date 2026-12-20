// Unit tests for the data-view helpers: value rendering keeps NULL
// distinct from `""`, row identity follows the PK, and the client-side
// upload guard mirrors the runner's default cap.

import { describe, expect, test } from "vite-plus/test";

import {
  challengeName,
  formatCell,
  insertDrafts,
  insertValues,
  isBlobText,
  pkColumns,
  R2_MULTI_DELETE_MAX,
  R2_UPLOAD_CAP_BYTES,
  rowKey,
  uploadSizeError,
} from "./model.ts";

describe("formatCell", () => {
  test("NULL, empty string, and text render distinctly", () => {
    expect(formatCell(null)).toEqual({ text: "NULL", isNull: true, isEmpty: false });
    expect(formatCell("")).toEqual({ text: "(empty)", isNull: false, isEmpty: true });
    expect(formatCell("hi")).toEqual({ text: "hi", isNull: false, isEmpty: false });
  });

  test("long text truncates with an ellipsis", () => {
    const long = "x".repeat(200);
    const formatted = formatCell(long);
    expect(formatted.isNull).toBe(false);
    expect(formatted.text.endsWith("…")).toBe(true);
    expect(formatted.text.length).toBe(161);
  });
});

describe("isBlobText", () => {
  test("matches cello hex blobs only", () => {
    expect(isBlobText("x'00ff'")).toBe(true);
    expect(isBlobText("x''")).toBe(true);
    expect(isBlobText("00ff")).toBe(false);
    expect(isBlobText("x'zz'")).toBe(false);
  });
});

describe("rowKey", () => {
  const columns = [
    { name: "id", type: "INTEGER", notNull: true, pk: 1 },
    { name: "email", type: "TEXT", notNull: false, pk: 0 },
  ];

  test("uses PK columns when the table has a key", () => {
    expect(rowKey(columns, { id: "7", email: "a@b.c" })).toEqual({ id: "7" });
  });

  test("falls back to every column without a PK", () => {
    const wide = columns.map((column) => ({ ...column, pk: 0 }));
    expect(rowKey(wide, { id: "7", email: null })).toEqual({ id: "7", email: null });
  });

  test("orders composite keys by pk slot", () => {
    const composite = [
      { name: "b", type: "TEXT", notNull: true, pk: 2 },
      { name: "a", type: "TEXT", notNull: true, pk: 1 },
    ];
    expect(pkColumns(composite)).toEqual(["a", "b"]);
  });
});

describe("upload guard", () => {
  test("refuses past the runner default cap, allows at it", () => {
    expect(R2_UPLOAD_CAP_BYTES).toBe(104_857_600);
    expect(R2_MULTI_DELETE_MAX).toBe(100);
    expect(uploadSizeError(R2_UPLOAD_CAP_BYTES)).toBeNull();
    expect(uploadSizeError(R2_UPLOAD_CAP_BYTES + 1)).not.toBeNull();
  });

  test("challenge name prefixes the label", () => {
    expect(challengeName("app.example.com")).toBe("_noite-challenge.app.example.com");
  });
});

describe("insert drafts and values", () => {
  const columns = [
    { name: "id", type: "INTEGER", notNull: true, pk: 1 },
    { name: "email", type: "TEXT", notNull: true, pk: 0 },
  ];

  test("fresh inserts start editable and untouched, so DDL defaults apply", () => {
    expect(insertDrafts(columns)).toEqual({
      id: { isNull: false, text: "", touched: false },
      email: { isNull: false, text: "", touched: false },
    });
    // Nothing touched means nothing to send: the autoincrement PK and
    // every default stay server-side instead of going out as `""`/NULL.
    expect(insertValues(columns, insertDrafts(columns))).toEqual({});
  });

  test("only touched fields travel; empty key text is omitted, explicit NULL sends", () => {
    expect(
      insertValues(columns, {
        ...insertDrafts(columns),
        email: { isNull: false, text: "a@b.c", touched: true },
      }),
    ).toEqual({ email: "a@b.c" });
    // Touched-then-cleared PK: omit so the row autoincrements instead of
    // failing with SQLITE_MISMATCH on `''`.
    expect(
      insertValues(columns, {
        ...insertDrafts(columns),
        id: { isNull: false, text: "", touched: true },
        email: { isNull: false, text: "a@b.c", touched: true },
      }),
    ).toEqual({ email: "a@b.c" });
    // Explicit NULL is a value, not an empty field — it sends, including
    // for the integer PK (which then autoincrements server-side).
    expect(
      insertValues(columns, {
        ...insertDrafts(columns),
        id: { isNull: true, text: "", touched: true },
        email: { isNull: true, text: "", touched: true },
      }),
    ).toEqual({ id: null, email: null });
  });
});
