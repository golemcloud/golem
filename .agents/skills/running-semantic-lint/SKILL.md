---
name: running-semantic-lint
description: Runs Golem's semantic rule linter through Amp during development, self-review or PR review. Use for scoped source policies, including conventions, architecture and SDK rules; does not replace native checks or full review.
---

# Running the semantic rule linter

Read `semantic-lint/README.md` for setup, scope and report semantics. Run `cargo make semantic-lint-setup` (or `npm --prefix semantic-lint ci` then `node semantic-lint/setup.ts`) once per checkout and after lockfile changes. This needs Node 24/npm and Git; inference also needs Amp. No Rust build, Bun, global scanner or generated dist is required. Use `cargo make semantic-lint-prepare-evidence` or `node semantic-lint/cli.ts prepare` for deterministic preparation only. For authorized model-assisted checking, use the repository Amp tool `semantic_lint` in the active thread. The CLI and plugin share preparation; the shipped convention rules do not limit the policies it can assess.

- Use `mode: worktree` for current files or `mode: staged` for an immutable index snapshot. For self-review and external review use `mode: pr` with a Golem PR number/URL, or `mode: range` with explicit base/head revisions. PR mode can fetch Git objects, never checkout or load PR code. Rules/config always come from this trusted checkout.
- Inspect resolved settings with `cargo make semantic-lint-explain-config --file PATH` before inference. YAML controls presets, models, questions, thresholds and evidence; tool `execution` fields override rule settings. Keep `execution.routing.skipCompliant` false unless the user opts into calibrated experimental skipping. Set `maxCalls` for the whole run, not per rule. Report uncovered candidates instead of silently spending more.
- Inspect the bundle and incremental report under ignored `tmp/semantic-lint/`, including the coverage ledger and effective settings. Configured answers map to compliant, violation or insufficient_context. Missing, skipped, failed, interrupted and budget-exhausted checks are not approvals. Context is explicitly selected, not automatically discovered by the model. Compare findings with the base because selection includes unchanged declarations in changed files.
- Validate each finding against its cited source and scoped exception before including it in a review. State the exact head and coverage limits. Keep normal native checks, plugin self-review and golem-review responsibilities unchanged; this tool neither posts findings nor authorizes review-state changes.

If the tool is absent or outdated, use Reload Configuration (`thread: reload configuration`) or the host's supported plugin loader. Setup does not reload an existing session. `cargo make semantic-lint-verify-amp` checks types and loads a fresh CLI process only. Do not bypass the active-thread API with another agent. A preparation-only request authorizes no inference.
