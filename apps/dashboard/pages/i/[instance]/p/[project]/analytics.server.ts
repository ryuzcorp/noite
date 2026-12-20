import { defineHead } from "void";

import { appBrand } from "../../../../_shell/brand.ts";

export const head = defineHead(() => ({
  meta: [
    {
      name: "description",
      content: `Traffic analytics and performance metrics with ${appBrand.name}.`,
    },
    { property: "og:title", content: `Analytics | ${appBrand.name}` },
  ],
  title: "Analytics",
}));
