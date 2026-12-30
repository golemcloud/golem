import { Effect, Schema } from "effect"
import { Agent, Snapshot } from "@golemcloud/effect-golem"

declare const context: Snapshot.SnapshotRestorationContext<{ key: string }>
const oldContext: Snapshot.SnapshotRestorationContext<{ key: string }> = {
  id: { key: "example" },
  agentId: context.agentId,
  config: {},
}
const strategy: Snapshot.Strategy<number, number, never, { key: string }> = {
  save: Effect.succeed,
  restore: (saved) => Effect.succeed(saved),
}
const restored = strategy.restore(1, oldContext)
const strategyRestored = Snapshot.strategy(strategy).restore(1, oldContext)
// @ts-expect-error Caller-created contexts do not guarantee SDK-produced aliases.
const view: Snapshot.SnapshotRestorationContextView<{ key: string }> = oldContext

const definition = Agent.defineAgent({
  name: "SnapshotContextTypes",
  id: { key: Schema.String },
  methods: {},
  snapshotting: Snapshot.define({ schema: Schema.Number, policy: Snapshot.policy.default }),
})
definition.implement({
  init: () => Effect.succeed(0),
  methods: () => ({}),
  snapshot: strategy,
})
definition.implement({
  init: () => Effect.succeed(0),
  methods: () => ({}),
  snapshot: {
    save: Effect.succeed,
    restore(saved, restored) {
      const view: Snapshot.SnapshotRestorationContextView<{ key: string }> = restored
      const identity: typeof restored.agentId = restored.actorId
      // @ts-expect-error The callback alias must retain its identity type.
      const invalid: number = restored.actorId
      void [view, identity, invalid]
      return Effect.succeed(saved)
    },
  },
})

void [view, restored, strategyRestored]
