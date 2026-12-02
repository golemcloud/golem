import { readFileSync } from "node:fs"
import { describe, expect, it } from "@effect/vitest"
import { Effect, Option, Result, Schema } from "effect"
import * as Config from "../src/Config.js"
import * as WitTypes from "../src/WitTypes.js"
import { compile } from "../src/WitCodec.js"
import { SchemaRef, type JsonValue } from "../src/SchemaRef.js"
import {
  field,
  schemaGraphsEquivalent,
  schemaType,
  t,
  variantCase,
  type DiscriminatorRule,
  type SchemaGraph,
  type SchemaType,
  type SchemaValue,
} from "../src/internal/schema-model/model.js"
import { schemaGraphFromWit, schemaValueFromWit } from "../src/internal/schema-model/wit.js"

interface CorpusRow {
  id: string
  type: string
  json: JsonValue
  wire?: unknown
}

const corpus = JSON.parse(
  readFileSync(
    new URL("../../../test-data/schema-conformance/types-v1.json", import.meta.url),
    "utf8",
  ),
) as {
  version: number
  defs: { id: string; body: any }[]
  types: Record<string, any>
  values: CorpusRow[]
  errors: CorpusRow[]
}

function discriminator(raw: any): DiscriminatorRule {
  const { rule, value } = raw
  switch (rule) {
    case "field-equals":
      return { tag: rule, val: value }
    case "field-absent":
      return { tag: rule, val: value.fieldName }
    case "prefix":
      return { tag: rule, val: value.prefix }
    case "suffix":
      return { tag: rule, val: value.suffix }
    case "contains":
      return { tag: rule, val: value.substring }
    case "regex":
      return { tag: rule, val: value.regex }
    default:
      throw new Error(`unhandled corpus discriminator: ${rule}`)
  }
}

// This translates independent expectations, not native declarations or values.
function expectedType(raw: any): SchemaType {
  const { kind, value } = raw
  switch (kind) {
    case "ref":
      return t.ref(value.id)
    case "record":
      return t.record(value.fields.map((f: any) => field(f.name, expectedType(f.body))))
    case "variant":
      return t.variant(
        value.cases.map((c: any) => variantCase(c.name, c.payload && expectedType(c.payload))),
      )
    case "union":
      return schemaType({
        tag: "union",
        branches: value.spec.branches.map((b: any) => ({
          tag: b.tag,
          body: expectedType(b.body),
          discriminator: discriminator(b.discriminator),
          metadata: {},
        })),
      })
    case "enum":
      return t.enum(value.cases)
    case "flags":
      return t.flags(value.flags)
    case "tuple":
      return t.tuple(value.elements.map(expectedType))
    case "option":
      return t.option(expectedType(value.inner))
    case "list":
      return t.list(expectedType(value.element))
    case "fixed-list":
      return t.fixedList(expectedType(value.element), value.length)
    case "map":
      return t.map(expectedType(value.key), expectedType(value.value))
    case "result":
      return t.result(expectedType(value.spec.ok), expectedType(value.spec.err))
    case "bool":
    case "s8":
    case "s16":
    case "s32":
    case "s64":
    case "u8":
    case "u16":
    case "u32":
    case "u64":
    case "f32":
    case "f64":
    case "char":
    case "string":
      return schemaType({ tag: kind })
    default:
      throw new Error(`unhandled corpus type: ${kind}`)
  }
}

function structural(value: SchemaValue): unknown {
  const kind = value.tag
  switch (value.tag) {
    case "record":
      return { kind, value: { fields: value.fields.map(structural) } }
    case "tuple":
    case "list":
    case "fixed-list":
      return { kind, value: { elements: value.elements.map(structural) } }
    case "option":
      return { kind, value: { inner: value.value === undefined ? null : structural(value.value) } }
    case "union":
      return { kind, value: { tag: value.unionTag, body: structural(value.body) } }
    case "variant":
      return {
        kind,
        value: {
          case: value.caseIndex,
          ...(value.payload === undefined ? {} : { payload: structural(value.payload) }),
        },
      }
    case "enum":
      return { kind, value: { case: value.caseIndex } }
    case "flags":
      return { kind, value: { bits: value.flags } }
    case "map":
      return {
        kind,
        value: { entries: value.entries.map((e) => [structural(e.key), structural(e.value)]) },
      }
    case "result":
      return { kind, value: { tag: value.result.tag, value: structural(value.result.value!) } }
    case "s64":
    case "u64":
      return { kind, value: String(value.value) }
    case "bool":
    case "s8":
    case "s16":
    case "s32":
    case "u8":
    case "u16":
    case "u32":
    case "f32":
    case "f64":
    case "char":
    case "string":
      return { kind, value: value.value }
    default:
      throw new Error(`unhandled native value: ${kind}`)
  }
}

const Delivery = WitTypes.Variant({
  disabled: undefined,
  mail: Schema.Struct({ address: Schema.String }),
  retry: WitTypes.Uint32,
})
const DeliveryUnion = WitTypes.DiscriminatedUnion([
  {
    tag: "mail",
    schema: Schema.Struct({ kind: Schema.String, address: Schema.String }),
    discriminator: { tag: "field-equals", val: { fieldName: "kind", literal: "mail" } },
  },
  {
    tag: "queue",
    schema: Schema.Struct({ kind: Schema.String, queueName: Schema.String }),
    discriminator: { tag: "field-equals", val: { fieldName: "kind", literal: "queue" } },
  },
])
type Node = { displayName: string; next: Node | null }
const Node: Schema.Codec<Node> = Schema.suspend(() =>
  Schema.Struct({ displayName: Schema.String, next: Schema.NullOr(Node) }),
)

const authored: Record<string, Schema.Codec<any, any>> = {
  bool: Schema.Boolean,
  s8: WitTypes.Int8,
  s16: WitTypes.Int16,
  s32: WitTypes.Int32,
  s64: WitTypes.Int64,
  u8: WitTypes.Uint8,
  u16: WitTypes.Uint16,
  u32: WitTypes.Uint32,
  u64: WitTypes.Uint64,
  f32: WitTypes.Float32,
  f64: Schema.Number,
  char: WitTypes.Char,
  string: Schema.String,
  variant: Delivery,
  "unit-variant": WitTypes.Variant({ disabled: undefined, enabled: undefined }),
  "payload-variant": WitTypes.Variant({
    none: undefined,
    scalar: WitTypes.Int32,
    record: Schema.Struct({ value: WitTypes.Int32 }),
    emptyRecord: Schema.Struct({}),
    emptyTuple: Schema.Tuple([]),
    tuple: Schema.Tuple([WitTypes.Int32]),
    pair: Schema.Tuple([WitTypes.Int32, Schema.String]),
    other: WitTypes.Int32,
  }),
  "nested-union": WitTypes.DiscriminatedUnion([
    {
      tag: "mail",
      schema: Schema.Struct({ kind: Schema.String, delivery: Delivery }),
      discriminator: { tag: "field-equals", val: { fieldName: "kind", literal: "mail" } },
    },
  ]),
  "record-union": DeliveryUnion,
  enum: Schema.Enum({ disabled: "disabled", enabled: "enabled" }),
  flags: WitTypes.Flags(["read", "write", "execute"]),
  tuple: Schema.Tuple([Schema.Option(WitTypes.Uint32), Schema.String]),
  list: Schema.Array(Schema.Option(Delivery)),
  "optional-list": Schema.Option(Schema.Array(Schema.String)),
  "fixed-list": WitTypes.FixedList(WitTypes.Uint8, 2),
  map: WitTypes.Map(Schema.String, WitTypes.Uint32),
  result: Schema.Result(Schema.String, WitTypes.Uint32),
  recursive: Node,
  "prefix-union": WitTypes.DiscriminatedUnion([
    { tag: "mail", schema: Schema.String, discriminator: { tag: "prefix", val: "mail:" } },
    { tag: "queue", schema: Schema.String, discriminator: { tag: "prefix", val: "queue:" } },
  ]),
  "suffix-union": WitTypes.DiscriminatedUnion([
    { tag: "queue", schema: Schema.String, discriminator: { tag: "suffix", val: ".queue" } },
  ]),
  "contains-union": WitTypes.DiscriminatedUnion([
    { tag: "cache", schema: Schema.String, discriminator: { tag: "contains", val: ":cache:" } },
  ]),
  "regex-union": WitTypes.DiscriminatedUnion([
    { tag: "job", schema: Schema.String, discriminator: { tag: "regex", val: "^job-[0-9]+$" } },
  ]),
  "overlap-union": WitTypes.DiscriminatedUnion([
    { tag: "mail", schema: Schema.String, discriminator: { tag: "regex", val: "^mail:.*$" } },
    { tag: "queue", schema: Schema.String, discriminator: { tag: "suffix", val: ".queue" } },
  ]),
  "presence-union": WitTypes.DiscriminatedUnion([
    {
      tag: "configured",
      schema: Schema.Struct({ timeout: Schema.NullOr(WitTypes.Uint32) }),
      discriminator: { tag: "field-equals", val: { fieldName: "timeout" } },
    },
    {
      tag: "inherited",
      schema: Schema.Struct({}),
      discriminator: { tag: "field-absent", val: "timeout" },
    },
  ]),
  record: Schema.Struct({
    displayName: Schema.String,
    delivery: Delivery,
    fallback: Schema.Option(DeliveryUnion),
  }),
}

const nativeValues: Record<string, unknown> = {
  "unit-variant/second": { _tag: "enabled" },
  "payload-variant/none": { _tag: "none" },
  "payload-variant/scalar": { _tag: "scalar", value: 3 },
  "payload-variant/record": { _tag: "record", value: { value: 5 } },
  "payload-variant/empty-record": { _tag: "emptyRecord", value: {} },
  "payload-variant/empty-tuple": { _tag: "emptyTuple", value: [] },
  "payload-variant/tuple": { _tag: "tuple", value: [7] },
  "payload-variant/pair": { _tag: "pair", value: [-2, "retained"] },
  "payload-variant/other": { _tag: "other", value: 3 },
  "nested-union/variant": { kind: "mail", delivery: { _tag: "retry", value: 13 } },
  "bool/false": false,
  "s8/min": -128,
  "s16/max": 32767,
  "s32/min": -2147483648,
  "s64/beyond-js-integer": -9007199254740993n,
  "u8/max": 255,
  "u16/max": 65535,
  "u32/max": 4294967295,
  "u64/max": 18446744073709551615n,
  "f32/fraction": 1.25,
  "f64/fraction": -19.625,
  "char/unicode": "中",
  "string/yaml-boolean-looking": "true",
  "string/empty": "",
  "variant/unit": { _tag: "disabled" },
  "variant/record": { _tag: "mail", value: { address: "ops@example.test" } },
  "variant/zero": { _tag: "retry", value: 0 },
  "union/mail": { kind: "mail", address: "ops@example.test" },
  "union/queue": { kind: "queue", queueName: "jobs" },
  "enum/second": "enabled",
  "flags/asymmetric": [true, false, true],
  "tuple/absent-first-slot": [Option.none(), "retained"],
  "list/optional-slots": [
    Option.some({ _tag: "disabled" }),
    Option.none(),
    Option.some({ _tag: "retry", value: 7 }),
  ],
  "list/empty": [],
  "optional-list/absent": Option.none(),
  "optional-list/present-empty": Option.some([]),
  "fixed-list/positions": [3, 11],
  "map/entry": new Map([["jobs", 7]]),
  "result/ok": Result.succeed("ready"),
  "result/err": Result.fail(7),
  "recursive/finite": { displayName: "outer", next: { displayName: "inner", next: null } },
  "union/prefix-mail": "mail:ops",
  "union/prefix-queue": "queue:jobs",
  "union/suffix": "jobs.queue",
  "union/contains": "app:cache:primary",
  "union/regex": "job-17",
  "union/overlap-mail-only": "mail:ops",
  "union/overlap-queue-only": "jobs.queue",
  "union/presence-null": { timeout: null },
  "union/presence-zero": { timeout: 0 },
  "union/field-absent": {},
  "record/nested-sums": {
    displayName: "nested",
    delivery: { _tag: "retry", value: 9 },
    fallback: Option.some({ kind: "queue", queueName: "backup" }),
  },
}

describe("native Effect type/value corpus", () => {
  it("accounts for every root and native value without skipped authoring rows", () => {
    expect(corpus.version).toBe(1)
    expect(Object.keys(authored).sort()).toEqual(Object.keys(corpus.types).sort())
    expect(Object.keys(nativeValues).sort()).toEqual(corpus.values.map((row) => row.id).sort())
  })

  it.each(Object.keys(authored))(
    "%s exports the independently expected ordinary schema",
    (name) => {
      const codec = Effect.runSync(compile(authored[name]))
      const expected: SchemaGraph = {
        defs: new Map(corpus.defs.map((def) => [def.id, { body: expectedType(def.body) }])),
        root: expectedType(corpus.types[name]),
      }
      expect(schemaGraphsEquivalent(schemaGraphFromWit(codec.schemaGraph), expected)).toBe(true)
    },
  )

  describe("config consumer", () => {
    it.each(Object.keys(authored))(
      "%s exports the independently expected config schema",
      (name) => {
        const compiled = Effect.runSync(
          Config.compileConfig({ setting: Config.static(authored[name]) }, name),
        )
        const expected: SchemaGraph = {
          defs: new Map(corpus.defs.map((def) => [def.id, { body: expectedType(def.body) }])),
          root: expectedType(corpus.types[name]),
        }
        expect(schemaGraphsEquivalent(compiled.leaves[0].declarationGraph, expected)).toBe(true)
        expect(
          schemaGraphsEquivalent(
            schemaGraphFromWit(compiled.leaves[0].codec.schemaGraph),
            expected,
          ),
        ).toBe(true)
      },
    )
  })

  it.each(corpus.values)("$id encodes/decodes the independently authored native value", (row) => {
    const codec = Effect.runSync(compile(authored[row.type]))
    const ref = new SchemaRef(codec.schemaGraph)
    const native = nativeValues[row.id]
    const encoded = Effect.runSync(codec.encode(native))
    expect.soft(structural(schemaValueFromWit(encoded))).toEqual(row.wire)
    expect(ref.unpackJson(encoded)).toEqual(row.json)
    expect(Effect.runSync(codec.decode(ref.packJson(row.json)))).toEqual(native)
    expect(Effect.runSync(codec.decode(encoded))).toEqual(native)
  })

  it.each(corpus.errors)("$id rejects the noncanonical input", (row) => {
    const codec = Effect.runSync(compile(authored[row.type]))
    expect(() => new SchemaRef(codec.schemaGraph).packJson(row.json)).toThrow()
  })
})
