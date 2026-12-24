import { defineAgent, method, Snapshot } from "@golemcloud/effect-golem";
import { Effect, Schema } from "effect";

// The calls in this instance. A runtime image holds them with the rest of the memory, so a
// restore from an image does not reset them.
let constructorCalls = 0;
let loadCalls = 0;

type State = { value: number };

// A counter that leaves the snapshot policy to the server. Its custom hooks would select
// application snapshots, so it declares the runtime image kind.
defineAgent({
  name: "EffectImageProbe",
  id: { name: Schema.String },
  methods: {
    increment: method({ input: {}, success: Schema.Number }),
    status: method({ input: {}, success: Schema.String }),
  },
  snapshotting: Snapshot.define({
    schema: Schema.Struct({ value: Schema.Number }),
    policy: Snapshot.policy.default,
    kind: "runtime-image",
  }),
}).implement<State>({
  init: () =>
    Effect.sync(() => {
      constructorCalls++;
      return { value: 0 };
    }),
  methods: (s: State) => ({
    increment: () => Effect.sync(() => ++s.value),
    status: () =>
      Effect.sync(() =>
        JSON.stringify({
          value: s.value,
          constructorCallsNow: constructorCalls,
          loadCallsNow: loadCalls,
        }),
      ),
  }),
  snapshot: {
    save: (s) => Effect.succeed({ value: s.value }),
    restore: (saved) =>
      Effect.sync(() => {
        loadCalls++;
        return { value: saved.value };
      }),
  },
});
