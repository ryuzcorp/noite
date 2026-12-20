### Changed

- Console labels now follow the project/instance vocabulary: the Noite ID **Apps** page is **OIDC clients**, **CI Trust & Tokens** is **Instance trust**, the project **Access** section is **Project sign-in**, and the settings anchor is **Project tokens**. Sidebar entries read **Instance settings** and **Project settings**, and the Groups entry has its own icon.
- The orphan top-level console **Settings** page is gone; appearance and install controls live under **Account**.
- The instance overview loads each project's request sparkline as its card scrolls into view instead of waiting for every project's metrics up front, so the project list and activity feed render sooner.

### Removed

- The console top-level `/settings` route; use **Account** for theme and install controls.
