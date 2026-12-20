import { defineHead } from "void";

import { appBrand } from "../../../../../_shell/brand.ts";

export const head = defineHead(() => ({
  title: "R2",
  meta: [
    {
      name: "description",
      content: `Browse, preview, upload and delete R2 objects in ${appBrand.name}.`,
    },
    { property: "og:title", content: `R2 | ${appBrand.name}` },
  ],
}));
