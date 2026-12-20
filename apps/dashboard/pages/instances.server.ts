import { defineHead } from "void";

import { appBrand } from "./_shell/brand.ts";

export const head = defineHead(() => ({
  title: "Instances",
  meta: [
    {
      name: "description",
      content: `Connect and manage Noite instances in ${appBrand.name}.`,
    },
    { property: "og:title", content: `Instances | ${appBrand.name}` },
  ],
}));
