import { defineHead } from "void";

import { appBrand } from "../../../../_shell/brand.ts";

export const head = defineHead(() => ({
  title: "Overview",
  meta: [
    {
      name: "description",
      content: `Project overview, production status and recent deployments with ${appBrand.name}.`,
    },
    { property: "og:title", content: `Project overview | ${appBrand.name}` },
  ],
}));
