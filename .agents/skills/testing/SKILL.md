---
name: testing
description: "Running and debugging tests in the Golem workspace. Use when writing tests, running specific tests, filtering tests, debugging test failures, or understanding test infrastructure."
---

# Testing in Golem

When adding, refactoring or reviewing worker-executor tests, their test-utils helpers, or runtime hooks and instrumentation added for tests, load `writing-executor-tests` before editing. It covers authoring and readability; this skill covers test execution. Running unchanged tests does not need the authoring skill.

Root-workspace Rust tests use [test-r](https://test-r.vigoo.dev). Each test crate or integration-test
entry point using test-r must call `test_r::enable!()`, and `test_r::test` must be in lexical scope
wherever `#[test]` is used. Separate workspaces may have their own harness setup.

```rust
#[cfg(test)]
test_r::enable!();

#[cfg(test)]
mod tests {
    use test_r::test;

    #[test]
    fn my_test() {
        // ...
    }
}
```

## Choosing the Right Test Command

**Do not run `cargo make test`** — it runs broad root-workspace unit, worker-executor, service, and
CLI integration suites and takes a very long time.

Main PRs run no tests. Follow the repository's local verification policy before opening or merging a PR. Start with the smallest affected test, module or package:

| Scope | Test Command |
|-------------|--------------|
| One Rust test or module | `cargo test -p <crate> -- <test_name> --report-time` |
| One crate's library tests | `cargo test -p <crate> --lib -- --report-time` |
| Worker executor behavior | Targeted integration test filter with `RUST_MIN_STACK=33554432`, as below |
| CLI behavior | `cargo-test-r run --package golem-cli --test integration <filter> -- --report-time` |
| CLI structured output/schema | `cargo test -p golem-cli cli_output_schema_ --lib` + `cargo make check-cli-output-schema` |

Broad suites are exceptions for a specific affected contract that targeted checks cannot cover, or an explicit user request: `cargo make unit-tests`, `cargo make worker-executor-tests`, `cargo make integration-tests`, and `cargo make cli-integration-tests`. Missing PR tests alone is not a reason to run them.

**Whenever tests are modified, always run the affected tests to verify they still pass before considering the task complete.**

For running specific tests during development:
```shell
cargo test -p <crate> -- <test_name> --report-time
```

Worker-executor integration tests need the same 32 MiB native thread stacks as the production
runtime. The `worker-executor-tests*` cargo-make tasks set `RUST_MIN_STACK=33554432`. Direct Cargo,
`cargo-test-r`, and prebuilt test-binary invocations bypass that task environment, so set it before
launching the process:

```shell
RUST_MIN_STACK=33554432 cargo test -p golem-worker-executor-tests --test integration -- <test_name> --report-time
```

Without this setting, the invocation stack guard can allocate and release a temporary stack on
every poll, adding page faults and latency that production's reusable stacks avoid. This setting
does not override tests that explicitly request a smaller stack. For an ignored test, use
`--include-ignored` and verify a nonzero executed test count; `--ignored` can select the test
without executing it in the pinned test-r version.

For `golem-cli` structured output schema or generator changes, load the
`modifying-cli-output-schema` skill. If arbitrary output generators changed,
rerun this prop test a few times to catch generator/schema drift:

```shell
cargo test -p golem-cli cli_output_schema_accepts_registered_generated_examples --lib -- --report-time
```

If CLI JSON output field names, `$type` names, or invoke JSON unwrapping changed,
also keep `golem-skills/skills` and tests under `golem-skills/tests` up to date.

## External Process Ownership

Tests that directly execute external processes belong in the CLI integration test suite. This
includes Golem binaries such as `golem` and `golem-cli`, and tools or compilers such as `cargo`,
`rustc`, `npm`, `npx`, `tsc`, `bun`, `sbt`, `scala-cli`, and `moon`.

- Unit tests and worker-executor tests must never spawn external processes.
- Non-CLI integration tests must use `golem-test-framework` for process-backed dependencies and
  must not spawn additional processes directly.
- CLI integration tests may spawn the processes required by the behavior they exercise.

Build generated code and test components before the test run rather than invoking their toolchains
from a unit or worker-executor test.

## Test Filtering Rules (test-r)

This project uses `test-r` which supports **multiple filter arguments after `--`**. Filters are OR-matched (a test runs if it matches any filter). Each filter is a **substring match**, not a regex.

Test names in `test-r` are module-qualified paths **without the crate/binary name prefix**. For example, `--list` shows `golem_common::model::oplog::payload::tests::roundtrip_ipaddress` or `integration::plugins::oplog_processor`, but the first segment (`golem_common::` or `integration::`) is the crate/binary name and is **not part of the filterable test name**. The filterable name starts from the second segment.

```shell
# Run a single specific test by function name (substring match):
cargo test -p <crate> -- roundtrip_ipaddress --report-time

# Run a single specific test using module path (substring match, omit first segment):
cargo test -p <crate> -- payload::tests::roundtrip_ipaddress --report-time

# Run a single specific test with --exact (must use FULL module path, omitting first segment):
cargo test -p <crate> -- model::oplog::payload::tests::roundtrip_ipaddress --exact --report-time
# For integration tests where --list shows integration::plugins::oplog_processor:
cargo test -p integration-tests --test integration -- plugins::oplog_processor --exact --report-time

# Run multiple specific tests (filters go AFTER --, not before):
cargo test -p <crate> -- test_name_1 test_name_2 test_name_3 --report-time

# WRONG - do NOT include the first segment (crate/binary name) in filters:
# cargo test -p golem-common -- golem_common::model::oplog --report-time
# cargo test -p integration-tests --test integration -- integration::plugins::oplog_processor --report-time

# WRONG - --exact with just the function name (needs full module path minus first segment):
# cargo test -p <crate> -- roundtrip_ipaddress --exact --report-time

# WRONG - multiple filters before -- causes "unexpected argument" error:
# cargo test -p <crate> test1 test2 -- --report-time

# WRONG - regex patterns don't work (filters are substring matches, not regex):
# cargo test -p <crate> -- "test_a|test_b" --report-time
# cargo test -p <crate> -- "test_.*pattern" --report-time
```

**Note:** `--list` in test-r ignores filters and always lists all tests. Do not use `--list` to verify that filters are working. Instead, do a real run and check the `filtered out` count in the result line.

## Debugging Test Failures

Use `--nocapture` when debugging tests:
```shell
cargo test -p <crate> -- <test> --nocapture
```

**Always save test output to a file** when running worker executor tests, integration tests, or CLI tests. These tests are slow and produce potentially thousands of lines of logs. Never pipe output directly to `grep`, `head`, `tail`, etc. — if you need to examine different parts of the output, you would have to re-run the entire slow test. Instead:
```shell
cargo test -p <crate> -- <test> --nocapture > tmp/test_output.txt 2>&1
# Then search/inspect the saved file as needed
rg -n "pattern" tmp/test_output.txt
```

**Handling hanging tests:** Load the `debugging-hanging-tests` skill for a step-by-step workflow.

## Test Components

Worker executor tests, integration tests, and CLI integration tests can depend on built WASM artifacts in `test-components/`. Generated `.wasm` files are generally not checked into the repository, so compiling the test components used by the selected tests is a separate prerequisite step before running the tests. The checked-in `concurrent-delivery-order` and `concurrent-runtime-events` WASMs are intentional minimal-fixture exceptions.

1. For a trusted test-r binary, use the [discovery example in CONTRIBUTING.md](../../../CONTRIBUTING.md#preparing-the-pull-request). Match the intended target, features, environment and filters. Discovery runs registration and generators, not fixture constructors or test bodies.
2. If starting from a changed fixture, SDK or CLI template, first omit the test filter and pass the changed files to the planner via Git (`--base <local-ref>` for committed changes). Use the reverse candidates to choose tests, then generate a fresh filtered report per binary.
3. Check that the intended cases appear. The report covers only declared dependencies. For missing declarations, ambiguous producers or a harness without discovery, inspect the test and its helpers before concluding that no build is needed.
4. Use `modifying-test-components` for missing or stale fixtures. Then run the same selection without `--discover-to`. Reserve `rebuild-all-test-components` for a full rebuild.

## Timeouts

Add a `#[timeout]` attribute for tests that should fail rather than hang:

```rust
use test_r::test;
use test_r::timeout;

#[test]
#[timeout("30s")]
async fn my_test() {
    // ...
}
```

Choose a timeout generous enough for normal execution but short enough to fail quickly when hung (30s–60s for most tests, up to 120s for complex integration tests).
