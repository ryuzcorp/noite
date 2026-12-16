// Pure logic tests for the data console: SQL read/write classification,
// KV cursor paging, and KV value rendering choice (JSON/text/hex).

import { describe, expect, test } from "vite-plus/test";

import {
  classifySql,
  formatHexDump,
  kvAdvance,
  kvCanPrev,
  kvCurrentCursor,
  kvHasNext,
  kvPageNumber,
  kvResetPaging,
  kvRetreat,
  kvValueRender,
} from "./api-data.ts";

const encoder = new TextEncoder();

function utf8(text: string): Uint8Array {
  return encoder.encode(text);
}

describe("classifySql", () => {
  test("read-only statements", () => {
    expect(classifySql("SELECT * FROM users")).toBe("read");
    expect(classifySql("  select 1;")).toBe("read");
    expect(classifySql("-- leading comment\nSELECT 1")).toBe("read");
    expect(classifySql("/* block */ SELECT 'DELETE FROM users'")).toBe("read");
    expect(classifySql("SELECT '-- not a comment'")).toBe("read");
    expect(classifySql("VALUES (1, 2)")).toBe("read");
    expect(classifySql("EXPLAIN QUERY PLAN SELECT 1")).toBe("read");
    expect(classifySql("PRAGMA table_info(users)")).toBe("read");
    expect(classifySql("WITH cte AS (SELECT 1) SELECT * FROM cte")).toBe("read");
    expect(
      classifySql(
        "WITH RECURSIVE x(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM x) SELECT * FROM x",
      ),
    ).toBe("read");
    expect(
      classifySql("WITH a AS (SELECT 1), b(c) AS NOT MATERIALIZED (SELECT 2) SELECT * FROM a, b"),
    ).toBe("read");
  });

  test("mutating statements", () => {
    expect(classifySql("INSERT INTO users (name) VALUES ('a')")).toBe("write");
    expect(classifySql("update users set name = 'b'")).toBe("write");
    expect(classifySql("DELETE FROM users")).toBe("write");
    expect(classifySql("CREATE TABLE t (id INTEGER)")).toBe("write");
    expect(classifySql("DROP TABLE t")).toBe("write");
    expect(classifySql("ALTER TABLE t ADD COLUMN c TEXT")).toBe("write");
    expect(classifySql("REPLACE INTO t VALUES (1)")).toBe("write");
    expect(classifySql("PRAGMA user_version = 1")).toBe("write");
    expect(classifySql("/* note */ UPDATE t SET x = 1")).toBe("write");
    expect(classifySql("WITH cte AS (SELECT 1) DELETE FROM users")).toBe("write");
    expect(classifySql("WITH cte AS (SELECT 1) INSERT INTO t SELECT * FROM cte")).toBe("write");
  });

  test("empty and comment-only input", () => {
    expect(classifySql("")).toBe("empty");
    expect(classifySql("   \n\t")).toBe("empty");
    expect(classifySql("-- just a comment\n")).toBe("empty");
    expect(classifySql("/* block only */")).toBe("empty");
    expect(classifySql(";")).toBe("empty");
    expect(classifySql(";;")).toBe("empty");
  });

  test("unparseable WITH defaults to write", () => {
    expect(classifySql("WITH broken AS")).toBe("write");
  });
});

describe("KV paging model", () => {
  test("starts on page 1 with no cursor", () => {
    const paging = kvResetPaging();
    expect(kvCurrentCursor(paging)).toBeUndefined();
    expect(kvPageNumber(paging)).toBe(1);
    expect(kvCanPrev(paging)).toBe(false);
    expect(kvHasNext(undefined)).toBe(false);
    expect(kvHasNext(null)).toBe(false);
    expect(kvHasNext("")).toBe(false);
    expect(kvHasNext("cursor-1")).toBe(true);
  });

  test("advance pushes cursors, retreat pops them, and state stays immutable", () => {
    const page1 = kvResetPaging();
    const page2 = kvAdvance(page1, "next-1");
    expect(page1.cursors).toEqual([]);
    expect(page2.cursors).toEqual(["next-1"]);
    expect(kvCurrentCursor(page2)).toBe("next-1");
    expect(kvPageNumber(page2)).toBe(2);
    expect(kvCanPrev(page2)).toBe(true);

    const page3 = kvAdvance(page2, "next-2");
    expect(page3.cursors).toEqual(["next-1", "next-2"]);
    expect(kvCurrentCursor(page3)).toBe("next-2");
    expect(kvPageNumber(page3)).toBe(3);

    const backTo2 = kvRetreat(page3);
    expect(backTo2.cursors).toEqual(["next-1"]);
    expect(kvCurrentCursor(backTo2)).toBe("next-1");

    const backTo1 = kvRetreat(backTo2);
    expect(backTo1.cursors).toEqual([]);
    expect(kvCurrentCursor(backTo1)).toBeUndefined();
    expect(kvPageNumber(backTo1)).toBe(1);
    expect(kvRetreat(backTo1)).toBe(backTo1);
  });

  test("advancing without a next cursor is a no-op", () => {
    const paging = kvAdvance(kvResetPaging(), "a");
    expect(kvAdvance(paging, null)).toBe(paging);
    expect(kvAdvance(paging, "")).toBe(paging);
    expect(kvAdvance(paging, undefined)).toBe(paging);
  });
});

describe("KV value rendering choice", () => {
  test("JSON content type pretty-prints valid JSON", () => {
    const result = kvValueRender({
      contentType: "application/json; charset=utf-8",
      bytes: utf8('{"a":1,"nested":{"ok":true}}'),
    });
    expect(result.mode).toBe("json");
    expect(result.display).toBe('{\n  "a": 1,\n  "nested": {\n    "ok": true\n  }\n}');
    expect(result.size).toBe(28);
    expect(result.truncated).toBe(false);
  });

  test("invalid JSON falls back to text", () => {
    const result = kvValueRender({
      contentType: "application/json",
      bytes: utf8("{not json"),
    });
    expect(result.mode).toBe("text");
    expect(result.display).toBe("{not json");
  });

  test("text content type renders decoded UTF-8", () => {
    const result = kvValueRender({
      contentType: "text/plain; charset=utf-8",
      bytes: utf8("hello\nworld"),
    });
    expect(result.mode).toBe("text");
    expect(result.display).toBe("hello\nworld");
  });

  test("missing or octet-stream type sniffs printable text", () => {
    expect(kvValueRender({ contentType: "", bytes: utf8("plain") }).mode).toBe("text");
    expect(
      kvValueRender({ contentType: "application/octet-stream", bytes: utf8("plain") }).mode,
    ).toBe("text");
  });

  test("binary bytes become a hex dump and keep the truncated flag", () => {
    const bytes = new Uint8Array([0x00, 0x01, 0x41, 0xff]);
    const result = kvValueRender({
      contentType: "application/octet-stream",
      bytes,
      truncated: true,
    });
    expect(result.mode).toBe("binary");
    expect(result.display.split("\n")[0]).toBe(`00000000  ${"00 01 41 ff".padEnd(47)}  ..A.`);
    expect(result.size).toBe(4);
    expect(result.truncated).toBe(true);
  });

  test("non-text content types and undecodable UTF-8 render as binary", () => {
    expect(
      kvValueRender({
        contentType: "image/png",
        bytes: new Uint8Array([0x89, 0x50, 0x4e, 0x47]),
      }).mode,
    ).toBe("binary");
    expect(
      kvValueRender({
        contentType: "text/plain",
        bytes: new Uint8Array([0xff, 0xfe, 0xfd]),
      }).mode,
    ).toBe("binary");
  });

  test("hex dump lines are capped with a byte-count footer", () => {
    const bytes = new Uint8Array(Array.from({ length: 32 }, (_, i) => i));
    const dump = formatHexDump(bytes, 16);
    const lines = dump.split("\n");
    expect(lines).toHaveLength(2);
    expect(lines[0]).toContain("00000000  00 01 02 03 04 05 06 07 08 09 0a 0b 0c 0d 0e 0f");
    expect(lines[1]).toBe("… 16 of 32 bytes shown");
  });
});
