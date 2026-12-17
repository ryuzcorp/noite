### Changed

- The Void edge dispatch wrapper now embeds a generated slice of `@void/edge` 1.17.1 instead of a hand-ported copy, and ISR key encoding is pinned to `@void/isr` 1.17.1 by generated test vectors. CI regenerates both and fails on drift (`docker/generate-void-edge.ts --check`).
