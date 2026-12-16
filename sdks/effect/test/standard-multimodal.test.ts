import { beforeEach, describe, expect, it } from "@effect/vitest"
import { Cause, Effect, Schema } from "effect"
import { registerAgent, __resetAgents } from "../src/Agent.js"
import { method } from "../src/Method.js"
import * as Multimodal from "../src/Multimodal.js"
import * as TaskUpdate from "../src/TaskUpdate.js"
import { AgentStream } from "../src/WitTypes.js"
import * as WitTypes from "../src/WitTypes.js"
import { toWitCodec } from "../src/WitCodec.js"
import { guest } from "../src/internal/guest.js"
import { validateSchemaGraph } from "../src/internal/schema-model/validation.js"
import { schemaValueFromWit, schemaValueToWit } from "../src/internal/schema-model/wit.js"

const roundTrip = <S extends Schema.Top>(schema: S, value: S["Type"]) =>
  Effect.gen(function* () {
    const codec = yield* toWitCodec(schema)
    expect(validateSchemaGraph(codec.graph)).toEqual([])
    const encoded = yield* Schema.encodeEffect(codec.codec)(value)
    return yield* Schema.decodeEffect(codec.codec)(schemaValueFromWit(schemaValueToWit(encoded)))
  })

describe("standard multimodal value", () => {
  it.effect("round-trips every part kind through WIT", () =>
    Effect.gen(function* () {
      const codec = yield* toWitCodec(Multimodal.standard())
      expect(codec.graph.root.metadata.role).toEqual({ tag: "standard-multimodal" })
      const value: Multimodal.StandardMultimodal = [
        Multimodal.text("hello"),
        Multimodal.text("# Title", { mediaType: "text/markdown", filename: "a.md" }),
        Multimodal.binary(new Uint8Array([0, 255, 7]), "image/png", { filename: "p.png" }),
        Multimodal.url("https://example.com/r.pdf", { mediaType: "application/pdf" }),
        Multimodal.data({ pages: 3, tags: ["x"] }),
        Multimodal.text("empty metadata", { metadata: {} }),
        Multimodal.data(null, { metadata: { source: "a2a", score: 0.5 } }),
      ]
      const decoded = yield* roundTrip(Multimodal.standard(), value)
      expect(decoded).toEqual(value)
      expect(decoded[5]).toHaveProperty("metadata", {})
      expect(decoded[0]).not.toHaveProperty("metadata")
    }),
  )

  it.effect("keeps a `__proto__` metadata key as an own key", () =>
    Effect.gen(function* () {
      const metadata = JSON.parse('{"__proto__":{"isAdmin":true},"source":"crm"}')
      const decoded = yield* roundTrip(Multimodal.standard(), [Multimodal.text("x", { metadata })])
      const record = (decoded[0] as { metadata: Record<string, unknown> }).metadata
      expect(Object.keys(record)).toEqual(["__proto__", "source"])
      expect(Object.getPrototypeOf(record)).toBe(Object.prototype)
      expect((record as { isAdmin?: unknown }).isAdmin).toBeUndefined()
    }),
  )

  it.effect("rejects a malformed part", () =>
    Effect.gen(function* () {
      const codec = yield* toWitCodec(Multimodal.standard())
      for (const value of [
        [{ _tag: "text" }],
        [{ _tag: "binary", content: { _tag: "inline", bytes: "not bytes" } }],
        [{ _tag: "image", text: "x" }],
        [{ _tag: "text", text: "x", metadata: [] }],
      ]) {
        const exit = yield* Effect.exit(Schema.encodeEffect(codec.codec)(value as never))
        expect(exit._tag, JSON.stringify(value)).toBe("Failure")
      }
    }),
  )

  it.effect("keeps the role on the type when nested or annotated", () =>
    Effect.gen(function* () {
      const nested = yield* toWitCodec(
        Schema.Struct({
          reply: Multimodal.standard(),
          update: TaskUpdate.schema,
        }),
      )
      expect(validateSchemaGraph(nested.graph)).toEqual([])
      const record = nested.graph.root.body as {
        fields: Array<{ metadata: { role?: unknown }; body: { metadata: { role?: unknown } } }>
      }
      expect(record.fields.map((f) => f.metadata.role)).toEqual([undefined, undefined])
      expect(record.fields[0]!.body.metadata.role).toEqual({ tag: "standard-multimodal" })
      expect(record.fields[1]!.body.metadata.role).toEqual({ tag: "task-update" })

      const annotated = yield* toWitCodec(
        Multimodal.standard().pipe(WitTypes.metadata({ doc: "the message" })),
      )
      expect(annotated.graph.root.metadata).toMatchObject({
        doc: "the message",
        role: { tag: "standard-multimodal" },
      })
      const update = yield* toWitCodec(TaskUpdate.schema.pipe(WitTypes.metadata({ doc: "u" })))
      expect(update.graph.root.metadata.role).toEqual({ tag: "task-update" })
    }),
  )

  it.effect("round-trips task updates with every append and last combination", () =>
    Effect.gen(function* () {
      const updates: Array<TaskUpdate.TaskUpdate> = [
        TaskUpdate.progress([Multimodal.text("step 1")]),
        TaskUpdate.artifact("a", [Multimodal.text("x")]),
        TaskUpdate.artifact("b", [Multimodal.data(1)], { append: true }),
        TaskUpdate.artifact("c", [], { last: true }),
        TaskUpdate.artifact("d", [Multimodal.url("https://y")], { append: true, last: true }),
      ]
      expect(updates[1]).toMatchObject({ append: false, last: false })
      for (const update of updates) {
        expect(yield* roundTrip(TaskUpdate.schema, update)).toEqual(update)
      }
      const stream = yield* toWitCodec(AgentStream(TaskUpdate.schema))
      expect(validateSchemaGraph(stream.graph)).toEqual([])
    }),
  )
})

describe("A2A handler declaration", () => {
  beforeEach(() => __resetAgents())

  const impl = {
    init: () => Effect.void,
    methods: () => Effect.succeed({}),
  } as never

  const failure = (registration: Effect.Effect<void, unknown>) =>
    Effect.gen(function* () {
      const exit = yield* Effect.exit(registration)
      if (exit._tag === "Success") throw new Error("expected the registration to fail")
      return Cause.findErrorOption(exit.cause)
    })

  it.effect("surfaces the handler, media types and skills as agent-type.a2a", () =>
    Effect.gen(function* () {
      yield* registerAgent(
        {
          name: "EffectA2aDeclared",
          id: {},
          methods: {
            onMessage: method({
              input: { message: Multimodal.standard() },
              success: Multimodal.standard(),
            }),
            updates: method({ input: {}, success: AgentStream(TaskUpdate.schema) }),
          },
          a2a: {
            handler: "onMessage",
            accepts: ["text/plain"],
            produces: ["application/json"],
            skills: [{ id: "order-help", name: "Order help", tags: ["orders"] }],
          },
        },
        impl,
      )
      const agentType = guest.discoverAgentTypes().find((t) => t.typeName === "EffectA2aDeclared")!
      expect(agentType.a2a).toEqual({
        handler: "onMessage",
        accepts: ["text/plain"],
        produces: ["application/json"],
        skills: [
          {
            id: "order-help",
            name: "Order help",
            description: undefined,
            tags: ["orders"],
            examples: [],
          },
        ],
      })
    }),
  )

  it.effect("rejects a missing handler and a handler without one standard input", () =>
    Effect.gen(function* () {
      const cases = [
        [
          { other: method({ input: { m: Multimodal.standard() }, success: Schema.String }) },
          "declares A2A handler 'onMessage', but it has no method with that name",
        ],
        [
          {
            onMessage: method({
              input: { m: Multimodal.standard(), extra: Schema.String },
              success: Multimodal.standard(),
            }),
          },
          "A2A handler 'onMessage' must take exactly one Multimodal.standard() input",
        ],
        [
          { onMessage: method({ input: { m: Schema.String }, success: Multimodal.standard() }) },
          "A2A handler 'onMessage' must take exactly one Multimodal.standard() input",
        ],
      ] as const
      for (const [index, [methods, message]] of cases.entries()) {
        const error = yield* failure(
          registerAgent(
            {
              name: `EffectA2aInvalid${index}`,
              id: {},
              methods,
              a2a: { handler: "onMessage" as never },
            },
            impl,
          ),
        )
        expect(error).toMatchObject({
          _tag: "Some",
          value: { _tag: "UnsupportedSchemaError", reason: expect.stringContaining(message) },
        })
      }
    }),
  )
})
