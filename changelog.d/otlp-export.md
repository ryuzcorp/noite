### Added

- Opt-in OTLP trace export: `RUNNER_OTEL_COLLECTOR` points every fleet's Cello traces at the operator's collector (HTTP/protobuf), with optional `RUNNER_OTEL_HEADERS` exporter auth headers. Traces go to the collector; `CELLO_OTEL_LOGS=bucket` keeps logs in the bucket Parquet stream the Errors/Logs tabs read. Unset keeps the bucket sink only. A bad URL (or headers without a collector) refuses boot with a clear error.
