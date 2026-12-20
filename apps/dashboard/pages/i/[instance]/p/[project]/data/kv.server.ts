import { defineHead } from "void";

import { appBrand } from "../../../../../_shell/brand.ts";

export const head = defineHead(() => ({
  title: "KV",
  meta: [
    {
      name: "description",
      content: `Browse, edit and delete KV namespace keys in ${appBrand.name}.`,
    },
    { property: "og:title", content: `KV | ${appBrand.name}` },
  ],
}));
