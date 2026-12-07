import { defineHead } from "void";

import { appBrand } from "./_brand.ts";

export const head = defineHead(() => ({
  meta: [
    {
      name: "description",
      content: `Identity, domains, and limits with ${appBrand.name}.`,
    },
    { property: "og:title", content: `Project | ${appBrand.name}` },
  ],
  title: "Project",
}));
