---
name: golem-troubleshoot-build
description: "Troubleshooting Golem build failures and debugging manifest file (golem.yaml) configuration. Use when a build fails, when environment variables or config values are not applied as expected, when diagnosing why a manifest property has the wrong value, or when using `golem component manifest-trace` to inspect how golem.yaml layers are resolved."
---

# Troubleshooting Golem Build Failures

Both `golem` and `golem-cli` can be used — all commands below work with either binary.

For the normal build workflow and `golem build` usage, load `golem-build`. This skill focuses on what to do when that build fails.

## Build Pipeline Overview

`golem build` executes a multi-step pipeline. Understanding which step failed is the first step to diagnosing problems:

1. **Check** — proposes dependency and configuration fixes first, then verifies build tools
2. **Build** — runs language-specific compilation commands to produce `componentWasm`, the final artifact used unchanged for metadata extraction and upload, without an output-copy stage
3. **Generate Bridge** — generates bridge SDK code for inter-component communication

Run a single step in isolation with `--step`:

```shell
golem build --step check --yes      # Run only the check step
golem build --step build --yes      # Run only the build step
```

## Build Tool Requirement Checks (After Dependency Fixes)

The **check** step verifies that required system tools are installed and meet minimum version requirements. The checks are language-specific:

### Rust Projects
| Tool | Check | Install Hint |
|------|-------|--------------|
| `rustc` | `rustc --version` (minimum version enforced) | `rustup install stable && rustup default stable` |
| `cargo` | `cargo version` (minimum version enforced) | Installed with Rust toolchain |
| `wasm32-wasip2` target | `rustup target list --installed` | `rustup target add wasm32-wasip2` |

### TypeScript and Effect Projects
| Tool | Check | Install Hint |
|------|-------|--------------|
| `node` | `node --version` (minimum version enforced) | https://nodejs.org/ |
| `npm` | `npm --version` (minimum version enforced) | Installed with Node.js |

### MoonBit Projects
| Tool | Check | Install Hint |
|------|-------|--------------|
| `moon` | `moon version` (minimum version enforced) | https://docs.moonbitlang.com |
| `wasm-tools` | `wasm-tools --version` (minimum version enforced) | https://github.com/bytecodealliance/wasm-tools |

If a tool is missing or below the minimum version, the check step fails with an error message and an install hint. To skip these checks (e.g., if you know tools are installed but detection fails), use `--skip-check`.

## Dependency Validation and Auto-Fix (Before Tool Checks)

Before tool checks, `golem build` validates project dependencies and can apply confirmed fixes. Accepted writes can remain even if a later tool check fails. Rust target detection can use `rustup`, but there is no separate minimum-version check for `rustup` itself.

### Rust Dependency Checks
The CLI inspects every Rust component's `Cargo.toml` (and workspace `Cargo.toml` if present) for:
- **`golem-rust`** — must be present with a semantically compatible version (or matching path for local development)
- **`log`** — checked if present, ensures the `kv` feature is enabled
- **`serde`** — checked if present, ensures the `derive` feature is enabled
- **`serde_json`** — checked if present, version compatibility verified

If dependencies are outdated or missing required features, the CLI shows a diff and prompts for confirmation before applying fixes.

### TypeScript Dependency Checks
The CLI inspects the root `package.json` for:
- **`@golemcloud/golem-ts-sdk`** — must be present with a compatible version
- **Rollup plugins** (`@rollup/plugin-node-resolve`, `@rollup/plugin-typescript`, `@rollup/plugin-commonjs`, `@rollup/plugin-json`) — version compatibility checked
- **`typescript`**, **`rollup`**, **`tslib`**, **`@types/node`** — version compatibility checked

The CLI also validates `tsconfig.json` settings:
- `compilerOptions.moduleResolution` must be `"bundler"`

### Effect Dependency Checks
The CLI inspects the root `package.json` for `@golemcloud/effect-golem`, `effect`, and the shared Rollup/TypeScript build tooling. Effect components require `compilerOptions.moduleResolution` to be `"bundler"`, but do not require the TypeScript SDK package.

### AGENTS.md and Skill Files
The CLI checks that the project's `AGENTS.md` and `.agents/skills/` directory contain up-to-date content matching the current CLI version's templates. Stale guidance updates are part of the confirmation-controlled dependency and configuration fix plan; `--yes` accepts them.

### Checking and Applying Fixes Without Compilation
Run the check step alone to validate and apply fixes without compiling components. This is **not a dry run**: `--yes` accepts dependency and configuration writes, including template guidance updates. Omit `--yes` to review the proposed dependency fixes at the confirmation prompt and decline them; do not treat the check step as a read-only inspection command.

```shell
golem build --step check --yes
```

## Common Build Errors and Solutions

### "X is not available" / Tool Not Found
The CLI cannot find a required tool. Check that it is installed and on your `PATH`:
```shell
which cargo     # Rust
which node      # TypeScript or Effect
which moon      # MoonBit
```

### "X version could not be detected"
The CLI found the tool but could not parse its version. This usually means a non-standard version string. Try updating the tool.

### Missing Rust Target
```
rust target wasm32-wasip2 is not installed
```
Fix: `rustup target add wasm32-wasip2`

### Dependency Version Mismatch
The CLI shows a diff of the changes it wants to make. Review the diff — it will update version numbers or add missing features. Pass `--yes` to auto-accept.

### TypeScript or Effect `tsconfig.json` Issues
If `moduleResolution` is not set to `"bundler"`, the build will fail during type checking. The CLI auto-fixes this during the check step.

### Failed to pre-initialize component
The `optimized` preset of TypeScript, Effect and Scala runs the module code during the build. When that code throws or calls a host import other than outgoing HTTP, the build fails. For TypeScript and Effect, the error names the source file, line and column, and its stack uses source positions:
```
Failed to pre-initialize component app:main at src/settings.ts:7:46:
wizer pre-initialization called unknown import `golem:agent/host@2.0.0#get-config-value` — this import is not available during pre-initialization
Stack:
    at src/settings.ts:7:46
```
Fix: move the host call into the actor's `init` or into a method. A failure inside an npm package keeps the package file in the stack (`node_modules/<package>/...`), and the first line names the application code that called it. For a call that spans several lines, the reported line can be the line of an argument.

The positions come from the source map that the bundler writes next to the bundle (`main.js.map`). When a custom Rollup configuration writes no map, the stack keeps bundle positions such as `user:1:2345`, and a note says so. Set `output.sourcemap` to `"hidden"` to write the map. The component never contains it.

### Up-to-Date Check Confusion
`golem build` tracks file hashes to skip unchanged steps. If files were modified outside the build (e.g., by `cargo build`), the check may be stale. Force a full rebuild:
```shell
golem build --force-build --yes
```

Or clean and rebuild:
```shell
golem clean
golem build --yes
```

## Diagnosing Manifest Configuration Issues with `manifest-trace`

Use `manifest-trace` to inspect manifest layers without requiring built components:

```shell
golem component manifest-trace
```

This command outputs a manifest-only trace for each component. Pass `--build` to incrementally build components and include their actor types. The trace shows:

- **Applied Layers** — the ordered list of configuration layers that contributed to the final values (e.g., component template, component definition, actor template, actor common, environment presets, custom presets)
- **Property Values and Origins** — for `env`, `plugins`, `files`, `initialCard`, `build`, and `componentWasm`, the merged value and the layers that supplied it
- **Config** — `properties.config` with its layer history, not a schema-free claim about effective config
- **Actors** — with `--build`, `agents` contains the resolved layers of each actor type: its `config`, `env`, `plugins`, `files`, `initialCard` and function bindings. Without `--build`, `manifestOnly` is `true` and no actor metadata is read, even if a Wasm file already exists
- **Merge Operations** — whether values were merged (showing inserted/updated entries) or entirely replaced, and from which layer

### Example Usage

```shell
# Trace all components
golem component manifest-trace

# Trace one component
golem component manifest-trace app:main

# Incrementally build and include actor types, effective static config and provenance
golem component manifest-trace app:main --build
```

Use `golem component manifest-trace --build` to incrementally build components and add effective static config, code defaults and provenance in `resolvedConfig`. Without `--build`, `resolvedConfig` is `null`; with it, the field is an array, which can be empty. Resolution uses local built component metadata and evaluates environment substitutions through the same resolver as `golem config list` and staging. It does not read deployed state or show actor creation overrides. Missing or invalid build output fails rather than falling back to manifest-only output. Each component's trace is printed when ready, so a later failure can leave partial output.

Config payloads are masked by default. Use `--show-secrets` only in a trusted terminal; do not share credential-bearing output.

### What to Look For

1. **Missing environment variables**: Check the `env` property trace to see if the variable was defined in a layer that was overridden or replaced by a later layer
2. **Wrong config values**: Inspect the layer history in `properties.config`, then use `--build` to check schema-validated values and provenance. Catalog selectors and changed union cases can replace inherited values; do not infer the final value by merging JSON objects yourself
3. **Plugin not applied**: Check the `plugins` property trace to see if the plugin was defined in a layer that is not in the `appliedLayers` list (e.g., an environment that is not active)
4. **Unexpected merge behavior**: Check `envMergeMode`, `pluginsMergeMode`, or `filesMergeMode` — these control whether later layers merge with or replace earlier values
5. **Wrong permissions**: Check the `initialCard` trace of the actor type under `agents`. The most specific layer that sets a card replaces the inherited card completely, and an actor with no card in any layer gets the default card
6. **Preset not active**: Verify that the expected preset appears in `appliedLayers` — if it is missing, it may not be set as the default or selected via the environment

### Combining with Environment Selection

To see how the trace changes under a specific environment:

```shell
golem component manifest-trace -E staging
```

This activates the `staging` environment's presets, letting you verify that environment-specific overrides are applied correctly.

## Related Skills

- Load `golem-build` for the normal `golem build` workflow and options
