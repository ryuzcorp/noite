import { expect, test } from "vite-plus/test";

import { targetDisplayName } from "./env.tsx";
import type { TargetSummary } from "./_lib/api.ts";

const production: TargetSummary = {
  id: "tgt-prod",
  kind: "production",
  sourceRef: "production",
} as TargetSummary;

const preview: TargetSummary = {
  id: "tgt-feat",
  kind: "preview",
  sourceRef: "refs/heads/feat",
} as TargetSummary;

const targets = [production, preview];

// Row actions bind to the target the rows were loaded with: the confirm
// text must name it, so a Delete loaded from a preview can never read as a
// production delete.
test("targetDisplayName names production, known previews, and pasted ids", () => {
  expect(targetDisplayName(targets, undefined)).toBe("production (project-level rows)");
  expect(targetDisplayName(targets, "")).toBe("production (project-level rows)");
  expect(targetDisplayName(targets, "tgt-prod")).toBe("production (project-level rows)");
  expect(targetDisplayName(targets, "tgt-feat")).toBe("refs/heads/feat");
  // A target-scoped grant pastes its own id without a listed target.
  expect(targetDisplayName([], "tgt-mine")).toBe("preview tgt-mine");
});
