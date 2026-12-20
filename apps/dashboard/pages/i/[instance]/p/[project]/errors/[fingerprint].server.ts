import { defineHead } from "void";

import { appBrand } from "../../../../../_shell/brand.ts";

export const head = defineHead(() => ({
  meta: [
    {
      name: "description",
      content: `One grouped error issue, its occurrences and stack trace with ${appBrand.name}.`,
    },
    { property: "og:title", content: `Error issue | ${appBrand.name}` },
  ],
  title: "Error issue",
}));
