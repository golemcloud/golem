---
name: writing-executor-tests
description: "Writes and reviews worker-executor tests as readable scenarios with independent expected results and causal synchronization. Use when adding, refactoring or reviewing executor tests, their test-utils helpers, or runtime hooks and instrumentation added for tests. Not needed for running unchanged tests."
---

# Writing executor tests

Read [`golem-worker-executor-tests/tests/AGENTS.md`](../../../golem-worker-executor-tests/tests/AGENTS.md) before editing. It owns the authoring rules, including the exception policy for runtime test hooks. Apply them to supporting helpers and runtime coordination too, even outside that directory. Using the DSL helpers alone does not satisfy the readability rules.

## Before writing

- Name the guarantee and a plausible wrong implementation. Choose inputs and an independently derived expected result that distinguish them.
- Give each independent lifecycle scenario its own test body. Identify only the phases that must share an executor, worker or recorded history; keep those together with named phase functions.
- For an ordering claim, identify the observable event that establishes each prerequisite and the dependency that holds it. If no production boundary exposes the required fact, check the actual primitive in a colocated test before proposing a runtime hook.

## Before handing back the change

When a test gains or changes a file dependency, check its filtered discovery report against the files the scenario actually reads, including update targets. Follow the fixture declarations in the scoped rules and the discovery workflow in `testing`.

Review every added or changed test body and helper against the scoped rules, after running the affected tests with `testing`. For a refactor, map the old scenarios, crash windows, effect counters and assertions to the new tests; preserve them all.

Read each test from its entry point: can a reviewer see setup, action and explicit checks without following scenario dispatch? Follow shared-helper callers and runtime-hook declarations too. Fix violations rather than treating a passing test, macro-generated test names or use of `OplogShape` as a readability check. Report any remaining hook exception with its rationale.

For durability-specific crash and replay evidence, load `understanding-durable-execution` and read `reference/testing-patterns.md`. For commands, test filters and fixture builds, load `testing`.
