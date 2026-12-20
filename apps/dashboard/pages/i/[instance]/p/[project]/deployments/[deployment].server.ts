import { defineHead } from "void";

import { appBrand } from "../../../../../_shell/brand.ts";

export const head = defineHead(() => ({
  title: "Deployment",
  meta: [
    {
      name: "description",
      content: `Deployment timeline and logs with ${appBrand.name}.`,
    },
    { property: "og:title", content: `Deployment | ${appBrand.name}` },
  ],
}));
