### Fixed

- Hosted HTML on an isolated tenant host no longer truncates when the edge flushes before the page's body is complete (Caddy runs with `flush_interval -1`). The first flush used to commit the app's `Content-Length` together with the larger shim-injected body, so `net/http` refused the write and the visitor received zero bytes. The edge now drops the app's `Content-Length` before injecting the shim, streams the rest of the page once an early flush commits, and injects the cookie shim exactly once.
