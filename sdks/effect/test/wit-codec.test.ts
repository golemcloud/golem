import { describe, expect, it } from "@effect/vitest"
import { Effect, Schema, SchemaGetter } from "effect"
import { compile, toWitCodec } from "../src/WitCodec.js"
import { Map as MapSchema, metadata } from "../src/WitTypes.js"
import { SchemaRef } from "../src/SchemaRef.js"

const Person = Schema.Struct({
  name: Schema.String,
  age: Schema.optionalKey(Schema.Number),
  alive: Schema.Boolean,
}).pipe(Schema.annotate({ title: "Person" }))

const Storage = Schema.TaggedUnion({
  memory: {},
  local: { path: Schema.String },
  s3: { bucket: Schema.String, key: Schema.String },
}).pipe(Schema.annotate({ title: "Storage" }))

const Tags = Schema.Array(Schema.String)

describe("toWitCodec", () => {
  it.effect("exports native tagged examples with declared getters", () =>
    Effect.gen(function* () {
      class Mail {
        get _tag() {
          return "mail" as const
        }
        get address() {
          return "alice"
        }
        get unrelated() {
          throw new Error("undeclared getter")
        }
      }
      const schema = Schema.Union([
        Schema.TaggedStruct("mail", { address: Schema.String }),
        Schema.TaggedStruct("disabled", {}),
      ]).pipe(Schema.annotate({ examples: [new Mail(), { _tag: "disabled" }] }))
      const compiled = yield* compile(schema)
      expect(compiled.graph.root.metadata.examples.map((text) => JSON.parse(text))).toEqual([
        { mail: { address: "alice" } },
        "disabled",
      ])
    }),
  )

  it.effect("exports native examples in the canonical schema representation", () =>
    Effect.gen(function* () {
      const Choice = Schema.Union([
        Schema.TaggedStruct("mail", { address: Schema.String }),
        Schema.TaggedStruct("disabled", {}),
      ]).pipe(Schema.annotate({ examples: [{ _tag: "mail", address: "keep_mail" }] }))
      const Record = Schema.Struct({
        choice: Choice,
        entries: MapSchema(Schema.String, Schema.String),
      }).pipe(
        Schema.annotate({
          examples: [
            {
              choice: { _tag: "disabled" },
              entries: new Map([["API_KEY", "keep_mail"]]),
            },
          ],
        }),
      )
      const compiled = yield* compile(Record)
      const ref = new SchemaRef(compiled.schemaGraph)
      const expected = { choice: "disabled", entries: [["API_KEY", "keep_mail"]] }
      expect(compiled.graph.root.metadata.examples.map((text) => JSON.parse(text))).toEqual([
        expected,
      ])
      expect(ref.validateJson(expected).success).toBe(true)
      expect(ref.toJsonSchema()).toMatchObject({
        examples: [expected],
        properties: { choice: { examples: [{ mail: { address: "keep_mail" } }] } },
      })
      const native = {
        choice: { _tag: "mail" as const, address: "keep_mail" },
        entries: new Map([["API_KEY", "keep_mail"]]),
      }
      const encoded = yield* compiled.encodeAsync(native)
      expect(ref.unpackJson(encoded)).toEqual({
        choice: { mail: { address: "keep_mail" } },
        entries: [["API_KEY", "keep_mail"]],
      })
      expect(yield* compiled.decode(encoded)).toEqual(native)
    }),
  )

  it.effect(
    "exports explicit canonical examples without executing constructors or transforms",
    () =>
      Effect.gen(function* () {
        let constructed = 0
        let encoded = 0
        let decoded = 0
        const Text = Schema.String.pipe(
          Schema.decodeTo(Schema.String, {
            decode: SchemaGetter.transform((value) => {
              decoded++
              return `${value}!`
            }),
            encode: SchemaGetter.transform((value) => {
              encoded++
              return value.slice(0, -1)
            }),
          }),
        )
        const Record = Schema.Struct({
          kind: Schema.Literal("example").pipe(
            Schema.withConstructorDefault(
              Effect.sync(() => {
                constructed++
                throw new Error("constructor must not run during export")
              }),
            ),
          ),
          text: Text,
        }).pipe(
          Schema.annotate({ examples: [{ kind: "example", text: "native!" }] }),
          metadata({ examples: ['{"kind":"example","text":"canonical"}'] }),
        )
        const compiled = yield* compile(Record)
        const ref = new SchemaRef(compiled.schemaGraph)
        const example = { kind: "example", text: "canonical" }
        expect(ref.toJsonSchema()).toMatchObject({ examples: [example] })
        expect(ref.validateJson(example).success).toBe(true)
        expect({ constructed, encoded, decoded }).toEqual({
          constructed: 0,
          encoded: 0,
          decoded: 0,
        })
        const native = { kind: "example" as const, text: "runtime!" }
        const wire = yield* compiled.encodeAsync(native)
        expect(ref.unpackJson(wire)).toEqual({ kind: "example", text: "runtime" })
        expect(yield* compiled.decode(wire)).toEqual(native)
        expect({ constructed, encoded, decoded }).toEqual({
          constructed: 0,
          encoded: 1,
          decoded: 1,
        })
      }),
  )

  it.effect("rejects native examples that do not conform to the published schema", () =>
    Effect.gen(function* () {
      const invalid = Schema.Struct({ name: Schema.String }).pipe(
        Schema.annotate({ examples: [{ name: 7 } as never] }),
      )
      expect(yield* Effect.result(compile(invalid))).toMatchObject({
        _tag: "Failure",
        failure: { _tag: "UnsupportedSchemaError" },
      })
    }),
  )

  it.effect(
    "requires canonical examples for transformed native examples, not ordinary codecs",
    () =>
      Effect.gen(function* () {
        let transformations = 0
        const Text = Schema.String.pipe(
          Schema.decodeTo(Schema.String, {
            decode: SchemaGetter.transform((value) => {
              transformations++
              return `${value}!`
            }),
            encode: SchemaGetter.transform((value) => {
              transformations++
              return value.slice(0, -1)
            }),
          }),
        )
        const schemas = [
          Schema.NumberFromString.pipe(Schema.annotate({ examples: [7] })),
          Schema.Struct({ n: Schema.NumberFromString }).pipe(
            Schema.annotate({ examples: [{ n: 7 }] }),
          ),
          Text.pipe(Schema.annotate({ examples: ["native!"] })),
          Schema.Array(Text).pipe(Schema.annotate({ examples: [["native!"]] })),
          Schema.Struct({ value: Text.pipe(Schema.annotate({ examples: ["native!"] })) }),
        ]
        for (const schema of schemas) {
          expect(yield* Effect.result(compile(schema))).toMatchObject({
            _tag: "Failure",
            failure: {
              _tag: "UnsupportedSchemaError",
              reason: expect.stringContaining("WitTypes.metadata"),
            },
          })
        }
        const ordinary = yield* compile(Schema.Struct({ n: Schema.NumberFromString }))
        expect(yield* ordinary.decode(yield* ordinary.encodeAsync({ n: 7 }))).toEqual({ n: 7 })
        const explicit = yield* compile(
          Schema.Struct({ n: Schema.NumberFromString }).pipe(
            Schema.annotate({ examples: [{ n: 7 }] }),
            metadata({ examples: ['{"n":"7"}'] }),
          ),
        )
        expect(new SchemaRef(explicit.schemaGraph).toJsonSchema()).toMatchObject({
          examples: [{ n: "7" }],
        })
        const explicitRoot = yield* compile(
          Text.pipe(
            Schema.annotate({ examples: ["native!"] }),
            metadata({ examples: ['"canonical"'] }),
          ),
        )
        expect(new SchemaRef(explicitRoot.schemaGraph).toJsonSchema()).toMatchObject({
          examples: ["canonical"],
        })
        const nested = yield* compile(
          Schema.Struct({
            first: Text.pipe(
              Schema.annotate({ examples: ["first!"] }),
              metadata({ examples: ['"first"'] }),
            ),
            second: Text.pipe(
              Schema.annotate({ examples: ["second!"] }),
              metadata({ examples: ['"second"'] }),
            ),
          }),
        )
        expect(new SchemaRef(nested.schemaGraph).toJsonSchema()).toMatchObject({
          properties: {
            first: { examples: ["first"] },
            second: { examples: ["second"] },
          },
        })
        const bridged = yield* compile(
          Schema.Struct({
            text: Text.pipe(
              Schema.annotate({ examples: ["native!"] }),
              metadata({ examples: ['"canonical"'] }),
            ),
          }).pipe(
            Schema.decodeTo(Schema.String, {
              decode: SchemaGetter.transform(({ text }) => text),
              encode: SchemaGetter.transform((text) => ({ text })),
            }),
          ),
        )
        expect(new SchemaRef(bridged.schemaGraph).toJsonSchema()).toMatchObject({
          properties: { text: { examples: ["canonical"] } },
        })
        expect(transformations).toBe(0)
      }),
  )

  it.effect("retains carrier examples and examples on every use of a shared schema", () =>
    Effect.gen(function* () {
      const Label = Schema.String.pipe(Schema.annotate({ examples: ["keep_me"] }))
      const Text = Schema.String.pipe(
        metadata({ examples: ['"wire"'] }),
        Schema.decodeTo(Schema.String, {
          decode: SchemaGetter.transform((text) => `${text}!`),
          encode: SchemaGetter.transform((text) => text.slice(0, -1)),
        }),
        metadata({ doc: "Description without replacement examples" }),
      )
      const root = yield* compile(Text)
      expect(new SchemaRef(root.schemaGraph).toJsonSchema()).toMatchObject({
        examples: ["wire"],
      })
      const record = yield* compile(
        Schema.Struct({ first: Label, second: Label, firstText: Text, secondText: Text }),
      )
      expect(new SchemaRef(record.schemaGraph).toJsonSchema()).toMatchObject({
        properties: {
          first: { examples: ["keep_me"] },
          second: { examples: ["keep_me"] },
          firstText: { examples: ["wire"] },
          secondText: { examples: ["wire"] },
        },
      })
      for (const [examples, expected] of [
        [undefined, ["wire"]],
        [['"replacement"'], ["replacement"]],
        [[], []],
      ] satisfies Array<[string[] | undefined, string[]]>) {
        const overridden = Text.pipe(metadata({ examples }))
        const compiled = yield* compile(overridden)
        expect(compiled.graph.root.metadata.examples.map((text) => JSON.parse(text))).toEqual(
          expected,
        )
        expect(
          new SchemaRef(compiled.schemaGraph).toJsonSchema({ includeDraftMarker: false }),
        ).toEqual({ type: "string", ...(expected.length > 0 ? { examples: expected } : {}) })
      }
    }),
  )

  it.effect("round-trips a record (Person) with an optional field present", () =>
    Effect.gen(function* () {
      const wc = yield* toWitCodec(Person)
      const value = { name: "Ada", age: 36, alive: true }
      const wv = yield* Schema.encodeEffect(wc.codec)(value)
      const back = yield* Schema.decodeEffect(wc.codec)(wv)
      expect(back).toEqual(value)
    }),
  )

  it.effect("round-trips a record (Person) with the optional field absent", () =>
    Effect.gen(function* () {
      const wc = yield* toWitCodec(Person)
      const value = { name: "Ada", alive: true }
      const wv = yield* Schema.encodeEffect(wc.codec)(value)
      const back = yield* Schema.decodeEffect(wc.codec)(wv)
      expect(back).toEqual(value)
    }),
  )

  it.effect("round-trips a tagged union (Storage), unit and payload cases", () =>
    Effect.gen(function* () {
      const wc = yield* toWitCodec(Storage)
      for (const value of [
        { _tag: "memory" as const },
        { _tag: "local" as const, path: "/tmp" },
        { _tag: "s3" as const, bucket: "b", key: "k" },
      ]) {
        const wv = yield* Schema.encodeEffect(wc.codec)(value)
        const back = yield* Schema.decodeEffect(wc.codec)(wv)
        expect(back).toEqual(value)
      }
    }),
  )

  it.effect("round-trips a list", () =>
    Effect.gen(function* () {
      const wc = yield* toWitCodec(Tags)
      const value = ["a", "b", "c"]
      const wv = yield* Schema.encodeEffect(wc.codec)(value)
      const back = yield* Schema.decodeEffect(wc.codec)(wv)
      expect(back).toEqual(value)
    }),
  )

  it.effect("round-trips a primitive string", () =>
    Effect.gen(function* () {
      const wc = yield* toWitCodec(Schema.String)
      const wv = yield* Schema.encodeEffect(wc.codec)("hi")
      const back = yield* Schema.decodeEffect(wc.codec)(wv)
      expect(back).toBe("hi")
    }),
  )
})
