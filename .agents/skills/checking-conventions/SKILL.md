---
name: checking-conventions
description: Runs Golem's scoped convention checks during development, self-review or PR review. Use when asked to check local conventions or run Jev rules; does not replace the normal review workflow.
---

# Checking conventions

Read `conventions/README.md` for setup, scope and report semantics. Use `cargo make conventions prepare` for deterministic preparation only. For authorized model-assisted checking, use the repository Amp tool `check_conventions` in the active thread; no standalone CLI decision bridge exists.

- For development, omit `head` to include the working tree. For self-review and external review, resolve the merge base and pass its SHA as `base` and the exact reviewed SHA as `head`. Inspect external source before trusting or loading its plugin.
- Keep `skipCompliant` false unless the user explicitly opts into experimental skipping. Set a call budget appropriate to the requested scope; the default is 20. Report uncovered candidates instead of silently spending more.
- Inspect the saved report and its ledger. A completed cited response can say compliant, violation or insufficient_context. Missing, skipped, failed, interrupted and budget-exhausted checks are not approvals. Compare findings with the base because selection includes unchanged declarations in changed files.
- Validate each finding against its cited source and scoped exception before including it in a review. State the exact head and coverage limits. Keep normal native checks, plugin self-review and golem-review responsibilities unchanged; this tool neither posts findings nor authorizes review-state changes.

If the tool is absent, reload the repository plugin using the host's supported plugin loader. Do not invent an Amp command or bypass the active-thread API with another agent. A preparation-only request authorizes no inference.
