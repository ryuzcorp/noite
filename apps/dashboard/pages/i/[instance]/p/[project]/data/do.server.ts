import { defineHead } from "void";

import { appBrand } from "../../../../../_shell/brand.ts";

export const head = defineHead(() => ({
  title: "Durable Objects",
  meta: [
    {
      name: "description",
      content: `Inspect Durable Object classes and instances in ${appBrand.name}.`,
    },
    { property: "og:title", content: `Durable Objects | ${appBrand.name}` },
  ],
}));
