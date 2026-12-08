import { defineConfig } from "oxlint";
import antiSlop from "ultracite/oxlint/anti-slop";
import core from "ultracite/oxlint/core";

export default defineConfig({
  extends: [core, antiSlop],
  // apps/dashboard is a standalone VICE app with its own oxlint config and
  // plugins (installed from its own lockfile), checked by its own gate.
  ignorePatterns: [...core.ignorePatterns, "apps/dashboard/**"],
});
