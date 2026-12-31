---
name: golem-add-agent-scala
description: "Adding a new Scala actor (agent) to a Golem component. Use when the user asks to create, add, or define a new actor type, implement an actor trait, or add actor methods in a Scala Golem project."
---

# Adding a New Actor to a Scala Golem Component

## Overview

An **actor** is a durable, stateful unit of computation in Golem. Each actor type is defined as a **trait + implementation class** pair using annotations from `golem.runtime.annotations`.

## Steps

1. **Create the actor trait file** — add `src/main/scala/<package>/<AgentName>.scala`
2. **Create the actor implementation file** — add `src/main/scala/<package>/<AgentName>Impl.scala`
3. **Annotate the trait** with `@agentDefinition` extending `BaseAgent`
4. **Annotate the implementation** with `@agentImplementation()`
5. **Build** — run `golem build` to verify

## Actor Definition

The trait defines the actor's API:

```scala
import golem.runtime.annotations.agentDefinition
import golem.BaseAgent

import scala.concurrent.Future

@agentDefinition(mount = "/counters/{name}")
trait CounterAgent extends BaseAgent {

  class Id(val name: String)

  def increment(): Future[Int]

  def getCount(): Future[Int]
}
```

The implementation provides the behavior:

```scala
import golem.runtime.annotations.agentImplementation

import scala.concurrent.Future

@agentImplementation()
final class CounterAgentImpl(private val name: String) extends CounterAgent {
  private var count: Int = 0

  override def increment(): Future[Int] = Future.successful {
    count += 1
    count
  }

  override def getCount(): Future[Int] = Future.successful(count)
}
```

## Actor Identity

The actor's constructor parameters are its key: `upsert` with the same parameters addresses the same keyed actor. Declare them as an inner `class Id(...)` in the trait:

```scala
@agentDefinition()
trait ShardAgent extends BaseAgent {
  class Id(val region: String, val partition: Int)
  // ...
}
```

The implementation class takes separate parameters with the same types and order:

```scala
@agentImplementation()
final class ShardAgentImpl(region: String, partition: Int) extends ShardAgent {
  // ...
}
```

## Custom Types

Use case classes for structured data. The SDK requires a `zio.blocks.schema.Schema` for custom types used as method parameters or return values. For collections, use `List[T]` instead of `Array[T]` — `Array` does not have automatic `Schema` derivation support:

```scala
import zio.blocks.schema.Schema

final case class Coordinates(lat: Double, lon: Double) derives Schema
final case class WeatherReport(temperature: Double, description: String) derives Schema

@agentDefinition()
trait WeatherAgent extends BaseAgent {
  class Id(val location: String)
  def getWeather(coords: Coordinates): Future[WeatherReport]
}
```

Identity fields appear in the actor key and in telemetry. Never put API keys in `Id`.
If the weather provider needs a key, inject `Config[WeatherConfig]` into the
implementation with an `apiKey: Secret[String]` field and extend
`AgentConfig[WeatherConfig]` on the trait; see `golem-add-secret-scala`.

## Returning Failures

Actor methods should distinguish between **domain errors** (expected failure outcomes) and **uncaught errors**:

- **Uncaught errors** (`Future.failed`, thrown exceptions that escape the method) fail the invocation without retry. They do not repeat completed effects.
- **Domain errors** that the caller should observe as a normal failure result must be expressed in the method's return type using `Either[E, A]` wrapped in a `Future`. Both `E` and `A` need a `Schema` instance.

```scala
import golem.runtime.annotations.{agentDefinition, agentImplementation}
import golem.BaseAgent
import zio.blocks.schema.Schema

import scala.concurrent.Future

enum WithdrawError derives Schema:
  case InsufficientFunds(available: Long)
  case AccountClosed

@agentDefinition(mount = "/wallets/{owner}")
trait Wallet extends BaseAgent {
  class Id(val owner: String)

  def withdraw(amount: Long): Future[Either[WithdrawError, Long]]
}

@agentImplementation()
final class WalletImpl(private val owner: String) extends Wallet {
  private var balance: Long = 0L
  private var closed: Boolean = false

  override def withdraw(amount: Long): Future[Either[WithdrawError, Long]] =
    Future.successful {
      if (closed) Left(WithdrawError.AccountClosed)
      else if (amount > balance) Left(WithdrawError.InsufficientFunds(balance))
      else {
        balance -= amount
        Right(balance)
      }
    }
}
```

Returning `Left(WithdrawError.X)` completes the invocation successfully — the caller receives the error as a value. Returning a failed `Future` (e.g. `Future.failed(new RuntimeException(...))`) or letting an exception escape instead fails the invocation without retry.

## HTTP API Annotations

Actors can expose methods as HTTP endpoints using `@endpoint` and `@header`:

```scala
import golem.runtime.annotations.{endpoint, header}

@agentDefinition(mount = "/api/{id}")
trait ApiAgent extends BaseAgent {
  class Id(val id: String)

  @endpoint(method = "GET", path = "/data")
  def getData(@header("Authorization") auth: String): Future[String]

  @endpoint(method = "POST", path = "/update")
  def update(body: UpdateRequest): Future[UpdateResponse]
}
```

## Related Skills

- Load `golem-js-runtime` for details on the QuickJS runtime environment, available Web/Node.js APIs, and npm compatibility
- Load `golem-file-io-scala` for reading and writing files from actor code

## Key Constraints

- All actor traits must extend `BaseAgent` and be annotated with `@agentDefinition`
- All actor implementations must be annotated with `@agentImplementation()`
- Custom types used in actor methods require a `zio.blocks.schema.Schema` instance (use `derives Schema` in Scala 3)
- Constructor parameters are the actor's key — they must be serializable types with `Schema` instances
- The `class Id(...)` inner class in the actor trait defines the constructor parameter schema
- The implementation takes identity fields as separate constructor parameters in declaration order
- A keyed actor is created implicitly on first use through `upsert`; `create` makes a new actor with a new actor ID and no key (see `golem-multi-instance-agent-scala`)
- Invocations overlap by default and interleave at Future boundaries, without CPU-thread parallelism. Set `@agentDefinition(serial = true)` for whole-actor exclusion, or use `new golem.concurrent.Mutex` and `mutex.withLock { ... }` for a critical section across waits. Use `golem.concurrent.Implicits.global` for continuations.
- The `scalacOptions += "-experimental"` flag is required for macro annotations
