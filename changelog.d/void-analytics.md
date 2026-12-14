### Added

- Void CLI compatibility: `void project analytics` (ranges 24h/7d/30d/90d, host/path/traffic filters, human/bot split, top lists, `--by path|ua|path,ua` breakdown) and `void project analytics on|off`. Visit views are classified server-side from access-log headers (including recognised bots and the raw user agent, bounded per day to 100 keys per host/path/referrer/user-agent dimension and 2000 cells, with overflow counted under `(other)`); the toggle uses the existing per-project analytics/browser-telemetry setting and is audited.
