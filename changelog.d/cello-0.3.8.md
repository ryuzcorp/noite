### Changed

- The bundled Cello runtime is now **0.3.8** (`ghcr.io/ryuzcorp/cello:0.3.8@sha256:cbe4ab8dfabe6f4808d66d8696c569ef057744f4768dda8e331580ca2a6c356c`), the image published by `publish.yml` for tag `v0.3.8`. The 0.3.6→0.3.8 bump changes no enforced sandbox byte: every proxied constant is identical and the request inventory matches the old allowlist plus the already-refused bridge delete.
