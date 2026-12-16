import { defineHandler, defineHead, type InferProps } from "void";

import { appBrand } from "./_brand.ts";
import { adminEmailConfigured } from "./_lib/server/bootstrap.ts";

export const loader = defineHandler((c) => ({
  adminEmail: adminEmailConfigured(c.env) ?? "",
}));

export type Props = InferProps<typeof loader>;

export const head = defineHead(() => ({
  title: "Setup",
  meta: [
    { name: "description", content: `Create the first ${appBrand.name} account with a passkey.` },
    { property: "og:title", content: `Setup | ${appBrand.name}` },
  ],
}));
