import { Effect, Schema } from "effect"
import { defineAgent, method, Snapshot } from "@golemcloud/effect-golem"

const value = [3, 5, 7].reduce((sum, item) => sum * 2 + item, 0)
let saves = 0

defineAgent({
  name: "JsGuestSmoke",
  description: `Effect initialized value: ${value}, clock: ${Date.now()}`,
  id: {},
  snapshotting: Snapshot.custom({ policy: Snapshot.policy.default }),
  methods: { get: method({ input: {}, success: Schema.Number }) },
}).implement({
  init: () => Effect.succeed({}),
  methods: () => ({ get: () => Effect.succeed(value) }),
  snapshot: {
    save: () =>
      Effect.gen(function* () {
        saves++
        if (saves === 1) return yield* Effect.fail("save string rejection")
        if (saves === 2) return yield* Effect.fail(new Error("save Error rejection"))
        if (saves === 3) return yield* Effect.die(new Error("save defect"))
        return new Uint8Array([17, 43])
      }),
    restore: () => Effect.succeed({}),
  },
})
