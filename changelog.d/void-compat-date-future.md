### Fixed

- Void deploy `compatibilityDate` validation now matches workerd: a date after today's UTC date is refused with a 400 naming `compatibilityDate` (previously UTC tomorrow was also accepted). An omitted date still defaults to the UTC deploy day, and the manifest date and user `compatibilityFlags` pass through to the deployed Worker config.
