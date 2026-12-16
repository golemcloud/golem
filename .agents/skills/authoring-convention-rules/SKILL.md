---
name: authoring-convention-rules
description: Adds or changes Golem YAML convention rules, path scopes, selectors and evidence fixtures. Use when extending Jev checks for a crate, module or SDK.
---

# Authoring convention rules

Rules belong in `conventions/rules/`, not agent settings. Read `conventions/README.md` and the nearest rule before editing. The inactive SDK template is a starting shape, not an established SDK policy.

Find the nearest existing equivalent and define one observable convention with its exceptions. Prefer a native lint when syntax alone decides the outcome. Scope a judgment rule by directory globs and language; all matching rules apply, so exclude modules with a different contract rather than relying on an override.

Select a complete syntax node and require named context roles for every owner, accessor or contract needed to judge it. A declaration alone can hide the relevant policy. Keep missing evidence incomplete. Add compliant, violating, allowed-exception and missing-context fixtures with independently checked provisional labels. Run `cargo make check-conventions` to test actual selectors and completeness without inference.

Semantic evaluation requires an explicitly authorized Amp run in shadow mode and human validation of the findings. Preparation tests do not establish model accuracy. Do not promote a new rule or model version to automatic skipping based on one successful example.
