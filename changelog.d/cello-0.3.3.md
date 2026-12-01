### Changed

- The bundled Cello runtime is now **0.3.3** (`ghcr.io/ryuzcorp/cello:0.3.3@sha256:d9110ef715b122f7c9950e8ba159942dcf4418208df248b5b72657e062d48bcb`), the image published by `publish.yml` for tag `v0.3.3`.
- The control worker opts into `enable_request_signal`: under Cello 0.3.3 `request.signal` fires on client disconnect only with that flag (or a compatibility date of 2026-11-17 or later), and the request-timeout middleware and the SSE stream loops stop on it.
