### Added

- Platform ISR edge cache in front of Void app fleets: cached ISR pages are served by the Go edge without invoking or waking the worker, deployment-scoped keys, query-allowlist variants, Pages-protocol JSON entries with the `X-VoidPages-Build` stale-build rule, stale-while-revalidate with one background refresh that wakes a sleeping fleet through `/v1/edge/wake`, credential/range/API/dotted-path/CSP-nonce bypass and opt-out rules, a bounded LRU store by entries and bytes, and a protected-route bypass so cached pages never evade the Void access gate.
- `POST /projects/{id}/revalidate` (`void project purge-cache`) also purges the matching edge ISR entries through the loopback Caddy admin route `POST /edge/isr/purge`, for all deployments or the requested paths.
