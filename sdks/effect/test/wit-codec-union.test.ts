import { describe, it, expect } from "@effect/vitest"
import { Effect, Result, Schema } from "effect"
import { toWitCodec, UnsupportedSchemaError } from "../src/WitCodec.js"
import { Int32, withVariantCaseName } from "../src/WitTypes.js"

const compile = (s: Schema.Top) => toWitCodec(s as any)

const tryCompile = (s: Schema.Top) =>
  Effect.result(toWitCodec(s as any)) as Effect.Effect<
    Result.Result<unknown, UnsupportedSchemaError>
  >

const roundtrip = (s: Schema.Top, v: unknown) =>
  Effect.gen(function* () {
    const wc = yield* compile(s)
    const codec = wc.codec as Schema.Codec<any, any, never, never>
    const sv = yield* Schema.encodeEffect(codec)(v)
    const back = yield* Schema.decodeEffect(codec)(sv)
    return { wc, sv, back }
  })

describe("Schema.Union → WIT variant", () => {
  it.effect("rejects unnamed payload sums", () =>
    Effect.gen(function* () {
      const U = Schema.Union([Schema.String, Schema.Number])
      const result = yield* tryCompile(U)
      expect(Result.isFailure(result)).toBe(true)
      expect(Result.isFailure(result) ? result.failure.reason : "").toMatch(/explicit case names/)
    }),
  )

  it.effect("withVariantCaseName supplies stable case names", () =>
    Effect.gen(function* () {
      const U = Schema.Union([
        Schema.String.pipe(withVariantCaseName("text")),
        Schema.Number.pipe(withVariantCaseName("count")),
      ])
      const wc = yield* compile(U)
      const root = wc.graph.root.body
      expect(root?.tag).toBe("variant")
      expect((root as any).cases.map((c: any) => c.name)).toEqual(["text", "count"])
    }),
  )

  it.effect("selects a uniquely matching named payload, then round-trips", () =>
    Effect.gen(function* () {
      const U = Schema.Union([
        Schema.String.pipe(withVariantCaseName("text")),
        Int32.pipe(withVariantCaseName("count")),
      ])
      const a = yield* roundtrip(U, "hi")
      expect(a.back).toBe("hi")
      expect((a.sv as any).caseIndex).toBe(0)

      const b = yield* roundtrip(U, 42)
      expect(b.back).toBe(42)
      expect((b.sv as any).caseIndex).toBe(1)
    }),
  )

  it.effect("supports unit cases via Null inside a >= 2-real-member union", () =>
    Effect.gen(function* () {
      const U = Schema.Union([
        Schema.String.pipe(withVariantCaseName("text")),
        Schema.Number.pipe(withVariantCaseName("count")),
        Schema.Null.pipe(withVariantCaseName("nothing")),
      ])
      const wc = yield* compile(U)
      const root = wc.graph.root.body as any
      // 'nothing' has no payload (payload undefined).
      expect(root.cases.map((c: any) => c.name)).toEqual(["text", "count", "nothing"])
      expect(root.cases[2].payload).toBeUndefined()

      const a = yield* roundtrip(U, "x")
      expect(a.back).toBe("x")

      // Null members round-trip to null.
      const r = yield* roundtrip(U, null)
      expect(r.back).toBeNull()
    }),
  )

  it.effect("rejects ambiguous unions (two strings)", () =>
    Effect.gen(function* () {
      const U = Schema.Union([Schema.String, Schema.String])
      const r = yield* tryCompile(U)
      expect(Result.isFailure(r)).toBe(true)
      expect(Result.isFailure(r) ? r.failure : null).toBeInstanceOf(UnsupportedSchemaError)
      expect(Result.isFailure(r) ? r.failure?.reason : null).toMatch(/ambiguous union/)
    }),
  )

  it.effect("rejects duplicate object members without _tag", () =>
    Effect.gen(function* () {
      const U = Schema.Union([
        Schema.Struct({ x: Schema.Number }),
        Schema.Struct({ y: Schema.String }),
      ])
      const r = yield* tryCompile(U)
      expect(Result.isFailure(r)).toBe(true)
      expect(Result.isFailure(r) ? r.failure?.reason : null).toMatch(/object members/)
    }),
  )

  it.effect("rejects duplicate variant case names", () =>
    Effect.gen(function* () {
      const U = Schema.Union([
        Schema.String.pipe(withVariantCaseName("foo")),
        Schema.Number.pipe(withVariantCaseName("foo")),
      ])
      const r = yield* tryCompile(U)
      expect(Result.isFailure(r)).toBe(true)
      expect(Result.isFailure(r) ? r.failure?.reason : null).toMatch(/duplicate variant case name/)
    }),
  )

  it.effect("still recognises a tagged-union before the generic fallback", () =>
    Effect.gen(function* () {
      const U = Schema.TaggedUnion({
        memory: {},
        local: { path: Schema.String },
      })
      const wc = yield* compile(U)
      const root = wc.graph.root.body as any
      expect(root.tag).toBe("variant")
      expect(root.cases.map((c: any) => c.name)).toEqual(["memory", "local"])
      const r = yield* roundtrip(U, { _tag: "local", path: "/tmp" })
      expect(r.back).toEqual({ _tag: "local", path: "/tmp" })
    }),
  )

  it.effect("rejects primitive ⇄ literal overlap", () =>
    Effect.gen(function* () {
      const U = Schema.Union([Schema.String, Schema.Literal("x")])
      const r = yield* tryCompile(U)
      expect(Result.isFailure(r)).toBe(true)
      expect(Result.isFailure(r) ? r.failure?.reason : null).toMatch(
        /primitive .* overlaps a literal/,
      )
    }),
  )

  it.effect("rejects mixing plain object with tagged object", () =>
    Effect.gen(function* () {
      const U = Schema.Union([
        Schema.Struct({ x: Schema.Number }),
        Schema.Struct({ _tag: Schema.Literal("named"), name: Schema.String }),
      ])
      const r = yield* tryCompile(U)
      expect(Result.isFailure(r)).toBe(true)
      expect(Result.isFailure(r) ? r.failure?.reason : null).toMatch(
        /mix plain object members with `_tag`/,
      )
    }),
  )

  it.effect("rejects unions containing typed arrays (unknown shape)", () =>
    Effect.gen(function* () {
      const { Uint8ArraySchema } = yield* Effect.promise(() => import("../src/WitTypes.js"))
      const U = Schema.Union([Uint8ArraySchema as any, Schema.String])
      const r = yield* tryCompile(U)
      expect(Result.isFailure(r)).toBe(true)
      expect(Result.isFailure(r) ? r.failure?.reason : null).toMatch(/shape cannot be classified/)
    }),
  )

  it.effect("Null | Undefined | T does NOT collapse to option, falls to variant", () =>
    Effect.gen(function* () {
      const U = Schema.Union([
        Schema.Null.pipe(withVariantCaseName("null")),
        Schema.Undefined.pipe(withVariantCaseName("absent")),
        Schema.String.pipe(withVariantCaseName("text")),
      ])
      const wc = yield* compile(U)
      expect(wc.graph.root.body.tag).toBe("variant")
      // round-trips for both empties and the real value
      expect((yield* roundtrip(U, "x")).back).toBe("x")
      expect((yield* roundtrip(U, null)).back).toBeNull()
      expect((yield* roundtrip(U, undefined)).back).toBeUndefined()
    }),
  )

  it.effect("Schema.Option still emits option-type (not collapsed by toEncoded)", () =>
    Effect.gen(function* () {
      const wc = yield* compile(Schema.Option(Schema.String))
      expect(wc.graph.root.body.tag).toBe("option")
    }),
  )

  it.effect("Schema.Result still emits result-type", () =>
    Effect.gen(function* () {
      const wc = yield* compile(Schema.Result(Schema.Number, Schema.String))
      expect(wc.graph.root.body.tag).toBe("result")
    }),
  )

  it.effect("rejects optional _tag from being treated as discriminator", () =>
    Effect.gen(function* () {
      const U = Schema.Union([
        Schema.Struct({
          _tag: Schema.optionalKey(Schema.Literal("x")),
          a: Schema.Number,
        }),
        Schema.Struct({
          _tag: Schema.optionalKey(Schema.Literal("y")),
          b: Schema.String,
        }),
      ])
      // Both optional-tag structs become plain objects → rejected as
      // ambiguous plain object members.
      const r = yield* tryCompile(U)
      expect(Result.isFailure(r)).toBe(true)
    }),
  )

  it.effect("mixed union: string | object-with-tag round-trips", () =>
    Effect.gen(function* () {
      const U = Schema.Union([
        Schema.String.pipe(withVariantCaseName("text")),
        Schema.Struct({ _tag: Schema.Literal("named"), name: Schema.String }).pipe(
          withVariantCaseName("named"),
        ),
      ])
      const a = yield* roundtrip(U, "raw")
      expect(a.back).toBe("raw")
      const b = yield* roundtrip(U, { _tag: "named", name: "x" } as const)
      expect(b.back).toEqual({ _tag: "named", name: "x" })
    }),
  )
})
