import { defineHandler } from "void";

export const GET = defineHandler(async (c) =>
  c.json({ error: "payment gateway unavailable", code: "upstream_503" }, 500),
);
