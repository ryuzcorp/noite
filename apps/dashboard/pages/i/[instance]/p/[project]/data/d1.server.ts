import { defineHead } from "void";

import { appBrand } from "../../../../../_shell/brand.ts";

export const head = defineHead(() => ({
  title: "D1",
  meta: [
    {
      name: "description",
      content: `Browse D1 tables, run SQL and manage snapshots for ${appBrand.name}.`,
    },
    { property: "og:title", content: `D1 | ${appBrand.name}` },
  ],
}));
