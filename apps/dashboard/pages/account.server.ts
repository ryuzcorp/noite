import { defineHead } from "void";

import { appBrand } from "./_brand.ts";

export const head = defineHead(() => ({
  title: "Account",
  meta: [
    {
      name: "description",
      content: `Manage your ${appBrand.name} passkeys and session.`,
    },
    { property: "og:title", content: `Account | ${appBrand.name}` },
  ],
}));
