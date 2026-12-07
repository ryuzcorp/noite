import { defineHead } from "void";

import { appBrand } from "./_brand.ts";

export const head = defineHead(() => ({
  meta: [
    {
      name: "description",
      content: `D1 browsing and editing, read-only Durable Object inspection, and R2 browsing, upload, and delete in ${appBrand.name}.`,
    },
    { property: "og:title", content: `Data | ${appBrand.name}` },
  ],
  title: "Data",
}));
