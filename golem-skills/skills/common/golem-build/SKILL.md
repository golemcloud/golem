---
name: golem-build
description: "Building a Golem application. Use when asked to build a Golem project, compile components to WASM, or troubleshoot build errors."
---

# Building a Golem Application with `golem build`

Both `golem` and `golem-cli` can be used — all commands below work with either binary.

## Usage

```shell
golem build --yes
```

Run this from the application root directory (where the root `golem.yaml` is located). It builds all components defined in the project. **Always pass `--yes`** to avoid interactive prompts.

## What `golem build` Does

The build is a multi-step pipeline:

1. **Check** — verifies that required build tools are installed (e.g., `cargo` for Rust, `npm`/`node` for TypeScript).
2. **Build** — executes the build commands defined in `golem.yaml` for each component to produce the final artifact at `componentWasm`. These commands are language-specific:
   - **Rust**: runs `cargo build --target wasm32-wasip2` (or with `--release` for the release preset).
   - **TypeScript**: runs `rollup` to bundle the component (type checking happens in-process during bundling), then injects the bundle into a prebuilt QuickJS WASM and optionally preinitializes it.
   - **Effect**: runs `tsc` and `rollup`, then injects the bundle into the QuickJS WASM shipped by `@golemcloud/effect-golem`. Effect actors are self-describing, so this pipeline does not run `golem-typegen`.
   - **Scala**: runs Scala.js compilation, JavaScript linking, QuickJS WASM injection, actor wrapper generation, and WASM composition.
3. **Generate Bridge** — automatically generates guest clients selected by component `dependencies.agents` and `dependencies.tools`, and any explicitly selected bridge targets. Local providers build before their consumers; dependency clients are generated before consumer compilation. Prefer function dependencies over explicit bridge selection for clients used by a component. Configure runtime function bindings separately: a dependency does not add a binding, and a binding alone does not generate a client.

### Up-to-date Checks

`golem build` tracks file hashes of sources and targets. If nothing changed since the last build, steps are skipped automatically. Use `--force-build` to bypass this.

With the `optimized` preset, the `preinitializeJs` step of a TypeScript, Effect, or Scala component runs module-level code, and an up-to-date build keeps whatever that code fetched at the last build that ran the step. Load `golem-js-runtime` for module-level `await`.

## Build Output

`componentWasm` is the sole final artifact used for metadata extraction and upload. Golem uses its bytes unchanged, without an output-copy stage. Paths are relative to the effective component directory.

The built-in templates configure `componentWasm` as follows:

- **Rust (debug preset)**: `target/wasm32-wasip2/debug/<component_name_snake_case>.wasm`
- **Rust (release preset)**: `target/wasm32-wasip2/release/<component_name_snake_case>.wasm`
- **TypeScript, Effect, and Scala (optimized preset)**: `golem-temp/agents/<component_name_snake_case>.preinitialized.wasm`
- **TypeScript, Effect, and Scala (quick preset)**: `golem-temp/agents/<component_name_snake_case>.dynamic.wasm`

Rust paths use the resolved Cargo target directory (`cargoTarget`), which defaults to `target`. The component name in snake_case is derived from the component name in `golem.yaml`. For example, a Rust component named `my-app:rust-main` produces `target/wasm32-wasip2/debug/my_app_rust_main.wasm` with the debug preset and default target directory.

### Component Sizes

A successful `golem build` ends with `Built N components (preset: <preset>)` and one row per component, ordered by name. Each row shows the final artifact's raw size and raw-size change since the previous successful explicit build. Text uses decimal KB and MB. Raw sizes come from file metadata without reading or compressing the artifact for this report.

Use `golem build --gzip-size` to include gzip analysis sizes. This uses the same deterministic level-9 compression as the size collector and caches unchanged measurements. The compressed bytes are discarded; deployment and storage use the original Wasm. Gzip analysis is off by default, even when a cached measurement exists. The flag does not change the raw-size delta baseline.

`new` means there is no baseline for that component, environment, and effective preset. `unchanged` means the raw size is the same, including when the build steps were up to date. A signed change shows growth or reduction. Different environments and presets keep separate baselines, so switching from `optimized` to `quick` and back in one environment compares with the previous `optimized` build in that environment. A renamed component is new. Mixed presets use `preset: mixed` in the header and identify the preset on each row; no custom preset appears as `none`.

The baseline is `build-sizes.json` in the application's Golem temp directory. Malformed history produces a warning and is replaced after successful measurement; those components report `new`. Filesystem read and write errors still fail the command. Failed builds leave the history unchanged. A full `golem clean` removes it, so the next build reports `new`. An implicit build during `golem deploy` does not advance it. Check-only and bridge-only commands do not measure artifacts or print the size header.

Run builds for one application sequentially. Concurrent builds can overwrite each other's size baselines.

With `--format json` or `--format yaml`, the `$type: build` result contains `built` and a `components` list. Each row contains `componentName`, `preset` (applied custom layers and their ordered `selections`), `rawBytes`, `gzipBytes`, and `deltaBytes`. These are exact byte counts. `gzipBytes` is `null` unless `--gzip-size` is requested. `deltaBytes` is `null` for new components, zero for unchanged sizes, and signed otherwise. The list is empty when the build step was not selected.

## Available Options

| Option | Description |
|--------|-------------|
| `[COMPONENT_NAME]...` | Build only specific components (by default, all components are built) |
| `-s, --step <STEP>` | Run specific build step(s): `check`, `build`, `gen-bridge` |
| `--skip-check` | Skip build-time requirement checks |
| `--force-build` | Skip up-to-date checks, rebuild everything |
| `--gzip-size` | Calculate and report cached gzip analysis sizes in addition to raw sizes |
| `-P, --preset <PRESET>` | Select a component preset (e.g., `release`) |
| `-Y, --yes` | Non-interactive mode — **always use this flag** |

## Build Configuration in `golem.yaml`

Build commands are defined per component template and preset in `golem.yaml`:

```yaml
componentTemplates:
  rust:
    presets:
      debug:
        fast: true
        default: true
        build:
        - command: cargo build --target wasm32-wasip2
        componentWasm: "target/wasm32-wasip2/debug/<name>.wasm"
```

The `build` section is a list of steps. Each step can be:
- `command:` — a shell command to execute
- `injectToPrebuiltQuickjs:` — injects a JS bundle into a QuickJS WASM (TypeScript/Effect/Scala only)
- `preinitializeJs:` — preinitializes the JS runtime in the WASM (TypeScript/Effect/Scala only; the output has no core Wasm names, so trap backtraces show function indexes)

Each step can specify `sources` and `targets` for incremental builds, `dir` for the working directory, and `env` for environment variables.

### Fast Presets and Deployment

Component and component-template presets can carry `fast: true`. Built-in templates mark `quick` for TypeScript, Effect and Scala, and `debug` for Rust, MoonBit and Go. MoonBit also marks `debug-gc`. The marker does not change preset selection or build commands.

Golem records the preset that built each artifact under `golem-temp/build-presets/`, next to the size baseline. An up-to-date build preserves that record. Deploying a recorded fast build to any server other than the built-in `local` server prints a warning naming the component and preset, even when an up-to-date build reuses the artifact under a different current preset. Custom server URLs count as non-local even when they point at localhost. The warning never rejects the deployment. An artifact without a current build record has no fast-preset warning.

## Cleaning Build Artifacts

```shell
golem clean
```

This removes `golem-temp/` and any other directories listed in the `clean` section of each preset.

## Common Build Errors

- **Missing `wasm32-wasip2` target** (Rust): run `rustup target add wasm32-wasip2`
- **Missing npm packages** (TypeScript/Effect): `golem build` automatically runs `npm install` if `package.json` is present but `node_modules` is missing
- **Type errors** (TypeScript/Effect): fix the errors in `.ts` source files reported by the language's build pipeline

For a deeper breakdown of build pipeline stages, dependency auto-fix behavior, and manifest tracing, load `golem-troubleshoot-build`.

## Related Skills

- Load `golem-generating-tool-clients` to generate and import typed clients for existing built-in functions or MCP imports
- Load `golem-troubleshoot-build` when a build fails or when diagnosing manifest/configuration issues
