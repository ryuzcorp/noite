import { defineHead } from "void";

import { appBrand } from "./_brand.ts";

export const head = defineHead(() => ({
  title: "Sign in",
  meta: [
    { name: "description", content: `Sign in to ${appBrand.name} with a passkey.` },
    { property: "og:title", content: `Sign in | ${appBrand.name}` },
  ],
}));
