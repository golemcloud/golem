---
name: golem-custom-snapshot-ts
description: "Enabling snapshot-based recovery and implementing custom snapshot save/load functions for TypeScript actors (agents). Use when adding manual update support, custom state serialization, or — equally importantly — when a long-running actor's oplog is growing large and recovery/replay is becoming slow (heartbeats, polling loops, recurring tasks, frequent state changes). Snapshotting compacts the oplog and lets recovery start from the latest snapshot instead of replaying full history."
---

# Custom Snapshots in TypeScript

Golem actors can opt into snapshotting to support manual (snapshot-based) updates and snapshot-based recovery. In the TypeScript SDK this is configured declaratively with the `snapshotting` option on `defineAgent(...)`, and — when you need full control over the bytes — with a `snapshot: { save, load }` block on `.implement(...)`.

## When to Use Snapshotting

Snapshotting solves two distinct problems:

1. **Manual / snapshot-based component updates** — required when updating actors between incompatible component versions.
2. **Fast recovery and reduced replay work** — for long-running actors whose oplog grows over time (heartbeats, polling loops, recurring tasks, actors with frequent state changes). Without snapshotting, every recovery replays the full oplog from the beginning, which becomes increasingly expensive. With periodic snapshotting, recovery starts from the latest snapshot and replays only the entries after it.

> **You cannot opt out of oplog writes for a durable actor.** Snapshots reduce recovery replay work; they do not reduce oplog writes or stored oplog volume. Do *not* try to skip persistence.

## Enabling Snapshotting

Set the `snapshotting` option on `defineAgent(...)`. Without it, snapshotting is disabled:

```typescript
import { z } from 'zod';
import { defineAgent, method, http } from '@golemcloud/golem-ts-sdk';

export const CounterAgent = defineAgent({
    name: 'CounterAgent',
    id: { name: z.string() },
    http: http.mount('/counters/{name}'),
    // Typed state schema + a policy for WHEN to snapshot.
    snapshotting: { state: z.object({ count: z.number() }), policy: { everyNInvocations: 1 } },
    methods: {
        increment: method({ input: {}, returns: z.number(), http: http.post('/increment') }),
    },
});
```

### Snapshotting Policies

The policy controls **when** a snapshot is taken. It can be given directly (`snapshotting: 'default'`) or inside `{ policy, state }`:

| Policy | Example | Description |
|------|---------|-------------|
| `'disabled'` | (default when omitted) | No snapshotting |
| `'default'` | `snapshotting: 'default'` | Enable snapshot support with the server's default policy. **The server default may be `disabled`**, so use `{ everyNInvocations }` or `{ periodicSeconds }` to guarantee snapshotting is active. |
| `{ everyNInvocations: number }` | `{ everyNInvocations: 1 }` | Snapshot every N successful invocations (use `1` for every invocation) |
| `{ periodicSeconds: number }` | `{ periodicSeconds: 30 }` | Snapshot at most once per N-second interval |

Snapshots are for durable actors only. An ephemeral actor takes no snapshots, and the SDK refuses an ephemeral actor definition whose `snapshotting` value is not disabled, with an error that names the actor.

### Snapshot Kind

`kind` chooses what a periodic snapshot holds: `'application'` (the state that the typed state schema or `snapshot.save` produces) or `'runtime-image'`. Without it, an implementation with a `snapshot` block and the `multipart` form take `'application'`, and a bare policy or a `state` schema without hooks takes `'runtime-image'`. **Runtime images are the default.** A snapshot-assisted automatic update needs application snapshots: with runtime images, it replays the full oplog into the new revision. Set it in the object form, next to `policy`, `state` or `multipart`; a kind alone, a kind inside a policy object such as `{ periodicSeconds: 30, kind }`, or a kind with a `'disabled'` policy is a definition error. The `multipart` form needs both hooks, also with `'runtime-image'`.

```typescript
snapshotting: { policy: { periodicSeconds: 30 }, kind: 'runtime-image' },
```

With `runtime-image`, a periodic snapshot is an image of the agent's WebAssembly state, so periodic snapshots call no save or load hook and the agent needs none for them. **The kind chooses only what periodic snapshots hold.** A manual snapshot-based update uses the save and load that the agent has, generated or custom, whatever its kind, because an image restores only into the component revision that took it. With `kind: 'runtime-image'` and no state schema, `implement(...)` needs no `snapshot: { save, load }` block. A `snapshot` block, a `state` schema or the `multipart` hooks still serve manual snapshot-based updates, so to take images and keep custom hooks for updates, add `kind: 'runtime-image'` next to the `snapshot` block. Without save and load support, the save returns an error that says the agent type has no snapshot hooks, so a manual snapshot-based update of the agent fails.

## Typed State Snapshotting (recommended)

Give `snapshotting` a `state` schema that describes every ordinary field needed to restore the complete state. Saving rejects undeclared ordinary fields rather than silently dropping them; SDK helpers and configuration are attached separately and are not part of the snapshot. On recovery the executor restores the validated state from the last snapshot and replays the oplog tail. This is the declarative replacement for a custom `snapshot.save`/`snapshot.load` pair.

```typescript
export const CounterAgentImpl = CounterAgent.implement({
    // Every ordinary state field returned here must be declared by the schema.
    init: () => ({ count: 0 }),
    methods: {
        increment() {
            this.count += 1;
            return this.count;
        },
    },
});
```

A typed `state` schema without a `snapshot` block takes runtime images unless it declares `kind: 'application'`; declare it when the periodic snapshots must hold the schema's JSON, for example `snapshotting: { state, policy: { everyNInvocations: 1 }, kind: 'application' }`. A bare enabled policy without a `state` schema (e.g. `snapshotting: 'default'` or `snapshotting: { everyNInvocations: 5 }`) and without a `snapshot` block takes runtime images and needs no hooks. With `kind: 'application'`, it requires a custom `snapshot: { save, load }` implementation. A `snapshot: { load }` block without `save` is valid only next to a `state` schema, and a `save` without `load` is invalid. Automatic loading is generated only when a `state` schema provides a JSON-deserializable state contract.

### Evolving the State Schema

During a manual update, the source revision saves a snapshot, and the target revision validates the saved JSON against its own `state` schema. The SDK uses the schema's decoded value as the restored state. It does not call `init`, so a default supplied only by `init` does not fill a missing snapshot field.

With Zod, give new fields a `.default(...)` value or make them `.optional()`:

```typescript
snapshotting: {
    state: z.object({
        count: z.number(),
        label: z.string().default(''),
        lastUpdated: z.number().optional(),
    }),
    policy: { everyNInvocations: 1 },
}
```

This schema can load an earlier snapshot containing only `count`. The restored `label` is `''`; `lastUpdated` may be absent, so methods must handle that case. A new required field without a decoding default makes loading fail when the saved JSON does not contain it.

For a rename or type change, accept the earlier representation and convert it to the complete target state. Use custom `save` and `load` functions when the schema cannot do this. A version marker can help `load` select the conversion, but it does not convert the state by itself. Test loading a snapshot saved by the source revision, not just a save/load round-trip in the target revision.

If schema validation fails during a manual update, the update fails and the actor stays on its source revision. Run `golem actor get <AGENT_ID>` and inspect the update history. It shows `Failed update to ...` with details containing `Manual update failed to load snapshot: ...` and the loader error. A typed schema mismatch includes `snapshot state does not match its declared schema`. Fix the schema or loader in a new revision, deploy it, and request the update again.

The same decoding rule applies when an automatic update uses a snapshot from the source revision. A decoding failure during a snapshot-assisted automatic update has `UPDATE_SNAPSHOT_INCOMPATIBLE`.

### SQLite Databases

Typed state snapshotting handles each top-level `DatabaseSync` field of the actor (from `node:sqlite`). Do not declare these fields in the `state` schema.

- **In-memory database** (`new DatabaseSync(':memory:')`) or **temporary database** (`new DatabaseSync('')`): the snapshot holds the contents of the database. The snapshot then uses the `multipart/mixed` format.
- **File-backed database** (`new DatabaseSync('/app.db')`): the snapshot holds only the location of the file. The executor's filesystem snapshot restores the file before the load. The load then opens the database again at that location.
- A database with an open transaction makes the save fail. This also applies to a file-backed database. Commit or roll back before the invocation ends.
- A closed `DatabaseSync` in a field makes the save fail. Remove the field, or set it to an open database, before the invocation ends.
- A save that fails has these effects. For an automatic snapshot, Golem writes no snapshot record and restarts the actor, which replays its oplog. Each failed save costs a restart and a replay. For a manual update, the update fails, and the actor stays on its current revision.

The load reads each file-backed database to fill SQLite's page cache:

- The load always reads the schema of the database.
- When all pages of the database fit in the page cache, the load also reads every page. With the default cache size, the limit is 488 pages of 4 KiB, just under 2 MB. This read costs time and memory up to that size.
- When the database is larger or empty, the load reads only the schema.

```typescript
import { DatabaseSync } from 'node:sqlite';

export const NotesAgentImpl = NotesAgent.implement({
    init: () => {
        const cache = new DatabaseSync(':memory:'); // contents go into the snapshot
        const notes = new DatabaseSync('/notes.db'); // restored by the filesystem snapshot
        notes.exec('CREATE TABLE IF NOT EXISTS notes (id INTEGER PRIMARY KEY, text TEXT)');
        return { count: 0, cache, notes };
    },
    methods: { /* ... */ },
});
```

> **Filesystem snapshots restore the file.** A typed snapshot with a file-backed database relies on the executor's filesystem snapshots to restore the database file. The native macOS local server enables filesystem snapshots by default. Standalone executors and other local-server platforms disable them by default. Set `filesystem_snapshots.enabled = true` to enable them there. On an executor without them, the database file makes the actor's files differ from its initial files. The executor then takes no automatic snapshot of the actor, so the actor recovers by a replay without data loss, and a snapshot-based manual update of the actor fails. The load fails when the database file is missing at its recorded location.

Limits:

- The snapshot holds only the main database of a connection. It does not hold databases added with `ATTACH`, or tables in the `temp` schema.
- The load opens a database again with the default options of `node:sqlite`, for example `readOnly: false` and `timeout: 0`. To use other options, open the database in a custom `load`. When `load` returns a `DatabaseSync` in a field, the SDK keeps that database. It does not open another database for that field.
- A `DatabaseSync` inside a nested object makes the save fail. A `StatementSync`, `Session` or `SQLTagStore` field also makes the save fail. Keep them out of the state, or use custom `save` and `load` functions.
- The field name of an in-memory database must not contain a double quote, a carriage return, a line feed or a lone UTF-16 surrogate. Such a name makes the save fail. The field name of a file-backed database has no such limit.
- A start from an automatic snapshot can fall back to the previous usable automatic snapshot or a full replay. This can occur when the restored connection and the live connection hold different pages in their page caches. A database that is larger than the page cache can cause this. A database whose pages the actor did not all read can also cause it.
- A reopened connection does not keep connection state. This state includes functions from `db.function()` and `db.aggregate()`, an authorizer, and per-connection PRAGMAs. An actor that needs this state sets it again in a custom `load`.

## Custom Snapshotting

For state the default JSON path can't represent (a compact binary format, cross-version migration logic), supply a `snapshot: { save, load }` block on `.implement(...)`. `save()` runs on the live actor state and returns raw snapshot bytes. `load(bytes, context)` is a separate restoration factory: it has no `this`, does not call `init`, and must return a complete fresh state object.

```typescript
import { z } from 'zod';
import { defineAgent, method, http } from '@golemcloud/golem-ts-sdk';

export const CounterWithSnapshot = defineAgent({
    name: 'CounterWithSnapshot',
    id: { name: z.string() },
    http: http.mount('/snapshot-counters/{name}'),
    snapshotting: { everyNInvocations: 1 },
    methods: {
        increment: method({
            input: {},
            returns: z.number(),
            promptHint: 'Increase the count by one',
            description: 'Increases the count by one and returns the new value',
            http: http.post('/increment'),
        }),
    },
});

export const CounterWithSnapshotImpl = CounterWithSnapshot.implement({
    init: () => ({ value: 0 }),
    methods: {
        increment() {
            this.value += 1;
            return this.value;
        },
    },
    snapshot: {
        save() {
            const snapshot = new Uint8Array(4);
            new DataView(snapshot.buffer).setUint32(0, this.value);
            return snapshot;
        },
        load(bytes, _context) {
            const value = new DataView(
                bytes.buffer,
                bytes.byteOffset,
                bytes.byteLength,
            ).getUint32(0);
            return { value };
        },
    },
});
```

### Signatures

```typescript
// save: serialize the actor's state into raw snapshot bytes.
save(): Uint8Array | Promise<Uint8Array>

// load: construct complete state from snapshot bytes and restore context.
load(bytes: Uint8Array, context: SnapshotRestoreContext): State | Promise<State>
```

A custom `snapshot` block can override the default serialization. The restore context provides the constructor input (`id`), the actor ID (`agentId`) and a fresh config view. A snapshot holds no caller: if the actor must remember its creator, keep `ctx.caller.original.ref` (a `PrincipalRef`) in its state in `init`. The restore context also has a `caller`, but during a restore it is the actor itself.

The SDK warms SQLite connections it opens during restore. It does not warm connections returned by a custom `load` unless you set `warmDatabases: true` in the same `snapshot` block as the byte-based `load` hook. Warm-up reads the SQLite catalog and, for file-backed databases, reads all pages when they fit in the page cache. The connection's authorizer must allow these operations. Explicit multipart loaders manage their connections themselves.

Consider opting in when the oplog tail expects a warm cache: a cold connection can make different filesystem calls during replay, causing recovery to fall back to an older snapshot or full replay.

## Saving Is Read-Only

For now, Golem runs `save` in read-only mode too, for an automatic snapshot and for a manual update, and does not write anything it does to the oplog. Reading the actor's state, local computation, and other permitted reads can be used to build the snapshot. Mutating host operations and outgoing HTTP or actor RPC calls are rejected before they take effect, and the save fails: Golem keeps no automatic snapshot of that point, and a manual update fails and the actor stays on its source revision. The hooks also reject the creation of function stdin and output attachments. This is a restriction for now, not the final contract of the hooks: later versions can allow more calls in them.

## Restoration Is Read-Only

Snapshot loading is a specially supported SDK lifecycle operation, not an actor method. Golem runs `load` in read-only mode and does not write anything it does to the oplog. Decoding, local computation, fresh randomness, config reads, and other permitted reads can be used to build the returned state. Mutating host operations and outgoing HTTP or actor RPC calls are rejected before they take effect.

The SDK installs the returned state only after `load` succeeds. If it throws or rejects, partial state is discarded. A manual update remains on the previous component version. During automatic recovery, Golem recreates the component without the failed automatic snapshot. It then tries the previous usable automatic snapshot. After that, it uses the authoritative baseline of the last successful update or a full replay. During an automatic update, the update fails, and the actor stays on its source revision: with `UPDATE_SNAPSHOT_INCOMPATIBLE` when the update selected an automatic snapshot, else with `UPDATE_REPLAY_FAILED`. Without a pending update, when the snapshot of the last successful update does not load, the start of the actor fails.

## A Restored Actor Must Behave Like the Live Actor

After `load`, Golem replays the invocations recorded after the snapshot and compares every result with the oplog. The restored state must give exactly the results that the live state gave, for every later method result and host call. When a result differs, the replay diverges with `Unexpected oplog entry at <index>: expected …, got …`, and the error names the oplog index of the snapshot that the failing replay started from, if any, and the oplog indexes of the snapshots that recovery rejected before it. After an automatic snapshot, Golem rejects the snapshot and tries an older restore point. But once the actor has run live from a faulty restore, for example after a restart right after a snapshot, no older restore point reproduces the results it recorded, and the actor fails with a `Recovery` error, possibly long after the snapshot was taken.

So `load` must rebuild every value that a later result depends on in the same way as the live code keeps it. Common mistakes:

- **Derived or cached values computed differently on load.** Live code keeps `approxBytes += JSON.stringify(row).length` for each write, but `load` sets `approxBytes = bytes.length`. Recompute the value from the restored data with the live formula, or save it.
- **Fields that a custom `save` leaves out**, so that `load` resets them. Typed `state` snapshotting refuses undeclared fields; a custom `save`/`load` pair does not check this.
- **Approximate counters or statistics** that `load` resets or estimates.
- **Order-dependent results**: a `Map` or `Set` that `load` fills in another insertion order, or a sort without a total order.

Test restoration by behavior. Keep `save` and `load` as plain functions over the state, apply the same operations to a live state and to `load(save(state))`, and compare the results of every method that reads state:

```typescript
const live = { items: ['a', 'bb'], approx: 3 };
const restored = loadState(saveState(live));
expect(add(restored, 'ccc')).toBe(add(live, 'ccc'));
```

Comparing `save(load(save(x)))` with `save(x)` is not enough: it does not find a value that `save` leaves out.

## Actor Files

A snapshot holds only the actor's in-memory state: the typed `state` with the contents of in-memory databases, or the bytes that a custom `save` returns. It does not hold the files that the actor wrote.

- On an executor with filesystem snapshots, Golem captures the actor's files at the same point as the snapshot and restores them before `load` runs, so `load` can read them. The snapshot and the files form one restore point.
- Do not write files in `save` or `load`, and do not copy file contents into the snapshot to keep them. Golem does not run `save` again in a replay, and both run in read-only mode.
- On an executor without filesystem snapshots, Golem takes a snapshot only while the actor's files are its initial files. After the actor changes its files, Golem takes no automatic snapshot: a start uses an older restore point or replays the full oplog, which writes the files again without data loss. A snapshot-based manual update fails with `UPDATE_NEEDS_FILESYSTEM_SNAPSHOTS`.

The native macOS local server enables filesystem snapshots by default. Standalone executors and other local-server platforms disable them by default. Set `filesystem_snapshots.enabled = true` to enable them there. See [Actor files and snapshots](https://learn.golem.cloud/next/develop/snapshotting#actor-files-and-snapshots).

## Best Practices

1. **Prefer the typed `state` schema** unless you need a compact binary format or cross-version migration logic.
2. **Keep snapshots small** — large snapshots impact recovery and update time.
3. **Version your snapshot format** — include a version byte or marker so `load` can handle snapshots from older versions.
4. **Test round-trips by behavior** — verify that the state that `load` returns, without calling `init`, gives the same method results as the live state. See [A Restored Actor Must Behave Like the Live Actor](#a-restored-actor-must-behave-like-the-live-actor).
5. **Handle migration** — when the state schema changes between versions, `load` in the new version should be able to parse snapshots from the old version.
6. **Define both or neither** — always provide `save` and `load` together to keep serialization consistent.

## Project Template

A ready-made project with snapshotting can be created using:

```shell
golem new --yes --template ts/snapshotting my-project
```
