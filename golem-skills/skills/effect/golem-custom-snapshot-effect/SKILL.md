---
name: golem-custom-snapshot-effect
description: "Enabling schema-driven snapshots and snapshot-based recovery for Effect Golem actors (agents). Use when adding manual update support, evolving persisted state schemas, or reducing recovery time for long-running durable actors whose oplogs grow through recurring work or frequent state changes."
---

# Snapshot-Based Recovery in Effect

Effect Golem actors use `Snapshot.define(...)` to persist schema-validated state for manual
(snapshot-based) component updates and faster durable recovery. Prefer this schema-driven path over
custom byte or JSON serialization.

## When to Use Snapshots

Snapshots solve two related problems:

1. **Manual component updates** — carry durable state across revisions whose API changes are not
   compatible with automatic oplog replay.
2. **Faster recovery and reduced replay work** — restore a long-running actor from a recent
   snapshot, then replay only newer oplog entries.

Durable actors always write the oplog. Snapshots reduce recovery replay work; they do not reduce
oplog writes or stored oplog volume. Do not make persistence calls non-durable to avoid oplog growth.

## Add Schema-Driven Snapshot State

Declare the complete persisted state with Effect Schema, place the snapshot definition on the
actor, and select `Snapshot.ref<Saved>()` for matching `Ref` state inside `.implement({ ... })`:

```typescript
import { Effect, Ref, Schema } from "effect";
import { defineAgent, method, Snapshot } from "@golemcloud/effect-golem";

const CounterState = Schema.Struct({
  count: Schema.Number,
});

export const CounterAgent = defineAgent({
  name: "CounterAgent",
  mode: "durable",
  id: {
    name: Schema.String,
  },
  snapshotting: Snapshot.define({
    schema: CounterState,
    policy: Snapshot.policy.everyN(1),
  }),
  methods: {
    increment: method({
      input: {},
      success: Schema.Number,
    }),
  },
}).implement({
  init: () => Ref.make({ count: 0 }),
  methods: (state) => ({
      increment: () =>
        Ref.updateAndGet(state, ({ count }) => ({ count: count + 1 })).pipe(
          Effect.map(({ count }) => count),
        ),
  }),
  snapshot: Snapshot.ref<{ count: number }>(),
});
```

If this implementation is in `src/counter-agent.ts`, register it from the component entry point:

```typescript
// src/main.ts
import "./counter-agent.js";
```

The emitted `.js` suffix is required by the generated ESM/NodeNext project layout.

### Snapshot Policies

`Snapshot.define` requires a policy:

| Policy                                   | Meaning                                                                    |
| ---------------------------------------- | -------------------------------------------------------------------------- |
| `Snapshot.policy.default`                | Use the host's default cadence                                             |
| `Snapshot.policy.manual`                 | Alias of `default`; useful when snapshots are primarily for manual updates |
| `Snapshot.policy.everyN(10)`             | Snapshot after every 10 successful invocations                             |
| `Snapshot.policy.periodic("30 seconds")` | Snapshot at most once per interval                                         |

The server default is disabled, so use `everyN(...)` or `periodic(...)` when periodic snapshots
must actually occur. `everyN` accepts an integer from 1 through 65,535. Use `everyN(1)` when a
recovery scenario must produce a snapshot after every successful invocation.

### Snapshot Kind

`kind` chooses what a periodic snapshot holds: `"application"` (the state that the strategy saves) or `"runtime-image"`. Without it, `Snapshot.custom` and `Snapshot.multipart` take `"application"`, because their strategies are custom code, and so does `Snapshot.define` when the implementation's `snapshot` strategy has a handwritten `save` or `restore`. `Snapshot.define` with schema-shaped state or `Snapshot.ref()` takes `"runtime-image"`, because its schema derives the snapshot. **Runtime images are the default.** A snapshot-assisted automatic update needs application snapshots: with runtime images, it replays the full oplog into the new revision. Pass `kind` to `Snapshot.define`, `Snapshot.custom` or `Snapshot.multipart`, or use `Snapshot.runtimeImage` for an actor with no snapshot strategy:

```ts
snapshotting: Snapshot.runtimeImage({ policy: Snapshot.policy.periodic("30 seconds") }),
```

With `runtime-image`, a periodic snapshot is an image of the agent's WebAssembly state, so periodic snapshots call no save or load hook and the agent needs none for them. **The kind chooses only what periodic snapshots hold.** A manual snapshot-based update uses the save and load that the agent has, generated or custom, whatever its kind, because an image restores only into the component revision that took it. To take images and keep custom hooks for updates, pass `kind: "runtime-image"` to `Snapshot.custom(...)` or `Snapshot.multipart(...)`; `Snapshot.define({ schema, policy, kind: "runtime-image" })` keeps the schema JSON for updates. An agent defined with `Snapshot.runtimeImage` has no strategy, so its save returns an error that says the agent type has no snapshot hooks, and a manual snapshot-based update of the agent fails.

### State Rules

- Use `Snapshot.ref<Saved>()` when state is a `Ref<Saved>` matching the snapshot schema.
- Treat the returned `Ref` as the source of truth. Read with `Ref.get` and update immutably with
  `Ref.set`, `Ref.update`, `Ref.modify`, or `Ref.updateAndGet`.
- Keep all persisted values compatible with the declared schema. Do not put functions, services,
  or JavaScript `Map` instances in snapshot state.
- Automatic snapshot state is private JSON rather than public WIT. JSON-representable schemas such
  as `Schema.Record(Schema.String, ValueSchema)`, including nested arrays and optional fields, are
  supported even though open-ended records cannot be constructor or method schemas.
- Restoration receives the constructor parameters from the host, as initialization does; include
  them in snapshot state only if the methods also need them as mutable persisted data.
- Preserve the snapshot definition and implementation snapshot strategy when changing methods in a
  later component revision.

## How Recovery Works

For `Snapshot.define`, the SDK owns save and load:

1. On save, it reads the bound `Ref`, encodes the value through the declared Effect Schema, and
   writes a JSON snapshot envelope.
2. On restore, it decodes the persisted value through the **new revision's schema**.
3. It restores the state through the implementation's snapshot strategy before constructing
   handlers.

This decoder boundary is how Effect actors evolve snapshot state. There is no
`Snapshot.migrate`, `migrations`, or `version` option in `@golemcloud/effect-golem`.

For now, Golem runs the save and the load in read-only mode, for an automatic snapshot and for
a manual update, and does not write anything they do to the oplog. Mutating host operations,
outgoing HTTP or actor RPC calls, and the creation of function stdin and output attachments in a
`Snapshot.custom` save or load are rejected before they take effect. A rejected save keeps no
automatic snapshot of that point, and a manual update fails and the actor stays on its source
revision. This is a restriction for now, not the final contract of the hooks: later versions
can allow more calls in them.

## Actor Files

A snapshot holds only the actor's in-memory state: the value of the snapshot `Ref`, encoded
through the schema of `Snapshot.define`, or the bytes that a `Snapshot.custom` save returns. It
does not hold the files that the actor wrote.

- On an executor with filesystem snapshots, Golem captures the actor's files at the same point as
  the snapshot and restores them before the snapshot loads, so the restore can read them. The
  snapshot and the files form one restore point.
- Do not write files in a `Snapshot.custom` save or load, and do not copy file contents into the
  snapshot state to keep them. Golem does not run the save again in a replay, and the save and the
  load run in read-only mode.
- On an executor without filesystem snapshots, Golem takes a snapshot only while the actor's files
  are its initial files. After the actor changes its files, Golem takes no automatic snapshot: a
  start uses an older restore point or replays the full oplog, which writes the files again
  without data loss. A snapshot-based manual update fails with `UPDATE_NEEDS_FILESYSTEM_SNAPSHOTS`.

The native macOS local server enables filesystem snapshots by default. Standalone executors and
other local-server platforms disable them by default. Set `filesystem_snapshots.enabled = true`
to enable them there. See
[Actor files and snapshots](https://learn.golem.cloud/next/develop/snapshotting#actor-files-and-snapshots).

## Evolve the State Schema

Version the user state when incompatible schema changes are likely. A new revision should accept
every historical encoded shape that can still be restored, transform it to one current in-memory
shape, and encode only the current shape.

For example, revision 1 persisted this state:

```typescript
const SnapshotV1 = Schema.Struct({
  version: Schema.Literal(1),
  count: Schema.Number,
});
```

Revision 2 adds `label`. Use Effect v4's `Schema.decodeTo` and
`SchemaTransformation.transform` to migrate V1 while keeping V2 unchanged:

```typescript
import { Schema, SchemaTransformation } from "effect";

const SnapshotV1 = Schema.Struct({
  version: Schema.Literal(1),
  count: Schema.Number,
});

const SnapshotV2 = Schema.Struct({
  version: Schema.Literal(2),
  count: Schema.Number,
  label: Schema.String,
});

const CurrentCounterState = Schema.Union([SnapshotV1, SnapshotV2]).pipe(
  Schema.decodeTo(
    SnapshotV2,
    SchemaTransformation.transform({
      decode: (snapshot) =>
        snapshot.version === 1
          ? {
              version: 2 as const,
              count: snapshot.count,
              label: "default",
            }
          : snapshot,
      encode: (snapshot) => snapshot,
    }),
  ),
);
```

Use the evolved schema and current initial state in the new revision:

```typescript
snapshotting: Snapshot.define({
  schema: CurrentCounterState,
  policy: Snapshot.policy.everyN(10),
}),

// Inside .implement({ ... }):
init: () => Ref.make({ version: 2, count: 0, label: "default" }),
snapshot: Snapshot.ref<typeof SnapshotV2.Type>(),
```

`CurrentCounterState` decodes either persisted V1 or V2 into V2. Its encoder receives only V2 and
emits V2 for future snapshots. Keep old union members and decode cases for as long as an actor may
still restore a snapshot written by those revisions.

For an existing unversioned snapshot, use its exact old struct as the historical union member;
adding a version field later does not make old snapshots contain that field.

## Avoid the Manual-Byte Path

`Snapshot.custom(...)` exists for genuinely user-managed binary formats, but it is not needed for
ordinary state persistence or schema evolution. Do not add `JSON.stringify`, `JSON.parse`,
`Uint8Array`, `DataView`, or invented save/load methods when `Snapshot.define` can describe and
migrate the state.

## Update Checklist

1. Keep the actor `mode` durable. An ephemeral actor takes no snapshots, and the SDK refuses an ephemeral actor that declares `snapshotting`, with an error that names the actor.
2. Declare all persisted state in the schema passed to `Snapshot.define`.
3. Select an explicit policy appropriate to recovery frequency.
4. Select `Snapshot.ref<Saved>()` and route all state reads and writes through its `Ref`.
5. Before deploying a schema change, make the new schema decode every supported old shape.
6. Preserve the actor name and actor id field contract unless the update intentionally
   changes identity.
7. Build with `golem build`; do not edit generated files under `golem-temp/`.
