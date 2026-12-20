import { defineHead } from "void";

import { appBrand } from "../../_shell/brand.ts";

export const head = defineHead(() => ({
  title: "Tokens",
  meta: [
    { name: "description", content: `OIDC trust policies and deploy tokens in ${appBrand.name}.` },
    { property: "og:title", content: `Tokens | ${appBrand.name}` },
  ],
}));
