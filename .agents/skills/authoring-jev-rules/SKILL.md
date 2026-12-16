---
name: authoring-jev-rules
description: Adds or changes YAML policies, path scopes, selectors and evidence fixtures for the Amp Jev linter. Use when extending source lint rules for a crate, module or SDK.
---

# Authoring Jev lint rules

Rules belong in `jev-lint/rules/`, not agent settings. Read `jev-lint/README.md` and the nearest rule before editing. The inactive SDK template is a starting shape, not an established SDK policy.

Define one observable requirement and its exceptions from the owning contract or nearest existing equivalent. Policies can cover architecture, error handling, SDK consistency or conventions; the shipped examples do not limit the engine. Prefer a native lint when syntax alone decides the outcome. Scope a judgment rule by directory globs and language; all matching rules apply, so exclude modules with a different contract rather than relying on an override.

Select a complete syntax node and require named context roles for every owner, accessor or contract needed to judge it. A declaration alone can hide the relevant policy. Keep missing evidence incomplete. Add compliant, violating, allowed-exception and missing-context fixtures with independently checked provisional labels. Run `cargo make check-jev-lint` to test actual selectors and completeness without inference.

Semantic evaluation requires an explicitly authorized Amp run in shadow mode and human validation of the findings. Preparation tests do not establish model accuracy. Do not promote a new rule or model version to automatic skipping based on one successful example.
