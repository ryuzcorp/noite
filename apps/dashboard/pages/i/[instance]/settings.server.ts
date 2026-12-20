import { defineHead } from "void";

import { appBrand } from "../../_shell/brand.ts";

export const head = defineHead(() => ({
  title: "Instance",
  meta: [
    { name: "description", content: `Instance health and console connection in ${appBrand.name}.` },
    { property: "og:title", content: `Instance | ${appBrand.name}` },
  ],
}));
