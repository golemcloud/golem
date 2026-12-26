---
name: golem-custom-snapshot-scala
description: "Enabling snapshot-based recovery and implementing custom snapshot save/load functions for Scala actors (agents). Use when adding manual update support, custom state serialization, or — equally importantly — when a long-running actor's oplog is growing large and recovery/replay is becoming slow (heartbeats, polling loops, recurring tasks, frequent state changes). Snapshotting compacts the oplog and lets recovery start from the latest snapshot instead of replaying full history."
---

# Custom Snapshots in Scala

Golem actors can implement snapshotting to support manual (snapshot-based) updates and snapshot-based recovery. The Scala SDK provides two approaches: automatic JSON-based snapshotting via `Snapshotted[S]` and custom binary hooks.

## When to Use Snapshotting

Snapshotting solves two distinct problems:

1. **Manual / snapshot-based component updates** — required when updating actors between incompatible component versions.
2. **Fast recovery and reduced replay work** — for long-running actors whose oplog grows over time (heartbeats, polling loops, recurring tasks, actors with frequent state changes). Without snapshotting, every recovery replays the full oplog from the beginning, which becomes increasingly expensive. With periodic snapshotting (`every(N)` or `periodic(...)`), recovery starts from the latest snapshot and replays only the entries after it.

> **You cannot opt out of oplog writes for a durable actor.** Snapshots reduce recovery replay work; they do not reduce oplog writes or stored oplog volume. Do *not* try to skip persistence.

## Enabling Snapshotting

Snapshotting must be enabled in the `@agentDefinition` annotation. Without it, snapshotting is disabled:

```scala
@agentDefinition(snapshotting = "every(1)")
trait MyAgent extends BaseAgent {
  class Id(val value: String)
  def doSomething(): Future[String]
}
```

### Snapshotting Modes

The `snapshotting` parameter accepts these values:

| Mode | Description |
|------|-------------|
| `"disabled"` | No snapshotting (default when omitted) |
| `"enabled"` | Enable snapshot support with the server's default policy. **The server default is `disabled`**, so this may have no effect. Use `"every(N)"` or `"periodic(…)"` to guarantee snapshotting is active. |
| `"every(N)"` | Snapshot every N successful function calls (use `"every(1)"` for every invocation) |
| `"periodic(duration)"` | Snapshot at most once per time interval (e.g., `"periodic(30s)"`) |

Snapshots are for durable actors only. An ephemeral actor takes no snapshots, and the SDK refuses an ephemeral actor definition whose `snapshotting` value is not disabled, with an error that names the actor.

### Snapshot Kind

`snapshotKind` chooses what a periodic snapshot holds: `"application"` (the state that `Snapshotted[S]` or the custom hooks save) or `"runtime-image"`. Without it, an implementation with `saveSnapshot`/`loadSnapshot` byte hooks or `saveSnapshotParts`/`loadSnapshotParts` takes `"application"`, and any other implementation, also one that mixes in `Snapshotted[S]`, takes `"runtime-image"`. **Runtime images are the default.** A snapshot-assisted automatic update needs application snapshots: with runtime images, it replays the full oplog into the new revision. It needs enabled `snapshotting`. `SnapshotKind.application` and `SnapshotKind.runtimeImage` in `golem.runtime` hold the two values.

```scala
@agentDefinition(snapshotting = "periodic(30 seconds)", snapshotKind = SnapshotKind.runtimeImage)
trait ImageAgent extends BaseAgent { ... }
```

With `runtime-image`, a periodic snapshot is an image of the agent's WebAssembly state, so periodic snapshots call no save or load hook and the agent needs none for them. **The kind chooses only what periodic snapshots hold.** A manual snapshot-based update uses the save and load that the agent has, generated or custom, whatever its kind, because an image restores only into the component revision that took it. With `"runtime-image"` the implementation needs neither `Snapshotted[S]` nor `saveSnapshot`/`loadSnapshot`; when it has one of them, a manual snapshot-based update uses it. To take images and keep byte hooks for updates, add `snapshotKind = SnapshotKind.runtimeImage` next to the hooks. Without save and load support, the save returns an error that says the agent type has no snapshot hooks, so a manual snapshot-based update of the agent fails.

```scala
@agentDefinition(snapshotting = "periodic(30s)")
trait PeriodicAgent extends BaseAgent { ... }

@agentDefinition(snapshotting = "every(10)")
trait BatchAgent extends BaseAgent { ... }
```

## Automatic JSON Snapshotting with `Snapshotted[S]`

The recommended approach. Bundle all mutable state into a case class with a `Schema` instance, then mix `Snapshotted[S]` into the implementation class:

**1. Define the state type:**

```scala
final case class CounterState(value: Int)
object CounterState {
  implicit val schema: Schema[CounterState] = Schema.derived
}
```

**2. Enable snapshotting on the actor definition:**

```scala
@agentDefinition(snapshotting = "every(1)")
@description("A counter with automatic JSON-based state persistence.")
trait AutoSnapshotCounter extends BaseAgent {
  class Id(val value: String)
  def increment(): Future[Int]
}
```

**3. Mix in `Snapshotted[S]` on the implementation:**

```scala
@agentImplementation()
final class AutoSnapshotCounterImpl(private val name: String)
    extends AutoSnapshotCounter
    with Snapshotted[CounterState] {

  var state: CounterState = CounterState(0)

  override def increment(): Future[Int] =
    Future.successful {
      state = state.copy(value = state.value + 1)
      state.value
    }
}

object AutoSnapshotCounterImpl {
  def loadSnapshot(
    state: CounterState,
    context: SnapshotRestoreContext
  ): Future[AutoSnapshotCounterImpl] =
    Future.successful {
      val instance = new AutoSnapshotCounterImpl(context.identity[String](0))
      instance.state = state
      instance
    }
}
```

The macro detects `Snapshotted[S]`, summons `Schema[S]` at compile time, and generates snapshot handlers that serialize/deserialize `state` as JSON using zio-schema. Deserialization is automatic, while the companion `loadSnapshot` factory controls how that state and the restore context construct the complete implementation instance.

### Requirements for `Snapshotted[S]`

- The implementation must have a `var state: S` field.
- `S` must be a case class with a `Schema` instance.
- The companion object must define `loadSnapshot(state: S, context: SnapshotRestoreContext): Future[Impl]`.

## Custom Snapshot Hooks

For custom binary serialization, define `saveSnapshot()` on the implementation class and the restoration factory `loadSnapshot(...)` on its companion object:

```scala
@agentDefinition(snapshotting = "every(1)")
trait SnapshotCounter extends BaseAgent {
  class Id(val value: String)
  def increment(): Future[Int]
}

@agentImplementation()
final class SnapshotCounterImpl(private val name: String) extends SnapshotCounter {
  private var value: Int = 0

  def saveSnapshot(): Future[Array[Byte]] =
    Future.successful(encodeU32(value))

  override def increment(): Future[Int] =
    Future.successful {
      value += 1
      value
    }

  private def encodeU32(i: Int): Array[Byte] =
    Array(
      ((i >>> 24) & 0xff).toByte,
      ((i >>> 16) & 0xff).toByte,
      ((i >>> 8) & 0xff).toByte,
      (i & 0xff).toByte
    )

}

object SnapshotCounterImpl {
  def loadSnapshot(
    bytes: Array[Byte],
    context: SnapshotRestoreContext
  ): Future[SnapshotCounterImpl] = Future.successful {
    val value =
      ((bytes(0) & 0xff) << 24) |
        ((bytes(1) & 0xff) << 16) |
        ((bytes(2) & 0xff) << 8) |
        (bytes(3) & 0xff)

    val instance = new SnapshotCounterImpl(context.identity[String](0))
    instance.value = value
    instance
  }
}
```

### Method Signatures

```scala
// Save: serialize the actor's current state to bytes
def saveSnapshot(): Future[Array[Byte]]

// Companion factory: construct a complete actor from bytes and restore context
def loadSnapshot(
  bytes: Array[Byte],
  context: SnapshotRestoreContext
): Future[Implementation]
```

The macro detects these convention methods and wires them into the snapshot exports automatically. The restore context provides the identity fields (the decoded constructor parameters), the actor ID, and fresh configuration. A snapshot holds no caller, and the restore context has none: to remember the actor's creator, give the constructor a `golem.InvocationContext` parameter and keep its `caller.original.ref` (an `Option[PrincipalRef]`) in the state you save.

## Saving Is Read-Only

For now, Golem runs `saveSnapshot` in read-only mode too, for an automatic snapshot and for a manual update, and does not write anything it does to the oplog. Reading the actor's state, local computation, and other permitted reads can be used to build the snapshot. Mutating host operations and outgoing HTTP or actor RPC calls are rejected before they take effect, and the save fails: Golem keeps no automatic snapshot of that point, and a manual update fails and the actor stays on its source revision. The hooks also reject the creation of function stdin and output attachments. This is a restriction for now, not the final contract of the hooks: later versions can allow more calls in them.

## Restoration Is Read-Only

`loadSnapshot` is a specially supported SDK lifecycle operation, not an actor method. Normal construction is skipped, and the factory must return the complete fresh instance. Golem installs it only after the returned `Future` succeeds.

Snapshot loading runs in read-only mode and writes nothing to the oplog. Decoding, local computation, config reads, and other permitted reads can be used to construct the instance. Mutating host operations and outgoing HTTP or actor RPC calls are rejected before they take effect.

If the factory fails, partial state is discarded. A manual update remains on the previous component version. During automatic recovery, Golem recreates the component without the failed automatic snapshot. It then tries the previous usable automatic snapshot. After that, it uses the authoritative baseline of the last successful update or a full replay. During an automatic update, the update fails, and the actor stays on its source revision: with `UPDATE_SNAPSHOT_INCOMPATIBLE` when the update selected an automatic snapshot, else with `UPDATE_REPLAY_FAILED`. Without a pending update, when the snapshot of the last successful update does not load, the start of the actor fails.

## Actor Files

A snapshot holds only the actor's in-memory state: the JSON of `Snapshotted[S]`, or the bytes that `saveSnapshot` returns. It does not hold the files that the actor wrote.

- On an executor with filesystem snapshots, Golem captures the actor's files at the same point as the snapshot and restores them before `loadSnapshot` runs, so `loadSnapshot` can read them. The snapshot and the files form one restore point.
- Do not write files in `saveSnapshot` or `loadSnapshot`, and do not copy file contents into the snapshot to keep them. Golem does not run `saveSnapshot` again in a replay, and both run in read-only mode.
- On an executor without filesystem snapshots, Golem takes a snapshot only while the actor's files are its initial files. After the actor changes its files, Golem takes no automatic snapshot: a start uses an older restore point or replays the full oplog, which writes the files again without data loss. A snapshot-based manual update fails with `UPDATE_NEEDS_FILESYSTEM_SNAPSHOTS`.

The native macOS local server enables filesystem snapshots by default. Standalone executors and other local-server platforms disable them by default. Set `filesystem_snapshots.enabled = true` to enable them there. See [Actor files and snapshots](https://learn.golem.cloud/next/develop/snapshotting#actor-files-and-snapshots).

## Best Practices

1. **Prefer `Snapshotted[S]`** — automatic JSON serialization via zio-schema is simpler and less error-prone.
2. **Keep state in one case class** — bundle all mutable state into a single `var state: S` for clean persistence.
3. **Keep snapshots small** — large snapshots impact recovery and update time.
4. **Use custom hooks for binary formats** — when you need compact encoding or compatibility with non-Scala components.
5. **Test round-trips** — verify that save → load produces equivalent state without ordinary initialization.
6. **Handle migration** — when the state schema changes between versions, `loadSnapshot` should handle snapshots from older versions.
