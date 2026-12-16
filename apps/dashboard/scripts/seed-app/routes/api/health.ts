import { defineHandler } from "void";

interface SeedEnv {
  DB?: D1Database;
  FILES?: R2Bucket;
  SERVICE_NAME?: string;
}

export const GET = defineHandler(async (c) => {
  const env = c.env as SeedEnv;
  console.log(
    "request",
    c.req.method,
    new URL(c.req.url).pathname,
    env.SERVICE_NAME ?? "__APP_SLUG__",
  );
  let orders = 0;
  if (env.DB !== undefined) {
    const row = await env.DB.prepare("SELECT COUNT(*) AS n FROM orders").first<{ n: number }>();
    orders = Number(row?.n ?? 0);
  }
  return {
    ok: true,
    service: env.SERVICE_NAME ?? "__APP_SLUG__",
    orders,
    storage: env.FILES === undefined ? "unbound" : "r2",
    time: new Date().toISOString(),
  };
});
