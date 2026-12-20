import { defineHead } from "void";

import { appBrand } from "../../../../_shell/brand.ts";

export const head = defineHead(() => ({
  meta: [
    {
      name: "description",
      content: `Live log tail, retained history, and requests with ${appBrand.name}.`,
    },
    { property: "og:title", content: `Logs | ${appBrand.name}` },
  ],
  title: "Logs",
}));
