import { expect, test } from "vite-plus/test";

import { renderHtml } from "ilha/test";
import { DataDenied, NeedsScope } from "./_ui.tsx";

// A 403 is a scope denial, not a fetch failure: the note names the missing
// scope instead of surfacing a bare `forbidden`. Every other status keeps
// the runner's code and message.
test("a 403 renders the needs-scope note", async () => {
  const html = await renderHtml(
    () => <NeedsScope status={403} code="forbidden" message="nope" scope="project:deploy" />,
    { markers: false, snapshot: false },
  );
  expect(html).toContain("Needs scope");
  expect(html).toContain("project:deploy");
  expect(html).not.toContain("forbidden");
});

test("a non-403 keeps the runner code and message", async () => {
  const html = await renderHtml(
    () => <NeedsScope status={500} code="internal" message="boom" scope="project:read" />,
    { markers: false, snapshot: false },
  );
  expect(html).toContain("internal");
  expect(html).toContain("boom");
  expect(html).not.toContain("Needs scope");
});

test("a data 404 keeps the runner code and message (undeployed preview storage)", async () => {
  const html = await renderHtml(
    () => (
      <DataDenied
        status={404}
        code="not_found"
        message="preview storage not deployed"
        scope="project:data:read"
      />
    ),
    { markers: false, snapshot: false },
  );
  expect(html).toContain("not_found");
  expect(html).toContain("preview storage not deployed");
  expect(html).not.toContain("Needs scope");
});

test("a data 403 without the shared-storage code names the scope", async () => {
  const html = await renderHtml(
    () => <DataDenied status={403} code="forbidden" message="nope" scope="project:data:write" />,
    { markers: false, snapshot: false },
  );
  expect(html).toContain("Needs scope");
  expect(html).toContain("project:data:write");
});

test("a shed-load 503 renders the retryable notice with its delay", async () => {
  const html = await renderHtml(
    () => (
      <DataDenied
        status={503}
        code="transfer_busy"
        message="lane full"
        scope="project:data:read"
        retryAfterMs={5000}
      />
    ),
    { markers: false, snapshot: false },
  );
  expect(html).toContain("Runner busy");
  expect(html).toContain("lane full");
  expect(html).toContain("5 seconds");
  expect(html).not.toContain("Needs scope");
});

test("a mutation-lane 503 without a delay still renders retryable", async () => {
  const html = await renderHtml(
    () => (
      <DataDenied
        status={503}
        code="mutation_busy"
        message="lane full"
        scope="project:data:write"
      />
    ),
    { markers: false, snapshot: false },
  );
  expect(html).toContain("Runner busy");
  expect(html).toContain("wait a moment and retry");
});
