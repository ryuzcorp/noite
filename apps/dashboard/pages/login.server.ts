import { defineHead } from "void";

import { appBrand } from "./_shell/brand.ts";

export const head = defineHead(() => ({
  title: "Sign in",
  meta: [
    {
      name: "description",
      content: `Sign in to ${appBrand.name} with the Noite instance you run.`,
    },
    { property: "og:title", content: `Sign in | ${appBrand.name}` },
  ],
}));
