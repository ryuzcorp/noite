import { defineHead } from "void";

import { appBrand } from "../../../_shell/brand.ts";

export const head = defineHead(() => ({
  title: "Noite ID OIDC clients",
  meta: [
    { name: "description", content: `Noite ID OIDC clients in ${appBrand.name}.` },
    { property: "og:title", content: `Noite ID OIDC clients | ${appBrand.name}` },
  ],
}));
