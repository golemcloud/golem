# Ops Rebuild Tasks

`[ ]` pending, `[~]` active, `[x]` complete.

## Contract

- [x] Stable destination and navigation model locked.
- [x] Metrics dashboard, Explore, and panel catalogue locked.
- [x] Oplog bounded-search and correlation direction locked.
- [x] Configuration Environment/Account/Server scope locked.
- [x] TUI-only first milestone and deferred work recorded.

## Foundation

- [x] Add typed `OpsDestination` and per-destination route stacks.
- [x] Add horizontal scrollable Ops tab bar and direct leader navigation.
- [x] Reserve `App` for `TuiApp`, align page modules with destinations, and use
  `mod.rs` for directory-backed TUI modules.
- [x] Move modular Overview, Deployments, Metrics, Oplog, Configuration,
  Stream, and SSH page state into `OpsWorkspace`.
- [~] Delegate Ops input, update, render, help, actions, and hit geometry from
  the shell to `OpsWorkspace` and its page modules.
- [x] Delegate Overview route-local key/pointer input and render-page selection
  through typed workspace results; keep provider execution at the shell edge.
- [x] Introduce a typed `OpsEvent` boundary before moving page update loops out
  of the shell; do not create a second route or focus model during extraction.
- [~] Add shared async, collection, details, time-range, and chart state.
- [x] Move Agents retained state and metadata caching under `OpsWorkspace`;
  keep provider execution at the shell edge until typed update delegation.
- [ ] Derive help and palette visibility from exact route/focus.

## Metrics backend

- [x] Add temporality and source oplog index to local metric models/store.
- [x] Upgrade local observability schema to version 2.
- [x] Replace whole-range in-memory queries and every-Nth sampling.
- [x] Add truthful bucket transforms, gauge seeds, gaps, and approximation flags.
- [x] Add typed Agent/Server dashboard request and response.
- [~] Add exporter source-index attributes in the 1.6.0 source; publication is
  a separate checkpoint.
- [ ] Publish the exporter, advance the artifact lock and provisioned plugin
  version together, and validate the fetched artifact. Do not commit the WASM.

## Metrics UI

- [x] Add Dashboard/Explore and Agent/Server controls.
- [x] Add global range, live/pause, refresh, and freshness state.
- [x] Implement Agent stats and six curated panels.
- [x] Implement Server stats and nine curated panels.
- [x] Add responsive chart grid, cursor inspection, expansion, and handoff.
- [x] Add paged Explore families/series and six-series compatibility checks.

## Oplog and Stream

- [x] Add executor scan-limit configuration and generated config updates.
- [x] Separate raw GET paging from structured POST search.
- [x] Carry scanned progress and continuations across gRPC/service/REST/client.
- [x] Add CLI time-range search flags and preserve structured entry output.
- [x] Extract typed Oplog presentation and implement safe grouping.
- [x] Retain typed entries and attribution in the Oplog explorer projection.
- [x] Separate instant loaded filtering from bounded server search.
- [x] Add per-Agent lenient grouping for contiguous pages and disable adjacency
  inference for sparse server results.
- [x] Mark open, partial, and orphan groups instead of rejecting malformed or
  incomplete loaded history.
- [x] Add semantic journal rows, loaded event map, and structured attribution
  details.
- [x] Adapt row identity density for single- and multi-Agent scopes with safe
  handling for long AgentIDs.
- [ ] After the journal checkpoint is visually accepted, add foldable
  typed-schema trees, category/index navigation, and dedicated
  invocation-timeline/console summary subviews.
- [x] Implement exact/mixed scope, order, Stop/Resume, and Load More.
- [x] Extract typed Stream transport from CLI output.
- [x] Add persistent background Stream buffer, unread, reconnect, and drop state.

## Agent SSH

- [x] Extract shared connection/submission/cwd/fingerprint session state from
  the standalone Reedline adapter.
- [x] Add one exact-Agent SSH route under Agents without adding an Ops tab.
- [x] Add native input, visible cursor, local history, semantic transcript,
  scrolling, context-generation checks, and direct command-palette entry.
- [x] Add native completion, persistent shared history, multiline editing, and
  shell-token highlighting without embedding Reedline or a nested CLI.
- [x] Add explicit `ctrl+c` cancellation backed by the invocation key, with a
  visible warning and lookup key when an already-running command cannot stop.

## Deployments and Configuration

- [x] Add current deployment and recent revision landing.
- [x] Add full history, revision details, and typed compare.
- [x] Rebuild revision details as resizable Categories, Entries, and Details;
  retain zero-count categories and selected-change detail in compare.
- [x] Add Environment configuration kinds with typed masked projections.
- [x] Add full Account catalogue with typed projections.
- [x] Add resolved/observed Server configuration and capability kinds.

## Overview and acceptance

- [x] Add lightweight deployment/server/collector/Stream status and a stable
  quick-jump directory without querying Metrics or full revision composition.
- [x] Add explicit cross-destination scope/range handoff.
- [~] Add all page/state preview fixtures behind `tui-preview` (all ready-state destinations complete; exceptional and nested route states remain).
- [x] Complete wide/medium/narrow/short/1×1 automated render coverage.
- [ ] Complete focused tests, checks, generated artifacts, and manual demo run.
- [ ] Update review ledger and mark the Ops foundation accepted.

## Ops UX consolidation

- [x] Give every active text input explicit mode ownership, shared input
  styling, a visible terminal cursor, and apply/cancel semantics.
- [x] Replace the query-heavy Overview dashboard with a cheap status and
  quick-jump cockpit.
- [x] Apply one hierarchy and continuous pane chrome across Ops destinations.
- [x] Move related investigation actions out of pane-title decoration into one
  reusable in-pane Related row.
- [x] Persist right/bottom placement, both ratios, and promoted main pane per
  multi-pane Ops view.
- [x] Add the Agent action chooser for Details, Oplog, Metrics, Stream, and SSH.
- [x] Add typed, pointer-addressable breadcrumbs with middle elision for long
  AgentIDs and deep deployment routes.
- [x] Make Agent, Metrics, Oplog, and Stream scope handoffs visible in-page.
- [x] Rebuild Oplog as a navigable master/details journal and forensic viewer.
- [x] Bring row selection, pane scrolling, split resizing, and scrollbar
  interaction to pointer parity on every Ops destination.
- [x] Review Metrics chart density, legends, inspection, and empty/error states
  as a final minimal-Grafana pass.
- [ ] Complete terminal visual review of each finished checkpoint before Ops
  acceptance.
