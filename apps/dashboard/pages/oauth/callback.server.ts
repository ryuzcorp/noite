// The callback page's server module. The shell is static — the exchange
// runs entirely in the browser straight against the runner — so this file
// only sets the document head from `brand.json`.
import { defineHead } from "void";

import { appBrand } from "../_brand.ts";

export const head = defineHead(() => ({
  title: "Signing in",
  meta: [
    {
      name: "description",
      content: `Finishing the OAuth sign-in with a Noite Farol runner for ${appBrand.name}.`,
    },
    { property: "og:title", content: `Signing in | ${appBrand.name}` },
  ],
}));
