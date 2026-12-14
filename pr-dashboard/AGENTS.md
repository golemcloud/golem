# PR dashboard

The live Golem 2 PR dashboard: a separate pnpm project outside the Cargo build, deployed to the
`vigoo/golem-ci` Box with `amp boxes deploy` from this folder.

- Effect on the server and in the page. Read `node_modules/effect/AGENTS.md` and, for the page,
  `node_modules/effect/ai-docs/src/90_ui` before changing Effect code. The `effect` version is pinned
  because Effect UI is a preview.
- `src/compute/Compute.ts` is the whole ranking as one pure function. Keep it free of I/O and keep
  ties breaking on the PR key, so equal inputs give the same order. `test/compute.test.ts` covers it.
- `src/sync/Sync.ts` polls GitHub every `POLL_MINUTES` (default 5) and refetches only PRs whose
  `updatedAt` or head changed. It rereads Linear hourly and the planning site every 6 hours.
- The store is one SQLite file in `AMP_DEPLOYMENT_DATA_DIRECTORY`. It holds the API responses and the
  last computed dashboard.
- `config.json` lists the watched repositories and the review rules.
- The service needs the deployment secrets `GITHUB_TOKEN` and `LINEAR_API_KEY`.
- Run `pnpm lint` and `pnpm test`. Lint names its paths, because `oxlint .` runs out of memory.
