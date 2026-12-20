import { defineHead } from "void";

import { appBrand } from "../../../_shell/brand.ts";

export const head = defineHead(() => ({
  title: "Noite ID apps",
  meta: [
    { name: "description", content: `Noite ID OIDC apps in ${appBrand.name}.` },
    { property: "og:title", content: `Noite ID apps | ${appBrand.name}` },
  ],
}));
