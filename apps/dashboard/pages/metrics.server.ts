import { defineHead } from "void";

import { appBrand } from "./_brand.ts";

export const head = defineHead(() => ({
  meta: [
    { name: "description", content: `Request, latency, and CPU counters with ${appBrand.name}.` },
    { property: "og:title", content: `Metrics | ${appBrand.name}` },
  ],
  title: "Metrics",
}));
