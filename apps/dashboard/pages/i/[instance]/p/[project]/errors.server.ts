import { defineHead } from "void";

import { appBrand } from "../../../../_shell/brand.ts";

export const head = defineHead(() => ({
  meta: [
    {
      name: "description",
      content: `Grouped error issues and triage with ${appBrand.name}.`,
    },
    { property: "og:title", content: `Errors | ${appBrand.name}` },
  ],
  title: "Errors",
}));
