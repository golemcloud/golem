---
name: running-jev-lint
description: Runs Golem's generic Amp Jev linter during development, self-review or PR review. Use for scoped source policies, including conventions, architecture and SDK rules; does not replace native checks or full review.
---

# Running the Amp Jev linter

Read `jev-lint/README.md` for setup, scope and report semantics. Use `cargo make jev-lint prepare` for deterministic preparation only. For authorized model-assisted checking, use the repository Amp tool `jev_lint` in the active thread; no standalone CLI decision bridge exists. The shipped convention rules are examples, not a limit on the policies the linter can assess.

- Use `mode: worktree` for current files or `mode: staged` for an immutable index snapshot. For self-review and external review use `mode: pr` with a Golem PR number/URL, or `mode: range` with explicit base/head revisions. PR mode can fetch Git objects, never checkout or load PR code. Rules/config always come from this trusted checkout.
- Inspect resolved settings with `cargo make jev-lint explain --file PATH` before inference. YAML controls presets, models, questions, thresholds and evidence; tool `execution` fields override rule settings. Keep `execution.routing.skipCompliant` false unless the user opts into calibrated experimental skipping. Set `maxCalls` for the whole run, not per rule. Report uncovered candidates instead of silently spending more.
- Inspect the bundle and incremental report under ignored `tmp/jev-lint/`, including the coverage ledger and effective settings. Configured answers map to compliant, violation or insufficient_context. Missing, skipped, failed, interrupted and budget-exhausted checks are not approvals. Context is explicitly selected, not automatically discovered by the model. Compare findings with the base because selection includes unchanged declarations in changed files.
- Validate each finding against its cited source and scoped exception before including it in a review. State the exact head and coverage limits. Keep normal native checks, plugin self-review and golem-review responsibilities unchanged; this tool neither posts findings nor authorizes review-state changes.

If the tool is absent, reload the repository plugin using the host's supported plugin loader. Do not invent an Amp command or bypass the active-thread API with another agent. A preparation-only request authorizes no inference.
