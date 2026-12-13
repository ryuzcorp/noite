/* Stub for the `cloudflare:workers` platform module under `vp test`. */
/* oxlint-disable eslint/max-classes-per-file -- three stub bases share the mock factory module */
// oxlint-disable-next-line typescript/no-extraneous-class -- constructible base.
class StubDurableObject<Env> {
  protected ctx: DurableObjectState;
  protected env: Env;

  constructor(ctx: DurableObjectState, env: Env) {
    this.ctx = ctx;
    this.env = env;
  }
}

class StubWorkerEntrypoint<Env> {
  protected ctx: ExecutionContext;
  protected env: Env;

  constructor(ctx: ExecutionContext, env: Env) {
    this.ctx = ctx;
    this.env = env;
  }
}

// oxlint-disable-next-line typescript/no-extraneous-class -- constructible base.
class StubRpcTarget {}

export const DurableObject = StubDurableObject;
export const RpcTarget = StubRpcTarget;
export const WorkerEntrypoint = StubWorkerEntrypoint;
