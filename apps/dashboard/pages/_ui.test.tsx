import { expect, test } from "bun:test";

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

test("a preview-shared denial renders the production-only notice", async () => {
  const html = await renderHtml(
    () => (
      <DataDenied
        status={403}
        code="preview_data_shared"
        message="preview targets share production storage"
        scope="project:data:read"
      />
    ),
    { markers: false, snapshot: false },
  );
  expect(html).toContain("Production data only");
  expect(html).toContain("preview targets share production storage");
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
