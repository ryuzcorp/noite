### Fixed

- Void deploys now honour the manifest's `compatibilityDate` (from the app's `void.config.ts` / Wrangler `compatibility_date`) as the deployed Worker's `compatibility_date`, so redeploying does not silently opt an app into newly date-gated runtime behaviour. A missing date still falls back to the UTC deploy day; malformed, future, or unsupported dates are refused at deploy with a clear 4xx error naming `compatibilityDate`.
