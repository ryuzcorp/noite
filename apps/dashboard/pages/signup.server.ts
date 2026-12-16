import { defineHandler, defineHead, type InferProps } from "void";

import { appBrand } from "./_brand.ts";
import { isOpenRegistrationEnabled } from "./_lib/server/accounts.ts";
import { dbFromContext } from "./_lib/server/runtime.ts";

export const loader = defineHandler(async (c) => {
  const db = dbFromContext(c);
  return { openRegistration: await isOpenRegistrationEnabled(db) };
});

export type Props = InferProps<typeof loader>;

export const head = defineHead(() => ({
  title: "Sign up",
  meta: [
    { name: "description", content: `Create a ${appBrand.name} account with an invitation.` },
    { property: "og:title", content: `Sign up | ${appBrand.name}` },
  ],
}));
