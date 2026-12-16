// The console home page's server module: the shell is static and the client
// loads the signed-in console state from /api/me.
import { defineHead } from "void";

import { appBrand } from "./_brand.ts";

export const head = defineHead(() => ({
  title: "Console",
  meta: [
    {
      name: "description",
      content: `${appBrand.name} hosted console for Noite instances.`,
    },
    { property: "og:title", content: `Console | ${appBrand.name}` },
  ],
}));
