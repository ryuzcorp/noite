import { defineHead } from "void";

import { appBrand } from "./_brand.ts";

export const head = defineHead(() => ({
  meta: [
    { name: "description", content: `Masked env vars with guarded writes in ${appBrand.name}.` },
    { property: "og:title", content: `Env vars | ${appBrand.name}` },
  ],
  title: "Env vars",
}));
