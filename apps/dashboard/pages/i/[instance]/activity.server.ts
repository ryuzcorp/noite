import { defineHead } from "void";

import { appBrand } from "../../_shell/brand.ts";

export const head = defineHead(() => ({
  title: "Activity",
  meta: [
    { name: "description", content: `Deployments across projects in ${appBrand.name}.` },
    { property: "og:title", content: `Activity | ${appBrand.name}` },
  ],
}));
