import { defineHead } from "void";

import { appBrand } from "./_brand.ts";

export const head = defineHead(() => ({
  title: "Projects",
  meta: [
    { name: "description", content: `List and inspect Noite projects with ${appBrand.name}.` },
    { property: "og:title", content: `Projects | ${appBrand.name}` },
  ],
}));
