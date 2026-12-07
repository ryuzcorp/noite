// The home page's server module. The shell home page is static — pairing
// runs entirely in the browser straight against the runner — so this file
// only sets the document head from `brand.json`.
import { defineHead } from "void";

import { appBrand } from "./_brand.ts";

export const head = defineHead(() => ({
  title: "Pair",
  meta: [
    {
      name: "description",
      content: `Pair ${appBrand.name} with a Noite Farol runner over OAuth PKCE.`,
    },
    { property: "og:title", content: `Pair | ${appBrand.name}` },
  ],
}));
