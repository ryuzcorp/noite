# Tests and changelog fragments

Read before writing or debugging a test, or adding release notes.

## Test hygiene

Tests must catch real, consumer-visible bugs. No retries, no wall-clock sleeps in tests: flakes are bugs, fix them at the root — poll the real condition (`expect.poll`), await a real signal, inject the clock (hand-fired timers, paused time, fake timers), or use `AbortSignal.timeout` for a pure deadline. `scripts/check-tests.ts` (run in `check.yml`) enforces this; `scripts/check-tests.test.ts` unit-tests the checker.

A fail-before test proves a fix: reproduce the bug first, then revert the fix and confirm the test fails.

Tests that publish refs or read mirrors go through the one shared fake platform node (`source::mirror::FakeNode::seed`, wired through the `set_test_remote` seam so the real `git fetch`/`push` transport runs with no Cello node). Keep the guard alive until the test's last mirror read or publish, and never add a second fake.

## Changelog fragments

Release notes go in `changelog.d/<unique-topic>.md` (one file per change, the CHANGELOG's own `### <Section>` headings with `- ` bullets); the release script also folds pending `## [Unreleased]` notes. `bun scripts/check-changelog.ts` validates fragments and pending notes. Add an `### Operator action required` bullet whenever an upgrading operator must know or do something.

## PR size

Prefer small, focused changes. When a PR-like diff is large this repo expects the work to be split into reviewable steps.
