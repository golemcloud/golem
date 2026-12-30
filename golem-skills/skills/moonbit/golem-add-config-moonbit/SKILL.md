---
name: golem-add-config-moonbit
description: "Adding typed configuration to a MoonBit Golem actor (agent). Use when the user asks to add configuration, settings, or typed config parameters to a MoonBit actor."
---

# Adding Typed Configuration to an Actor (MoonBit)

The MoonBit SDK has full support for **code-first typed configuration** via `#derive.config`, `@config.Config[T]`, and `@config.Secret[T]`, equivalent to the Rust SDK's `ConfigSchema` / `#[agent_config]`.

## 1. Define Config Types with `#derive.config`

Annotate record structs with `#derive.config`. This auto-generates `ConfigField` trait implementations (via `golem_sdk_tools`) for schema collection and typed loading. Config types can be nested but must not be generic.

```moonbit
#derive.config
pub(all) struct DatabaseConfig {
  host : String
  port : UInt
  timeout : UInt64
}

#derive.config
pub(all) struct AppConfig {
  app_name : String
  debug : Bool
  database : DatabaseConfig  // nested config type
}
```

### Supported field types

Use `#derive.config` structs for groups of independent declaration paths. A `#derive.golem_schema` data record, enum or variant is one whole static value; its fields do not become separate declarations. Standard data containers can hold these schema types. Keep nested config groups outside containers.

Portable defaults are canonical JSON strings on static fields:

```moonbit
#derive.golem_schema
pub(all) struct Settings {
  max_chars : UInt
}

#derive.config
pub(all) struct Defaults {
  #derive.config(default="{\"maxChars\":31}")
  settings : Settings
  #derive.config(default="null")
  label : String?
}
```

Defaults fill missing static values below deployment values and creation overrides; an invalid supplied value still fails. They are not runtime read fallbacks. A group cannot have a default: put defaults on its leaves or use a whole data record. An omitted default differs from `default="null"` on an optional field. Never use a callback or a MoonBit expression as a portable default.

Implicit declaration paths, static record fields and Enum/Variant case names use lowerCamelCase: `app_name` becomes `appName`, `httpURL` becomes `httpUrl`, and `HTTPReady` becomes `httpReady`. Collisions after projection are errors. Native field access and ordinary method schemas retain their source names. String data, arbitrary map keys, union branch tags and discriminator literals remain unchanged. Examples follow the schema projection, including examples attached to nested nodes.

Explicit `#derive.config(name="Settings/Exact")` names are exact declaration path segments; dots, double quotes, backslashes, empty names and a leading `$` are invalid. A dot separates groups in CLI paths, not characters within a declared name. Catalog selectors are values and are not recased.

## 2. Inject Config into the Actor Constructor

Add a `@config.Config[T]` parameter to the actor's `new` function. The platform loads and validates all config values at actor construction time:

```moonbit
#derive.agent
pub(all) struct MyAgent {
  config : @config.Config[AppConfig]
}

fn MyAgent::new(config : @config.Config[AppConfig]) -> MyAgent {
  { config, }
}
```

Access config values through `self.config.value`:

```moonbit
pub fn MyAgent::do_work(self : Self) -> Unit {
  let cfg = self.config.value
  if cfg.debug {
    @log.debug("Connected to \{cfg.database.host}:\{cfg.database.port}")
  }
}
```

`Config.value` is the whole constructor-materialized record, not a host-reading getter. Repeated method calls do not refresh it. A config field named `value` is valid: read it as `self.config.value.value`. Snapshot restoration loads a new `Config` through the existing restoration path.

## 3. Add Secrets with `@config.Secret[T]`

Wrap sensitive fields in `@config.Secret[T]`. Secrets are stored per-environment and fetched dynamically. Regular config is materialized by `load_config` and remains that loaded value; restoring an actor loads a new config value.

```moonbit
#derive.config
pub(all) struct DatabaseConfig {
  host : String
  port : UInt
  password : @config.Secret[String]  // secret field
}
```

Access the current secret value with `get()`. It is an `async fn` that raises `@types.AgentError`, so call it from an `async fn` and propagate or handle the error. Import `"golemcloud/golem_sdk/interface/golem/core/types" @types` in `moon.pkg` to name the error:

```moonbit
pub async fn MyAgent::connect(self : Self) -> Unit {
  let db = self.config.value.database
  let password = db.password.get()
  // use password...
}
```

## 4. Provide Config Values

### In `golem.yaml` (application manifest)

Config values use the canonical schema JSON/YAML, not MoonBit's native `ToJson` representation. `UInt64` and `Int64` values are decimal strings:

```yaml
agents:
  MyAgent:
    config:
      appName: "my-app"
      debug: true
      database:
        host: "localhost"
        port: 5432
        timeout: "30000"
```

### Secrets via `secretDefaults` in the manifest

```yaml
secretDefaults:
  local:
    database:
      password: "{{ DB_PASSWORD }}"
```

### Secrets via CLI

```shell
golem secret create database.password --type String --value "pwd"
golem secret update database.password --value "new-pwd"
```

## 5. How It Works Under the Hood

1. `#derive.config` is processed by `golem_sdk_tools` (see `config_types.mbt` and `config_emit.mbt`).
2. For each annotated struct, the tool generates `ConfigField` trait implementations with:
   - `collect_entries(path)` — declares the config schema to the platform (field paths and WIT types)
   - `load(path)` — loads typed values from the host at runtime
3. `@config.load_config()` is called during actor construction, which recursively loads all fields.
4. `Secret[T]` fields store only the key path and expected type; each `get()` obtains a fresh secret handle and explicitly reveals its value.
5. Missing required secrets fail actor creation, not deployment. Static defaults and manifest values use canonical JSON/YAML; in particular, 64-bit integers are decimal strings.

## Key Constraints

- `#derive.config` does not support generic (parameterized) structs
- Config types cannot have cycles (validated at build time)
- `#derive.config` types cannot be nested inside `Option`, `Array`, `Result`, or `Tuple` containers — only direct nesting of one config struct inside another is allowed
- `Secret` cannot wrap a `#derive.config` type — only primitive/leaf types
- Config values (non-secret) are materialized at construction; secrets are fetched dynamically on each `get()` call
- A whole data record is one creation override; use a nested `#derive.config` group when its fields must have independent paths
