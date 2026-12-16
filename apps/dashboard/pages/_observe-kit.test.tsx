import { expect, test } from "vite-plus/test";

import {
  areaGeometry,
  filterLogs,
  niceMax,
  parseLogEntry,
  parseLogFrameData,
  parseLogLine,
  statusClass,
} from "./_observe-kit.tsx";

test("parseLogLine extracts an ISO timestamp, level and message", () => {
  const row = parseLogLine("2026-12-16T12:34:56.789Z ERROR cello::x: boom");
  expect(row.ts).toBe("2026-12-16T12:34:56.789Z");
  expect(row.tsMs).toBe(Date.parse("2026-12-16T12:34:56.789Z"));
  expect(row.level).toBe("error");
  expect(row.message).toBe("ERROR cello::x: boom");
  expect(row.raw).toBe("2026-12-16T12:34:56.789Z ERROR cello::x: boom");
});

test("parseLogLine strips ANSI CSI sequences before classifying and displaying", () => {
  const row = parseLogLine("\u001b[33m2026-12-16T00:00:00Z WARN worker: slow\u001b[0m");
  expect(row.ts).toBe("2026-12-16T00:00:00.000Z");
  expect(row.level).toBe("warn");
  expect(row.message).toBe("WARN worker: slow");
});

test("parseLogLine lets cell_console's console method override the tracing level", () => {
  const error = parseLogLine("INFO cell_console: ERROR something failed");
  expect(error.level).toBe("error");
  expect(error.message).toBe("INFO cell_console: ERROR something failed");
  const logged = parseLogLine("INFO cell_console: LOG hello");
  expect(logged.level).toBe("info");
});

test("parseLogLine treats unprefixed lines as info with no timestamp", () => {
  const row = parseLogLine("plain console output");
  expect(row.ts).toBeNull();
  expect(row.tsMs).toBeNull();
  expect(row.level).toBe("info");
  expect(row.message).toBe("plain console output");
});

test("parseLogEntry uses the journal timestamp and stream with the line classifier", () => {
  const row = parseLogEntry({
    body: "2026-12-16T00:00:00Z ERROR handler: failed",
    seq: 7,
    stream: "stderr",
    tsUs: 1_700_000_000_123_000,
  });
  expect(row.seq).toBe(7);
  expect(row.stream).toBe("stderr");
  expect(row.tsMs).toBe(1_700_000_000_123);
  expect(row.ts).toBe(new Date(1_700_000_000_123).toISOString());
  expect(row.level).toBe("error");
  expect(row.message).toBe("ERROR handler: failed");
});

test("parseLogFrameData accepts a JSON string snapshot and falls back to one raw line", () => {
  expect(parseLogFrameData(JSON.stringify(["first", "second"]))).toEqual({
    kind: "snapshot",
    lines: ["first", "second"],
  });
  expect(parseLogFrameData("plain frame line")).toEqual({
    kind: "line",
    line: "plain frame line",
  });
  expect(parseLogFrameData(JSON.stringify({ message: "not a snapshot" }))).toEqual({
    kind: "line",
    line: JSON.stringify({ message: "not a snapshot" }),
  });
});

test("filterLogs applies level and case-insensitive text filters", () => {
  const rows = [
    parseLogLine("2026-12-16T00:00:00Z ERROR boom happened"),
    parseLogLine("2026-12-16T00:00:01Z WARN slow request"),
    parseLogLine("plain line"),
  ];
  expect(filterLogs(rows, { level: "error", query: "" })).toHaveLength(1);
  expect(filterLogs(rows, { level: "warn", query: "SLOW" })[0]?.level).toBe("warn");
  expect(filterLogs(rows, { level: "all", query: "BOOM" })).toHaveLength(1);
  expect(filterLogs(rows, { level: "warn", query: "boom" })).toHaveLength(0);
  expect(filterLogs(rows, { level: "all", query: "   " })).toHaveLength(3);
});

test("statusClass buckets HTTP status codes by class", () => {
  expect(statusClass(200)).toBe("2xx");
  expect(statusClass(304)).toBe("3xx");
  expect(statusClass(404)).toBe("4xx");
  expect(statusClass(503)).toBe("5xx");
  expect(statusClass(101)).toBe("other");
  expect(statusClass(Number.NaN)).toBe("other");
});

test("niceMax rounds up to a 1, 2 or 5 power-of-ten ceiling", () => {
  expect(niceMax([])).toBe(1);
  expect(niceMax([0, 0])).toBe(1);
  expect(niceMax([-5])).toBe(1);
  expect(niceMax([3])).toBe(5);
  expect(niceMax([7])).toBe(10);
  expect(niceMax([100])).toBe(100);
  expect(niceMax([15, 25])).toBe(50);
});

test("areaGeometry stacks humans under bots against a shared max", () => {
  const geometry = areaGeometry(
    [
      { name: "Humans", tone: "chart1", values: [10, 20] },
      { name: "Bots", tone: "chart2", values: [5, 5] },
    ],
    { width: 100, height: 100, padY: 10 },
  );
  expect(geometry.max).toBe(50);
  expect(geometry.layers).toHaveLength(2);
  expect(geometry.layers[0]?.line).toBe("0.00,74.00 100.00,58.00");
  expect(geometry.layers[0]?.area).toBe("0.00,74.00 100.00,58.00 100.00,90.00 0.00,90.00");
  expect(geometry.layers[1]?.line).toBe("0.00,66.00 100.00,50.00");
  expect(geometry.layers[1]?.area).toBe("0.00,66.00 100.00,50.00 100.00,58.00 0.00,74.00");
});

test("areaGeometry keeps zero and negative values on the baseline", () => {
  const zero = areaGeometry(
    [
      { name: "A", tone: "chart1", values: [0, 0] },
      { name: "B", tone: "chart2", values: [0, 0] },
    ],
    { width: 100, height: 100, padY: 10 },
  );
  expect(zero.max).toBe(1);
  expect(zero.layers[0]?.line).toBe("0.00,90.00 100.00,90.00");
  expect(zero.layers[1]?.area).toBe("0.00,90.00 100.00,90.00 100.00,90.00 0.00,90.00");
  const negative = areaGeometry([{ name: "Clamped", tone: "chart1", values: [-5, 3] }], {
    height: 100,
    padY: 10,
    width: 100,
  });
  expect(negative.max).toBe(5);
  expect(negative.layers[0]?.line).toBe("0.00,90.00 100.00,42.00");
});

test("areaGeometry overlays unstacked series on their own values and handles empty input", () => {
  const overlaid = areaGeometry(
    [
      { name: "Peak", tone: "chart1", values: [10, 10] },
      { name: "Average", tone: "chart2", values: [5, 5] },
    ],
    { height: 100, padY: 10, stacked: false, width: 100 },
  );
  expect(overlaid.max).toBe(10);
  expect(overlaid.layers[0]?.line).toBe("0.00,10.00 100.00,10.00");
  expect(overlaid.layers[1]?.line).toBe("0.00,50.00 100.00,50.00");
  const empty = areaGeometry([{ name: "None", tone: "chart1", values: [] }]);
  expect(empty.max).toBe(1);
  expect(empty.layers[0]).toEqual({ area: "", line: "" });
  const single = areaGeometry([{ name: "One", tone: "chart1", values: [5] }], {
    height: 100,
    padY: 10,
    width: 100,
  });
  expect(single.layers[0]?.line).toBe("0.00,10.00 100.00,10.00");
});
