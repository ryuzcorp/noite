import { describe, expect, test } from "vite-plus/test";

import {
  deploymentFilters,
  deploymentRow,
  deploymentStatusLabel,
  deploymentTarget,
  deploymentTimeline,
  isInFlight,
  isReady,
  mergeDeploymentRows,
  metricKpis,
  targetFilterChoices,
  type DeploymentAttempt,
} from "./api-deploys.ts";
import type { AppMetric, TargetSummary } from "../_shared/runner/api.ts";

const SHA = "0123456789abcdef0123456789abcdef01234567";

function attempt(overrides: Partial<DeploymentAttempt> = {}): DeploymentAttempt {
  return {
    id: "dep-1",
    intent: "deploy",
    generation: 1,
    projectId: "proj-1",
    sha: SHA,
    sourceRef: "production",
    createdAt: "2026-12-16T10:00:00.000Z",
    status: "serving",
    updatedAt: "2026-12-16T10:01:00.000Z",
    ...overrides,
  };
}

function target(overrides: Partial<TargetSummary> = {}): TargetSummary {
  return {
    id: "tgt-1",
    kind: "production",
    projectId: "proj-1",
    sourceRef: "production",
    currentGeneration: 1,
    createdAt: "2026-12-16T09:00:00.000Z",
    updatedAt: "2026-12-16T10:00:00.000Z",
    ...overrides,
  };
}

function metric(overrides: Partial<AppMetric> = {}): AppMetric {
  return {
    appId: "proj-1",
    bucketTs: "2026-12-16T10:00:00.000Z",
    requests: 0,
    errors: 0,
    p50Ms: 0,
    p95Ms: 0,
    memoryMaxBytes: 0,
    memoryAvgBytes: 0,
    cpuMs: 0,
    ...overrides,
  };
}

describe("deployment row model", () => {
  const now = Date.parse("2026-12-16T10:05:00.000Z");

  test("serving row uses finishedAt for duration and labels the target", () => {
    const row = deploymentRow(
      attempt({
        actor: "Ada",
        commitMessage: "Ship the console\nsecond line",
        finishedAt: "2026-12-16T10:01:30.000Z",
      }),
      now,
    );
    expect(row.shortSha).toBe("0123456");
    expect(row.commitMessage).toBe("Ship the console");
    expect(row.targetKind).toBe("production");
    expect(row.targetLabel).toBe("Production");
    expect(row.actor).toBe("Ada");
    expect(row.statusLabel).toBe("Ready");
    expect(row.timeLabel).toBe("5m ago");
    expect(row.durationLabel).toBe("1m 30s");
    expect(row.inFlight).toBe(false);
  });

  test("terminal row without finishedAt falls back to updatedAt and commitAuthor", () => {
    const row = deploymentRow(
      attempt({
        actor: undefined,
        commitAuthor: "Grace",
        commitMessage: undefined,
        finishedAt: undefined,
        status: "failed",
        updatedAt: "2026-12-16T10:00:45.000Z",
      }),
      now,
    );
    expect(row.actor).toBe("Grace");
    expect(row.commitMessage).toBe("");
    expect(row.statusLabel).toBe("Failed");
    expect(row.durationLabel).toBe("45s");
    expect(row.timeLabel).toBe("5m ago");
  });

  test("in-flight row measures elapsed time and defaults missing actor", () => {
    const row = deploymentRow(
      attempt({
        actor: undefined,
        commitAuthor: undefined,
        status: "building",
        updatedAt: "2026-12-16T10:00:12.000Z",
      }),
      now,
    );
    expect(row.inFlight).toBe(true);
    expect(row.actor).toBe("—");
    expect(row.statusLabel).toBe("Building");
    expect(row.durationLabel).toBe("5m 00s");
  });

  test("preview branches and drafts get preview labels", () => {
    expect(deploymentTarget("refs/heads/feat/login")).toEqual({
      kind: "preview",
      label: "feat/login",
    });
    expect(deploymentTarget("refs/drafts/abc123")).toEqual({
      kind: "preview",
      label: "draft abc123",
    });
    expect(deploymentTarget("production")).toEqual({ kind: "production", label: "Production" });
    expect(deploymentTarget(undefined)).toEqual({ kind: "production", label: "Production" });
  });

  test("status labels and in-flight classification cover lifecycle words", () => {
    expect(deploymentStatusLabel("serving")).toBe("Ready");
    expect(deploymentStatusLabel("success")).toBe("Ready");
    expect(deploymentStatusLabel("cancelled")).toBe("Cancelled");
    expect(deploymentStatusLabel("in_progress")).toBe("In progress");
    expect(deploymentStatusLabel("")).toBe("Unknown");
    expect(isInFlight("queued")).toBe(true);
    expect(isInFlight("activating")).toBe(true);
    expect(isInFlight("serving")).toBe(false);
    expect(isInFlight("failed")).toBe(false);
    expect(isReady("serving")).toBe(true);
    expect(isReady("success")).toBe(true);
    expect(isReady("building")).toBe(false);
  });
});

describe("deployment filters", () => {
  test("empty or blank filters are omitted from the query object", () => {
    expect(deploymentFilters({})).toEqual({});
    expect(deploymentFilters({ status: "", targetId: "  ", cursor: "" })).toEqual({});
  });

  test("status, target, cursor and limit are carried with trimmed values", () => {
    expect(
      deploymentFilters({
        status: " serving ",
        targetId: " tgt-feat ",
        cursor: "cur-2",
        limit: 25,
      }),
    ).toEqual({
      status: "serving",
      targetId: "tgt-feat",
      cursor: "cur-2",
      limit: 25,
    });
  });

  test("target filter choices list production first then previews", () => {
    const choices = targetFilterChoices([
      target({ id: "tgt-feat", kind: "preview", sourceRef: "refs/heads/feat" }),
      target({ id: "tgt-prod", kind: "production", sourceRef: "production" }),
      target({ id: "tgt-fix", kind: "preview", sourceRef: "refs/heads/fix" }),
      target({ id: "tgt-prod", kind: "production", sourceRef: "production" }),
    ]);
    expect(choices).toEqual([
      { value: "", label: "All targets" },
      { value: "tgt-prod", label: "Production" },
      { value: "tgt-feat", label: "feat" },
      { value: "tgt-fix", label: "fix" },
    ]);
  });
});

describe("deployment timeline", () => {
  const created = "2026-12-16T10:00:00.000Z";
  const updated = "2026-12-16T10:01:00.000Z";
  const finished = "2026-12-16T10:02:00.000Z";

  test("queued is the current stage with createdAt", () => {
    const timeline = deploymentTimeline({
      status: "queued",
      createdAt: created,
      updatedAt: created,
      finishedAt: undefined,
    });
    expect(timeline.stages.map((stage) => stage.key)).toEqual([
      "queued",
      "building",
      "checking",
      "staging",
      "migrating",
      "activating",
      "serving",
    ]);
    expect(timeline.stages[0]).toMatchObject({ key: "queued", state: "current", at: created });
    expect(timeline.stages.slice(1).every((stage) => stage.state === "pending")).toBe(true);
    expect(timeline.stages[1]?.at).toBeUndefined();
    expect(timeline.outcome).toBeNull();
  });

  test("an active stage marks earlier stages done and only names known timestamps", () => {
    const timeline = deploymentTimeline({
      status: "building",
      createdAt: created,
      updatedAt: updated,
      finishedAt: undefined,
    });
    expect(timeline.stages[0]).toMatchObject({ key: "queued", state: "done", at: created });
    expect(timeline.stages[1]).toMatchObject({ key: "building", state: "current", at: updated });
    expect(timeline.stages[2]?.state).toBe("pending");
    expect(timeline.outcome).toBeNull();
  });

  test("serving completes every stage and stamps serving with finishedAt", () => {
    const timeline = deploymentTimeline({
      status: "serving",
      createdAt: created,
      updatedAt: updated,
      finishedAt: finished,
    });
    expect(timeline.stages.every((stage) => stage.state === "done")).toBe(true);
    expect(timeline.stages[0]?.at).toBe(created);
    expect(timeline.stages[6]).toMatchObject({ key: "serving", at: finished });
    expect(timeline.stages[3]?.at).toBeUndefined();
    expect(timeline.outcome).toEqual({
      status: "serving",
      label: "Ready",
      tone: "ok",
      at: finished,
    });
  });

  test("serving without finishedAt uses updatedAt", () => {
    const timeline = deploymentTimeline({
      status: "serving",
      createdAt: created,
      updatedAt: updated,
      finishedAt: undefined,
    });
    expect(timeline.stages[6]?.at).toBe(updated);
    expect(timeline.outcome?.at).toBe(updated);
  });

  test("failed closes with an outcome at finishedAt and leaves future stages pending", () => {
    const timeline = deploymentTimeline({
      status: "failed",
      createdAt: created,
      updatedAt: updated,
      finishedAt: finished,
    });
    expect(timeline.stages[0]).toMatchObject({ key: "queued", state: "done", at: created });
    expect(timeline.stages.slice(1).every((stage) => stage.state === "pending")).toBe(true);
    expect(timeline.outcome).toEqual({
      status: "failed",
      label: "Failed",
      tone: "bad",
      at: finished,
    });
  });

  test("cancelled without finishedAt stamps updatedAt on the outcome", () => {
    const timeline = deploymentTimeline({
      status: "cancelled",
      createdAt: created,
      updatedAt: updated,
      finishedAt: undefined,
    });
    expect(timeline.outcome).toEqual({
      status: "cancelled",
      label: "Cancelled",
      tone: "bad",
      at: updated,
    });
  });

  test("legacy aliases normalize to lifecycle stages", () => {
    const success = deploymentTimeline({
      status: "success",
      createdAt: created,
      updatedAt: updated,
      finishedAt: finished,
    });
    expect(success.stages.every((stage) => stage.state === "done")).toBe(true);
    expect(success.outcome?.status).toBe("serving");

    const deploying = deploymentTimeline({
      status: "deploying",
      createdAt: created,
      updatedAt: updated,
      finishedAt: undefined,
    });
    expect(deploying.stages[3]).toMatchObject({ key: "staging", state: "current", at: updated });
    expect(deploying.outcome).toBeNull();
  });

  test("unknown non-terminal statuses surface an idle outcome", () => {
    const timeline = deploymentTimeline({
      status: "paused",
      createdAt: created,
      updatedAt: updated,
      finishedAt: undefined,
    });
    expect(timeline.outcome).toEqual({
      status: "paused",
      label: "Paused",
      tone: "idle",
      at: updated,
    });
  });
});

describe("24h metric KPI fold", () => {
  test("aggregates requests, error rate, weighted p95 and cpu per request", () => {
    const kpis = metricKpis([
      metric({
        bucketTs: "2026-12-16T11:00:00.000Z",
        requests: 10,
        errors: 2,
        p95Ms: 100,
        cpuMs: 50,
      }),
      metric({ bucketTs: "2026-12-16T10:00:00.000Z", requests: 0, errors: 0, p95Ms: 0, cpuMs: 0 }),
      metric({
        bucketTs: "2026-12-16T12:00:00.000Z",
        requests: 30,
        errors: 3,
        p95Ms: 200,
        cpuMs: 150,
      }),
    ]);
    expect(kpis.requests).toEqual({ total: 40, series: [0, 10, 30] });
    expect(kpis.errorRate.total).toBeCloseTo(0.125);
    expect(kpis.errorRate.series).toEqual([0, 0.2, 0.1]);
    expect(kpis.p95.total).toBe(175);
    expect(kpis.p95.series).toEqual([0, 100, 200]);
    expect(kpis.cpu.total).toBe(5);
    expect(kpis.cpu.series).toEqual([0, 5, 5]);
  });

  test("empty metric rows yield zero totals and empty sparklines", () => {
    const kpis = metricKpis([]);
    expect(kpis.requests).toEqual({ total: 0, series: [] });
    expect(kpis.errorRate.total).toBe(0);
    expect(kpis.p95.total).toBe(0);
    expect(kpis.cpu.total).toBe(0);
  });
});

describe("live row merge", () => {
  test("incoming updates replace rows, new rows prepend, filter keeps matching", () => {
    const old = [
      attempt({ id: "dep-old", status: "serving", createdAt: "2026-12-16T09:00:00.000Z" }),
      attempt({ id: "dep-mid", status: "building", createdAt: "2026-12-16T10:00:00.000Z" }),
    ];
    const incoming = [
      attempt({ id: "dep-new", status: "building", createdAt: "2026-12-16T11:00:00.000Z" }),
      attempt({ id: "dep-mid", status: "serving", createdAt: "2026-12-16T10:00:00.000Z" }),
    ];
    const merged = mergeDeploymentRows(old, incoming);
    expect(merged.map((row) => row.id)).toEqual(["dep-new", "dep-mid", "dep-old"]);
    expect(merged.find((row) => row.id === "dep-mid")?.status).toBe("serving");

    const onlyBuilding = mergeDeploymentRows(old, incoming, "building");
    expect(onlyBuilding.map((row) => row.id)).toEqual(["dep-new"]);
  });
});
