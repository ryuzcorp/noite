### Fixed

- `POST /api/v1/email/send` creates its send ledger itself: on an instance whose first void-platform request was an instance send, the table was missing and every send failed with `upstream_error` ("email store unavailable").
