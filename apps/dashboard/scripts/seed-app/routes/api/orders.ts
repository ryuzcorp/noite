import { defineHandler } from "void";

interface SeedEnv {
  DB: D1Database;
}

interface OrderRow {
  id: string;
  customer: string;
  amount: number;
  status: string;
  created_at: string;
}

export const GET = defineHandler(async (c) => {
  const env = c.env as SeedEnv;
  const result = await env.DB.prepare(
    "SELECT id, customer, amount, status, created_at FROM orders ORDER BY created_at DESC LIMIT 25",
  ).all<OrderRow>();
  return { orders: result.results ?? [] };
});

export const POST = defineHandler(async (c) => {
  const env = c.env as SeedEnv;
  let body: { customer?: unknown; amount?: unknown } = {};
  try {
    body = (await c.req.json()) as typeof body;
  } catch {
    return c.json({ error: "invalid_json" }, 400);
  }
  const customer = typeof body.customer === "string" ? body.customer.trim() : "";
  const amount = typeof body.amount === "number" ? Math.trunc(body.amount) : NaN;
  if (customer === "" || !Number.isFinite(amount) || amount <= 0) {
    return c.json({ error: "customer and positive amount are required" }, 400);
  }
  if (amount > 100_000) {
    throw new Error("checkout guard: amount exceeds the sandbox limit");
  }
  const id = `ord-${crypto.randomUUID().slice(0, 8)}`;
  const createdAt = new Date().toISOString();
  await env.DB.prepare(
    "INSERT INTO orders (id, customer, amount, status, created_at) VALUES (?, ?, ?, ?, ?)",
  )
    .bind(id, customer, amount, "pending", createdAt)
    .run();
  return c.json({ id, customer, amount, status: "pending", created_at: createdAt }, 201);
});
