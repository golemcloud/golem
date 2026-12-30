---
name: golem-add-config-rust
description: "Adding typed configuration to a Rust Golem actor (agent). Use when the user asks about actor config, Config<T>, ConfigSchema, #[agent_config], or passing configuration values to actors."
---

# Adding Typed Configuration to an Actor (Rust)

Golem actors can receive typed configuration via `Config<T>` from `golem_rust::agentic::Config`. Configuration values are validated against a schema derived from your Rust struct.

## 1. Define a Config Struct

Derive `ConfigSchema` on a struct whose fields become config keys:

```rust
use golem_rust::{ConfigSchema, FromSchema, FromWire, IntoSchema, IntoWire, WireSchema};

#[derive(ConfigSchema)]
pub struct MyAgentConfig {
    pub foo: i32,
    pub bar: String,
    #[config_schema(default = r#"{"maxChars":80}"#)]
    pub settings: Settings,
    #[config_schema(nested)]
    pub nested: NestedConfig,
}

#[derive(IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
pub struct Settings {
    pub max_chars: u32,
}

#[derive(ConfigSchema)]
pub struct NestedConfig {
    pub a: bool,
    pub b: Vec<i32>,
}
```

- An ordinary data record such as `Settings` is one whole config value at `settings`. Give it the schema and wire derives shown above, not only `ConfigSchema`. The `Schema` derive is shorthand for these five derives. Its config JSON uses `maxChars`; its ordinary method schema keeps `max_chars`.
- Use `#[config_schema(nested)]` only for a config group that derives `ConfigSchema`. The example declares separate `nested.a` and `nested.b` values. It does not turn every record field into a group.
- `#[config_schema(default = "...")]` contains canonical JSON text for one whole static value. Discovery validates and exports the default. It does not call a factory, Serde or Rust's `Default` implementation. Do not put a default on a `secret` or `nested` field; a group can declare defaults on its static leaves.
- An omitted optional default differs from `default = "null"`. If neither a fill nor a code default supplies an `Option<T>` field, the host resolves it to `None`.

## 2. Add `Config<T>` to the Actor Constructor

Annotate the config parameter with `#[agent_config]`:

```rust
use golem_rust::{agent_definition, agent_implementation};
use golem_rust::agentic::Config;

#[agent_definition]
pub trait MyAgent {
    fn new(name: String, #[agent_config] config: Config<MyAgentConfig>) -> Self;
    fn get_foo(&self) -> i32;
}

struct MyAgentImpl {
    config: Config<MyAgentConfig>,
}

#[agent_implementation]
impl MyAgent for MyAgentImpl {
    fn new(_name: String, #[agent_config] config: Config<MyAgentConfig>) -> Self {
        Self { config }
    }

    fn get_foo(&self) -> i32 {
        self.config.get().expect("config").foo
    }
}
```

- The `#[agent_config]` annotation is **required** on the `Config<T>` parameter.
- Do not call `Config::new()` yourself in user code. `Config<T>` metadata is discovered from the `#[agent_config]` constructor parameter, and manual construction bypasses that registration path.
- Each `.get()` calls the config type's whole-value loader. Handle its `Result`; the SDK adds no value cache or local default fallback. Static reads use the host's captured values. Config-backed secrets still fetch and reveal a fresh secret on each `Secret::get()`.

## 3. Set Config in `golem.yaml`

Provide default values under `agents.<Name>.config` (or `components.<Name>.config`):

```yaml
agents:
  MyAgent:
    config:
      foo: 42
      bar: "hello"
      settings: { maxChars: 120 }
      nested:
        a: true
        b: [1, 2, 3]
```

Config keys default to lowerCamelCase: a Rust field named `request_timeout` uses `requestTimeout` in `golem.yaml` and CLI paths. `#[config_schema(rename = "...")]` and `#[config_schema(rename_all = "...")]` can override this mapping. Secret paths use the same declared config names. Generated Rust RPC override fields retain Rust identifiers.

Declaration path segments must be nonempty, must not start with `$`, and must not contain dots, double quotes or backslashes. Names that collide after lowerCamelCase normalization are rejected, even when their declared spelling differs. A slash is not a path separator. These declaration restrictions do not restrict arbitrary map keys or string data.

Within a config value, record fields and Enum/Variant cases use lowerCamelCase after ordinary schema naming. Collisions are rejected, including in nested schemas. Examples follow the projected schema; ordinary method schemas and their examples keep their native names. Use canonical config JSON/YAML rather than Serde enum tagging. See the shared [config guide](https://learn.golem.cloud/next/develop/config-and-secrets) and [type mapping](https://learn.golem.cloud/next/type-mapping) for canonical values and the Enum/Variant/explicit-Union distinction.

## 4. Pass Config via CLI

Override or supply config when creating an actor instance:

```shell
golem actor create --keyed 'MyAgent("agent-1")' \
  --config foo=42 \
  --config 'bar="hello"' \
  --config 'settings={"maxChars":120}' \
  --config nested.a=true \
  --config nested.b="[1, 2, 3]"
```

Dot-separated keys address explicit nested config groups. Supply a whole data record at its declared path, as with `settings` above. With `--keyed`, the command creates the keyed actor of the constructor parameters, so later `golem actor invoke 'MyAgent("agent-1")' ...` calls reach it; it fails when that actor already exists. Without `--keyed`, each call creates a new actor without a key, reachable only by the actor ID that the command prints.

## 5. RPC Config Overrides

When creating an actor via RPC, pass the generated `*ConfigRpc` type as the `config` of the async `create`. `upsert` takes no overrides:

```rust
let agent = MyAgentClient::create(
    name,
    golem_rust::CreateOptions {
        keyed: true,
        config: MyAgentConfigRpc {
            foo: Some(42),
            settings: Some(Settings { max_chars: 120 }),
            ..Default::default()
        },
        env: Vec::new(),
    },
)
.await?;
```

## Config Cascade

Config values follow the same cascade as environment variables:

**componentTemplates → components → actors**, with presets resolved within each template,
component, and actor layer, not as one final global layer.

- Values in `golem.yaml` act as defaults.
- Values passed via `golem actor create --config` or the `config` of an RPC `create` override those defaults.
- Portable code defaults complete absent static values below deployment and creation fills. They do not repair an invalid supplied value or a broken catalog selector. A supplied `null` clears an optional default; false, zero, empty strings and empty lists are supplied values, not absence. Optional tuple elements retain their positions.
- If the config includes `Secret<T>` fields, also use `golem-add-secret-rust` for secret-specific declaration and CLI guidance.
