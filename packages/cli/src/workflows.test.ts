import { describe, expect, test } from "vite-plus/test";

import {
  ciCancelPath,
  ciChecksPath,
  ciMigratePath,
  ciQueuePayload,
  ciRerunPath,
  ciRunLogPath,
  ciRunPath,
  ciRunStatusesPath,
  ciRunsPagePath,
  ciRunsPath,
  evaluateDoctor,
  parseCheckNames,
} from "./workflows.js";

describe("ci paths", () => {
  test("runs post to the project collection", () => {
    expect(ciRunsPath("p1")).toBe("/api/v1/projects/p1/ci/runs");
  });

  test("ids are escaped in every segment", () => {
    expect(ciRunPath("p/1", "r/1")).toBe(
      "/api/v1/projects/p%2F1/ci/runs/r%2F1"
    );
    expect(ciRunLogPath("p/1", "r/1")).toBe(
      "/api/v1/projects/p%2F1/ci/runs/r%2F1/log"
    );
    expect(ciRerunPath("p/1", "r/1")).toBe(
      "/api/v1/projects/p%2F1/ci/runs/r%2F1/rerun"
    );
    expect(ciCancelPath("p/1", "r/1")).toBe(
      "/api/v1/projects/p%2F1/ci/runs/r%2F1/cancel"
    );
    expect(ciRunStatusesPath("p/1", "r/1")).toBe(
      "/api/v1/projects/p%2F1/ci/runs/r%2F1/statuses"
    );
  });

  test("list pages with cursor and clamped limit", () => {
    expect(ciRunsPagePath("p1", { cursor: "", limit: "" })).toBe(
      "/api/v1/projects/p1/ci/runs"
    );
    expect(ciRunsPagePath("p1", { cursor: "c", limit: "5" })).toBe(
      "/api/v1/projects/p1/ci/runs?cursor=c&limit=5"
    );
    expect(() => ciRunsPagePath("p1", { cursor: "", limit: "0" })).toThrow(
      "--limit must be an integer 1-100"
    );
  });

  test("checks and migrate live under the ci namespace", () => {
    expect(ciChecksPath("p1")).toBe("/api/v1/projects/p1/ci/required-checks");
    expect(ciMigratePath("p1")).toBe("/api/v1/projects/p1/ci/migrate");
  });
});

describe("ci queue payload", () => {
  test("sha is required and triggers pass through", () => {
    expect(() =>
      ciQueuePayload({ sha: "", trigger: "", prNumber: "", idempotencyKey: "" })
    ).toThrow("sha required");
    expect(
      ciQueuePayload({
        sha: "a".repeat(40),
        trigger: "pull_request",
        prNumber: "42",
        idempotencyKey: "k",
      })
    ).toEqual({
      sha: "a".repeat(40),
      trigger: "pull_request",
      prNumber: 42,
      idempotencyKey: "k",
    });
  });

  test("pr numbers must be positive integers", () => {
    expect(() =>
      ciQueuePayload({
        sha: "a".repeat(40),
        trigger: "",
        prNumber: "0",
        idempotencyKey: "",
      })
    ).toThrow("--pr-number must be a positive integer");
  });

  test("check names split on commas and drop empties", () => {
    expect(parseCheckNames("lint, test,, ")).toEqual(["lint", "test"]);
    expect(parseCheckNames("")).toEqual([]);
  });
});

describe("doctor preflight", () => {
  test("unreachable runners fail the probe itself", () => {
    expect(evaluateDoctor({ reachable: false })).toEqual({
      code: 2,
      failures: ["runner unreachable: check --runner-url and NOITE_GRANT"],
    });
  });

  test("clean syncs pass with no failures", () => {
    expect(
      evaluateDoctor({
        reachable: true,
        blockingError: "",
        mirrorLagS: 12,
        pendingDeliveries: 0,
        requiredChecks: 2,
      })
    ).toEqual({ code: 0, failures: [] });
  });

  test("blocked syncs fail with actionable lines", () => {
    const verdict = evaluateDoctor({
      reachable: true,
      blockingError: "connection refused",
      mirrorLagS: 400,
      pendingDeliveries: 3,
    });

    expect(verdict.code).toBe(1);
    expect(verdict.failures).toEqual([
      "github sync blocked: connection refused",
      "3 deliveries still owed reconciliation",
      "mirror lag 400s exceeds 300s",
    ]);
  });
});
