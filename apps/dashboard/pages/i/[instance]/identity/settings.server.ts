import { defineHead } from "void";

import { appBrand } from "../../../_shell/brand.ts";

export const head = defineHead(() => ({
  title: "Noite ID settings",
  meta: [
    { name: "description", content: `Noite ID settings in ${appBrand.name}.` },
    { property: "og:title", content: `Noite ID settings | ${appBrand.name}` },
  ],
}));
