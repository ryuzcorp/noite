import { defineHead } from "void";

import { appBrand } from "../../_shell/brand.ts";

export const head = defineHead(() => ({
  title: "Overview",
  meta: [
    {
      name: "description",
      content: `Instance health, projects, and activity in ${appBrand.name}.`,
    },
    { property: "og:title", content: `Overview | ${appBrand.name}` },
  ],
}));
