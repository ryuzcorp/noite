import { defineHead } from "void";

import { appBrand } from "../../_shell/brand.ts";

export const head = defineHead(() => ({
  title: "Noite ID",
  meta: [
    {
      name: "description",
      content: `Noite ID users, groups, apps and settings in ${appBrand.name}.`,
    },
    { property: "og:title", content: `Noite ID | ${appBrand.name}` },
  ],
}));
