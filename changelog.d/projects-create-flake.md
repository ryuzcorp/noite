### Fixed

- The dropped-caller create/rename tests rendezvous on the detached task's `started` hook before aborting the caller: aborting on a blind 300 ms sleep could drop the waiter before it spawned the owned work under load, and the `finished` notification would never fire (30 s `Elapsed`). Same-race coverage for `rename`, plus deterministic `detached` unit tests for abort-before-spawn silence and the `started` rendezvous.
