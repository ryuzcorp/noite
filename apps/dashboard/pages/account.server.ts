import { defineHead } from "void";

import { appBrand } from "./_shell/brand.ts";

export const head = defineHead(() => ({
  title: "Account",
  meta: [
    {
      name: "description",
      content: `Manage your ${appBrand.name} account and connected instances.`,
    },
    { property: "og:title", content: `Account | ${appBrand.name}` },
  ],
}));
