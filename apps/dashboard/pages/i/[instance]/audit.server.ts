import { defineHead } from "void";

import { appBrand } from "../../_brand.ts";

export const head = defineHead(() => ({
  title: "Audit",
  meta: [
    { name: "description", content: `Instance audit trail in ${appBrand.name}.` },
    { property: "og:title", content: `Audit | ${appBrand.name}` },
  ],
}));
