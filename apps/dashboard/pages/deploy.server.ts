import { defineHead } from "void";

import { appBrand } from "./_brand.ts";

export const head = defineHead(() => ({
  title: "Deploy",
  meta: [
    { name: "description", content: `Deploy SHAs and roll back production with ${appBrand.name}.` },
    { property: "og:title", content: `Deploy | ${appBrand.name}` },
  ],
}));
