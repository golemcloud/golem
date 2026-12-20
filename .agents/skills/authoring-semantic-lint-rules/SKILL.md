---
name: authoring-semantic-lint-rules
description: Adds or changes YAML policies, path scopes, selectors and evidence fixtures for Golem's semantic rule linter. Use when extending source lint rules for a crate, module or SDK.
---

# Authoring semantic lint rules

Rules belong in `semantic-lint/rules/`, with project defaults and presets in `semantic-lint/config.yaml`, not agent settings. Read `semantic-lint/README.md` and the nearest rule before editing. The inactive SDK and context templates are starting shapes, not established policies.

Define one observable requirement and its exceptions from the owning contract or nearest existing equivalent. Policies can cover architecture, error handling, SDK consistency or conventions; the shipped examples do not limit the engine. Prefer a native lint when syntax alone decides the outcome. Scope a judgment rule by directory globs and language; all matching rules apply, so exclude modules with a different contract rather than relying on an override.

Use the `policy-check` preset for a basic judgment, or configure the question, choices and exhaustive standard-outcome mapping. Execution overrides belong in YAML; run-wide budgets cannot be changed by rules. `explain --file PATH` shows resolved settings without inference. Choice maps replace rather than merge.

Select a complete syntax node and require named context roles for every owner, accessor or contract needed to judge it. Use nodes, enclosing/nearby selectors or text guidance; choose candidate or base source explicitly. Presets supply imports, enclosing functions and nearby functions. Base examples show prior code, not proof of correctness. Keep missing evidence incomplete and avoid requiring roles valid code can lack. Add compliant, violating, allowed-exception and missing-context fixtures with independently checked provisional labels; `baseSources` supplies historical fixture context. Run `cargo make semantic-lint-check-config` and `cargo make semantic-lint-test-selection` to check configuration and test selectors/completeness without inference. Use `cargo make semantic-lint-explain-config --file PATH` to inspect effective settings. After implementation changes, run `cargo make semantic-lint-test-tooling` (or `npm --prefix semantic-lint run check`). If dependencies are missing, use `cargo make semantic-lint-setup`; the scanner is pinned locally by the npm lockfile, not installed globally.

Semantic evaluation requires an explicitly authorized Amp run in shadow mode and human validation of the findings. Preparation tests do not establish model accuracy. Skipping requires a configured threshold, evaluated response model version and the calibration hash from `explain`. A matching hash proves configuration identity only; do not claim it proves evaluation or accuracy.
