### Changed

- Noite now serves the Void 1.17 platform contract: discovery advertises `platformVersion` 1.17.0 (the minimum `void@1.17.1` accepts), `/capabilities` reports the new `workersAi` and `workerSettings` probes, and deploy manifests through v10 are validated (v10 `bindings.workersAi`, `bindings.versionMetadata`, `limits.subRequests` and `placement` are shape-checked and refused with their capability until implemented). The dashboard pins `void@1.17.1`.
