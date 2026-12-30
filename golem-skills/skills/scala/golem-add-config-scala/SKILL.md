---
name: golem-add-config-scala
description: "Adding typed configuration to Scala Golem actors (agents). Use when the user asks to add config, configuration, settings, or environment-specific parameters to an actor."
---

# Adding Typed Configuration to a Scala Actor

## Overview

Scala actors receive typed configuration via `Config[T]` from `golem.config`. The actor trait declares its config type by mixing in the `AgentConfig[T]` trait. Fresh construction retains an eagerly loaded record; snapshot restoration uses a callback that rebuilds the whole record on access. Read the whole record with `.value`, or use direct field syntax such as `config.appName`. If a field collides with a `Config` member, use `config.value.<field>`; a field named `value` is available as `config.value.value`.

## Steps

1. **Define config case classes** with `Schema.derived` in companion objects
2. **Mix in `AgentConfig[T]`** on the actor trait
3. **Accept `Config[T]`** in the implementation constructor
4. **Access config** via `config.value`

## Config Types

Define case classes for your configuration. Each needs an `implicit val schema` in its companion object:

```scala
import zio.blocks.schema.{Modifier, Schema}

final case class DbConfig(
  host: String,
  port: Int,
)

object DbConfig {
  implicit val schema: Schema[DbConfig] = Schema.derived
}

final case class MyAppConfig(
  appName: String,
  @Modifier.config("golem.config.default", """{"host":"localhost","port":5432}""")
  db: DbConfig,
)

object MyAppConfig {
  implicit val schema: Schema[MyAppConfig] = Schema.derived
}
```

A record without Secrets, such as `db`, is one static config value. A required record that contains Secrets is a group with independent declaration paths. Put a portable canonical JSON default on the owning static field with `Modifier.config("golem.config.default", json)`; defaults inside that whole value are rejected. Creation overrides take precedence over manifest fills, which take precedence over the code default. Defaults do not replace failed runtime reads.

### Custom wrappers

For a custom wrapper, declare one explicitly typed `golem.schema.WrapperMapping[A, Representation]` given in its source-visible companion. Use the same `wrap` and `unwrap` in the native `Schema.transform`; an arbitrary transform alone does not declare the compiled wire representation.

```scala
import golem.schema.WrapperMapping

final case class Checked(value: String)
object Checked {
  given mapping: WrapperMapping[Checked, String] with {
    def wrap(value: String): Checked = {
      require(value.startsWith("valid:"), "Expected a valid prefix")
      Checked(value)
    }
    def unwrap(value: Checked): String = value.value
  }
  implicit lazy val schema: Schema[Checked] =
    Schema[String].transform(mapping.wrap, mapping.unwrap)
}
```

A static `Checked` field uses a canonical JSON string default, such as `"valid:example"`, and a typed `Checked` creation override. Decoding and default validation call `wrap`; conversions do not run in the compiler. Mappings compose inside records, options and lists. A mapped config root or required Secret group exposes its representation's fields at the same paths; other static values stay whole. Ordinary one-field records do not unwrap automatically. Keep native schemas lazy for direct-wire use.

Keep config roots, expanded groups, their mapping declarations and representation records in the sources scanned by sbt/Mill. Discovery does not resolve imported/local or dependency-only mappings; cyclic mappings are also unsupported. Do not substitute a reflective fallback or change config loading to work around a discovery diagnostic.

## Actor Definition

Mix in `AgentConfig[T]` alongside `BaseAgent`:

```scala
import golem.BaseAgent
import golem.config.AgentConfig
import golem.runtime.annotations.{agentDefinition, description}

@agentDefinition()
trait MyAgent extends BaseAgent with AgentConfig[MyAppConfig] {
  class Id(val value: String)

  def greet(): Future[String]
}
```

## Actor Implementation

Accept `Config[T]` as a constructor parameter and access the resolved record:

```scala
import golem.config.Config
import golem.runtime.annotations.agentImplementation

@agentImplementation()
final class MyAgentImpl(input: String, config: Config[MyAppConfig]) extends MyAgent {
  override def greet(): Future[String] = {
    val cfg = config.value
    Future.successful(s"Hello from ${cfg.appName}! DB at ${cfg.db.host}:${cfg.db.port}")
  }
}
```

## Providing Config Values

**golem.yaml** — set defaults for actors:

```yaml
agents:
  MyAgent:
    config:
      appName: "My Application"
      db:
        host: "localhost"
        port: 5432
```

**CLI** — override at actor creation:

```shell
golem actor create --keyed 'MyAgent("agent-1")' \
  --config 'appName="My App"' \
  --config 'db={"host":"localhost","port":5432}'
```

**RPC** — override when creating the actor with the generated `create`; `keyed = true` creates the keyed actor of the constructor parameters and fails with `AgentRpcError.Conflict` when it already exists (`upsert` takes no overrides):

```scala
val client: Future[MyAgentRemote] = MyAgentClient.create(
  "agent-1",
  keyed = true,
  appName = Some("OverriddenApp"),
  db = Some(DbConfig("new-host", 9999))
)
```

## Key Constraints

- Config case classes need a companion object with `implicit val schema: Schema[T] = Schema.derived`
- The actor trait mixes in `AgentConfig[T]` to declare its config type
- The implementation class receives `Config[T]` as a constructor parameter
- Direct field syntax uses the same whole-record accessor and loading lifetime as `.value`; Secrets read their payloads separately through `get()`
- Config declaration names, record fields and Enum/Variant cases use lowerCamelCase in canonical JSON/YAML; native accessors and ordinary method schemas retain their names
- Creation overrides replace one complete static value, such as `db`; separate `db.host` and `db.port` declarations apply only when `db` is a config group
- Config cascade order: `componentTemplates` → `components` → `agents`, with presets resolved
  within each template, component, and actor layer, not as one final global layer
- If the config includes `Secret[T]` fields, also use `golem-add-secret-scala` for secret-specific declaration and CLI guidance
