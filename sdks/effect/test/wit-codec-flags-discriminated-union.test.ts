import { describe, expect, it } from "@effect/vitest"
import { Effect, Result, Schema } from "effect"
import { compile, toWitCodec, UnsupportedSchemaError } from "../src/WitCodec.js"
import { DiscriminatedUnion, Flags, Variant } from "../src/WitTypes.js"

const run = Effect.runPromise

describe("public flags and discriminated-union schemas", () => {
  it("preserves Variant record and excess-property validation in both directions", () => {
    const schema = Variant({ off: undefined, count: Schema.Number })
    const input = { _tag: "count", value: 7, extra: true }
    const array = Object.assign([], { _tag: "count", value: 7 })
    const empty = { _tag: "off", extra: true }
    const symbol = { _tag: "count", value: 7, [Symbol("extra")]: true }
    const hidden = Object.defineProperty({ _tag: "count", value: 7 }, "extra", { value: true })
    const getter = {
      _tag: "count",
      value: 7,
      get extra() {
        throw new Error("undeclared getter")
      },
    }
    for (const parse of [Schema.decodeUnknownEffect(schema), Schema.encodeUnknownEffect(schema)]) {
      expect(Effect.runSync(parse(input))).toEqual({ _tag: "count", value: 7 })
      expect(Effect.runSync(parse(getter))).toEqual({ _tag: "count", value: 7 })
      expect(Result.isFailure(Effect.runSync(Effect.result(parse(array))))).toBe(true)
    }
    for (const parse of [
      Schema.decodeUnknownEffect(schema, { onExcessProperty: "error" }),
      Schema.encodeUnknownEffect(schema, { onExcessProperty: "error" }),
    ]) {
      expect(Result.isFailure(Effect.runSync(Effect.result(parse(input))))).toBe(true)
      expect(Result.isFailure(Effect.runSync(Effect.result(parse(empty))))).toBe(true)
      expect(Result.isFailure(Effect.runSync(Effect.result(parse(symbol))))).toBe(true)
      expect(Effect.runSync(parse(hidden))).toEqual({ _tag: "count", value: 7 })
      expect(Effect.runSync(parse({ _tag: "count", value: 7 }))).toEqual({
        _tag: "count",
        value: 7,
      })
    }
  })

  it("reads declared Variant getters but ignores ambient selectors and payloads", () => {
    const schema = Variant({
      off: undefined,
      count: Schema.Number,
      maybe: Schema.UndefinedOr(Schema.Number),
    })
    const ordinary = Effect.runSync(toWitCodec(schema))
    const compiled = Effect.runSync(compile(schema))
    class Count {
      get _tag() {
        return "count" as const
      }
      get value() {
        return 7
      }
    }
    expect(Effect.runSync(compiled.decode(Effect.runSync(compiled.encode(new Count()))))).toEqual({
      _tag: "count",
      value: 7,
    })
    const probe = (encode: (input: never) => Effect.Effect<unknown, Schema.SchemaError>) => ({
      missing: Effect.runSync(Effect.result(encode({} as never))),
      off: Effect.runSync(Effect.result(encode({ _tag: "off" } as never))),
      count: Effect.runSync(Effect.result(encode({ _tag: "count" } as never))),
      maybe: Effect.runSync(Effect.result(encode({ _tag: "maybe", value: undefined } as never))),
    })
    const encoders = [
      Schema.encodeEffect(schema),
      Schema.encodeEffect(ordinary.codec),
      compiled.encode,
    ]
    for (const [name, value] of [
      ["_tag", "off"],
      ["value", 42],
    ] as const) {
      const original = Object.getOwnPropertyDescriptor(Object.prototype, name)
      let outcomes: ReturnType<typeof probe>[]
      try {
        Object.defineProperty(Object.prototype, name, { configurable: true, writable: true, value })
        outcomes = encoders.map(probe)
      } finally {
        if (original) Object.defineProperty(Object.prototype, name, original)
        else Reflect.deleteProperty(Object.prototype, name)
      }
      for (const outcome of outcomes) {
        expect(Result.isFailure(outcome.missing)).toBe(true)
        expect(Result.isSuccess(outcome.off)).toBe(true)
        expect(Result.isFailure(outcome.count)).toBe(true)
        expect(Result.isSuccess(outcome.maybe)).toBe(true)
      }
      const direct = outcomes[2]!.maybe
      if (Result.isSuccess(direct))
        expect(Effect.runSync(compiled.decode(direct.success as never))).toEqual({
          _tag: "maybe",
          value: undefined,
        })
    }
    const transformed = Variant({ text: Schema.NumberFromString })
    expect(Effect.runSync(Schema.encodeEffect(transformed)({ _tag: "text", value: 7 }))).toEqual({
      _tag: "text",
      value: "7",
    })
    expect(
      Effect.runSync(Schema.decodeUnknownEffect(transformed)({ _tag: "text", value: "7" })),
    ).toEqual({
      _tag: "text",
      value: 7,
    })
  })

  it("preserves prototype-declared tagged-variant payloads", async () => {
    const schema = Schema.Union([
      Schema.Struct({ _tag: Schema.Literal("Ready"), name: Schema.String }),
      Schema.Struct({ _tag: Schema.Literal("Empty") }),
    ])
    class Input {
      get _tag() {
        return "Ready" as const
      }
      get name() {
        return "Alice"
      }
      get unrelated() {
        throw new Error("undeclared getter")
      }
    }
    const ordinary = await run(toWitCodec(schema))
    const compiled = await run(compile(schema))
    const encoded = await run(Schema.encodeEffect(ordinary.codec)(new Input()))
    const decoded = await run(Schema.decodeEffect(ordinary.codec)(encoded))
    const direct = await run(compiled.decode(await run(compiled.encode(new Input()))))
    for (const output of [decoded, direct])
      expect(output).toStrictEqual({ _tag: "Ready", name: "Alice" })
  })

  it("preserves declared __proto__ fields on ordinary and direct record paths", async () => {
    for (const [schema, input] of [
      [
        Schema.Struct({ ["__proto__"]: Schema.Struct({ key: Schema.String }) }),
        { ["__proto__"]: { key: "own" } },
      ],
      [
        Schema.Struct({ ["__proto__"]: Schema.UndefinedOr(Schema.String) }),
        { ["__proto__"]: undefined },
      ],
      [Schema.Struct({ ["__proto__"]: Schema.optionalKey(Schema.String) }), {}],
    ] as const) {
      const ordinary = await run(toWitCodec(schema))
      const compiled = await run(compile(schema))
      const encoded = await run(Schema.encodeEffect(ordinary.codec)(input as never))
      const decoded = await run(Schema.decodeEffect(ordinary.codec)(encoded))
      const direct = await run(compiled.decode(await run(compiled.encode(input as never))))
      for (const output of [decoded, direct]) {
        expect(output).toEqual(input)
        expect(Object.hasOwn(output, "__proto__")).toBe(Object.hasOwn(input, "__proto__"))
        expect(Object.getPrototypeOf(output)).toBe(Object.prototype)
      }
    }
  })

  it("compiles and round-trips flags through the public wire codec", async () => {
    const compiled = await run(compile(Flags(["read", "write"])))
    expect(compiled.graph.root.body).toMatchObject({ tag: "flags", names: ["read", "write"] })
    const encoded = await run(compiled.encode([true, false]))
    expect(await run(compiled.decode(encoded))).toEqual([true, false])
    await expect(run(compiled.encode([true] as any))).rejects.toBeDefined()

    const malformed = structuredClone(encoded)
    ;(malformed.valueNodes[malformed.root] as any).val = [true]
    await expect(run(compiled.decode(malformed))).rejects.toBeDefined()
  })

  it("compiles, selects, and round-trips explicit discriminators", async () => {
    const schema = DiscriminatedUnion([
      {
        tag: "ssh",
        schema: Schema.String.pipe(Schema.check(Schema.isStartingWith("ssh://"))),
        discriminator: { tag: "prefix", val: "ssh://" },
      },
      {
        tag: "circle",
        schema: Schema.Struct({ kind: Schema.Literal("circle"), radius: Schema.Number }),
        discriminator: {
          tag: "field-equals",
          val: { fieldName: "kind", literal: "circle" },
        },
      },
    ])
    const compiled = await run(compile(schema))
    expect(compiled.graph.root.body.tag).toBe("union")
    for (const value of ["ssh://host", { kind: "circle", radius: 2 }] as const) {
      const encoded = await run(compiled.encode(value))
      expect(await run(compiled.decode(encoded))).toEqual(value)
    }
  })

  it("rejects duplicate tags and overlapping discriminators at compilation", async () => {
    const invalid = (branches: Parameters<typeof DiscriminatedUnion>[0]) =>
      run(Effect.result(compile(DiscriminatedUnion(branches))))
    const duplicate = await invalid([
      { tag: "x", schema: Schema.String, discriminator: { tag: "prefix", val: "a" } },
      { tag: "x", schema: Schema.String, discriminator: { tag: "prefix", val: "b" } },
    ])
    const overlap = await invalid([
      { tag: "a", schema: Schema.String, discriminator: { tag: "prefix", val: "a" } },
      { tag: "b", schema: Schema.String, discriminator: { tag: "suffix", val: "b" } },
    ])
    for (const result of [duplicate, overlap]) {
      expect(Result.isFailure(result)).toBe(true)
      expect(Result.isFailure(result) && result.failure).toBeInstanceOf(UnsupportedSchemaError)
    }
  })

  it("rejects asymmetric selected-branch values while decoding", async () => {
    const schema = DiscriminatedUnion([
      { tag: "a", schema: Schema.String, discriminator: { tag: "prefix", val: "a:" } },
      { tag: "b", schema: Schema.String, discriminator: { tag: "prefix", val: "b:" } },
    ])
    const compiled = await run(compile(schema))
    const encoded = await run(compiled.encode("a:value"))
    const node = encoded.valueNodes[encoded.root] as any
    node.val = { tag: "b", body: node.val.body }
    const decoded = await run(Effect.result(compiled.decode(encoded)))
    expect(Result.isFailure(decoded) && decoded.failure).toBeInstanceOf(Schema.SchemaError)
    const unmatched = await run(Effect.result(compiled.encode("c:value")))
    expect(Result.isFailure(unmatched) && unmatched.failure).toBeInstanceOf(Schema.SchemaError)
  })
})
