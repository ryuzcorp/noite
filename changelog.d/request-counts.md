### Fixed

- `GET /api/v1/usage?kind=requests` counts every admitted app request again, whether or not the project sets a monthly cap or a per-app rate limit. The edge stamped requests only into enforcement zones, so ordinary apps never landed a row in `edge_minute` and request totals (and anything reading the feed, like monthly limits) went blind while hourly telemetry kept counting. Enforcement is unchanged: a zero cap stays off and a zero rate stays unlimited.
