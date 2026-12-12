### Fixed

- Installer upgrades preserve a hand-placed `compose.tunnel.yaml` overlay: the installer's compose invocation (and the operator commands it prints) now layers the tunnel overlay on whenever the file exists in the install directory, alongside the existing multi-tenant overlay. Previously an upgrade recreated the runner without the overlay, so a tunnel install lost its Cloudflare credentials mount and crash-looped at boot on the missing credentials file.
