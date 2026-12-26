---
name: golem-edit-manifest
description: "Editing the Golem Application Manifest (golem.yaml). Use when modifying any section of golem.yaml — components, actors (agents), templates, presets, environments, httpApi, mcp, bridge SDKs, build commands, config, wasiConfig, plugins, files, custom commands, clean paths, retry policies, resource quotas, or secret defaults."
---

# Editing the Golem Application Manifest (golem.yaml)

The `golem.yaml` file in the project root is the **Golem Application Manifest**. It defines the entire application: components, actors, build steps, environments, HTTP/MCP deployments, and more.

**Manifest version**: Every current manifest document, including included fragments, must use `manifestVersion: "2.0.0"`. The editor schema publication is `2.0.0-dev.1`, available at `https://schema.golem.cloud/app/golem/2.0.0-dev.1/golem.schema.json`. The manifest format marker, schema publication, and application deployment version are separate values.

## Upgrading Older Manifests

At startup, commands that load an application manifest preview the upgrade plan for versions `1.5.0` and `1.6.0` and ask for confirmation before writing files. Use `--yes` when the upgrade is approved and no interactive prompt is needed. The upgrade sets `manifestVersion` to `"2.0.0"`, updates existing schema URLs to `2.0.0-dev.1`, and adds the current marker to included versionless fragments in the older application. Unknown or future versions are not rewritten.

The upgrade removes `outputWasm` from component and component-template base properties and presets. It keeps `componentWasm` unchanged as the sole actual built artifact path. It does not add a copy stage to preserve the removed staged artifact path.

If manifest configuration strings, including commands, still reference the removed staged artifact path, the CLI rejects the upgrade before any writes. Update those references to use the actual artifact identified by `componentWasm`, then retry. Do not guess profile-dependent paths or add a copy stage. A `1.5.0` manifest with bridge configuration still requires manual adjustment before the upgrade can proceed.

The guard inspects strings in the manifest, not the contents of external scripts invoked by commands. Check those scripts manually and update any staged-path references to use the actual `componentWasm` artifact. The upgrade does not inspect or rewrite external scripts.

## Top-Level Structure

```yaml
manifestVersion: "2.0.0"          # Required manifest format marker
app: my-app                       # Application name

includes:                          # (optional) Glob patterns for additional manifest fragments
  - "components/*/golem.yaml"

componentTemplates:                # Reusable property layers (build, env, plugins, files)
  <template-name>: { ... }

components:                        # Component definitions by name (namespace:name)
  <ns:name>: { ... }

tools:                             # Canonical function implementation declarations
  <tool-name>: { ... }

agents:                            # Actor type definitions by PascalCase name
  <AgentName>: { ... }

environments:                      # Deployment environments (local, cloud, custom)
  <env-name>: { ... }

version:                           # (optional) Logical version attached to each deployment
  git: { ... }                     #   git: | env: <VAR> | "1.2.3" (literal)

httpApi:                           # HTTP API domain deployments
  deployments: { ... }

mcp:                               # MCP (Model Context Protocol) deployments
  deployments: { ... }

bridge:                            # Bridge SDK generation configuration
  ts: { ... }
  rust: { ... }

customCommands:                    # User-defined CLI commands
  <command-name>: [...]

clean:                             # Extra paths for `golem clean`
  - "path/to/clean"

secretDefaults:                    # Secret defaults per environment
  <env-name>: {...}

retryPolicyDefaults:               # Retry policy defaults per environment
  <env-name>: {...}

resourceDefaults:                  # Quota resource defaults per environment
  <env-name>: {...}
```

## Components

Components are keyed by `namespace:name` (e.g., `my-app:billing`).

```yaml
components:
  my-app:billing:
    dir: billing                   # Base directory (relative to golem.yaml). Use "." for single-component apps ("module" for Go)
    templates:                     # Parent template names (inherit build, env, plugins, files)
      - rust
    componentWasm: target/wasm32-wasip2/debug/billing.wasm   # Final WASM for extraction and upload
    build:                         # Build commands (see Build Commands below)
      - command: cargo build --target wasm32-wasip2
    env:                           # Environment variables
      LOG_LEVEL: info
    tools: [search]                # Declaration names inherited by the component's actors
    plugins:                       # Plugin installations
      - installationName: otlp-exporter
        name: otlp-exporter
        version: "0.1.0"
    files:                         # Initial filesystem entries
      - sourcePath: ./data/config.json
        targetPath: /etc/config.json
    clean:                         # Extra clean paths
      - target/
    presets:                       # Named presets with overrides
      debug:
        default: true
        env:
          LOG_LEVEL: debug
      release:
        env:
          LOG_LEVEL: warn
```

### Key component fields

| Field | Type | Description |
|-------|------|-------------|
| `dir` | string | Base directory for resolving paths. `"."` for single-component apps (Go uses `"module"`) |
| `templates` | string or string[] | Parent template name(s) to inherit from |
| `componentWasm` | string | Path to the final WASM component used unchanged for metadata extraction and upload, relative to the effective component directory |
| `build` | array | Build commands (see Build Commands) |
| `env` | map | Environment variables (string → string) |
| `envMergeMode` | enum | `upsert` (default), `replace`, or `remove` |
| `tools` | string[] | Declaration names; omission inherits, an explicit list replaces inherited reachability including defaults |
| `plugins` | array | Plugin installations |
| `pluginsMergeMode` | enum | `append` (default), `prepend`, or `replace` |
| `files` | array | Initial filesystem entries |
| `filesMergeMode` | enum | `append` (default), `prepend`, or `replace` |
| `config` | any | Arbitrary configuration passed to actor |
| `wasiConfig` | map | WASI configuration variables (string → string) |
| `wasiConfigMergeMode` | enum | `upsert` (default), `replace`, or `remove` |
| `customCommands` | map | Component-level custom commands |
| `clean` | string[] | Extra clean paths |
| `presets` | map | Named presets (see Presets) |

## Component Templates

Templates define reusable property layers. Components reference them via `templates:`.

```yaml
componentTemplates:
  my-rust:
    templates: [rust]              # Inherits the built-in "rust" template (build, guestLanguage)
    env:
      RUST_LOG: info

components:
  my-app:service:
    templates: [my-rust]           # Inherits from "my-rust" and, through it, from "rust"
    dir: service
```

Templates support the same fields as components except `dir`. Templates can themselves reference other templates via `templates:`, but a template may be inherited only through a single path: using two templates that both inherit the same template (e.g. `templates: [my-ts, ts-extra]` where both inherit `ts`) is rejected. The same applies to the `templates` lists of actors and functions. The built-in templates (`rust`, `ts`, `effect`, `scala` and `moonbit`) are provided by the CLI; don't define templates with these names.

Templates can declare the guest language of the components built with them via `guestLanguage` (`ts`, `effect`, `rust`, `scala`, `moonbit` or `go`). The built-in templates declare it, so templates inheriting them don't need to. A custom template that builds a component on its own (without inheriting a built-in template) should declare it, otherwise language-specific CLI features (dependency checks, bridge generation, REPL) are unavailable for its components. The templates applied to a component must not declare different languages.

## Actors

Actor types are keyed by PascalCase name. They support the same cascading property fields as components (env, plugins, files, config, wasiConfig) but NOT build-related fields. Actors can also inherit from templates via `templates:`.

```yaml
agents:
  MyAgent:
    templates: [shared-runtime]    # Inherit env/plugins/files from a template
    env:
      CACHE_TTL: "300"
    plugins:
      - installationName: otlp-exporter
        name: otlp-exporter
        version: "0.1.0"
    files:
      - sourcePath: ./agent-data/model.bin
        targetPath: /data/model.bin
    presets:
      debug:
        default: true
        env:
          CACHE_TTL: "60"
```

### Initial permission cards

Use `initialCard` on a component or actor, with `lowerBound` and `upperBound` containing `positive` and `negative` permission-string lists. Caller lists make declarations reachable but do not grant runtime permission. This fragment assumes a `git` declaration exists in the environment; add its required filesystem permissions separately:

```yaml
agents:
  RepositoryAgent:
    tools: [git]
    initialCard:
      lowerBound:
        positive:
          - "env(?agent) @ ?agent : read : GOLEM_AGENT_ID"
          - "env(?agent) @ ?agent : read : GOLEM_AGENT_TYPE"
          - "tool(?env/git) @ ?agent : invoke : status --cwd=/workspace/**"
        negative:
          - "tool(?env/git) @ ?agent : invoke : status --short --null"
      upperBound:
        positive:
          - "env(?agent) @ ?agent : read : GOLEM_AGENT_ID"
          - "env(?agent) @ ?agent : read : GOLEM_AGENT_TYPE"
          - "tool(?env/git) @ ?agent : invoke : status --cwd=/workspace/**"
        negative: []
```

An explicit `initialCard` replaces the default card. The Rust, TypeScript, Go, MoonBit and Scala SDKs read the actor's ID from `GOLEM_AGENT_ID` and the name of its actor type from `GOLEM_AGENT_TYPE`, and the actor sees these variables only when its card allows the read, so for actors of these SDKs always include `env(?agent) @ ?agent : read : GOLEM_AGENT_ID` and `env(?agent) @ ?agent : read : GOLEM_AGENT_TYPE`, in the upper bound too when it has positive grants. Without them, Rust and TypeScript actors fail at their first call, and actors of these five SDKs fail when they load a snapshot. The Effect SDK reads neither variable, so Effect actors need these grants only when their own code reads the variables. `golem deploy` still warns about an Effect actor type whose card does not have both grants, because it cannot tell an Effect actor from a TypeScript actor. When the code of the Effect actors reads neither variable, this warning is only a hint: the deploy goes on, the actors work, and the two grants only stop the warning. Add a grant for each other environment variable that the code reads.

Component templates, components, component presets, actor templates, actors and actor presets can all set `initialCard`, in this order from least to most specific. The most specific layer that sets a card wins and replaces the inherited card completely; cards are never merged. A card on a component, a component template or a component preset therefore reaches every actor of the component that sets no card of its own, so it needs the `GOLEM_AGENT_ID` and `GOLEM_AGENT_TYPE` read grants under the same rule: always for actors of the five SDKs above, and for Effect actors only when their own code reads the variables. `golem component manifest-trace <component> --build` incrementally builds the component and shows which layer set each actor type's card. Without `--build`, the trace reads only the manifest and includes no actor types.

Use primary command and long-option names in manifests and permission shares. Short aliases require effective metadata and are rejected at these context-free boundaries. Runtime derivation resolves aliases before attenuation and freezes their meaning durably.

Function command paths match exactly. `.` means the root command, and whole-resource `*` means any invocation; an empty resource is not an alternative. Flags are unordered requirements, positionals are ordered prefixes, and extra arguments do not defeat a match. Thus `status` allows that command with arguments, not only an empty argument list. Denying `status --short --null` blocks both flags together even when reordered or accompanied by extras.

Attach option values with `=`. Inside a value, `*` matches zero or more non-slash characters and `**` can cross slashes. `/workspace/**` includes `/workspace/project/src`, but not `/workspace` without its slash; matching does not normalize paths. Quote spaces (`--message="two words"`) or empty values (`--message=""`), and backslash-escape literal stars. Preserve those escapes through YAML or JSON encoding.

Repeated options retain every occurrence. A positive `--include=/workspace/**` requires one matching value, not an all-values allowlist; use a negative `--include=/private/**` to block any matching private value. Repeating a positive requirement in a ceiling does not change this rule. Count requirements retain multiplicity. Opaque streams cannot satisfy restricted positive value patterns and cannot evade a potentially matching denial; authorization never drains streams. Derivation must narrow positives and retain or strengthen denials on both bounds.

## Config and WASI Config

The `config` field accepts arbitrary YAML values (objects, arrays, scalars) passed as typed configuration to the actor at runtime. The `wasiConfig` field is a string-to-string map of WASI-level configuration variables.

```yaml
components:
  my-app:service:
    config:
      model: gpt-4o-mini
      temperature: 0.2
      features:
        - summarize
        - translate
    wasiConfig:
      WASI_FLAG: enabled

agents:
  MyAgent:
    config:
      max_retries: 3
    wasiConfig:
      AGENT_WASI_OPT: "true"
```

Both fields follow the cascade hierarchy and support merge modes (`wasiConfigMergeMode` for `wasiConfig`).

## Cascade / Merge System

Properties cascade from general to specific:

```
componentTemplates (including their selected presets)
  → components (including their selected presets)
  → agents (including their selected presets)
```

Each level can override or merge with its parent using merge modes:

Presets apply within their owning layer, not after all other layers. Golem resolves the base
component, including its template and component presets, before it applies actor overrides and
actor presets.

| Property | Merge Mode Field | Type | Default | Options |
|----------|-----------------|------|---------|---------|
| `env` | `envMergeMode` | map | `upsert` | `upsert`, `replace`, `remove` |
| `wasiConfig` | `wasiConfigMergeMode` | map | `upsert` | `upsert`, `replace`, `remove` |
| `plugins` | `pluginsMergeMode` | vec | `append` | `append`, `prepend`, `replace` |
| `files` | `filesMergeMode` | vec | `append` | `append`, `prepend`, `replace` |
| `build` | `buildMergeMode` | vec | `append` | `append`, `prepend`, `replace` |

Function reachability is a name list, not a map with a merge mode. Omission inherits the previous list; an explicit list replaces it completely, including environment defaults. Component and actor templates and presets follow the same rule. Use `[]` to remove all inherited functions:

```yaml
components:
  my-app:service:
    tools: [search]

agents:
  RestrictedAgent:
    tools: []
```

Top-level `tools.<name>` owns function-specific binding `parameters`, implementation component local `config`, `initialCard`, filesystem and key scopes, and per-function middleware. `parameters` and provision `config` are distinct; do not substitute one for the other. Caller lists cannot override those settings. Declare separate names for different configurations of one implementation. Standalone invocation and MCP exports resolve declarations directly and need no caller list. Default Bash reachability requires an explicit `tools.bash.release` with `account: builtin-tool-owner@golem.cloud`, `name: bash`, `version: "0.4.0"`, and `filesystemAccess: allowed` on the consumer declaration. The CLI never adds an implicit release. Opt out with `environments.<environment>.tools.defaults: []` or explicit caller lists that omit Bash.

## Local function declarations

Functions discovered in application components have implicit declarations under their definition names. An explicit declaration with the same name replaces the implicit declaration. Set `component` to select a local implementation and optional `tool` to select its exported definition; without `tool`, the definition name is the declaration name. `tool` requires `component`. For published implementations, use `release` instead of a local component selector.

Use separate declaration names to configure the same definition independently:

```yaml
tools:
  documentation-search:
    component: my-app:search-implementation
    tool: search
    parameters: { index: documentation }
    config: { region: eu }
  incident-search:
    component: my-app:search-implementation
    tool: search
    parameters: { index: incidents }
    config: { region: us }
```

This assumes that `search` accepts binding parameter `index` and its implementation component accepts local configuration `region`. Caller lists select `documentation-search` or `incident-search`, not the definition name.

## Presets

Both components and actors support `presets` — named configurations that can override the properties allowed at that level. Component presets can override component-layer fields (build, env, plugins, files, config, wasiConfig, clean, customCommands); actor presets can override actor-layer fields (env, plugins, files, config, wasiConfig). Presets cannot override structural fields like `dir` or `templates`. Mark one preset as default with `default: true`.

```yaml
components:
  my-app:service:
    presets:
      debug:
        default: true               # Selected by default
        env:
          LOG_LEVEL: debug
      release:
        env:
          LOG_LEVEL: warn
```

## Build Commands

The `build` array contains commands executed during `golem build`. Each entry is one of:

### External command (most common)

```yaml
build:
  - command: cargo build --target wasm32-wasip2
    dir: .                         # Optional working directory
    env:                           # Optional extra env vars
      RUSTFLAGS: "-C opt-level=2"
    rmdirs: [target/old]           # Directories to delete before running (runs before mkdirs)
    mkdirs: [target/new]           # Directories to create before running (runs after rmdirs)
    sources: ["src/**/*.rs"]       # Inputs for up-to-date checks
    targets: ["target/wasm32-wasip2/debug/*.wasm"]  # Outputs for up-to-date checks
```

### TypeScript/QuickJS-specific commands

```yaml
build:
  - generateQuickjsCrate: golem-temp/quickjs-crate   # Generate QuickJS Rust crate
    wit: wit
    jsModules: { "main.js": "esm" }
    world: my-world                                    # Optional WIT world

  - generateQuickjsDts: golem-temp/bindings.d.ts      # Generate TypeScript declarations
    wit: wit

  - injectToPrebuiltQuickjs: golem-temp/quickjs.wasm  # Inject JS into prebuilt QuickJS
    module: dist/bundle.js
    into: golem-temp/output.wasm

  - preinitializeJs: golem-temp/quickjs.wasm           # Pre-initialize with JS source
    module: dist/bundle.js
    into: golem-temp/preinit.wasm
```

## Custom Commands

Define CLI commands at the application or component level:

```yaml
customCommands:
  test:
    - command: cargo test --target wasm32-wasip2
      dir: .
  lint:
    - command: cargo clippy --target wasm32-wasip2
```

Run with `golem exec <name>` (e.g., `golem exec test`).

`customCommands` can only contain `command:`-style external commands; they do not support `generateQuickjsCrate`, `injectToPrebuiltQuickjs`, or other build-specific command types.

## Environments

Environments configure where and how the application is deployed.

```yaml
environments:
  local:
    default: true                  # First environment is default if not specified
    server: local                  # Built-in local server
    cli:
      format: text
      autoConfirm: true
  cloud:
    server: cloud                  # Golem Cloud
  staging:
    server:                        # Custom server
      url: https://staging.example.com
      auth:
        oauth2: true               # or: staticToken: "my-token"
      workerUrl: https://staging-workers.example.com   # Optional separate worker URL
      allowInsecure: false         # Optional, allow insecure connections
    componentPresets: [release]    # Preset names to activate
    cli:
      format: json
      redeployAgents: true         # Delete and recreate actors; actor state is lost
    deployment:
      compatibilityCheck: true
      versionCheck: true
      securityOverrides: false
```

### Server options

| Value | Description |
|-------|-------------|
| `local` | Built-in local Golem server |
| `cloud` | Golem Cloud |
| `{ url, auth, ... }` | Custom server (see Custom Server below) |

### Custom server auth

```yaml
# OAuth2 (interactive login)
auth:
  oauth2: true

# Static token
auth:
  staticToken: "my-secret-token"
```

### CLI options

| Field | Description |
|-------|-------------|
| `format` | Default output: `text`, `json`, `yaml`, `pretty`, `pretty-json`, `pretty-yaml`, `toon` |
| `autoConfirm` | Auto-confirm prompts (`true`) |
| `redeployAgents` | Equivalent to `--redeploy-actors`: delete and recreate actors; actor state is lost |
| `reset` | Equivalent to `--reset`: delete existing actors for the deployed components after deployment, losing their state, and enable incompatibility-replacement fallbacks; the environment itself is retained |

Configure at most one destructive default. If both are enabled, `reset` takes precedence.

When `format: toon` is used, structured stdout is emitted as framed TOON documents. Parse exact `@toon` and `@end` marker lines, and treat the content between them as one TOON document. Stderr may still contain progress or diagnostics and should not be parsed as the structured payload.

### Deployment options

| Field | Type | Description |
|-------|------|-------------|
| `compatibilityCheck` | bool | Check component compatibility before deploying |
| `versionCheck` | bool | Reject a deploy whose logical version already exists in the environment (enforce version uniqueness). Default `false` |
| `securityOverrides` | bool | Allow security scheme overrides |

## Deployment Version

`version:` (top-level) and `environments.<name>.version:` (per-environment override) configure the
logical version attached to each deployment — derived from a git tag, the git commit hash, a static
string, or an environment variable. This is orthogonal to `versionCheck` above (which enforces
uniqueness of that version).

```yaml
version:                           # application-wide default
  git:
    tagPattern: "v*"               # required for git tag mode; "*" = all tags
    hashFallback: true             # untagged repo → short commit hash
    staticFallback: "v0.0.0"       # no git / not a repo → this value

environments:
  local:
    version:
      git:
        allowDirty: true           # partial override; inherits the rest from the root
```

Load `golem-deployment-version` for the full field reference (git tag/hash modes, `commitInfo`,
`hashFallback`, `staticFallback`, `allowDirty`, per-environment overrides, and how the version
interacts with `versionCheck`).

## HTTP API Deployments

Configure HTTP API domain deployments per environment.

Each deployment must define exactly one of:

- `subdomain`: a single DNS label resolved through the target environment server (`my-app.localhost:9006` locally by default, `my-app.apps.golem.cloud` on built-in cloud).
- `domain`: a full custom domain such as `api.example.com` for custom DNS or custom server environments.

The optional `scheme` field is the public `http` or `https` scheme advertised in OpenAPI. Omission defaults to `http` for built-in local and implicit local environments and `https` for built-in cloud. Explicit values override these defaults. Custom server environments require an explicit value; the management URL scheme is not inferred. This does not configure the listener.

```yaml
httpApi:
  deployments:
    local:
      - subdomain: my-app  # resolves to my-app.localhost:9006 by default
        webhookUrl: /webhooks/                     # Optional webhook path prefix
        agents:
          TaskAgent: {}                             # No auth
          SecureAgent:
            securityScheme: my-oidc                 # OIDC security scheme name
          DevAgent:
            testSessionHeaderName: X-Test-Auth      # Test auth header
    cloud:
      - subdomain: my-app  # resolves to my-app.apps.golem.cloud
        agents:
          TaskAgent: {}
          SecureAgent:
            securityScheme: prod-google-oidc
```

Actor names use **PascalCase** matching the actor type name in code.

## MCP Deployments

Configure MCP (Model Context Protocol) deployments per environment.

Each deployment must define exactly one of:

- `subdomain`: a single DNS label resolved through the target environment server (`my-mcp.localhost:9007` locally by default, `my-mcp.mcps.golem.cloud` on built-in cloud).
- `domain`: a full custom domain such as `mcp.example.com` for custom DNS or custom server environments.

```yaml
components:
  my-app:search-implementation:
    componentWasm: build/search-implementation.wasm

tools:
  search:
    component: my-app:search-implementation

mcp:
  deployments:
    local:
      - subdomain: my-mcp  # resolves to my-mcp.localhost:9007 by default
        tools:
          search:
            include: [query]
```

The MCP tool selects the top-level declaration `tools.search`. No caller function list or actor is required. The declaration supplies the implementation, configuration and middleware; `include`/`exclude` selects exported commands. A remote declaration requires an environment grant, which application deployment automatically reconciles when the deploy actor has permission.

## Function Client Dependencies

Prefer `dependencies.tools` for typed clients used by a component. Keep its
language template; `golem build` automatically generates the
clients in that language, like actor clients selected by `dependencies.agents`.
For a custom template, set `componentTemplates.<template-name>.guestLanguage`
and apply that template to the consumer.
No additional `bridge.<language>.internal.tools` selection is needed.

```yaml
components:
  my-app:consumer:
    # Keep the component's existing dir, templates and build settings.
    dependencies:
      tools: [search]
    tools: [search]
```

The dependency selects client generation, while the component or actor binding
exposes the function at runtime. Neither entry supplies the other. A binding alone
does not generate a client. Configure runtime permissions and consumer compiler
imports separately. A local function dependency builds its provider before the
consumer; a component cannot depend on its own guest bridge SDK. Use the SDK's
definition-owned client for a function defined in the same component.

Use explicit internal bridge selection only for a separate generation target,
such as another language or output directory. Load `golem-generating-tool-clients`
for built-in release and MCP import examples.

## Bridge SDK Generation

Generate typed client SDKs for calling actors from external code. The `agents` field accepts `"*"` (all actors), or a list of actor type names or component names (namespace:name).

```yaml
bridge:
  ts:
    external:
      agents: "*"                    # Generate for all actors
      outputDir: ./bridge-sdk/ts     # Optional custom output directory
  rust:
    external:
      agents:
        - MyAgent                    # Actor type name
        - my-app:billing             # Component name (all actors in that component)
      outputDir: ./bridge-sdk/rust
      additionalDerives:
        - '^Order.*=PartialEq,Eq'
        - 'Response$=custom_derive::ApiType'
      additionalDependencies:
        anyhow: "1"
        custom_derive:
          path: ./crates/custom-derive   # Relative to this manifest file
          package: custom-derive-macros
          features: [api]
          defaultFeatures: false
        git_derive:
          git: https://github.com/example/derive-macros
          tag: v1.2.3                    # Use at most one of branch/tag/rev
  go:
    external:
      agents: "*"                    # One Go module per actor type
```

The languages are `ts`, `effect`, `rust`, `scala`, `moonbit` and `go`.

`additionalDerives` entries are `<regex>=Trait,Trait`; every matching final generated Rust type name receives the merged, deduplicated derives. `additionalDependencies` accepts a version string or one source (`version`, `path`, or `git`) plus `package`, `features`, and `defaultFeatures`; git accepts one of `branch`, `tag`, or `rev`. Workspace and optional dependencies are not supported. These Rust-only fields are valid under `bridge.rust.external` and `bridge.rust.internal` for actor bridges only. An internal entry using them must select `agents`; function bridge generation is unchanged.

The low-level equivalent uses repeatable options and parses each dependency as Cargo TOML:

```shell
golem generate-bridge --language rust \
  --derive-rule '^Order.*=PartialEq,Eq' \
  --rust-dependency 'custom_derive = { package = "custom-derive-macros", path = "./crates/custom-derive", features = ["api"], default-features = false }'
```

CLI paths are relative to the invocation directory; manifest paths are relative to the directory containing the bridge declaration.

## Plugin Installations

Plugins are installed at any cascade level (template, component, actor, preset).

```yaml
plugins:
  - installationName: otlp-exporter
    name: otlp-exporter
    version: "0.1.0"
    account: golem                 # Optional account
    parameters:                    # Optional key-value config
      endpoint: http://localhost:4317
      protocol: grpc
```

## Initial Files

Mount files into the actor's virtual filesystem.

```yaml
files:
  - sourcePath: ./data/config.json       # Local path or URL
    targetPath: /etc/app/config.json      # Absolute path in actor filesystem
    permissions: read-only                # read-only (default) or read-write
  - sourcePath: ./static-assets/          # Directory — recursively included
    targetPath: /var/www/static/
  - sourcePath: https://example.com/model.bin   # Remote URL
    targetPath: /data/model.bin
```

## Template Substitution

Environment variable values support `{{ VAR_NAME }}` syntax. At deploy time, these resolve against the host machine's environment:

```yaml
env:
  API_KEY: "{{ MY_API_KEY }}"
  DB_URL: "prefix-{{ DB_HOST }}-suffix"
```

Missing host variables cause deployment failure.

## Secret Defaults

Secret defaults per environment use the same nested object style as `config`:

```yaml
secretDefaults:
  local:
    apiKey: "test-key-123"
  prod:
    apiKey: "{{ PROD_API_KEY }}"
```

## Retry Policy Defaults

Named retry policies created in the environment during deployment:

```yaml
retryPolicyDefaults:
  local:
    default-retry:
      priority: 10
      predicate: "true"                    # Always match
      policy:
        countBox:
          maxRetries: 3
          inner:
            exponential:
              baseDelay: { secs: 1, nanos: 0 }
              factor: 2.0
```

### Retry policy types

| Type | Fields | Description |
|------|--------|-------------|
| `"immediate"` | — | Retry immediately |
| `"never"` | — | Never retry |
| `periodic` | `{ secs, nanos }` | Fixed delay between retries |
| `exponential` | `{ baseDelay, factor }` | Exponentially increasing delay |
| `fibonacci` | `{ first, second }` | Fibonacci-sequence delays |
| `countBox` | `{ maxRetries, inner }` | Limit total retry count |
| `timeBox` | `{ limit, inner }` | Limit total retry time |
| `clamp` | `{ minDelay, maxDelay, inner }` | Clamp delay range |
| `addDelay` | `{ delay, inner }` | Add fixed delay to inner policy |
| `jitter` | `{ factor, inner }` | Add random jitter |
| `filteredOn` | `{ predicate, inner }` | Apply only when predicate matches |
| `andThen` | `[policy1, policy2]` | Sequential composition |
| `union` | `[policy1, policy2]` | Union of two policies |
| `intersect` | `[policy1, policy2]` | Intersection of two policies |

### Retry predicates

| Type | Fields | Description |
|------|--------|-------------|
| `"true"` | — | Always matches |
| `"false"` | — | Never matches |
| `propEq` | `{ property, value }` | Property equals value |
| `propNeq` | `{ property, value }` | Property not equal |
| `propGt` / `propGte` | `{ property, value }` | Greater than / greater or equal |
| `propLt` / `propLte` | `{ property, value }` | Less than / less or equal |
| `propExists` | string | Property exists |
| `propIn` | `{ property, values }` | Property in set |
| `propMatches` | `{ property, pattern }` | Regex match |
| `propStartsWith` | `{ property, prefix }` | Starts with prefix |
| `propContains` | `{ property, substring }` | Contains substring |
| `and` | `[pred1, pred2]` | Logical AND |
| `or` | `[pred1, pred2]` | Logical OR |
| `not` | predicate | Logical NOT |

Predicate values are typed: `{ text: "..." }`, `{ integer: 42 }`, or `{ boolean: true }`.

## Resource Quota Defaults

Quota resource definitions created during deployment:

```yaml
resourceDefaults:
  local:
    api-calls:
      limit:
        type: Rate
        value: 100
        period: minute
        max: 1000
      enforcementAction: reject        # reject, throttle, or terminate
      unit: request
      units: requests
    storage:
      limit:
        type: Capacity
        value: 1073741824              # 1 GB
      enforcementAction: reject
      unit: byte
      units: bytes
    connections:
      limit:
        type: Concurrency
        value: 50
      enforcementAction: throttle
      unit: connection
      units: connections
```

### Resource limit types

| Type | Required Fields | Description |
|------|----------------|-------------|
| `Rate` | `value`, `period`, `max` | Rate limit per time period. `period`: second/minute/hour/day/month/year |
| `Capacity` | `value` | Total capacity limit |
| `Concurrency` | `value` | Concurrent usage limit |

### Enforcement actions

| Action | Description |
|--------|-------------|
| `reject` | Reject requests exceeding the limit |
| `throttle` | Slow down requests exceeding the limit |
| `terminate` | Terminate the actor when limit is exceeded |

## Common Edit Patterns

### Add a new component

Insert a new key under `components:`:

```yaml
components:
  my-app:new-service:
    dir: new-service
    templates: [rust]
```

### Add environment variables to an actor

```yaml
agents:
  MyAgent:
    env:
      NEW_VAR: "value"
```

### Add a plugin to a component

```yaml
components:
  my-app:service:
    plugins:
      - installationName: my-plugin
        name: my-plugin
        version: "1.0.0"
        parameters:
          key: value
```

### Add a new environment

```yaml
environments:
  staging:
    server:
      url: https://staging.example.com
      auth:
        staticToken: "{{ STAGING_TOKEN }}"
```

### Add HTTP API deployment for a new environment

```yaml
httpApi:
  deployments:
    staging:
      - domain: api-staging.example.com
        scheme: https
        agents:
          MyAgent: {}
```

### Add clean paths

Root-level clean paths apply to `golem clean` globally; component-level clean paths are scoped to that component:

```yaml
clean:
  - golem-temp/
  - dist/

components:
  my-app:web:
    clean:
      - node_modules/.cache/
      - build/
```

## Field Scope Matrix

This table shows where each property can be defined:

| Field | Root | Component Template | Component | Actor | Component Preset | Actor Preset |
|-------|:----:|:------------------:|:---------:|:-----:|:----------------:|:------------:|
| `templates` | — | ✅ | ✅ | ✅ | — | — |
| `guestLanguage` | — | ✅ | — | — | — | — |
| `build` | — | ✅ | ✅ | — | ✅ | — |
| `env` | — | ✅ | ✅ | ✅ | ✅ | ✅ |
| `wasiConfig` | — | ✅ | ✅ | ✅ | ✅ | ✅ |
| `plugins` | — | ✅ | ✅ | ✅ | ✅ | ✅ |
| `files` | — | ✅ | ✅ | ✅ | ✅ | ✅ |
| `config` | — | ✅ | ✅ | ✅ | ✅ | ✅ |
| `tools` | — | ✅ | ✅ | ✅ | ✅ | ✅ |
| `customCommands` | ✅ | ✅ | ✅ | — | ✅ | — |
| `clean` | ✅ | ✅ | ✅ | — | ✅ | — |
| `dir` | — | — | ✅ | — | — | — |
| `componentWasm` | — | ✅ | ✅ | — | ✅ | — |

## Related Skills

- Load `golem-generating-tool-clients` to select built-in releases or MCP imports, generate typed clients, and configure consumer imports separately from deployment bindings
- Load `golem-profiles-and-environments` for detailed guidance on CLI profiles, app environments, component presets, and how they interact
- Load `golem-deployment-version` for the `version:` source (git tag/hash, static, env var) and the `versionCheck` uniqueness policy

## Edit Guardrails

- **Do not invent fields**: most manifest objects use `additionalProperties: false` — only use fields documented above.
- **Require `manifestVersion: "2.0.0"`**: use this marker for new documents. For versions `1.5.0` and `1.6.0`, use the CLI's confirmed upgrade described above instead of only changing the marker.
- **Actor names use PascalCase**: matching the class/trait name in code (e.g., `MyAgent`, not `my-agent`).
- **Component names use `namespace:name`** format (e.g., `my-app:billing`).
- **Only one `default: true` preset** per preset map.
- **Merge modes are intentional**: `env`, `wasiConfig`, `plugins`, `files`, and `build` respect merge modes. Don't silently replace arrays/maps unless a merge mode of `replace` is set.
- **Template substitution** (`{{ VAR }}`) in env values resolves from host environment at deploy time. Missing variables cause deployment failure.
