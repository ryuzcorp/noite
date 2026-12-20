import { defineHead } from "void";

import { appBrand } from "../../_shell/brand.ts";

export const head = defineHead(() => ({
  title: "Projects",
  meta: [
    { name: "description", content: `Every project on this instance in ${appBrand.name}.` },
    { property: "og:title", content: `Projects | ${appBrand.name}` },
  ],
}));
