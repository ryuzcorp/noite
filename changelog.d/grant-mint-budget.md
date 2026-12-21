### Changed

- `POST /api/v1/grants` now mints against a per-principal-per-project budget (60 mints a minute on each project) instead of one per-principal budget across all projects: one service principal fronting many projects gets a full budget per project. Attempts that never reach a validated project (invented ids, unmintable scopes, no minting privilege) share one per-principal fallback bucket at the same budget. The 429 body and `Retry-After` behaviour are unchanged.
