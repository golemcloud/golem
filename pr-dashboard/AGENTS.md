# PR dashboard

The live Golem 2 PR dashboard: a separate pnpm project outside the Cargo build, deployed to the
`vigoo/golem-ci` Box with `amp boxes deploy` from this folder.

- Effect on the server and in the page. Read `node_modules/effect/AGENTS.md` and, for the page,
  `node_modules/effect/ai-docs/src/90_ui` before changing Effect code. The `effect` version is
  pinned because Effect UI is a preview.
- `src/compute/` is the whole ranking as one pure function, `compute` in `Compute.ts`, which runs
  the steps in order: `PullRequest` (review facts), `Context` (shared lookups), `Links` (tickets,
  issues and PR prerequisites), `Review` (next action and reviewer rules), `Ranking` (order per
  dependency mode) and `Output` (rows, tracks and reviewer load). Keep it free of I/O and keep
  ties breaking on the PR key, so equal inputs give the same order. `test/compute.test.ts` covers
  it.
- `src/ui/DashboardPage.ts` is the page component. Its view is built from view functions, one file
  per part of the page (`PrRow`, `Detail`, `Controls`, `Footer`); they take a `Page` and return a
  builder, as in `ai-docs/src/90_ui/01_basics/60_view-functions.ts`.
- `src/sync/Sync.ts` polls GitHub every `POLL_MINUTES` (default 5) and refetches only PRs whose
  `updatedAt`, head, CI rollup or merge state changed, or that a webhook marked stale. It rereads
  Linear and the planning site hourly. A failed read of any source keeps its stored copy and the
  pass still computes.
- The store is one SQLite file in `AMP_DEPLOYMENT_DATA_DIRECTORY`. It holds the API responses and
  the last computed dashboard.
- `config.json` holds the org, the Linear team, `ampKeyOwner` (the GitHub login whose Amp key runs
  the note jobs; only that person gets links to the jobs' private threads, and `forViewer` removes
  them for anyone else), and the starting repositories and review rules. Signed-in members edit the
  repositories and rules on `/settings` (`src/ui/SettingsPage.ts`, `src/routes/Settings.ts`). Each
  save is a row in `settings_change`, with who saved it and a summary; the latest row replaces the
  file's values through `LiveConfig`, which the sync reads on every pass. A save carries the version
  it was edited from and is refused when someone saved in between.
- The page's controls are Effect UI Kit components (`effect/ui/kit`), drawn and styled once in
  `src/ui/Kit.ts`. Style them through the data attributes the kit writes, such as `data-pressed`.
- GitHub access and sign-in go through a GitHub App on the org. `/setup` creates it from a
  manifest and the store keeps its credentials (`github-app` snapshot), so no app secret is a
  deployment secret. Until the app exists, the service reads GitHub with `GITHUB_TOKEN`, skips
  sign-in, and must stay a private deployment. Once it exists, `/` and `/api` need a session of an
  org member (`src/auth/Session.ts`), membership is rechecked hourly, and the deployment can be
  public.
- `/webhooks/github` and `/webhooks/linear` check signatures and only wake the sync loop for an
  early pass; the sync still reads everything from the APIs. The Linear webhook needs the
  deployment secret `LINEAR_WEBHOOK_SECRET`; `LINEAR_API_KEY` stays for reads.
- `src/notify/Slack.ts` posts to the Slack incoming webhook in the deployment secret
  `SLACK_WEBHOOK_URL` (`#golem-dev-pr`) when a PR's next step becomes "Ready to merge" after a
  compute. The `notification` table records each message by PR and head commit, so a restart never
  sends twice. Without the secret it sends nothing.
- `/mcp` is an MCP server for agents (`src/mcp/Mcp.ts`), with the tools `get_order`, `get_pr` and
  `my_work`. Their answers (`src/mcp/Answers.ts`) reuse the page's helpers in `src/ui/logic.ts`,
  so an agent sees the same order and task groups as a person. A request needs a bearer token that
  a member creates at `/settings/tokens` (`src/auth/Tokens.ts`). The store keeps only the token's
  SHA-256 hash. Like a session, a token rechecks its owner's org membership hourly, and the owner
  leaving the org deletes their tokens. `test/mcp.test.ts` covers the answers.
- `src/enrich/` adds model notes to PRs: a summary of every PR, a verdict on its open review
  threads, and up to three suggested Linear tickets for a PR without one. Drafts get none.
  `Jobs.ts` picks the jobs, builds the prompts and checks the answers; it is pure and
  `test/enrich.test.ts` covers it. Its `LIMITS` set how much of the description, file list, diff,
  threads and Linear issue list a prompt carries, headers and markers included, and `GENERATED`
  lists the files the diff leaves out. The diff comes from the per-file patches, because GitHub's
  diff endpoint refuses PRs with more than 300 files. `Enricher.ts` runs one job at a time with
  `amp -x` (`AmpJob.ts`), which reads the prompt on stdin, with every tool disabled, on the model
  in `AMP_JOB_MODEL` (Haiku by default) and with the deployment secret `AMP_JOB_API_KEY`; without
  the secret it does nothing. A job's key hashes its prompt version and the stored values it reads
  (the tickets key leaves out the file and issue lists on purpose), and the `enrich_job` table
  keeps every model result, failed or not, so a key never runs twice. A job whose input GitHub
  could not give is not stored and runs on a later plan. A summary waits while CI runs or GitHub's
  merge state is UNKNOWN. `AMP_JOB_DAILY_CAP` (default 500) limits jobs per UTC day; a job runs
  the model at most twice, once more when the first run fails or answers off-schema. Bump a
  prompt's version in `Jobs.ts` when you change it.
- `src/sources/Planning.ts` parses the planning site's object literals with JSON5 and never runs
  its scripts, so the planning site cannot reach this process or its secrets.
- Notes never change the ranking. Accepting a suggested ticket on the page (`POST /links`) stores
  a `ticket_link`, which compute treats like a ticket ID in the PR's title.
- Run `pnpm format` after editing, then `pnpm lint` and `pnpm test`. Lint fails on unformatted
  code (dprint, width 100) and names its paths, because `oxlint .` runs out of memory.
- Main validation runs `cargo make validate-pr-dashboard` (install, lint, test and build) in its
  language lane. Pull requests run no checks, so run that task or the pnpm scripts before merging.

## Style

- Write code a reader can scan: one step per line, named intermediate values, early returns.
- Oxlint rejects nested ternaries, functions over 80 lines and complexity over 12. Split such a
  function into named steps instead of disabling the rule; use a lookup table for value mappings.
- Give a long view its own view function with a name that says what it renders.
