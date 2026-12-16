import { defineScheduled } from "void";

export const cron = "* * * * *";

export default defineScheduled(async (_controller, env) => {
  const db = (env as Record<string, unknown>)["DB"] as D1Database | undefined;
  if (db !== undefined) {
    await db
      .prepare("INSERT INTO cron_runs (ran_at) VALUES (?)")
      .bind(new Date().toISOString())
      .run();
  }
});
