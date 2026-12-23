---
name: golem-wait-for-external-input-scala
description: "Waiting for external input using Golem promises in a Scala Golem project. Use when the user asks about promises, waiting for external events, human-in-the-loop workflows, pausing an actor (agent) until an external signal, or suspending execution until data arrives from outside."
---

# Waiting for External Input with Golem Promises (Scala)

## Overview

A **Golem promise** lets an actor suspend its execution until an external event completes it. The actor creates a promise, passes the promise ID to an external system (another actor, a webhook, a UI, an HTTP API call), and then awaits the result. Creation does not suspend the actor. For durable actors awaiting a pending promise, suspension can occur after the suspension policy delay when all active work permits it. Suspension frees guest execution resources; persisted state and other resources remain.

## API

All functions are on the `golem.HostApi` object:

| Method | Signature | Description |
|--------|-----------|-------------|
| `createPromise` | `(): Future[PromiseId]` | Creates a new promise and returns its ID |
| `awaitPromise` | `(id: PromiseId): Future[Array[Byte]]` | Awaits promise completion (async Future) |
| `completePromise` | `(id: PromiseId, data: Array[Byte]): Future[Boolean]` | Completes a promise with raw bytes |

### JSON Helpers (Schema-based)

For structured data, use the JSON variants which require an implicit `zio.blocks.schema.Schema[A]`:

| Method | Signature |
|--------|-----------|
| `awaitPromiseJson[A]` | `(id: PromiseId, rejectExtraFields: Boolean = false)(implicit Schema[A]): Future[A]` |
| `completePromiseJson[A]` | `(id: PromiseId, value: A)(implicit Schema[A]): Future[Boolean]` |

## Imports

```scala
import golem.HostApi
import golem.HostApi.PromiseId
import scala.concurrent.Future
import golem.concurrent.Implicits.global
import zio.blocks.schema.Schema
```

## Usage Pattern

### 1. Create a Promise and Await Its Future

```scala
val data: Future[Array[Byte]] = HostApi.createPromise().flatMap { promiseId =>
  // Pass promiseId to an external system before awaiting its completion.
  HostApi.awaitPromise(promiseId)
}
```

### 2. Create a Promise and Wait with JSON Decoding

```scala
case class Decision(status: String) derives Schema

val decision: Future[Decision] = HostApi.createPromise().flatMap { promiseId =>
  HostApi.awaitPromiseJson[Decision](promiseId)
}
```

### 3. Complete a Promise from Another Actor

```scala
val completed: Future[Boolean] = HostApi.completePromise(promiseId, "approved".getBytes)
// Or with JSON:
val completedJson: Future[Boolean] = HostApi.completePromiseJson(promiseId, Decision("approved"))
```

## PromiseId Structure

A `PromiseId` contains an `agentId`, a `fingerprint` and an `oplogIdx`. The `fingerprint` is a UUID that identifies the actor incarnation that created the promise. To let an external system complete the promise via the Golem REST API, the actor must expose all three fields. The external caller then sends:

```
POST /v1/runtime/envs/{environment_id}/agents/{agent_id}/complete
Content-Type: application/json

{"oplogIdx": <oplog_idx>, "fingerprint": "<fingerprint_uuid>", "data": [<bytes>]}
```

`{agent_id}` is the actor ID, a UUID. All three body fields are required. Use `JsAgentId.toAgentId` and `JsUuid.toUuid` from `golem.host.js` to convert the `agentId` to a `golem.AgentId` and the `fingerprint` to a `java.util.UUID`.

## Full Example: Human-in-the-Loop Approval

```scala
import golem.*
import golem.host.js.{JsAgentId, JsUuid}
import golem.runtime.annotations.{agentDefinition, agentImplementation}
import scala.concurrent.Future
import golem.concurrent.Implicits.global
import zio.blocks.schema.Schema

case class Decision(status: String) derives Schema

@agentDefinition
trait WorkflowAgent extends BaseAgent {
  class Id(val name: String)

  def startApproval(): Future[String]
}

@agentImplementation()
class WorkflowAgentImpl(private val name: String) extends WorkflowAgent {
  override def startApproval(): Future[String] = {
    // 1. Create a promise
    HostApi.createPromise().flatMap { promiseId =>
      // Publish the identity before waiting (replace with your notification integration).
      val agentId     = JsAgentId.toAgentId(promiseId.agentId)
      val fingerprint = JsUuid.toUuid(promiseId.fingerprint)
      println(
        s"Approval for $name: agent $agentId, " +
          s"fingerprint $fingerprint, oplog index ${promiseId.oplogIdx}"
      )

      // 3. Wait for external completion
      HostApi.awaitPromiseJson[Decision](promiseId).map { decision =>
        if (decision.status == "approved")
          s"Workflow $name approved ✅"
        else
          s"Workflow $name rejected ❌"
      }
    }
  }
}
```

## Use Cases

- **Human-in-the-loop**: Pause a workflow until a human approves or rejects
- **Webhook callbacks**: Wait for an external HTTP callback to arrive
- **Inter-actor synchronization**: One actor creates a promise, another completes it
- **External event ingestion**: Suspend until an IoT sensor, payment gateway, or third-party API sends a signal
