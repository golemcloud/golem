---
name: golem-custom-snapshot-rust
description: "Enabling snapshot-based recovery and implementing custom snapshot save/load functions for Rust actors (agents). Use when adding manual update support, custom state serialization, or — equally importantly — when a long-running actor's oplog is growing large and recovery/replay is becoming slow (heartbeats, polling loops, recurring tasks, frequent state changes). Snapshotting compacts the oplog and lets recovery start from the latest snapshot instead of replaying full history."
---

# Custom Snapshots in Rust

Golem actors can implement custom `save_snapshot` and `load_snapshot` functions to support manual (snapshot-based) updates and snapshot-based recovery.

## When to Use Snapshotting

Snapshotting solves two distinct problems:

1. **Manual / snapshot-based component updates** — required when updating actors between incompatible component versions.
2. **Fast recovery and reduced replay work** — for long-running actors whose oplog grows over time (heartbeats, polling loops, recurring tasks, actors with frequent state changes). Without snapshotting, every recovery replays the full oplog from the beginning, which becomes increasingly expensive. With periodic snapshotting (`every(N)` or `periodic(...)`), recovery starts from the latest snapshot and replays only the entries after it.

> **You cannot opt out of oplog writes for a durable actor.** Snapshots reduce recovery replay work; they do not reduce oplog writes or stored oplog volume. Do *not* try to skip persistence.

## Enabling Snapshotting

Snapshotting must be enabled via the `snapshotting` attribute on `#[agent_definition]`. Without it, snapshotting is disabled:

```rust
#[agent_definition(serial = true, mount = "/counters/{name}", snapshotting = "every(1)")]
pub trait CounterAgent {
    fn new(name: String) -> Self;

    #[endpoint(post = "/increment")]
    fn increment(&mut self) -> u32;
}
```

### Snapshotting Modes

The `snapshotting` attribute accepts these values:

| Mode | Example | Description |
|------|---------|-------------|
| `"disabled"` | (default when omitted) | No snapshotting |
| `"enabled"` | `snapshotting = "enabled"` | Enable snapshot support with the server's default policy. **The server default is `disabled`**, so this may have no effect. Use `"every(N)"` or `"periodic(…)"` to guarantee snapshotting is active. |
| `"every(N)"` | `snapshotting = "every(1)"` | Snapshot every N successful function calls (use `"every(1)"` for every invocation) |
| `"periodic(duration)"` | `snapshotting = "periodic(30s)"` | Snapshot at most once per time interval (uses `humantime` durations) |

Snapshots are for durable actors only. An ephemeral actor takes no snapshots, and the SDK refuses an ephemeral actor definition whose `snapshotting` value is not disabled, with an error that names the actor.

### Snapshot Kind

`snapshot_kind` chooses what a periodic snapshot holds: `"application"` (the state that `save_snapshot` or the serde default returns) or `"runtime-image"`. Without it, an implementation of `save_snapshot`/`load_snapshot` or `save_snapshot_parts`/`load_snapshot_parts` takes `"application"`, and any other implementation, also one whose struct derives serde, takes `"runtime-image"`. **Runtime images are the default.** A snapshot-assisted automatic update needs application snapshots: with runtime images, it replays the full oplog into the new revision. It needs an enabled `snapshotting` value.

```rust
#[agent_definition(snapshotting = "periodic(30s)", snapshot_kind = "runtime-image")]
pub trait ImageAgent { ... }
```

With `runtime-image`, a periodic snapshot is an image of the agent's WebAssembly state, so periodic snapshots call no save or load hook and the agent needs none for them. **The kind chooses only what periodic snapshots hold.** A manual snapshot-based update uses the save and load that the agent has, generated or custom, whatever its kind, because an image restores only into the component revision that took it. With `"runtime-image"` the agent struct does not need serde derives. A manual snapshot-based update uses `save_snapshot`/`load_snapshot` when you implement them, else the serde JSON when the struct implements `Serialize` and `DeserializeOwned`. To take images and keep custom hooks for updates, add `snapshot_kind = "runtime-image"` next to the hooks. A struct with neither compiles, but its save returns an error that says the agent type has no snapshot hooks, so a manual snapshot-based update of the agent fails.

```rust
#[agent_definition(mount = "/periodic/{name}", snapshotting = "periodic(30s)")]
pub trait PeriodicAgent { ... }

#[agent_definition(mount = "/batch/{name}", snapshotting = "every(10)")]
pub trait BatchAgent { ... }
```

## Automatic Snapshotting (Default)

When snapshotting is enabled and the implementation has no custom `save_snapshot`/`load_snapshot`, the SDK provides JSON-based snapshotting — no custom code needed. Without a declared kind such an actor takes runtime images for its periodic snapshots and uses the JSON snapshot only for manual snapshot-based updates; declare `snapshot_kind = "application"` when periodic snapshots must hold the JSON. With `snapshot_kind = "application"`, the actor struct must implement `serde::Serialize` and `serde::de::DeserializeOwned`; otherwise the build fails. The macros generate the snapshot handlers.

```rust
use serde::{Serialize, Deserialize};
use golem_rust::{agent_definition, agent_implementation, endpoint};

#[agent_definition(serial = true, mount = "/counters/{name}", snapshotting = "every(1)", snapshot_kind = "application")]
pub trait CounterAgent {
    fn new(name: String) -> Self;

    #[endpoint(post = "/increment")]
    fn increment(&mut self) -> u32;
}

#[derive(Serialize, Deserialize)]  // This enables automatic snapshotting
struct CounterImpl {
    name: String,
    count: u32,
}

#[agent_implementation(mount = "/counters/{name}")]
impl CounterAgent for CounterImpl {
    fn new(name: String) -> Self {
        Self { name, count: 0 }
    }

    #[endpoint(post = "/increment")]
    fn increment(&mut self) -> u32 {
        self.count += 1;
        self.count
    }
    // No save_snapshot/load_snapshot needed — serde handles it automatically
}
```

## Custom Snapshotting

For custom binary formats, compatibility with non-Rust components, or migration between different state schemas, implement both `save_snapshot` and `load_snapshot` on the actor implementation:

```rust
use golem_rust::{agent_definition, agent_implementation, endpoint};

#[agent_definition(serial = true, mount = "/snapshot-counters/{name}", snapshotting = "every(1)")]
pub trait CounterWithSnapshotAgent {
    fn new(name: String) -> Self;

    #[endpoint(post = "/increment")]
    fn increment(&mut self) -> u32;
}

struct CounterImpl {
    _name: String,
    count: u32,
}

#[agent_implementation(mount = "/snapshot-counters/{name}")]
impl CounterWithSnapshotAgent for CounterImpl {
    fn new(name: String) -> Self {
        Self {
            _name: name,
            count: 0,
        }
    }

    #[endpoint(post = "/increment")]
    fn increment(&mut self) -> u32 {
        self.count += 1;
        log::info!("The new value is {}", self.count);
        self.count
    }

    async fn load_snapshot(
        bytes: Vec<u8>,
        context: golem_rust::agentic::SnapshotRestoreContext,
    ) -> Result<Self, String> {
        let arr: [u8; 4] = bytes
            .try_into()
            .map_err(|_| "Expected a 4-byte long snapshot")?;
        let mut parameters = golem_rust::agentic::DirectAgentInput::new(context.parameters)
            .map_err(|error| error.to_string())?;
        let name: String = parameters
            .take()
            .map_err(|error| error.to_string())?;
        parameters.finish().map_err(|error| error.to_string())?;

        Ok(Self {
            _name: name,
            count: u32::from_be_bytes(arr),
        })
    }

    async fn save_snapshot(&self) -> Result<Vec<u8>, String> {
        Ok(self.count.to_be_bytes().to_vec())
    }
}
```

### Rules

- **Both `save_snapshot` and `load_snapshot` must be implemented together**, or neither. The macro enforces this at compile time.
- When custom implementations are present, automatic serde-based snapshotting is bypassed.
- `save_snapshot` returns `Result<Vec<u8>, String>` — the bytes are the snapshot payload.
- `load_snapshot` is an associated restoration factory. It receives `Vec<u8>` and `SnapshotRestoreContext`, then returns a complete `Self` in `Result<Self, String>`.
- Restoration does not call `new`. Use the context's `parameters`, `agent_type`, and `agent_id` fields to reconstruct identity-dependent state. A snapshot holds no caller: to remember the actor's creator, keep `ctx.caller().original().principal_ref()` (a `PrincipalRef`) in the state you save. Actor config can be read through `Config::<T>::new().get()` while restoring.
- `parameters` is a `SchemaValueTree`. Pass it to `DirectAgentInput::new`, call `take::<T>()` once for each constructor parameter in declaration order, then call `finish()` to reject extra values and incomplete wire data. Each method returns a `WireError` on malformed input.
- Both methods are `async` — they can perform asynchronous operations during serialization/deserialization.
- Returning `Err` from `load_snapshot` rejects the incomplete instance. A manual update fails and remains on the previous component version. During automatic recovery, Golem recreates the component without the failed automatic snapshot. It then tries the previous usable automatic snapshot. After that, it uses the authoritative baseline of the last successful update or a full replay. During an automatic update, the update fails, and the actor stays on its source revision: with `UPDATE_SNAPSHOT_INCOMPATIBLE` when the update selected an automatic snapshot, else with `UPDATE_REPLAY_FAILED`. Without a pending update, when the snapshot of the last successful update does not load, the start of the actor fails.

## Method Signatures

```rust
// Save: serialize the actor's current state to bytes
async fn save_snapshot(&self) -> Result<Vec<u8>, String>

// Load: construct a complete actor from previously saved bytes and restore context
async fn load_snapshot(
    bytes: Vec<u8>,
    context: SnapshotRestoreContext,
) -> Result<Self, String>
```

## Saving Is Read-Only

For now, Golem runs `save_snapshot` in read-only mode too, for an automatic snapshot and for a manual update, and does not write anything it does to the oplog. Reading the actor's state, local computation, and other permitted reads can be used to build the snapshot. Mutating host operations and outgoing HTTP or actor RPC calls are rejected before they take effect, and the save fails: Golem keeps no automatic snapshot of that point, and a manual update fails and the actor stays on its source revision. The hooks also reject the creation of function stdin and output attachments. This is a restriction for now, not the final contract of the hooks: later versions can allow more calls in them.

## Restoration Is Read-Only

`load_snapshot` is a specially supported SDK lifecycle operation, not an actor method. Golem runs it in read-only mode and does not write anything it does to the oplog. Decoding, local computation, fresh randomness, config reads, and other permitted reads can be used to build the returned value. Mutating host operations and outgoing HTTP or actor RPC calls are rejected before they take effect.

Do not initialize an ordinary instance and mutate it after loading. Construct and return the complete restored `Self`; the SDK installs it only after the factory succeeds.

## A Restored Actor Must Behave Like the Live Actor

After `load_snapshot`, Golem replays the invocations recorded after the snapshot and compares every result with the oplog. The restored actor must give exactly the results that the live actor gave, for every later method result and host call. When a result differs, the replay diverges with `Unexpected oplog entry at <index>: expected …, got …`, and the error names the oplog index of the snapshot that the failing replay started from, if any, and the oplog indexes of the snapshots that recovery rejected before it. After an automatic snapshot, Golem rejects the snapshot and tries an older restore point. But once the actor has run live from a faulty restore, for example after a restart right after a snapshot, no older restore point reproduces the results it recorded, and the actor fails with a `Recovery` error, possibly long after the snapshot was taken.

So `load_snapshot` must rebuild every value that a later result depends on in the same way as the live code keeps it. This also applies to the automatic serde snapshotting when fields use `#[serde(skip)]` or a custom deserializer. Common mistakes:

- **Derived or cached values computed differently on load.** Live code keeps `approx_bytes += row.len()` for each write, but `load_snapshot` sets `approx_bytes = bytes.len()`. Recompute the value from the restored data with the live formula, or save it.
- **Fields that `save_snapshot` leaves out**, so that `load_snapshot` resets them.
- **Approximate counters or statistics** that `load_snapshot` resets or estimates.
- **Order-dependent results**: a `HashMap` or `HashSet` whose iteration order differs after the rebuild, or a sort without a total order. Use `BTreeMap`/`BTreeSet` or sort by a complete key when the order reaches a result.

Test restoration by behavior. Keep the encoding and decoding in plain functions over the state, apply the same operations to a live state and to the state decoded from its encoding, and compare the results of every method that reads state:

```rust
#[test]
fn restored_state_behaves_like_live_state() {
    let mut live = State::default();
    live.add("a");
    let mut restored = State::decode(&live.encode()).unwrap();
    assert_eq!(restored.add("bb"), live.add("bb"));
}
```

Comparing `save(load(save(x)))` with `save(x)` is not enough: it does not find a value that `save_snapshot` leaves out.

## Actor Files

A snapshot holds only the actor's in-memory state: the serde form of the actor, or the bytes that `save_snapshot` returns. It does not hold the files that the actor wrote.

- On an executor with filesystem snapshots, Golem captures the actor's files at the same point as the snapshot and restores them before `load_snapshot` runs, so `load_snapshot` can read them. The snapshot and the files form one restore point.
- Do not write files in `save_snapshot` or `load_snapshot`, and do not copy file contents into the snapshot to keep them. Golem does not run `save_snapshot` again in a replay, and both run in read-only mode.
- On an executor without filesystem snapshots, Golem takes a snapshot only while the actor's files are its initial files. After the actor changes its files, Golem takes no automatic snapshot: a start uses an older restore point or replays the full oplog, which writes the files again without data loss. A snapshot-based manual update fails with `UPDATE_NEEDS_FILESYSTEM_SNAPSHOTS`.

The native macOS local server enables filesystem snapshots by default. Standalone executors and other local-server platforms disable them by default. Set `filesystem_snapshots.enabled = true` to enable them there. See [Actor files and snapshots](https://learn.golem.cloud/next/develop/snapshotting#actor-files-and-snapshots).

## Best Practices

1. **Prefer automatic (serde) snapshotting** unless you need a compact binary format or cross-version migration logic.
2. **Keep snapshots small** — large snapshots impact recovery and update time.
3. **Version your snapshot format** — include a version byte or tag so `load_snapshot` can handle snapshots from older versions.
4. **Test round-trips by behavior** — verify that the state that `load_snapshot` returns, without calling `new`, gives the same method results as the live state. See [A Restored Actor Must Behave Like the Live Actor](#a-restored-actor-must-behave-like-the-live-actor).
5. **Handle migration** — when the state schema changes between versions, `load_snapshot` in the new version should be able to parse snapshots from the old version.

## Project Template

A ready-made project with snapshotting can be created using:

```shell
golem new --yes --template rust/snapshotting my-project
```
