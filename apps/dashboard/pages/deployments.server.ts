import { defineHead } from "void";

import { appBrand } from "./_brand.ts";

export const head = defineHead(() => ({
  meta: [
    { name: "description", content: `Targets and deploy history with ${appBrand.name}.` },
    { property: "og:title", content: `Deployments | ${appBrand.name}` },
  ],
  title: "Deployments",
}));
