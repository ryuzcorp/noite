import { defineHead } from "void";

export const head = defineHead(() => ({
  meta: [{ name: "description", content: "CI run status and log." }],
  title: "CI run",
}));
