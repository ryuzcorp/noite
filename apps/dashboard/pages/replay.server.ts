import { defineHead } from "void";

import { appBrand } from "./_brand.ts";

export const head = defineHead(() => ({
  title: "Replay",
  meta: [
    {
      name: "description",
      content: `Reproduce D1 regressions between SHAs with ${appBrand.name}.`,
    },
    { property: "og:title", content: `Replay | ${appBrand.name}` },
  ],
}));
