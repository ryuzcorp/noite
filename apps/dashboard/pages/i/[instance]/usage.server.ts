import { defineHead } from "void";

import { appBrand } from "../../_shell/brand.ts";

export const head = defineHead(() => ({
  title: "Usage",
  meta: [
    { name: "description", content: `Per-project usage and limits in ${appBrand.name}.` },
    { property: "og:title", content: `Usage | ${appBrand.name}` },
  ],
}));
