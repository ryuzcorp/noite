# `noite` — Host Operational CLI

Zero-dependency Rust binary for operating a self-hosted **Noite** instance (installable via `mise use github:ryuzcorp/noite` once release tarballs are published, or `cargo build --manifest-path apps/cli/Cargo.toml --release`).

Noite is [Void CLI](https://void.cloud/reference/cli) compatible: **`noite` owns host/instance operations only** (`start`, `stop`, `restart`, `update`, `status`, `doctor`, `backup`, `restore`, `logs`, `usage`, `uninstall`, `version`) and never duplicates app workflows (`void init`, `void connect`, `void deploy`, `void db`, `void project`, `void github`).

```sh
noite start --domain app.example.com
noite status
noite doctor
noite update
```
