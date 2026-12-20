import { defineHead } from "void";

import { appBrand } from "../../../../_shell/brand.ts";

export const head = defineHead(() => ({
  title: "Data",
  meta: [
    {
      name: "description",
      content: `D1 databases, R2 buckets, KV namespaces and Durable Objects in ${appBrand.name}.`,
    },
    { property: "og:title", content: `Data | ${appBrand.name}` },
  ],
}));
