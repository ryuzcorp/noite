### Fixed

- Transfer export: orphaned export spool directories (which hold plaintext `project.json` env and the Git bundle during an export) are now prefixed `export-` to avoid colliding with `import-*` spools, swept immediately on runner boot before requests are admitted, and age-swept before subsequent exports.
