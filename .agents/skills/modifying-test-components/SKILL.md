---
name: modifying-test-components
description: Builds or modifies selected test WASM components in test-components/. Use for fixture source changes, missing artifacts, or SDK changes requiring targeted downstream rebuilds.
---

# Modifying Test Components

Build only the Wasm files the selected tests need. Start with the test-r discovery report described in **Test Components** in `testing`. A file can exist and still need a rebuild after its SDK, bindings or inherited CLI template changed.

## Find the Dependency and Build Path

Read the selected app's `AGENTS.md` and manifest when present. If the report cannot identify one producer, trace the expected export through the manifest's copy rules and inherited templates. One app can produce several exports. Check its SDK dependencies in the manifests rather than inferring the language from its name.

For listed apps, the script uses `GOLEM_CLI` or searches the Cargo target directory (debug before release), then PATH. **After a CLI template change, rebuild the CLI from the current checkout and set `GOLEM_CLI` to the absolute path of that binary.** The CLI embeds templates at compile time. An older debug `golem` can otherwise win over a rebuilt `golem-cli`. From the repository root, for example (Bash and jq):

```bash
set -o pipefail
GOLEM_CLI=$(cargo build -p golem-cli --bin golem-cli --message-format=json-render-diagnostics |
  jq -er 'select(.reason == "compiler-artifact" and .target.name == "golem-cli" and .executable) | .executable') || exit 1
export GOLEM_CLI
```

After SDK and binding setup, use the application directory from `bash build-components.sh list-apps` in `test-components`. Choose one command per app:

```shell
cd test-components
# Missing fixture with current inputs:
bash build-components.sh --app agent-updates-v2
# Known or suspected stale output, including SDK, binding or template changes:
GOLEM_FIXTURE_CACHE= bash build-components.sh rebuild --app agent-updates-v2
```

The script tries cache restoration before cleaning. Clear `GOLEM_FIXTURE_CACHE` for that invocation and use `rebuild` to clean the app first. Otherwise the CLI can skip compilation and copy the old Wasm when only a path dependency changed. Check the build log for the expected compiler step before trusting the export.

`--app` uses the group's build and copy steps. Keep benchmarks, retention fixtures and tracked Wasms on their dedicated paths. For an unlisted app follow its own build instructions. All mutating `golem build` commands require `--yes`. Verify the copied top-level `test-components/*.wasm`, not just an intermediate `golem-temp` file.

## Keep Automatic Migrations

Before rebuilding, note the existing status of the selected component's source directory. A build
with the latest locally built Golem binary may migrate tracked source files, including manifests,
embedded skills, and other current-format metadata. Inspect changes newly produced by the build to
confirm they are migration output, then keep and include all of them in the changeset. They are part
of the rebuild even when they are unrelated to the source or SDK change that prompted it. Do not
revert, discard, or omit these migrations to narrow the diff; test components intentionally evolve
with Golem.

## SDK Prerequisites

- Rust SDK change: rebuild only components whose manifests resolve to the changed local SDK.
- TypeScript SDK change: from `sdks/ts`, install dependencies, run `pnpm run build`, then `pnpm run build-agent-template` before affected TS components. Current tooling also needs the repository's configured Node/pnpm, WASI SDK, `wasm-rquickjs-cli`, Rust `wasm32-wasip2`, and other prerequisites documented by `sdks/ts/AGENTS.md`/CI.
- `cargo make build-sdk-ts` skips when `packages/golem-ts-sdk/dist`, `packages/golem-ts-sdk/wasm/agent_guest.wasm`, `agent_guest.names.json` and `oplog_processor_guest.names.json` in the same `wasm` directory all exist; that is an existence cache, not freshness validation. Clean/rebuild explicitly after TS SDK source changes.

## Tracked Concurrent Fixtures

Two intentional exceptions are tracked WASMs and are excluded from `build-components.sh`:

- `test-components/concurrent-delivery-order/concurrent_delivery_order.wasm` — `cargo make build-concurrent-delivery-order-component`
- `test-components/concurrent-runtime-events/concurrent_runtime_events.wasm` — `cargo make build-concurrent-runtime-events-component`

Use only their dedicated tasks; they build minimal component-model-async fixtures and run `wasm-tools validate --features all`. Commit changed fixture WASMs.

## Validate

Confirm every expected destination exists and is non-empty; run `wasm-tools validate --features all <artifact>` when diagnosing or changing component construction. Then run the smallest consuming test. Tests that invoke Cargo, Golem, npm, or compilers as subprocesses belong specifically in the CLI integration test suite; unit, worker-executor, and non-CLI integration tests must not spawn them. Do not add legacy build fallbacks or compatibility paths; that remains prohibited until the repository-wide backward-compatibility policy is revised.
