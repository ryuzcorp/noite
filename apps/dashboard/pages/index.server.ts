// The home page's server module. The shell home page is static — sign-in
// runs entirely in the browser straight against the runner — so this file
// only sets the document head from `brand.json`.
import { defineHead } from "void";

import { appBrand } from "./_brand.ts";

export const head = defineHead(() => ({
  title: "Sign in",
  meta: [
    {
      name: "description",
      content: `Sign ${appBrand.name} in to a Noite Farol runner over OAuth 2.1 + PKCE.`,
    },
    { property: "og:title", content: `Sign in | ${appBrand.name}` },
  ],
}));
