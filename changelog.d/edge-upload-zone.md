### Fixed

- Void CLI deploy asset uploads (`PUT /void-upload/*`) on the API host now draw from their own per-client edge zone, configured by `NOITE_EDGE_UPLOAD_RPM` (default `12000`, `0` falls back to the API limit), so a deploy's burst of assets no longer exhausts the API's `NOITE_EDGE_RPM` budget; every other API path keeps its existing budget.
