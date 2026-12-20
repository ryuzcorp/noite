import { defineHead } from "void";

import { appBrand } from "../../../_shell/brand.ts";

export const head = defineHead(() => ({
  title: "Noite ID groups",
  meta: [
    { name: "description", content: `Noite ID groups in ${appBrand.name}.` },
    { property: "og:title", content: `Noite ID groups | ${appBrand.name}` },
  ],
}));
