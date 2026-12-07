import { defineHead } from "void";

import { appBrand } from "./_brand.ts";

export const head = defineHead(() => ({
  title: "CI runs",
  meta: [
    { name: "description", content: `Inspect and rerun CI runs with ${appBrand.name}.` },
    { property: "og:title", content: `CI runs | ${appBrand.name}` },
  ],
}));
