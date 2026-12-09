### Fixed

- Sandboxes on rootful Podman (`NOITE_ENGINE=podman`) get Cello 0.3.6's Podman behaviour: DNS and opted-in internet egress work, kill and abort settle within seconds, and on AppArmor hosts sandboxes run under Cello's `cello-default` profile (the image now ships `apparmor_parser`). Previously the runner's engine proxy hid the engine from Cello, which then treated Podman as Docker.
