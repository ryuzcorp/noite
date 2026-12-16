import { defineHead } from "void";

import { appBrand } from "./_brand.ts";

export const head = defineHead(() => ({
  title: "Setup",
  meta: [
    { name: "description", content: `Create the first ${appBrand.name} account with a passkey.` },
    { property: "og:title", content: `Setup | ${appBrand.name}` },
  ],
}));
