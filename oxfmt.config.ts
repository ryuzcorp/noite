import { defineConfig } from "oxfmt";
import ultracite from "ultracite/oxfmt";

export default defineConfig({
  ...ultracite,
  // Blume's `:::type` callouts: oxfmt joins a directive's lines into one,
  // and Blume then drops the whole callout from the page.
  // runner-types/ stays generated until slice 3 deletes apps/noite;
  // never reformat it.
  ignorePatterns: [
    ...(ultracite.ignorePatterns ?? []),
    "**/*.mdx",
    "apps/noite/src/lib/runner-types/**",
  ],
});
