import { expect, test } from "vite-plus/test";
import { render, renderHtml } from "ilha/test";

import {
  AreaChart,
  areaGeometry,
  bucketIndexForPointer,
  filterLogs,
  formatBucketTime,
  formatTickValue,
  niceMax,
  parseLogEntry,
  parseLogFrameData,
  parseLogLine,
  statusClass,
  yTicks,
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

test("bucketIndexForPointer maps pointer positions across buckets", () => {
  expect(bucketIndexForPointer(100, 100, 400, 4)).toBe(0);
  expect(bucketIndexForPointer(250, 100, 400, 4)).toBe(1);
  expect(bucketIndexForPointer(350, 100, 400, 4)).toBe(2);
  expect(bucketIndexForPointer(499, 100, 400, 4)).toBe(3);
  expect(bucketIndexForPointer(50, 100, 400, 4)).toBe(0);
  expect(bucketIndexForPointer(900, 100, 400, 4)).toBe(3);
  expect(bucketIndexForPointer(100, 100, 1, 1)).toBe(0);
  expect(bucketIndexForPointer(100.5, 100, 1, 1)).toBe(0);
  expect(bucketIndexForPointer(9999, 100, 1, 1)).toBe(0);
  expect(bucketIndexForPointer(-50, 0, 400, 4)).toBe(0);
  expect(bucketIndexForPointer(1000, 0, 400, 4)).toBe(3);
});

test("bucketIndexForPointer returns null for empty or zero-width plots", () => {
  expect(bucketIndexForPointer(100, 0, 400, 0)).toBeNull();
  expect(bucketIndexForPointer(100, 0, 0, 4)).toBeNull();
  expect(bucketIndexForPointer(100, 0, 1, 0)).toBeNull();
});

test("yTicks divides the scale into zero, midpoint and max", () => {
  expect(yTicks(10)).toEqual([0, 5, 10]);
  expect(yTicks(1)).toEqual([0, 0.5, 1]);
  expect(yTicks(niceMax([7]))).toEqual([0, 5, 10]);
  expect(yTicks(niceMax([3]))).toEqual([0, 2.5, 5]);
  expect(yTicks(niceMax([120]))).toEqual([0, 100, 200]);
});

test("formatTickValue appends a unit to compact numbers or defers to valueFormat", () => {
  expect(formatTickValue(0)).toBe("0");
  expect(formatTickValue(10)).toBe("10");
  expect(formatTickValue(1500)).toBe("1.5K");
  expect(formatTickValue(10, "ms")).toBe("10 ms");
  expect(formatTickValue(1500, "req")).toBe("1.5K req");
  expect(formatTickValue(50, "ms", (value) => `${value}%`)).toBe("50%");
  expect(formatTickValue(0, "ms", (value) => `${value}%`)).toBe("0%");
});

test("formatBucketTime shows local HH:mm up to a day and MMM d, HH:mm beyond", () => {
  const morning = new Date(2026, 0, 2, 3, 4, 0).getTime();
  const afternoon = new Date(2026, 11, 17, 14, 5, 0).getTime();
  expect(formatBucketTime(morning, 60_000)).toBe("03:04");
  expect(formatBucketTime(morning, 86_400_000)).toBe("03:04");
  expect(formatBucketTime(morning, 86_400_001)).toBe("Jan 2, 03:04");
  expect(formatBucketTime(afternoon, 86_400_001)).toBe("Dec 17, 14:05");
});

test("formatBucketTime returns an empty string for invalid inputs", () => {
  const ts = new Date(2026, 0, 2, 3, 4, 0).getTime();
  expect(formatBucketTime(Number.NaN, 60_000)).toBe("");
  expect(formatBucketTime(ts, Number.NaN)).toBe("");
  expect(formatBucketTime(Number.POSITIVE_INFINITY, 60_000)).toBe("");
  expect(formatBucketTime(ts, Number.POSITIVE_INFINITY)).toBe("");
  expect(formatBucketTime(9_000_000_000_000_000, 60_000)).toBe("");
});

test("AreaChart renders a focusable labelled plot and legend", async () => {
  const html = await renderHtml(
    () => (
      <AreaChart
        label="Requests per minute"
        series={[
          { name: "Humans", tone: "chart1", values: [10, 20] },
          { name: "Bots", tone: "chart2", values: [5, 5] },
        ]}
      />
    ),
    { markers: false, snapshot: false },
  );
  expect(html).toContain('role="group"');
  expect(html).toMatch(/tabindex="0"/i);
  expect(html).toContain('role="img"');
  expect(html).toContain('aria-label="Requests per minute"');
  expect(html).toContain(
    'aria-label="Requests per minute. Use arrow keys to inspect values, Escape to clear."',
  );
  expect(html).toContain("Humans");
  expect(html).toContain("Bots");
  expect(html).not.toContain('role="tooltip"');
});

test("AreaChart tooltip shows the local time, series names, values and extra", async () => {
  const t0 = new Date(2026, 0, 2, 3, 4, 0).getTime();
  const t1 = t0 + 60_000;
  const ui = render(() => (
    <AreaChart
      label="Traffic"
      timestamps={[t0, t1]}
      unit="ms"
      tooltipExtra={(index) => (index === 0 ? "Peak load" : null)}
      series={[
        { name: "Humans", tone: "chart1", values: [10, 30] },
        { name: "Bots", tone: "chart2", values: [20, 40] },
      ]}
    />
  ));
  try {
    await ui.settled();
    const wrapper = ui.query<HTMLElement>('[role="group"]');
    expect(wrapper).not.toBeNull();
    if (!wrapper) {
      return;
    }
    Object.defineProperty(wrapper, "getBoundingClientRect", {
      configurable: true,
      value: () => ({
        bottom: 160,
        height: 160,
        left: 0,
        right: 600,
        top: 0,
        width: 600,
        x: 0,
        y: 0,
      }),
    });

    expect(ui.query('[role="tooltip"]')).toBeNull();
    await ui.dispatch(
      '[role="group"]',
      new MouseEvent("pointermove", { bubbles: true, clientX: 10 }),
    );
    expect(ui.query('[role="tooltip"]')).not.toBeNull();
    const first = ui.query('[role="tooltip"]')?.textContent ?? "";
    expect(first).toContain("03:04");
    expect(first).not.toContain("03:05");
    expect(first).toContain("Humans");
    expect(first).toContain("10 ms");
    expect(first).toContain("Bots");
    expect(first).toContain("20 ms");
    expect(first).toContain("Peak load");

    await ui.dispatch(
      '[role="group"]',
      new MouseEvent("pointermove", { bubbles: true, clientX: 599 }),
    );
    const second = ui.query('[role="tooltip"]')?.textContent ?? "";
    expect(second).toContain("03:05");
    expect(second).not.toContain("03:04");
    expect(second).toContain("30 ms");
    expect(second).toContain("40 ms");
    expect(second).not.toContain("Peak load");

    await ui.dispatch('[role="group"]', new MouseEvent("pointerleave"));
    expect(ui.query('[role="tooltip"]')).toBeNull();
  } finally {
    ui.unmount();
  }
});

test("AreaChart keyboard navigation inspects values and Escape clears the tooltip", async () => {
  const t0 = new Date(2026, 0, 2, 3, 4, 0).getTime();
  const t1 = t0 + 60_000;
  const ui = render(() => (
    <AreaChart
      label="Traffic"
      timestamps={[t0, t1]}
      series={[
        { name: "Humans", tone: "chart1", values: [10, 30] },
        { name: "Bots", tone: "chart2", values: [20, 40] },
      ]}
    />
  ));
  try {
    await ui.settled();
    const wrapper = ui.query<HTMLElement>('[role="group"]');
    expect(wrapper).not.toBeNull();
    if (!wrapper) {
      return;
    }
    wrapper.focus();
    expect(document.activeElement).toBe(wrapper);

    await ui.dispatch(
      '[role="group"]',
      new KeyboardEvent("keydown", { bubbles: true, key: "ArrowRight" }),
    );
    expect(ui.query('[role="tooltip"]')).not.toBeNull();
    const initial = ui.query('[role="tooltip"]')?.textContent ?? "";
    expect(initial).toContain("Humans");
    expect(initial).toContain("Bots");
    expect(initial).toContain("03:04");

    await ui.dispatch(
      '[role="group"]',
      new KeyboardEvent("keydown", { bubbles: true, key: "ArrowRight" }),
    );
    const next = ui.query('[role="tooltip"]')?.textContent ?? "";
    expect(next).toContain("03:05");
    expect(next).toContain("30");
    expect(next).toContain("40");

    await ui.dispatch(
      '[role="group"]',
      new KeyboardEvent("keydown", { bubbles: true, key: "ArrowLeft" }),
    );
    expect(ui.query('[role="tooltip"]')?.textContent).toContain("03:04");

    await ui.dispatch(
      '[role="group"]',
      new KeyboardEvent("keydown", { bubbles: true, key: "Home" }),
    );
    const home = ui.query('[role="tooltip"]')?.textContent ?? "";
    expect(home).toContain("03:04");
    expect(home).not.toContain("03:05");
    expect(home).toContain("10");
    expect(home).toContain("20");

    await ui.dispatch(
      '[role="group"]',
      new KeyboardEvent("keydown", { bubbles: true, key: "End" }),
    );
    const end = ui.query('[role="tooltip"]')?.textContent ?? "";
    expect(end).toContain("03:05");
    expect(end).not.toContain("03:04");
    expect(end).toContain("30");
    expect(end).toContain("40");

    await ui.dispatch(
      '[role="group"]',
      new KeyboardEvent("keydown", { bubbles: true, key: "Escape" }),
    );
    expect(ui.query('[role="tooltip"]')).toBeNull();
  } finally {
    ui.unmount();
  }
});
