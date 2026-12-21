### Added

- `POST /api/v1/projects/{id}/commits` takes Outer's edit ops server-side: `edits` (exact-match replacements, `old` exactly once unless `replaceAll`), `lineEdits` (inclusive 1-based ranges), `inserts` (after-line anchors), and one unified-diff or Codex `*** Begin Patch` `patch`, each with per-file `expectBlob` pins. Ops apply against the base tree inside the same CAS/collaborator guards as puts (pins first, then exact edits, line ops, patch; a rejected op fails the whole commit), with the same caps and refusals Outer's mirror engine produced. Failures are coded JSON the transport edge passes through: `invalid_argument` (400, full retry detail), `not_found` (404, missing base file), `tip_moved` / `blob_conflict` (409). The zero-match hint quotes file text, so deploy-only grants get counts without the closest-lines window.

### Changed

- The commit/archive mutation budget and the build-admission budget are keyed per principal _and_ project (60/min each): one service principal fronting many projects gets a full budget per project, while one principal still cannot flood a single project. Grant minting stays per principal.

### Fixed

- Conflicting `expectBlob` pins for one file across different op kinds (`puts`, `edits`, `lineEdits`, `inserts`) are a 400 through one shared check instead of the first pin silently winning; oversized `old` texts skip the zero-match hint (counts still report) under a per-request hint work budget; and out-of-range or overflowing numbered-hunk starts refuse with a typed 400 instead of panicking.
