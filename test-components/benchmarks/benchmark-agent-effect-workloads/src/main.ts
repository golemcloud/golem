import { Effect, Schema } from "effect";
import { defineAgent, method, WitTypes, Http, Durability } from "@golemcloud/effect-golem";
import { randomBytes } from "node:crypto";
import './streaming.js';

function cpuIntensive(length: number): number {
  const n = Math.trunc(length) >>> 0;
  const a = Array.from({ length: n }, () => new Uint32Array(n).fill(1));
  const b = Array.from({ length: n }, () => new Uint32Array(n).fill(2));
  const c = Array.from({ length: n }, () => new Uint32Array(n));
  for (let i = 0; i < n; i++) {
    for (let j = 0; j < n; j++) {
      let sum = 0;
      for (let k = 0; k < n; k++) sum = (sum + a[i]![k]! * b[k]![j]!) >>> 0;
      c[i]![j] = sum;
    }
  }
  let result = 0;
  for (let i = 0; i < n; i++) for (let j = 0; j < n; j++) result ^= c[i]![j]!;
  return result >>> 0;
}

const oplogHeavy = (length: number, commit: boolean) => Effect.gen(function* () {
  let result = 0;
  for (let i = 0; i < length; i++) {
    result ^= randomBytes(4).readUInt32LE();
    if (commit) yield* Durability.oplogCommit(1);
  }
  return result >>> 0;
});

const oplogMethod = method({
  input: { length: WitTypes.Uint32, commit: Schema.Boolean },
  success: WitTypes.Uint32,
});

const Benchmark = defineAgent({
  name: "EffectBenchmarkAgent",
  id: { name: Schema.String },
  http: Http.mount("/effect/{name}"),
  methods: {
    echo: method({ input: { message: Schema.String }, success: Schema.String, http: [Http.post("/echo/{message}")] }),
    largeInput: method({
      input: { input: Schema.Array(WitTypes.Uint8) },
      success: WitTypes.Uint32,
      http: [Http.post("/large-input")],
    }),
    cpuIntensive: method({ input: { length: Schema.Number }, success: WitTypes.Uint32, http: [Http.post("/cpu-intensive")] }),
    oplogHeavy: oplogMethod,
    sleep: method({ input: { millis: WitTypes.Uint64 }, success: Schema.Boolean }),
  },
});

export const EffectBenchmarkAgent = Benchmark.implement({
  init: () => Effect.void,
  methods: () => ({
    echo: ({ message }) => Effect.succeed(message),
    largeInput: ({ input }: { input: ReadonlyArray<number> }) => Effect.sync(() => input.length),
    cpuIntensive: ({ length }) => Effect.sync(() => cpuIntensive(length)),
    oplogHeavy: ({ length, commit }) => oplogHeavy(length, commit),
    sleep: ({ millis }) => Effect.sleep(Number(millis)).pipe(Effect.as(true)),
  }),
});

export const EffectEphemeralBenchmarkAgent = defineAgent({
  name: "EffectEphemeralBenchmarkAgent",
  id: { name: Schema.String },
  mode: "ephemeral",
  methods: { oplogHeavy: oplogMethod },
}).implement({
  init: () => Effect.void,
  methods: () => ({ oplogHeavy: ({ length, commit }) => oplogHeavy(length, commit) }),
});

export const EffectRpcBenchmarkAgent = defineAgent({
  name: "EffectRpcBenchmarkAgent",
  id: { name: Schema.String },
  methods: {
    echo: method({ input: { message: Schema.String }, success: Schema.String }),
    largeInput: method({ input: { input: Schema.Array(WitTypes.Uint8) }, success: WitTypes.Uint32 }),
    cpuIntensive: method({ input: { length: Schema.Number }, success: WitTypes.Uint32 }),
    oplogHeavy: oplogMethod,
  },
}).implement({
  init: (id) => Effect.succeed(id),
  methods: (state) => ({
    echo: (input) => Effect.flatMap(Benchmark.client.upsert(state), (client) => client.echo(input)).pipe(Effect.scoped, Effect.orDie),
    largeInput: (input) => Effect.flatMap(Benchmark.client.upsert(state), (client) => client.largeInput(input)).pipe(Effect.scoped, Effect.orDie),
    cpuIntensive: (input) => Effect.flatMap(Benchmark.client.upsert(state), (client) => client.cpuIntensive(input)).pipe(Effect.scoped, Effect.orDie),
    oplogHeavy: (input) => Effect.flatMap(Benchmark.client.upsert(state), (client) => client.oplogHeavy(input)).pipe(Effect.scoped, Effect.orDie),
  }),
});
