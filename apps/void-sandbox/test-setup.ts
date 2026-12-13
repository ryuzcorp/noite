/**
 * Test setup for `vp test` (see package.json `test`: `vp test run`).
 *
 * The `cloudflare:workers` platform module is aliased to
 * `./cloudflare-workers-stub.ts` via `vite.config.ts`, so the real controller
 * classes run over the real `void/_sandbox-container` base with only the
 * platform bindings faked. `controller.test.ts` asserts the stub stays
 * method-free so it can never pollute the method-set gate.
 *
 * Never ships: the image build bundles from `worker.ts`, which never imports
 * this file.
 */

export const testSetupLoaded = true;
