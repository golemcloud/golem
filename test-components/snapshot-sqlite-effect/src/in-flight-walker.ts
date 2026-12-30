import { defineAgent, method, Snapshot } from "@golemcloud/effect-golem";
import { Effect, Schema } from "effect";

type State = { finished: string[] };

// Waits `count` times and adds the number of each step to a running sum.
const steps = (name: string, millis: number, count: number, log: string[]) =>
  Effect.gen(function* () {
    let sum = 0;
    for (let step = 1; step <= count; step++) {
      yield* Effect.sleep(millis);
      sum += step;
      log.push(`${name}-${step}:${sum}`);
    }
  });

// An agent whose invocation waits for the timers of two fibers with state in local variables, for
// the tests of runtime images that are taken while invocations run.
defineAgent({
  name: "InFlightWalker",
  id: { name: Schema.String },
  methods: {
    walk: method({ input: { tag: Schema.String }, success: Schema.String }),
    finished: method({ input: {}, success: Schema.Array(Schema.String) }),
  },
  snapshotting: Snapshot.runtimeImage({ policy: Snapshot.policy.default }),
}).implement<State>({
  init: () => Effect.sync(() => ({ finished: [] })),
  methods: (s: State) => ({
    walk: ({ tag }) =>
      Effect.gen(function* () {
        const log: string[] = [];
        yield* Effect.all(
          [steps(`${tag}-slow`, 1000, 3, log), steps(`${tag}-quick`, 700, 4, log)],
          { concurrency: "unbounded" },
        );
        const result = log.join(" ");
        s.finished.push(result);
        return result;
      }),
    finished: () => Effect.sync(() => s.finished),
  }),
});
