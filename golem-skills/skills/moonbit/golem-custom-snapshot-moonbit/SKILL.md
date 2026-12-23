---
name: golem-custom-snapshot-moonbit
description: "Enabling snapshot-based recovery and implementing custom snapshot save/load functions for MoonBit actors (agents). Use when adding manual update support, custom state serialization, or — equally importantly — when a long-running actor's oplog is growing large and recovery/replay is becoming slow (heartbeats, polling loops, recurring tasks, frequent state changes). Snapshotting compacts the oplog and lets recovery start from the latest snapshot instead of replaying full history."
---

# Custom Snapshots in MoonBit

Golem actors can implement the `Snapshottable` trait to support manual (snapshot-based) updates and snapshot-based recovery.

## When to Use Snapshotting

Snapshotting solves two distinct problems:

1. **Manual / snapshot-based component updates** — required when updating actors between incompatible component versions.
2. **Fast recovery and reduced replay work** — for long-running actors whose oplog grows over time (heartbeats, polling loops, recurring tasks, actors with frequent state changes). Without snapshotting, every recovery replays the full oplog from the beginning, which becomes increasingly expensive. With periodic snapshotting (`every_n(N)`), recovery starts from the latest snapshot and replays only the entries after it.

> **You cannot opt out of oplog writes for a durable actor.** Snapshots reduce recovery replay work; they do not reduce oplog writes or stored oplog volume. Do *not* try to skip persistence.

## Automatic JSON Snapshotting (Default)

When the actor struct derives `ToJson` and `@json.FromJson`, the SDK's code generation automatically provides JSON-based snapshotting. Enable it via the `snapshotting` attribute on `#derive.agent`:

```moonbit
#derive.agent(snapshotting="every_n(1)")
#derive(ToJson, @json.FromJson)
struct Counter {
  name : String
  mut value : UInt64
}

fn Counter::new(name : String) -> Counter {
  { name, value: 0 }
}

pub fn Counter::increment(self : Self) -> Unit {
  self.value += 1
}

pub fn Counter::get_value(self : Self) -> UInt64 {
  self.value
}
```

The code generation tool detects both `ToJson` and `@json.FromJson` derives and generates JSON saving plus a restoration factory. Automatic loading is generated only when the complete actor type is JSON-deserializable.

### Snapshotting Modes

The `snapshotting` attribute accepts these values:

| Mode | Example | Description |
|------|---------|-------------|
| (omitted) | `#derive.agent` | Snapshotting disabled |
| Every N | `#derive.agent(snapshotting="every_n(1)")` | Snapshot every N successful invocations |

Snapshots are for durable actors only. An ephemeral actor takes no snapshots, and the SDK refuses an ephemeral actor definition whose `snapshotting` value is not disabled, with an error that names the actor.

### Snapshot Kind

`snapshot_kind` chooses what a periodic snapshot holds: `"application"` (the JSON or custom state) or `"runtime-image"`. Without it, an actor that implements `@agents.Snapshottable` or `@agents.MultipartSnapshottable` takes `application`, and any other actor, also one that derives `ToJson` and `FromJson`, takes `runtime-image`. **Runtime images are the default.** A snapshot-assisted automatic update needs application snapshots: with runtime images, it replays the full oplog into the new revision. It needs enabled `snapshotting`.

```moonbit
#derive.agent(snapshotting="every_n(5)", snapshot_kind="runtime-image")
```

With `runtime-image`, a periodic snapshot is an image of the agent's WebAssembly state, so periodic snapshots call no save or load hook and the agent needs none for them. **The kind chooses only what periodic snapshots hold.** A manual snapshot-based update uses the save and load that the agent has, generated or custom, whatever its kind, because an image restores only into the component revision that took it. With `"runtime-image"` the agent needs neither `derive(ToJson, @json.FromJson)` nor a `Snapshottable` implementation; when it has one of them, a manual snapshot-based update uses it. To take images and keep custom hooks for updates, add `snapshot_kind="runtime-image"` next to the `Snapshottable` implementation. Without save and load support, the save returns an error that says the agent type has no snapshot hooks, so a manual snapshot-based update of the agent fails.

## Custom Snapshotting

For custom binary serialization or cross-version migration, implement the saving-only `Snapshottable` trait and define a separate static restoration factory:

```moonbit
pub(open) trait Snapshottable {
  save_snapshot(Self) -> Bytes
}

pub fn Agent::load_snapshot(
  bytes : Bytes,
  context : @agents.SnapshotRestoreContext,
) -> Result[Agent, String]
```

### Example

```moonbit
#derive.agent(snapshotting="every_n(1)")
struct Counter {
  name : String
  mut value : UInt64
}

fn Counter::new(name : String) -> Counter {
  { name, value: 0 }
}

pub fn Counter::increment(self : Self) -> Unit {
  self.value += 1
}

pub fn Counter::get_value(self : Self) -> UInt64 {
  self.value
}

///|
pub impl @agents.Snapshottable for Counter with fn save_snapshot(self) {
  // Serialize value as 8 big-endian bytes
  let arr : Array[Byte] = []
  for i = 7; i >= 0; i = i - 1 {
    arr.push(((self.value >> (i * 8)).to_int() & 0xff).to_byte())
  }
  Bytes::from_array(arr)
}

///|
pub fn Counter::load_snapshot(
  bytes : Bytes,
  context : @agents.SnapshotRestoreContext,
) -> Result[Counter, String] {
  if bytes.length() != 8 {
    return Err("Expected an 8-byte long snapshot")
  }
  let mut v : UInt64 = 0
  for i = 0; i < 8; i = i + 1 {
    v = v | (bytes[i].to_uint64() << ((7 - i) * 8))
  }
  let name : String = context.identity(0) catch {
    error => return Err(Show::to_string((error : Error)))
  }
  Ok({ name, value: v })
}
```

### Method Signatures

```moonbit
// Save: serialize the actor's current state to bytes
save_snapshot(Self) -> Bytes

// Load: static factory returning a complete actor from bytes and restore context
// Return Err to reject the snapshot
Agent::load_snapshot(Bytes, SnapshotRestoreContext) -> Result[Agent, String]
```

The restoration factory does not receive `self` and does not call `Agent::new`. Its `SnapshotRestoreContext` provides the identity fields (the constructor parameters, read with `context.identity(index)`), the actor ID and the actor type. A snapshot holds no caller: to remember the actor's creator, keep `ctx.caller().original.principal_ref()` (a `PrincipalRef`) in the state. Fresh actor configuration remains available through the SDK's config API.

## Saving Is Read-Only

For now, Golem runs `save_snapshot` in read-only mode too, for an automatic snapshot and for a manual update, and does not write anything it does to the oplog. Reading the actor's state, local computation, and other permitted reads can be used to build the snapshot. Mutating host operations and outgoing HTTP or actor RPC calls are rejected before they take effect, and the save fails: Golem keeps no automatic snapshot of that point, and a manual update fails and the actor stays on its source revision. The hooks also reject the creation of function stdin and output attachments. This is a restriction for now, not the final contract of the hooks: later versions can allow more calls in them.

## Restoration Is Read-Only

`load_snapshot` is a specially supported SDK lifecycle operation, not an actor method. It must return the complete fresh actor value; the SDK installs that value only after the factory succeeds.

Snapshot loading runs in read-only mode and writes nothing to the oplog. Decoding, local computation, config reads, and other permitted reads can be used to construct the value. Mutating host operations and outgoing HTTP or actor RPC calls are rejected before they take effect.

If the factory returns `Err`, partial state is discarded. A manual update remains on the previous component version. During automatic recovery, Golem recreates the component without the failed automatic snapshot. It then tries the previous usable automatic snapshot. After that, it uses the authoritative baseline of the last successful update or a full replay. During an automatic update, the update fails, and the actor stays on its source revision: with `UPDATE_SNAPSHOT_INCOMPATIBLE` when the update selected an automatic snapshot, else with `UPDATE_REPLAY_FAILED`. Without a pending update, when the snapshot of the last successful update does not load, the start of the actor fails.

## Actor Files

A snapshot holds only the actor's in-memory state: the JSON of the actor, or the bytes that `save_snapshot` returns. It does not hold the files that the actor wrote.

- On an executor with filesystem snapshots, Golem captures the actor's files at the same point as the snapshot and restores them before `load_snapshot` runs, so `load_snapshot` can read them. The snapshot and the files form one restore point.
- Do not write files in `save_snapshot` or `load_snapshot`, and do not copy file contents into the snapshot to keep them. Golem does not run `save_snapshot` again in a replay, and both run in read-only mode.
- On an executor without filesystem snapshots, Golem takes a snapshot only while the actor's files are its initial files. After the actor changes its files, Golem takes no automatic snapshot: a start uses an older restore point or replays the full oplog, which writes the files again without data loss. A snapshot-based manual update fails with `UPDATE_NEEDS_FILESYSTEM_SNAPSHOTS`.

The native macOS local server enables filesystem snapshots by default. Standalone executors and other local-server platforms disable them by default. Set `filesystem_snapshots.enabled = true` to enable them there. See [Actor files and snapshots](https://learn.golem.cloud/next/develop/snapshotting#actor-files-and-snapshots).

## How the SDK Wires Snapshots

The code generation tool (`golem_sdk_tools agents`) produces a `ConstructedAgent` struct for each actor. When snapshotting is enabled:

1. If the actor has `ToJson` + `@json.FromJson` derives, generated code provides JSON saving and a restoration factory.
2. If the actor has a manual `impl Snapshottable`, the static `Agent::load_snapshot` factory is required and the custom binary implementation is used instead.
3. The `ConstructedAgent` records the `snapshottable` interface reference and `snapshot_format` (`Json` or `Binary`).
4. Registration keeps normal construction and snapshot restoration as distinct factories.
5. The SDK's `save-snapshot` and `load-snapshot` WIT exports delegate to these operations.

## Best Practices

1. **Prefer automatic (JSON) snapshotting** — derive `ToJson` and `@json.FromJson` on the actor struct for zero-effort persistence.
2. **Keep snapshots small** — large snapshots impact recovery and update time.
3. **Version your snapshot format** — include a version byte so `load_snapshot` can handle snapshots from older versions.
4. **Test round-trips** — verify that `save_snapshot` → `load_snapshot` produces equivalent state without calling `new`.
5. **Handle migration** — when the state schema changes between versions, `load_snapshot` in the new version should be able to parse snapshots from the old version.
6. **Return `Err` to reject incompatible snapshots** — `load_snapshot` returning `Err` causes the update to fail gracefully, reverting the actor to the old version.
