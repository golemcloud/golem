import { defineAgent, method } from '@golemcloud/effect-golem';
import { Effect, Queue, Schema } from 'effect';
import { invocationId } from 'golem:agent/invocation-context@2.0.0';

const Probe = defineAgent({
  name: 'EffectIdleProbe',
  id: { name: Schema.String },
  serial: true,
  methods: {
    park: method({ input: {}, success: Schema.String }),
    release: method({ input: {}, success: Schema.String }),
    completed: method({ input: {}, success: Schema.Boolean }),
    observations: method({ input: {}, success: Schema.Array(Schema.String) }),
  },
});

Probe.implement({
  init: () => Effect.gen(function* () {
    return {
      queue: yield* Queue.unbounded<void>(), completed: 0, observations: [] as string[],
    };
  }),
  methods: (state) => ({
    park: () => Effect.gen(function* () {
      const owner = invocationId()!.id;
      const identity = `${owner.highBits}:${owner.lowBits}`;
      state.observations.push(identity);
      yield* Queue.take(state.queue).pipe(
        Effect.andThen(Effect.sync(() => {
          const after = invocationId()!.id;
          state.observations.push(`${after.highBits}:${after.lowBits}`);
          state.completed += 1;
        })),
        Effect.forkDetach,
      );
      return identity;
    }),
    release: () => Effect.gen(function* () {
      const owner = invocationId()!.id;
      yield* Queue.offer(state.queue, undefined);
      return `${owner.highBits}:${owner.lowBits}`;
    }),
    completed: () => Effect.sync(() => state.completed === 1),
    observations: () => Effect.sync(() => state.observations),
  }),
});
