### Added

- `NOITE_ENGINE=podman` in the installer: rootful Podman (socket-activated, no resident daemon) as the container engine for Void sandboxes. The installer adds only the Docker CLI and compose plugin and talks to Podman through a CLI context; the default stays `docker`. `/ready` reports the engine as `sandbox.engineName`.

### Changed

- The sandbox relay socket lives on a dedicated `noite-relay` volume instead of a `volume-subpath` mount of the data volume, which Podman ignores. Existing installs migrate on first boot: the old relay is replaced, no data moves, and installs whose compose file predates the volume keep the previous layout.
