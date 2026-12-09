### Added

- V2 commit reads carry more metadata (additive; v1 shapes unchanged): `GitCommitSummary` gains `body` (the commit message after the subject line, `""` for subject-only messages) in `history`, `commits/{sha}` and `diff` responses, and `TreeEntry` gains `lines` (line count for blobs, `null` unless requested, for binary files, or above the 256 KiB text cap). Line counts are opt-in via `GET /v2/projects/{project_id}/tree?lines=true` so the default tree stays a single `ls-tree`; the listing still caps at 5,000 files.
