import { defineHead } from "void";

import { appBrand } from "../../_shell/brand.ts";

export const head = defineHead(() => ({
  title: "Members",
  meta: [
    { name: "description", content: `Instance members and invites in ${appBrand.name}.` },
    { property: "og:title", content: `Members | ${appBrand.name}` },
  ],
}));
