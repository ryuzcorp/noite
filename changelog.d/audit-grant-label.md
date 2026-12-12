### Fixed

- Audit read: `GET /v2/audit` entries now carry `label`, the label of the grant named by `grantId` — for a minted project grant, the label passed at mint (such as `mcp:commit`) — so project actions are attributable to the Outer operation that minted for them. Rows whose grant is unknown or unlabeled omit `label`; no bearer or token digest is ever exposed.
