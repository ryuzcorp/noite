import { defineHandler } from "void";

export const GET = defineHandler(async () => {
  throw new Error("checkout pipeline: inventory reservation failed");
});
