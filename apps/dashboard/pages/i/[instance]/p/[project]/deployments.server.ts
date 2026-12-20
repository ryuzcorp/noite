import { defineHead } from "void";

import { appBrand } from "../../../../_shell/brand.ts";

export const head = defineHead(() => ({
  title: "Deployments",
  meta: [
    {
      name: "description",
      content: `Deployment history and previews with ${appBrand.name}.`,
    },
    { property: "og:title", content: `Deployments | ${appBrand.name}` },
  ],
}));
