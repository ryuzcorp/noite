### Added

- Project readers can page through fleet stdout and stderr across restarts with `GET /v2/projects/{id}/logs/entries`, and read hourly status counts, window latency percentiles and traffic breakdowns with `GET /v2/projects/{id}/metrics/summary`. Both reads default to production and accept a preview environment id.
