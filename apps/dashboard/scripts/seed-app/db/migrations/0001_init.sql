CREATE TABLE IF NOT EXISTS orders (
  id TEXT PRIMARY KEY NOT NULL,
  customer TEXT NOT NULL,
  amount INTEGER NOT NULL,
  status TEXT NOT NULL,
  created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS cron_runs (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  ran_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS webhook_deliveries (
  id TEXT PRIMARY KEY NOT NULL,
  event TEXT NOT NULL,
  delivered_at TEXT NOT NULL
);

INSERT OR IGNORE INTO orders (id, customer, amount, status, created_at)
VALUES ('ord-seed-1', 'ada@example.com', 4200, 'paid', '2026-12-16T00:00:00Z');
