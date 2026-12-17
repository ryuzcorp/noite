### Changed

- The Caddy build stage follows Docker's re-push of `caddy:2.11.9-builder` (`sha256:409a9e515de42fb07fda78ac23b0c37f75d6a039858c399cad3de5c1c97eeeeb`). The linux/amd64 and linux/arm64 manifests Noite builds from are byte-identical; only the riscv64 and Windows legs moved. Caddy is still 2.11.9.
