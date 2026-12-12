### Fixed

- Hosted publish gate: deploys of apps with large framework chunks no longer refused at the publish gate when the complete manifest fits the raised caps — the per-reviewable-file cap is 1 MiB (was 256 KiB), with the 8 MiB total-reviewable-text and 16 MiB serialized-request caps unchanged, so chunky bundles travel in full for review instead of being refused or truncated.
