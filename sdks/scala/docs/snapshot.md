# Snapshotting

Golem supports snapshotting to persist agent state across restarts. The Golem Scala SDK provides several ways to
configure snapshotting, from schema-driven JSON persistence to custom binary serialization.

## Table of Contents

- [Enabling Snapshotting](#enabling-snapshotting)
- [Snapshotting Modes](#snapshotting-modes)
- [Automatic JSON Snapshotting with Snapshotted\[S\]](#automatic-json-snapshotting-with-snapshotteds)
- [Custom Snapshot Hooks](#custom-snapshot-hooks)
- [Restoration Semantics](#restoration-semantics)
- [Examples in the Codebase](#examples-in-the-codebase)
- [Best Practices](#best-practices)

---

## Enabling Snapshotting

To enable snapshotting for an agent, set the `snapshotting` parameter on `@agentDefinition`:

```scala
@agentDefinition(snapshotting = "enabled")
trait MyAgent extends BaseAgent {
  class Id(val value: String)
  def doSomething(): Future[String]
}
```

Without this annotation parameter, snapshotting is disabled and no snapshot exports are generated.

---

## Snapshotting Modes

The `snapshotting` parameter accepts the following values:

| Mode              | Description                                              |
|-------------------|----------------------------------------------------------|
| `"disabled"`      | No snapshotting (default when omitted)                   |
| `"enabled"`       | Use the server's default policy, which may be disabled      |
| `"periodic(10s)"` | Snapshot at most once every 10 seconds (duration format)  |
| `"every(5)"`      | Snapshot every 5 successful function calls               |

Examples:

```scala
@agentDefinition(snapshotting = "enabled")
trait EnabledAgent extends BaseAgent { ... }

@agentDefinition(snapshotting = "periodic(30s)")
trait PeriodicAgent extends BaseAgent { ... }

@agentDefinition(snapshotting = "every(10)")
trait BatchAgent extends BaseAgent { ... }
```

### Snapshot Kind

`snapshotKind` chooses what a periodic snapshot holds: `"application"` (the state that `Snapshotted[S]` or the
custom hooks save) or `"runtime-image"` (an image of the agent's WebAssembly state). Without it, an agent with custom
byte or multipart snapshot hooks takes `application` snapshots, and every other agent, also one with `Snapshotted[S]`,
takes runtime images. A snapshot-assisted automatic update needs `application` snapshots. It needs enabled
`snapshotting`.

```scala
import golem.runtime.SnapshotKind

@agentDefinition(snapshotting = "periodic(30s)", snapshotKind = SnapshotKind.runtimeImage)
trait ImageAgent extends BaseAgent { ... }
```

Periodic runtime image snapshots call no snapshot hook, so the implementation needs neither `Snapshotted[S]` nor
`saveSnapshot`/`loadSnapshot` for them. Manual snapshot-based updates still use the hooks, because an image restores
only into the component revision that took it.

---

## Automatic JSON Snapshotting with `Snapshotted[S]`

The recommended approach for most agents. Bundle all mutable state into a case class with a `Schema` instance,
then mix `Snapshotted[S]` into the implementation class:

**1. Define the state type:**

```scala
final case class CounterState(value: Int)
object CounterState {
  implicit val schema: Schema[CounterState] = Schema.derived
}
```

**2. Enable snapshotting on the agent definition:**

```scala
@agentDefinition(snapshotting = "enabled")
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
  ): Future[AutoSnapshotCounterImpl] = Future.successful {
    val instance = new AutoSnapshotCounterImpl(context.identity[String](0))
    instance.state = state
    instance
  }
}
```

The macro detects `Snapshotted[S]` on the implementation class, summons `Schema[S]` at compile time, and generates
snapshot handlers that serialize/deserialize `state` as JSON. The companion `loadSnapshot` factory receives the
decoded state and constructs the complete implementation instance. The normal constructor path is not run first.

---

## Custom Snapshot Hooks

For agents that need custom binary serialization (e.g., for performance or compatibility), define
`saveSnapshot()` on the implementation class and `loadSnapshot()` on its companion object:

```scala
@agentDefinition(snapshotting = "enabled")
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
    val instance = new SnapshotCounterImpl(context.identity[String](0))
    instance.value =
      ((bytes(0) & 0xff) << 24) |
        ((bytes(1) & 0xff) << 16) |
        ((bytes(2) & 0xff) << 8) |
        (bytes(3) & 0xff)
    instance
  }
}
```

The macro detects these convention methods and wires them into the snapshot exports automatically.

**Method signatures:**

- `def saveSnapshot(): Future[Array[Byte]]` — serialize current state to bytes
- Companion `def loadSnapshot(bytes: Array[Byte], context: SnapshotRestoreContext): Future[Impl]` — construct a
  complete fresh implementation instance

---

## Multipart Snapshots

To project JSON-backed state separately from arbitrary named bytes, use these paired convention methods:

- Instance `def saveSnapshotParts(): Future[MultipartSnapshot]`
- Companion `def loadSnapshotParts(snapshot: MultipartSnapshot, context: SnapshotRestoreContext): Future[Impl]`

`MultipartSnapshot` holds a JSON AST and `Map[String, SnapshotPart]`, where each part has `bytes: Array[Byte]`
and `contentType: String`. `MultipartSnapshot.fromState[S: Schema](state, parts)` and `snapshot.decodeState[S]`
use the existing schema codecs and return `Either[SnapshotError, ...]`.
`snapshot.requirePart("index", "application/octet-stream")` returns checked bytes in the same error style.
Use `Future.fromTry(result.toTry)` to lift a complete decode/check/construct operation into the loader.
The live instance does not need a schema, and no new mixin is required.

Keep normal policy annotations and registration. Incomplete or conflicting hook pairs, including multipart
combined with explicit byte hooks or `Snapshotted[S]`, fail compilation. Existing simpler modes remain unchanged.
Binary-only applications use JSON null state; zero-part bundles still emit multipart. Part names are case-sensitive
`[A-Za-z0-9_][A-Za-z0-9_.-]*`, and content types are bare ASCII MIME types without parameters, normalized lowercase.
Parts are application-owned bytes, not automatically managed resources. The SDK owns envelope encoding; the envelope holds no caller.

Hooks run unpersisted and may be retried. Whole-buffer copies amplify peak memory usage; the host's 64 KiB
inline/blob-spill threshold is not a snapshot size cap. See the
[cross-SDK multipart examples](https://learn.golem.cloud/next/develop/snapshotting).

---

## Restoration Semantics

`loadSnapshot` is a specially supported SDK lifecycle operation, not an agent method. It is an alternative to normal
initialization: the implementation's companion factory receives the snapshot and a `SnapshotRestoreContext`, and it
must return the complete fresh instance. The SDK installs that instance only after the returned `Future` succeeds.

`SnapshotRestoreContext` provides typed identity fields, the typed agent ID, and fresh configuration. A snapshot
holds no caller, and `SnapshotRestoreContext` has none: to remember the agent's creator, give the constructor a `golem.InvocationContext` parameter and keep its `caller.original.ref` (an `Option[PrincipalRef]`) in its state. Snapshot loading runs in read-only mode and writes nothing to the oplog. It may decode data, perform
local computation, read configuration, and use other permitted reads. Mutating host operations and outgoing HTTP or
agent RPC calls are rejected before they take effect.

If loading fails, the partial instance is discarded. A manual update remains on the previous component version.
During automatic recovery, Golem rejects the automatic snapshot that failed and starts the agent again. It then tries
the previous usable automatic snapshot. After that, it uses the snapshot of the last successful manual update or
snapshot-assisted automatic update. Without one, it replays the full history.

---

## Examples in the Codebase

| Example                    | Approach              | Description                                     |
|----------------------------|-----------------------|-------------------------------------------------|
| `SnapshotCounterImpl`      | Custom hooks          | Instance save plus companion restoration factory |
| `AutoSnapshotCounterImpl`  | `Snapshotted[S]`      | Automatic JSON serialization via Schema          |

---

## Best Practices

1. **Prefer `Snapshotted[S]`** — automatic JSON serialization is simpler and less error-prone than custom hooks
2. **Keep state in one case class** — bundle all mutable state into a single `var state: S` for clean persistence
3. **Keep snapshots small** — large snapshots impact component startup time
4. **Use custom hooks for binary formats** — when you need compact encoding or compatibility with non-Scala components
5. **Test round-trips** — verify that save → load produces equivalent state without normal initialization
