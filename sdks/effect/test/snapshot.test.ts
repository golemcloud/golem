import { afterEach, beforeEach, describe, expect, it } from "@effect/vitest"
import { Context, Duration, Effect, Ref, Schema, SchemaGetter } from "effect"
import { EnvironmentClient } from "../src/host/EnvironmentClient.js"
import {
  __resetAgents,
  defineAgent,
  dispatchLoadSnapshot,
  dispatchSaveSnapshot,
} from "../src/Agent.js"
import { method } from "../src/Method.js"
import { guest, loadSnapshot } from "../src/internal/guest.js"
import * as Snapshot from "../src/Snapshot.js"
import { defineConfig } from "../src/Config.js"
import {
  __resetEnvironment as __resetGetEnvironmentForTest,
  __setEnvironment as __setGetEnvironmentForTest,
} from "./mocks/wasi-cli-environment.js"
import {
  __resetGetConfigValueImpl as __resetGetConfigValueForTest,
  __setGetConfigValueImpl as __setGetConfigValueForTest,
} from "./mocks/golem-agent-host.js"
import { toWitCodec } from "../src/WitCodec.js"
import {
  encodeBinaryEnvelope,
  encodeJsonEnvelope,
  SnapshotEnvelopeError,
  UnsupportedSnapshotFormatError,
} from "../src/internal/snapshotEnvelope.js"
import { schemaValueFromWit, schemaValueToWit } from "../src/internal/schema-model/wit.js"
import { v, type SchemaValue } from "../src/internal/schema-model/model.js"
import { InvocationContext, PrincipalRef, PrincipalRefSchema } from "../src/InvocationContext.js"
import type { AgentId } from "../src/AgentId.js"
import * as Ids from "../src/Ids.js"
import { withCaller } from "./mocks/golem-agent-invocation-context.js"
import { userPrincipal } from "./callers.js"

const anonymous = { tag: "anonymous" } as const
const wire = (...fields: Array<SchemaValue>) => schemaValueToWit(v.record(fields))
const read = <A>(value: NonNullable<Awaited<ReturnType<typeof guest.invoke>>>): A => {
  const decoded = schemaValueFromWit(value)
  if (decoded.tag !== "string" && decoded.tag !== "f64") {
    throw new Error(`Expected a scalar value, got ${decoded.tag}`)
  }
  return decoded.value as A
}
const oidcBob = userPrincipal("bob")

// ---------------------------------------------------------------------------
// Auto-snapshot agent
// ---------------------------------------------------------------------------

const AutoSnapshotCounterSpec = defineAgent({
  name: "AutoSnapshotCounter",
  id: { name: Schema.String },
  snapshotting: Snapshot.define({
    schema: Schema.Struct({
      count: Schema.Number,
      owner: Schema.String,
      groups: Schema.Record(
        Schema.String,
        Schema.Struct({
          values: Schema.Array(Schema.Number),
          note: Schema.optional(Schema.String),
        }),
      ),
    }),
    policy: Snapshot.policy.everyN(5),
  }),
  methods: {
    value: method({ input: {}, success: Schema.Number }),
    add: method({ input: { by: Schema.Number }, success: Schema.Number }),
    owner: method({ input: {}, success: Schema.String }),
  },
})

const initializeAutoCounter = (({ name }) =>
  Ref.make<{
    readonly count: number
    readonly owner: string
    readonly groups: Readonly<
      Record<string, { readonly values: ReadonlyArray<number>; readonly note?: string }>
    >
  }>({
    count: 0,
    owner: name,
    groups: {
      primary: { values: [1, 2, 3], note: "nested record" },
      secondary: { values: [] },
    },
  })) satisfies Parameters<typeof AutoSnapshotCounterSpec.implement>[0]["init"]

const AutoSnapshotCounter = AutoSnapshotCounterSpec.implement({
  init: initializeAutoCounter,
  methods: (state) => ({
    value: () => Ref.get(state).pipe(Effect.map((s) => s.count)),
    add: ({ by }) =>
      Ref.updateAndGet(state, (s) => ({ ...s, count: s.count + by })).pipe(
        Effect.map((s) => s.count),
      ),
    owner: () => Ref.get(state).pipe(Effect.map((s) => s.owner)),
  }),
  snapshot: Snapshot.ref(),
})

// ---------------------------------------------------------------------------
// Custom-snapshot agent
// ---------------------------------------------------------------------------

const customStore: {
  saveCalls: number
  loadCalls: number
  restoredId: Readonly<{ name: string }> | undefined
} = {
  saveCalls: 0,
  loadCalls: 0,
  restoredId: undefined,
}

const CustomSnapshotAgent = defineAgent({
  name: "CustomSnapshotAgent",
  id: { name: Schema.String },
  snapshotting: Snapshot.custom({ policy: Snapshot.policy.periodic(Duration.seconds(30)) }),
  methods: {
    value: method({ input: {}, success: Schema.Number }),
    add: method({ input: { by: Schema.Number }, success: Schema.Number }),
  },
}).implement({
  init: ({ name }) => Ref.make({ count: 0, owner: name }),
  methods: (ref) => ({
    value: () => Ref.get(ref).pipe(Effect.map((s) => s.count)),
    add: ({ by }) =>
      Ref.updateAndGet(ref, (s) => ({ ...s, count: s.count + by })).pipe(
        Effect.map((s) => s.count),
      ),
  }),
  snapshot: {
    save: (ref) =>
      Effect.gen(function* () {
        customStore.saveCalls++
        const s = yield* Ref.get(ref)
        return new TextEncoder().encode(JSON.stringify(s))
      }),
    restore: (bytes, { id }) =>
      Effect.gen(function* () {
        customStore.loadCalls++
        customStore.restoredId = id
        const decoded: { count: number; owner: string } = JSON.parse(
          new TextDecoder().decode(bytes),
        )
        return yield* Ref.make(decoded)
      }),
  },
})

// ---------------------------------------------------------------------------
// Auto snapshots can use the state directly when its type exactly matches the schema.
// ---------------------------------------------------------------------------

let directInitCalls = 0
const DirectSnapshotAgent = defineAgent({
  name: "DirectSnapshotAgent",
  id: {},
  snapshotting: Snapshot.define({
    schema: Schema.Struct({ count: Schema.Number }),
    policy: Snapshot.policy.default,
  }),
  methods: {
    value: method({ input: {}, success: Schema.Number }),
  },
}).implement({
  init: () => Effect.sync(() => ({ count: ++directInitCalls })),
  methods: (state) => ({ value: () => Effect.succeed(state.count) }),
})

// ---------------------------------------------------------------------------
// Custom-snapshot agent that reads a config service inside its save/load
// handlers — exercises the §E.2.a wiring in `dispatchSaveSnapshot` /
// `dispatchLoadSnapshot` (see notes/config-audit-and-plan.md).
// ---------------------------------------------------------------------------

class ConfigCustomCfg extends defineConfig("ConfigCustomCfg", {
  prefix: Schema.String,
}) {}

const configCustomStore: { saveCalls: number; loadCalls: number; lastBytes: Uint8Array | null } = {
  saveCalls: 0,
  loadCalls: 0,
  lastBytes: null,
}

const ConfigCustomAgent = defineAgent({
  name: "ConfigCustomAgent",
  id: { name: Schema.String },
  config: ConfigCustomCfg,
  snapshotting: Snapshot.custom({ policy: Snapshot.policy.default }),
  methods: {
    value: method({ input: {}, success: Schema.Number }),
    add: method({ input: { by: Schema.Number }, success: Schema.Number }),
  },
}).implement({
  init: ({ name }) => Ref.make({ count: 0, owner: name }),
  methods: (ref) => ({
    value: () => Ref.get(ref).pipe(Effect.map((s) => s.count)),
    add: ({ by }) =>
      Ref.updateAndGet(ref, (s) => ({ ...s, count: s.count + by })).pipe(
        Effect.map((s) => s.count),
      ),
  }),
  snapshot: {
    save: (ref) =>
      Effect.gen(function* () {
        configCustomStore.saveCalls++
        // Read the config service from inside the save handler.
        const cfg = yield* ConfigCustomCfg
        const prefix = yield* cfg.prefix
        const s = yield* Ref.get(ref)
        return new TextEncoder().encode(`${prefix}:${JSON.stringify(s)}`)
      }),
    restore: (bytes) =>
      Effect.gen(function* () {
        configCustomStore.loadCalls++
        const context = yield* InvocationContext
        expect(context.caller.immediate.toString()).toBe(`user ("https://example.test","bob")`)
        // Read the config service from inside the load handler too.
        const cfg = yield* ConfigCustomCfg
        const prefix = yield* cfg.prefix
        const text = new TextDecoder().decode(bytes)
        if (!text.startsWith(`${prefix}:`)) {
          throw new Error(
            `load handler: payload prefix '${text.slice(0, 20)}' does not match config prefix '${prefix}'`,
          )
        }
        const decoded = JSON.parse(text.slice(prefix.length + 1)) as {
          count: number
          owner: string
        }
        return yield* Ref.make(decoded)
      }),
  },
})

describe("snapshotting", () => {
  beforeEach(async () => {
    await __resetAgents()
    customStore.saveCalls = 0
    customStore.loadCalls = 0
    customStore.restoredId = undefined
    configCustomStore.saveCalls = 0
    configCustomStore.loadCalls = 0
    configCustomStore.lastBytes = null
    directInitCalls = 0
    void AutoSnapshotCounter
    void CustomSnapshotAgent
    void ConfigCustomAgent
    void DirectSnapshotAgent
  })

  afterEach(() => {
    __resetGetEnvironmentForTest()
    __resetGetConfigValueForTest()
  })

  // -------------------------------------------------------------------------
  // Metadata
  // -------------------------------------------------------------------------

  it.effect("reflects auto snapshot policy in AgentType metadata", () =>
    Effect.gen(function* () {
      const types = yield* Effect.sync(() => guest.discoverAgentTypes())
      const t = types.find((t) => t.typeName === "AutoSnapshotCounter")!
      // A schema-derived snapshot without a declared kind takes runtime images.
      expect(t.snapshotting).toEqual({
        tag: "enabled",
        val: { trigger: { tag: "every-n-invocation", val: 5 }, kind: "runtime-image" },
      })
    }),
  )

  it.effect("reflects custom snapshot policy in AgentType metadata", () =>
    Effect.gen(function* () {
      const types = yield* Effect.sync(() => guest.discoverAgentTypes())
      const t = types.find((t) => t.typeName === "CustomSnapshotAgent")!
      expect(t.snapshotting.tag).toBe("enabled")
      if (t.snapshotting.tag !== "enabled") throw new Error()
      // Custom save and restore strategies without a declared kind take application snapshots.
      expect(t.snapshotting.val.kind).toBe("application")
      const trigger = t.snapshotting.val.trigger
      expect(trigger.tag).toBe("periodic")
      if (trigger.tag !== "periodic") throw new Error()
      // 30 s in nanoseconds
      expect(trigger.val).toBe(30_000_000_000n)
    }),
  )

  it.effect("passes a declared snapshot kind to AgentType metadata", () =>
    Effect.gen(function* () {
      defineAgent({
        name: "RuntimeImageOnlyAgent",
        id: {},
        snapshotting: Snapshot.runtimeImage({ policy: Snapshot.policy.everyN(4) }),
        methods: { ping: method({ input: {}, success: Schema.Void }) },
      }).implement({ init: () => Effect.void, methods: () => ({ ping: () => Effect.void }) })
      defineAgent({
        name: "RuntimeImageAutoAgent",
        id: {},
        snapshotting: Snapshot.define({
          schema: Schema.Struct({ count: Schema.Number }),
          policy: Snapshot.policy.periodic(Duration.seconds(2)),
          kind: "runtime-image",
        }),
        methods: { ping: method({ input: {}, success: Schema.Void }) },
      }).implement({
        init: () => Effect.succeed({ count: 0 }),
        methods: () => ({ ping: () => Effect.void }),
      })
      defineAgent({
        name: "ApplicationCustomAgent",
        id: {},
        snapshotting: Snapshot.custom({ policy: Snapshot.policy.default, kind: "application" }),
        methods: { ping: method({ input: {}, success: Schema.Void }) },
      }).implement({
        init: () => Effect.succeed(new Uint8Array(new ArrayBuffer(0))),
        methods: () => ({ ping: () => Effect.void }),
        snapshot: {
          save: (state) => Effect.succeed(state),
          restore: (saved) => Effect.succeed(new Uint8Array(saved)),
        },
      })
      const types = yield* Effect.sync(() => guest.discoverAgentTypes())
      const snapshotting = (name: string) => types.find((t) => t.typeName === name)!.snapshotting
      expect(snapshotting("RuntimeImageOnlyAgent")).toEqual({
        tag: "enabled",
        val: { trigger: { tag: "every-n-invocation", val: 4 }, kind: "runtime-image" },
      })
      expect(snapshotting("RuntimeImageAutoAgent")).toEqual({
        tag: "enabled",
        val: { trigger: { tag: "periodic", val: 2_000_000_000n }, kind: "runtime-image" },
      })
      expect(snapshotting("ApplicationCustomAgent")).toEqual({
        tag: "enabled",
        val: { trigger: { tag: "default" }, kind: "application" },
      })
      expect(snapshotting("AutoSnapshotCounter")).toEqual({
        tag: "enabled",
        val: { trigger: { tag: "every-n-invocation", val: 5 }, kind: "runtime-image" },
      })
    }),
  )

  it.effect("resolves a schema snapshot with handwritten strategies to application", () =>
    Effect.gen(function* () {
      const schemaSnapshot = (kind?: Snapshot.SnapshotKind) =>
        Snapshot.define({
          schema: Schema.Struct({ count: Schema.Number }),
          policy: Snapshot.policy.everyN(3),
          ...(kind === undefined ? {} : { kind }),
        })
      const implementation = {
        init: () => Effect.succeed({ count: 0 }),
        methods: () => ({ ping: () => Effect.void }),
        snapshot: {
          save: (state: { readonly count: number }) => Effect.succeed({ count: state.count }),
          restore: (saved: { readonly count: number }) => Effect.succeed({ count: saved.count }),
        },
      }
      defineAgent({
        name: "HandwrittenDefineAgent",
        id: {},
        snapshotting: schemaSnapshot(),
        methods: { ping: method({ input: {}, success: Schema.Void }) },
      }).implement(implementation)
      defineAgent({
        name: "HandwrittenDefineImageAgent",
        id: {},
        snapshotting: schemaSnapshot("runtime-image"),
        methods: { ping: method({ input: {}, success: Schema.Void }) },
      }).implement(implementation)
      defineAgent({
        name: "DirectDefineAgent",
        id: {},
        snapshotting: schemaSnapshot(),
        methods: { ping: method({ input: {}, success: Schema.Void }) },
      }).implement({
        init: () => Effect.succeed({ count: 0 }),
        methods: () => ({ ping: () => Effect.void }),
      })
      const types = yield* Effect.sync(() => guest.discoverAgentTypes())
      const kindOf = (name: string) => {
        const snapshotting = types.find((t) => t.typeName === name)!.snapshotting
        return snapshotting.tag === "enabled" ? snapshotting.val.kind : undefined
      }
      expect(kindOf("HandwrittenDefineAgent")).toBe("application")
      expect(kindOf("HandwrittenDefineImageAgent")).toBe("runtime-image")
      expect(kindOf("DirectDefineAgent")).toBe("runtime-image")
      expect(kindOf("AutoSnapshotCounter")).toBe("runtime-image")
    }),
  )

  it.effect("agents without `snapshot` keep snapshotting=disabled (regression)", () =>
    Effect.gen(function* () {
      const NoSnapAgent = defineAgent({
        name: "NoSnapAgent",
        id: {},
        methods: { ping: method({ input: {}, success: Schema.Void }) },
      }).implement({ init: () => Effect.void, methods: () => ({ ping: () => Effect.void }) })
      void NoSnapAgent
      const types = yield* Effect.sync(() => guest.discoverAgentTypes())
      const t = types.find((t) => t.typeName === "NoSnapAgent")!
      expect(t.snapshotting).toEqual({ tag: "disabled" })
    }),
  )

  it("rejects an ephemeral agent that declares snapshotting", async () => {
    defineAgent({
      name: "EphemeralSnapshotAgent",
      id: {},
      mode: "ephemeral",
      snapshotting: Snapshot.define({
        schema: Schema.Struct({ count: Schema.Number }),
        policy: Snapshot.policy.everyN(1),
      }),
      methods: { ping: method({ input: {}, success: Schema.Void }) },
    }).implement({
      init: () => Ref.make({ count: 0 }),
      methods: () => ({ ping: () => Effect.void }),
      snapshot: Snapshot.ref(),
    })

    let caught: unknown
    try {
      await guest.discoverAgentTypes()
    } catch (e) {
      caught = e
    }
    expect((caught as { tag?: string } | undefined)?.tag).toBe("invalid-type")
    expect((caught as { val?: string } | undefined)?.val).toContain(
      "agent 'EphemeralSnapshotAgent' is ephemeral and declares snapshotting, but ephemeral " +
        "agents take no snapshots. Remove the snapshotting option or make the agent durable.",
    )
  })

  it("validates the policy of a runtime image definition", async () => {
    defineAgent({
      name: "RuntimeImageBadPolicyAgent",
      id: {},
      snapshotting: Snapshot.runtimeImage({ policy: Snapshot.policy.everyN(0) }),
      methods: { ping: method({ input: {}, success: Schema.Void }) },
    }).implement({ init: () => Effect.void, methods: () => ({ ping: () => Effect.void }) })

    let caught: unknown
    try {
      await guest.discoverAgentTypes()
    } catch (e) {
      caught = e
    }
    expect((caught as { val?: string } | undefined)?.val).toContain(
      "agent 'RuntimeImageBadPolicyAgent' snapshot: snapshot policy 'everyN' must be a positive integer",
    )
  })

  it("rejects an unknown snapshot kind", async () => {
    defineAgent({
      name: "UnknownKindAgent",
      id: {},
      snapshotting: Snapshot.custom({
        policy: Snapshot.policy.default,
        kind: "image" as Snapshot.SnapshotKind,
      }),
      methods: { ping: method({ input: {}, success: Schema.Void }) },
    }).implement({
      init: () => Effect.succeed(new Uint8Array(new ArrayBuffer(0))),
      methods: () => ({ ping: () => Effect.void }),
      snapshot: {
        save: (state) => Effect.succeed(state),
        restore: (saved) => Effect.succeed(new Uint8Array(saved)),
      },
    })

    let caught: unknown
    try {
      await guest.discoverAgentTypes()
    } catch (e) {
      caught = e
    }
    expect((caught as { val?: string } | undefined)?.val).toContain(
      "agent 'UnknownKindAgent' snapshot: unknown snapshot kind 'image'",
    )
  })

  it("declines to save a runtime image agent without snapshot hooks", async () => {
    defineAgent({
      name: "RuntimeImageSaveAgent",
      id: {},
      snapshotting: Snapshot.runtimeImage({ policy: Snapshot.policy.default }),
      methods: { ping: method({ input: {}, success: Schema.Void }) },
    }).implement({ init: () => Effect.void, methods: () => ({ ping: () => Effect.void }) })

    await withCaller(anonymous, () => guest.initialize("RuntimeImageSaveAgent", wire()))
    await expect(dispatchSaveSnapshot()).rejects.toBe(
      "agent type 'RuntimeImageSaveAgent' has no snapshot hooks, so it can only have runtime image snapshots",
    )
  })

  it("saves and restores a runtime image agent through its schema or custom strategy", async () => {
    defineAgent({
      name: "RuntimeImageRefAgent",
      id: {},
      snapshotting: Snapshot.define({
        schema: Schema.Struct({ count: Schema.Number }),
        policy: Snapshot.policy.default,
        kind: "runtime-image",
      }),
      methods: { value: method({ input: {}, success: Schema.Number }) },
    }).implement({
      init: () => Ref.make({ count: 4 }),
      methods: (state) => ({ value: () => Ref.get(state).pipe(Effect.map((s) => s.count)) }),
      snapshot: Snapshot.ref(),
    })
    defineAgent({
      name: "RuntimeImageCustomAgent",
      id: {},
      snapshotting: Snapshot.custom({ policy: Snapshot.policy.default, kind: "runtime-image" }),
      methods: { value: method({ input: {}, success: Schema.Number }) },
    }).implement({
      init: () => Effect.succeed(new Uint8Array([5])),
      methods: (state) => ({ value: () => Effect.succeed(state[0]!) }),
      snapshot: {
        save: (state) => Effect.succeed(state),
        restore: (saved) => Effect.succeed(new Uint8Array(saved)),
      },
    })

    for (const [name, mimeType, value] of [
      ["RuntimeImageRefAgent", "application/json", 4],
      ["RuntimeImageCustomAgent", "application/octet-stream", 5],
    ] as const) {
      await withCaller(anonymous, () => guest.initialize(name, wire()))
      const snapshot = await dispatchSaveSnapshot()
      expect(snapshot.mimeType).toBe(mimeType)
      await __resetAgents()
      __setGetEnvironmentForTest([["GOLEM_AGENT_TYPE", name]])
      await dispatchLoadSnapshot(snapshot, wire())
      const out = await withCaller(anonymous, () => guest.invoke("value", wire()))
      expect(read<number>(out!)).toBe(value)
      await __resetAgents()
    }
  })

  // -------------------------------------------------------------------------
  // Auto round-trip
  // -------------------------------------------------------------------------

  it.each(["direct", "ref"])("auto: %s state restores PrincipalRef values", async (kind) => {
    const schema = Schema.Struct({
      creator: PrincipalRefSchema,
      references: Schema.Array(PrincipalRefSchema),
      ordinary: Schema.Struct({ issuer: Schema.String, subject: Schema.String }),
    })
    const original = new PrincipalRef("https://login.example/", "Subject-1")
    const other = new PrincipalRef("https://other.example/", "Subject-2")
    const initial: typeof schema.Type = {
      creator: original,
      references: [other, original],
      ordinary: { issuer: "https://login.example/", subject: "Subject-1" },
    }
    const spec = defineAgent({
      name: "PrincipalSnapshot",
      id: {},
      snapshotting: Snapshot.define({ schema, policy: Snapshot.policy.default }),
      methods: { check: method({ input: {}, success: Schema.Void }) },
    })
    const check = (state: typeof schema.Type) =>
      Effect.sync(() => {
        expect(state.creator).toBeInstanceOf(PrincipalRef)
        expect(state.creator.equals(new PrincipalRef("https://login.example/", "Subject-1"))).toBe(
          true,
        )
        expect(state.creator.equals(new PrincipalRef("https://login.example", "Subject-1"))).toBe(
          false,
        )
        expect(state.creator.equals(new PrincipalRef("https://login.example/", "subject-1"))).toBe(
          false,
        )
        expect(state.references[0]).toBeInstanceOf(PrincipalRef)
        expect(state.references[0].equals(other)).toBe(true)
        expect(state.references[1].equals(original)).toBe(true)
        expect(Object.getPrototypeOf(state.ordinary)).toBe(Object.prototype)
      })
    if (kind === "direct") {
      spec.implement({
        init: () => Effect.succeed(initial),
        methods: (state) => ({ check: () => check(state) }),
      })
    } else {
      spec.implement({
        init: () => Ref.make(initial),
        methods: (state) => ({ check: () => Ref.get(state).pipe(Effect.flatMap(check)) }),
        snapshot: Snapshot.ref(),
      })
    }
    await withCaller(anonymous, () => guest.initialize("PrincipalSnapshot", wire()))
    const snapshot = await dispatchSaveSnapshot()
    expect(JSON.parse(new TextDecoder().decode(snapshot.payload))).toEqual({
      version: 2,
      state: {
        creator: { issuer: "https://login.example/", subject: "Subject-1" },
        references: [
          { issuer: "https://other.example/", subject: "Subject-2" },
          { issuer: "https://login.example/", subject: "Subject-1" },
        ],
        ordinary: { issuer: "https://login.example/", subject: "Subject-1" },
      },
    })
    await __resetAgents()
    __setGetEnvironmentForTest([["GOLEM_AGENT_TYPE", "PrincipalSnapshot"]])
    await dispatchLoadSnapshot(snapshot, wire())
    await withCaller(oidcBob, () => guest.invoke("check", wire()))
  })

  it.each(["direct", "ref"])(
    "auto: %s state preserves PromiseId, unions and marker collisions",
    async (kind) => {
      const schema = Schema.Struct({
        promise: Ids.PromiseId,
        controls: Schema.Array(Schema.Union([Schema.String, Schema.BigInt])),
        collision: Schema.Unknown,
        transformed: Schema.NumberFromString,
      })
      const initial: typeof schema.Type = {
        promise: {
          agentId: "ffffffff-ffff-ffff-0000-000000000002" as AgentId,
          fingerprint: "00000000-0000-0007-ffff-ffffffffffff" as Ids.Uuid,
          oplogIdx: 9007199254740993n,
        },
        controls: ["9007199254740993", 9007199254740993n, 0n, -123n],
        collision: Object.fromEntries([
          ["$golemSnapshot", ["bigint", "42"]],
          ["__proto__", { $golemSnapshot: ["object", []], nested: [123n] }],
          ["single", { $golemSnapshot: ["object", []] }],
        ]),
        transformed: 7,
      }
      const spec = defineAgent({
        name: "PromiseSnapshot",
        id: {},
        snapshotting: Snapshot.define({ schema, policy: Snapshot.policy.default }),
        methods: { check: method({ input: {}, success: Schema.Void }) },
      })
      const check = (state: typeof schema.Type) =>
        Effect.sync(() => {
          expect(state).toEqual(initial)
          expect(Object.hasOwn(state.collision as object, "__proto__")).toBe(true)
        })
      if (kind === "direct") {
        spec.implement({
          init: () => Effect.succeed(initial),
          methods: (state) => ({ check: () => check(state) }),
        })
      } else {
        spec.implement({
          init: () => Ref.make(initial),
          methods: (ref) => ({ check: () => Ref.get(ref).pipe(Effect.flatMap(check)) }),
          snapshot: Snapshot.ref(),
        })
      }
      await withCaller(anonymous, () => guest.initialize("PromiseSnapshot", wire()))
      await withCaller(anonymous, () => guest.invoke("check", wire()))
      const snapshot = await dispatchSaveSnapshot()
      const persisted = JSON.parse(new TextDecoder().decode(snapshot.payload))
      expect(persisted.state.promise.oplogIdx).toEqual({
        $golemSnapshot: ["bigint", "9007199254740993"],
      })
      expect(persisted.state.promise.agentId.uuid.highBits).toEqual({
        $golemSnapshot: ["bigint", "18446744073709551615"],
      })
      expect(persisted.state.promise.fingerprint.lowBits).toEqual({
        $golemSnapshot: ["bigint", "18446744073709551615"],
      })
      expect(persisted.state.transformed).toBe("7")
      await __resetAgents()
      __setGetEnvironmentForTest([["GOLEM_AGENT_TYPE", "PromiseSnapshot"]])
      await dispatchLoadSnapshot(snapshot, wire())
      await withCaller(anonymous, () => guest.invoke("check", wire()))
    },
  )

  it.each([
    ["bigint", "01"],
    ["bigint", "-0"],
    ["bigint", "+1"],
    ["bigint", "1e3"],
    ["bigint", "1\n"],
    ["bigint", ""],
    ["bigint", "1.0"],
    ["bigint", 9007199254740992],
    ["bigint"],
    ["bigint", "1", "extra"],
    ["unknown", "1"],
    [
      "object",
      [
        ["x", 1],
        ["x", 2],
      ],
    ],
    ["object", [[1, 2]]],
    ["object", [["x"]]],
  ])("auto: rejects malformed snapshot state tag %j", async (...tag) => {
    __setGetEnvironmentForTest([["GOLEM_AGENT_TYPE", "DirectSnapshotAgent"]])
    await expect(
      dispatchLoadSnapshot(encodeJsonEnvelope({ $golemSnapshot: tag }), wire()),
    ).rejects.toThrow(SnapshotEnvelopeError)
  })

  it.effect("auto: save → load round-trips state and uses JSON envelope", () =>
    Effect.gen(function* () {
      const stringCodec = yield* toWitCodec(Schema.String)
      const numberCodec = yield* toWitCodec(Schema.Number)
      const aliceWv = yield* Schema.encodeEffect(stringCodec.codec)("alice")
      const sevenWv = yield* Schema.encodeEffect(numberCodec.codec)(7)

      yield* Effect.promise(() =>
        withCaller(oidcBob, () => guest.initialize("AutoSnapshotCounter", wire(aliceWv))),
      )
      yield* Effect.promise(() => withCaller(oidcBob, () => guest.invoke("add", wire(sevenWv))))
      yield* Effect.promise(() => withCaller(oidcBob, () => guest.invoke("add", wire(sevenWv))))

      const snapshot = yield* Effect.promise(() => dispatchSaveSnapshot())
      expect(snapshot.mimeType).toBe("application/json")
      const obj = JSON.parse(new TextDecoder().decode(snapshot.payload))
      expect(obj.version).toBe(2)
      expect(obj).not.toHaveProperty("principal")
      expect(obj.state).toEqual({
        count: 14,
        owner: "alice",
        groups: {
          primary: { values: [1, 2, 3], note: "nested record" },
          secondary: { values: [] },
        },
      })

      // Reset (simulating new container) and load.
      yield* Effect.promise(() => __resetAgents())

      __setGetEnvironmentForTest([["GOLEM_AGENT_TYPE", "AutoSnapshotCounter"]])

      yield* Effect.promise(() => dispatchLoadSnapshot(snapshot, wire(aliceWv)))

      const out = yield* Effect.promise(() =>
        withCaller(oidcBob, () => guest.invoke("value", wire())),
      )
      const value = read<number>(out!)
      expect(value).toBe(14)

      const ownerOut = yield* Effect.promise(() =>
        withCaller(oidcBob, () => guest.invoke("owner", wire())),
      )
      const owner = read<string>(ownerOut!)
      expect(owner).toBe("alice")
    }),
  )

  it("auto: asynchronous host codecs run during constructor decode, save, and restoration", async () => {
    const calls: Array<string> = []
    const transform = (operation: string) =>
      SchemaGetter.transformEffect((value: string) =>
        Effect.gen(function* () {
          yield* Effect.promise(() => Promise.resolve())
          const host = yield* EnvironmentClient
          const env = yield* host.getEnvironment
          const marker = env.find(([key]) => key === "CODEC_MARKER")?.[1]
          calls.push(`${operation}:${marker}`)
          return `${value}:${marker}`
        }),
      )
    const constructorString = Schema.String.pipe(
      Schema.decodeTo(Schema.String, {
        decode: transform("constructor"),
        encode: SchemaGetter.passthrough(),
      }),
    )
    const savedString = Schema.String.pipe(
      Schema.decodeTo(Schema.String, {
        decode: transform("decode"),
        encode: transform("encode"),
      }),
    )
    defineAgent({
      name: "HostCodecSnapshot",
      id: { owner: constructorString },
      snapshotting: Snapshot.define({
        schema: Schema.Struct({ value: savedString }),
        policy: Snapshot.policy.manual,
      }),
      methods: { read: method({ input: {}, success: Schema.String }) },
    }).implement<{ readonly value: string }>({
      init: ({ owner }) => Effect.succeed({ value: owner }),
      methods: (state) => ({ read: () => Effect.succeed(state.value) }),
    })

    __setGetEnvironmentForTest([["CODEC_MARKER", "init"]])
    await withCaller(anonymous, () =>
      guest.initialize("HostCodecSnapshot", wire(v.string("alice"))),
    )
    __setGetEnvironmentForTest([["CODEC_MARKER", "save"]])
    const snapshot = await dispatchSaveSnapshot()
    const envelope = JSON.parse(new TextDecoder().decode(snapshot.payload))
    expect(envelope.state).toEqual({ value: "alice:init:save" })

    await __resetAgents()
    __setGetEnvironmentForTest([
      ["GOLEM_AGENT_TYPE", "HostCodecSnapshot"],
      ["CODEC_MARKER", "load"],
    ])
    await withCaller(anonymous, () => dispatchLoadSnapshot(snapshot, wire(v.string("restored"))))
    const result = await withCaller(anonymous, () => guest.invoke("read", wire()))
    expect(read<string>(result!)).toBe("alice:init:save:load")
    expect(calls).toEqual(["constructor:init", "encode:save", "decode:load", "constructor:load"])
  })

  it("auto: init runs once for initialization and is skipped during restoration", async () => {
    await withCaller(anonymous, () => guest.initialize("DirectSnapshotAgent", wire()))
    expect(directInitCalls).toBe(1)
    const snapshot = await dispatchSaveSnapshot()

    await __resetAgents()
    __setGetEnvironmentForTest([["GOLEM_AGENT_TYPE", "DirectSnapshotAgent"]])
    await dispatchLoadSnapshot(snapshot, wire())

    expect(directInitCalls).toBe(1)
    const out = await withCaller(anonymous, () => guest.invoke("value", wire()))
    expect(read<number>(out!)).toBe(1)
  })

  it("auto: load rejects an envelope whose mime type is binary", async () => {
    const stringCodec = await Effect.runPromise(toWitCodec(Schema.String))
    const aliceWv = await Effect.runPromise(Schema.encodeEffect(stringCodec.codec)("alice"))

    __setGetEnvironmentForTest([["GOLEM_AGENT_TYPE", "AutoSnapshotCounter"]])

    const wrong = encodeBinaryEnvelope(new Uint8Array([1, 2, 3]))
    await expect(dispatchLoadSnapshot(wrong, wire(aliceWv))).rejects.toThrow(SnapshotEnvelopeError)
  })

  it("auto: load rejects record state that does not match the private snapshot schema", async () => {
    const stringCodec = await Effect.runPromise(toWitCodec(Schema.String))
    const aliceWv = await Effect.runPromise(Schema.encodeEffect(stringCodec.codec)("alice"))

    __setGetEnvironmentForTest([["GOLEM_AGENT_TYPE", "AutoSnapshotCounter"]])

    const malformed = encodeJsonEnvelope({
      count: 1,
      owner: "alice",
      groups: { broken: { values: ["not-a-number"] } },
    })
    await expect(dispatchLoadSnapshot(malformed, wire(aliceWv))).rejects.toThrow()
  })

  // -------------------------------------------------------------------------
  // Custom round-trip
  // -------------------------------------------------------------------------

  it.effect("custom: save → load round-trips via user-supplied bytes", () =>
    Effect.gen(function* () {
      const stringCodec = yield* toWitCodec(Schema.String)
      const numberCodec = yield* toWitCodec(Schema.Number)
      const carolWv = yield* Schema.encodeEffect(stringCodec.codec)("carol")
      const threeWv = yield* Schema.encodeEffect(numberCodec.codec)(3)

      yield* Effect.promise(() =>
        withCaller(oidcBob, () => guest.initialize("CustomSnapshotAgent", wire(carolWv))),
      )
      yield* Effect.promise(() => withCaller(oidcBob, () => guest.invoke("add", wire(threeWv))))
      yield* Effect.promise(() => withCaller(oidcBob, () => guest.invoke("add", wire(threeWv))))

      const snapshot = yield* Effect.promise(() => dispatchSaveSnapshot())
      expect(snapshot.mimeType).toBe("application/octet-stream")
      expect(customStore.saveCalls).toBe(1)

      yield* Effect.promise(() => __resetAgents())
      __setGetEnvironmentForTest([["GOLEM_AGENT_TYPE", "CustomSnapshotAgent"]])

      yield* Effect.promise(() => dispatchLoadSnapshot(snapshot, wire(carolWv)))
      expect(customStore.loadCalls).toBe(1)

      const out = yield* Effect.promise(() =>
        withCaller(oidcBob, () => guest.invoke("value", wire())),
      )
      const value = read<number>(out!)
      expect(value).toBe(6)
    }),
  )

  it.effect("custom: restore receives the constructor input passed to the load export", () =>
    Effect.gen(function* () {
      const stringCodec = yield* toWitCodec(Schema.String)
      const carolWv = yield* Schema.encodeEffect(stringCodec.codec)("carol")
      const daveWv = yield* Schema.encodeEffect(stringCodec.codec)("dave")

      yield* Effect.promise(() =>
        withCaller(oidcBob, () => guest.initialize("CustomSnapshotAgent", wire(carolWv))),
      )
      const snapshot = yield* Effect.promise(() => dispatchSaveSnapshot())

      yield* Effect.promise(() => __resetAgents())
      __setGetEnvironmentForTest([["GOLEM_AGENT_TYPE", "CustomSnapshotAgent"]])
      yield* Effect.promise(() => loadSnapshot.load(snapshot, wire(daveWv)))

      expect(customStore.loadCalls).toBe(1)
      expect(customStore.restoredId).toEqual({ name: "dave" })
    }),
  )

  it("custom: load rejects a constructor input that does not match the constructor schema", async () => {
    const stringCodec = await Effect.runPromise(toWitCodec(Schema.String))
    const carolWv = await Effect.runPromise(Schema.encodeEffect(stringCodec.codec)("carol"))
    await withCaller(oidcBob, () => guest.initialize("CustomSnapshotAgent", wire(carolWv)))
    const snapshot = await dispatchSaveSnapshot()

    await __resetAgents()
    __setGetEnvironmentForTest([["GOLEM_AGENT_TYPE", "CustomSnapshotAgent"]])
    await expect(loadSnapshot.load(snapshot, wire())).rejects.toBeDefined()
    expect(customStore.loadCalls).toBe(0)
  })

  it.effect("custom: save/load handlers can read the agent's config service", () =>
    Effect.gen(function* () {
      const stringCodec = yield* toWitCodec(Schema.String)
      const numberCodec = yield* toWitCodec(Schema.Number)
      const danWv = yield* Schema.encodeEffect(stringCodec.codec)("dan")
      const fourWv = yield* Schema.encodeEffect(numberCodec.codec)(4)

      const prefixWv = yield* Schema.encodeEffect(stringCodec.codec)("snapshot-prefix")
      __setGetConfigValueForTest((path) => {
        if (path.length === 1 && path[0] === "prefix") return schemaValueToWit(prefixWv)
        throw new Error(`unexpected config path: ${path.join(".")}`)
      })

      yield* Effect.promise(() =>
        withCaller(oidcBob, () => guest.initialize("ConfigCustomAgent", wire(danWv))),
      )
      yield* Effect.promise(() => withCaller(oidcBob, () => guest.invoke("add", wire(fourWv))))

      const snapshot = yield* Effect.promise(() => dispatchSaveSnapshot())
      expect(snapshot.mimeType).toBe("application/octet-stream")
      expect(configCustomStore.saveCalls).toBe(1)

      yield* Effect.promise(() => __resetAgents())
      __setGetEnvironmentForTest([["GOLEM_AGENT_TYPE", "ConfigCustomAgent"]])
      __setGetConfigValueForTest((path) => {
        if (path.length === 1 && path[0] === "prefix") return schemaValueToWit(prefixWv)
        throw new Error(`unexpected config path: ${path.join(".")}`)
      })

      yield* Effect.promise(() => dispatchLoadSnapshot(snapshot, wire(danWv)))
      expect(configCustomStore.loadCalls).toBe(1)

      const out = yield* Effect.promise(() =>
        withCaller(oidcBob, () => guest.invoke("value", wire())),
      )
      const value = read<number>(out!)
      expect(value).toBe(4)
    }),
  )

  it("custom: load handler that misuses config surfaces the failure as a thrown error", async () => {
    const stringCodec = await Effect.runPromise(toWitCodec(Schema.String))
    const danWv = await Effect.runPromise(Schema.encodeEffect(stringCodec.codec)("dan"))

    // First save with prefix=A, then load with prefix=B → load handler
    // throws because the embedded bytes don't begin with "B:".
    const prefixA = await Effect.runPromise(Schema.encodeEffect(stringCodec.codec)("A"))
    __setGetConfigValueForTest(() => schemaValueToWit(prefixA))

    await withCaller(oidcBob, () => guest.initialize("ConfigCustomAgent", wire(danWv)))
    const snapshot = await dispatchSaveSnapshot()

    await __resetAgents()
    __setGetEnvironmentForTest([["GOLEM_AGENT_TYPE", "ConfigCustomAgent"]])
    const prefixB = await Effect.runPromise(Schema.encodeEffect(stringCodec.codec)("B"))
    __setGetConfigValueForTest(() => schemaValueToWit(prefixB))

    await expect(dispatchLoadSnapshot(snapshot, wire(danWv))).rejects.toThrow(
      /does not match config prefix/,
    )
  })

  it("custom: load rejects an envelope whose mime type is JSON", async () => {
    const stringCodec = await Effect.runPromise(toWitCodec(Schema.String))
    const carolWv = await Effect.runPromise(Schema.encodeEffect(stringCodec.codec)("carol"))

    __setGetEnvironmentForTest([["GOLEM_AGENT_TYPE", "CustomSnapshotAgent"]])

    const wrong = encodeJsonEnvelope({ count: 0, owner: "carol" })
    await expect(dispatchLoadSnapshot(wrong, wire(carolWv))).rejects.toThrow(SnapshotEnvelopeError)
  })

  // -------------------------------------------------------------------------
  // Mutual exclusion + binding errors
  // -------------------------------------------------------------------------

  it("save without an active agent fails", async () => {
    await expect(dispatchSaveSnapshot()).rejects.toThrow(/not initialized/)
  })

  it("save fails for an active agent that did not declare a snapshot", async () => {
    const NoSnap = defineAgent({
      name: "NoSnap",
      id: {},
      methods: { ping: method({ input: {}, success: Schema.Void }) },
    }).implement({ init: () => Effect.void, methods: () => ({ ping: () => Effect.void }) })
    void NoSnap
    await withCaller(anonymous, () => guest.initialize("NoSnap", wire()))
    await expect(dispatchSaveSnapshot()).rejects.toThrow(/did not declare a snapshot/)
  })

  it("load fails when an agent is already initialized", async () => {
    const stringCodec = await Effect.runPromise(toWitCodec(Schema.String))
    const aliceWv = await Effect.runPromise(Schema.encodeEffect(stringCodec.codec)("alice"))
    await withCaller(oidcBob, () => guest.initialize("AutoSnapshotCounter", wire(aliceWv)))
    const fake = encodeJsonEnvelope({ count: 0, owner: "alice" })
    await expect(dispatchLoadSnapshot(fake, wire(aliceWv))).rejects.toThrow(/already initialized/)
  })

  it("load fails with the missing card grant when GOLEM_AGENT_TYPE is not readable", async () => {
    __setGetEnvironmentForTest([["GOLEM_AGENT_ID", "00000001-0000-8000-8000-000000000001"]])
    const fake = encodeJsonEnvelope({ count: 0, owner: "x" })
    await expect(dispatchLoadSnapshot(fake, wire())).rejects.toThrow(
      new Error(
        "load-snapshot: GOLEM_AGENT_TYPE is not readable: the agent's permission card must allow env(?agent) @ ?agent : read : GOLEM_AGENT_TYPE",
      ),
    )
  })

  it("load rejects malformed multipart/mixed envelopes (no body)", async () => {
    __setGetEnvironmentForTest([["GOLEM_AGENT_TYPE", "AutoSnapshotCounter"]])
    await expect(
      dispatchLoadSnapshot(
        {
          payload: new Uint8Array(0),
          mimeType: "multipart/mixed; boundary=abc",
        },
        wire(),
      ),
    ).rejects.toThrow(SnapshotEnvelopeError)
  })

  it("load rejects multipart/mixed without a boundary parameter", async () => {
    __setGetEnvironmentForTest([["GOLEM_AGENT_TYPE", "AutoSnapshotCounter"]])
    await expect(
      dispatchLoadSnapshot({ payload: new Uint8Array(0), mimeType: "multipart/mixed" }, wire()),
    ).rejects.toThrow(UnsupportedSnapshotFormatError)
  })

  it("restore failure closes resources acquired by the restoration strategy", async () => {
    let cleaned = false
    const CleanupOnRestoreFailure = defineAgent({
      name: "CleanupOnRestoreFailure",
      id: {},
      snapshotting: Snapshot.custom({ policy: Snapshot.policy.default }),
      methods: { ping: method({ input: {}, success: Schema.Void }) },
    }).implement({
      init: () => Effect.succeed("fresh"),
      methods: () => Effect.fail("methods failed"),
      snapshot: {
        save: (state) => Effect.succeed(new TextEncoder().encode(state)),
        restore: () =>
          Effect.acquireRelease(Effect.succeed("restored"), () =>
            Effect.sync(() => void (cleaned = true)),
          ),
      },
    })
    void CleanupOnRestoreFailure
    __setGetEnvironmentForTest([["GOLEM_AGENT_TYPE", "CleanupOnRestoreFailure"]])

    await expect(
      dispatchLoadSnapshot(encodeBinaryEnvelope(new Uint8Array([1])), wire()),
    ).rejects.toBeTruthy()
    expect(cleaned).toBe(true)
  })
})

// Compile-time regressions for state inference and snapshot environment constraints.
const checkSnapshotTypes = () => {
  const Auto = Snapshot.define({
    schema: Schema.Struct({ count: Schema.Number }),
    policy: Snapshot.policy.default,
  })
  defineAgent({ name: "TypeStateMismatch", id: {}, snapshotting: Auto, methods: {} }).implement({
    init: () => Effect.succeed({ count: "wrong" }),
    methods: () => ({}),
    // @ts-expect-error the strategy state must be exactly the state inferred from init
    snapshot: Snapshot.ref<{ count: number }>(),
  })

  defineAgent({ name: "TypeRefNeedsStrategy", id: {}, snapshotting: Auto, methods: {} }).implement({
    init: () => Ref.make({ count: 0 }),
    methods: () => ({}),
    // @ts-expect-error Ref state is not bidirectionally assignable with the schema-decoded state
    snapshot: undefined,
  })

  defineAgent({
    name: "TypeCustomNeedsStrategy",
    id: {},
    snapshotting: Snapshot.custom({ policy: Snapshot.policy.default }),
    methods: {},
    // @ts-expect-error Snapshot.custom requires an explicit byte strategy
  }).implement({ init: () => Effect.void, methods: () => ({}) })

  class Undeclared extends Context.Service<Undeclared, string>()("Undeclared") {}
  defineAgent({
    name: "TypeUndeclaredRestoreEnvironment",
    id: {},
    snapshotting: Snapshot.custom({ policy: Snapshot.policy.default }),
    methods: {},
  }).implement({
    init: () => Effect.succeed(""),
    methods: () => ({}),
    snapshot: {
      save: (state) => Effect.succeed(new TextEncoder().encode(state)),
      // @ts-expect-error restoration may only require declared/provided services
      restore: () => Undeclared,
    },
  })
}
void checkSnapshotTypes
