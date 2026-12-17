### Added

- Instances can be renamed from the Instances page, and sign-in can be enabled or disabled inline; the Connect dialog accepts bare domains and reports connection failures in plain language.
- The instance overview adds a "Deploy your first app" quickstart with copy-ready Void CLI and Git Push tabs, and the sign-in page spells out the three sign-in steps.
- The command palette (`Ctrl/⌘K`, with an OS-aware hint) covers navigation, project actions, Noite ID entries, Replay, and light/dark/system appearance; the sidebar groups entries under Overview, Projects, Noite ID, and Instance, and the instance switcher is a keyboard-accessible menu.
- Area and KPI charts support hover, focus, and arrow-key tooltips; the Usage page adds a "Chart kind" selector with a time-series chart, and the error list shows a 24-hour occurrence sparkline.
- Error detail links to "Reproduce in Replay", which pre-fills the replay scenario from the error and shows the error context on the Replay page.

### Changed

- Projects are organized into seven top-level tabs (Overview, Deployments, Observability, Data, Environment, Domains, Settings) with section sub-navigation inside Deployments, Observability, and Settings.
- Git and Void CLI deploys are presented equally: a Deploy button on every project tab opens a dialog offering both, the project's repository origin and source mode appear on Overview and Settings, and Git push is shown as disabled when the instance turns it off.
