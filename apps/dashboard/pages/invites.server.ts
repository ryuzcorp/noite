// The invites page's server module. The shell is static — invite calls run
// in the browser straight against the runner — so this file only sets the
// document head from `brand.json`.
import { defineHead } from "void";

import { appBrand } from "./_brand.ts";

export const head = defineHead(() => ({
  title: "Invites",
  meta: [
    {
      name: "description",
      content: `Mint and revoke Noite Farol operator invites with ${appBrand.name}.`,
    },
    { property: "og:title", content: `Invites | ${appBrand.name}` },
  ],
}));
