// Table tests for the reachability core: every row is one classification
// or backoff step, so runner outages, shed load, and refusals stay pinned.

import { describe, expect, test } from "vite-plus/test";
import { classifyStatus, nextAttempt, type ProbeOutcome, retryDelayMs } from "./reachability.ts";

describe("classifyStatus", () => {
  const cases: Array<[number, ProbeOutcome]> = [
    [200, "up"],
    [201, "up"],
    [400, "up"],
    [403, "up"],
    [404, "up"],
    [429, "up"],
    [401, "refused"],
    [500, "down"],
    [502, "down"],
    [503, "down"],
    [504, "down"],
    [520, "down"],
    [522, "down"],
    [527, "down"],
    [530, "down"],
    [599, "down"],
    [0, "up"],
  ];
  for (const [status, expected] of cases) {
    test(`status ${status} reads ${expected}`, () => {
      expect(classifyStatus(status)).toBe(expected);
    });
  }
});

describe("backoff", () => {
  test("attempts count consecutive failures", () => {
    expect(nextAttempt(0)).toBe(1);
    expect(nextAttempt(3)).toBe(4);
  });

  test("delays double from 1 s to a 15 s cap", () => {
    expect(retryDelayMs(1)).toBe(1000);
    expect(retryDelayMs(2)).toBe(2000);
    expect(retryDelayMs(3)).toBe(4000);
    expect(retryDelayMs(4)).toBe(8000);
    expect(retryDelayMs(5)).toBe(15_000);
    expect(retryDelayMs(6)).toBe(15_000);
    expect(retryDelayMs(100)).toBe(15_000);
  });

  test("attempt zero still waits the base delay", () => {
    expect(retryDelayMs(0)).toBe(1000);
  });
});
