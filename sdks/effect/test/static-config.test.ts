import { readFileSync } from "node:fs"
import { beforeEach, describe, expect, it } from "@effect/vitest"
import { Effect, Layer, Schema } from "effect"
import * as Config from "../src/Config.js"
import { ConfigClient } from "../src/host/ConfigClient.js"
import { SecretsLive } from "../src/host/SecretsClient.js"
import { ConfigOwner } from "../src/internal/compiledConfig.js"
import { configGraph } from "../src/internal/configSchema.js"
import { guest, loadSnapshot, saveSnapshot } from "../src/internal/guest.js"
import { __resetAgents, defineAgent } from "../src/Agent.js"
import { method } from "../src/Method.js"
import { SchemaRef, type JsonValue } from "../src/SchemaRef.js"
import {
  emptyMetadata,
  field,
  schemaGraphsEquivalent,
  schemaType,
  t,
  v,
  type SchemaType,
} from "../src/internal/schema-model/model.js"
import {
  schemaGraphFromWit,
  schemaValueFromWit,
  schemaValueToWit,
} from "../src/internal/schema-model/wit.js"
import { DiscriminatedUnion, Int32, Uint32, Map as MapSchema, metadata } from "../src/WitTypes.js"
import { compile, UnsupportedSchemaError } from "../src/WitCodec.js"
import { StaticDefaultsConfig } from "../../../test-components/permissions-effect/src/static-config.js"
import { __resetGetConfigValueImpl, __setGetConfigValueImpl } from "./mocks/golem-agent-host.js"
import { __setCaller } from "./mocks/golem-agent-invocation-context.js"
import { __setEnvironment } from "./mocks/wasi-cli-environment.js"

const corpus = JSON.parse(
  readFileSync(new URL("../../../test-data/config-conformance/v1.json", import.meta.url), "utf8"),
)
const principal = { tag: "anonymous" } as const
const empty = () => schemaValueToWit(v.record([]))

// Translate only the native schema kinds used by this hand-authored corpus.
const corpusType = (node: any): SchemaType => {
  const value = node.value
  switch (node.kind) {
    case "ref":
      return t.ref(value.id)
    case "record":
      return t.record(value.fields.map((entry: any) => field(entry.name, corpusType(entry.body))))
    case "tuple":
      return t.tuple(value.elements.map(corpusType))
    case "option":
      return t.option(corpusType(value.inner))
    case "list":
      return t.list(corpusType(value.element))
    case "union":
      return t.union(
        value.spec.branches.map((branch: any) => ({
          tag: branch.tag,
          body: corpusType(branch.body),
          metadata: emptyMetadata(),
          discriminator: {
            tag: branch.discriminator.rule,
            val:
              branch.discriminator.rule === "prefix"
                ? branch.discriminator.value.prefix
                : branch.discriminator.value,
          },
        })),
      )
    case "string":
    case "bool":
    case "u32":
    case "s32":
      return schemaType({ tag: node.kind })
    default:
      throw new Error(`Unmapped corpus kind: ${node.kind}`)
  }
}

interface Node {
  readonly displayName: string
  readonly next: Node | null
}
const Node: Schema.Codec<Node> = Schema.suspend(() =>
  Schema.Struct({
    displayName: Schema.String,
    next: Schema.NullOr(Node),
  }),
)

const schemaFields: Record<string, Config.ConfigFields> = {
  reference: StaticDefaultsConfig.fields,
  recursive: {
    tree: Config.static(Node, {
      defaultValue: { displayName: "outer", next: { displayName: "inner", next: null } },
    }),
  },
  canonicalName: { maxChars: Config.static(Uint32, { defaultValue: 19 }) },
  optionalDefault: {
    optional: Config.static(Schema.NullOr(Schema.String), { defaultValue: "from-code" }),
  },
  emptyValues: {
    enabled: Config.static(Schema.Boolean, { defaultValue: true }),
    names: Config.static(Schema.Array(Schema.String), { defaultValue: ["from-code"] }),
    label: Config.static(Schema.String, { defaultValue: "from-code" }),
  },
  recordUnion: {
    delivery: Config.static(
      DiscriminatedUnion([
        {
          tag: "mail",
          schema: Schema.Struct({
            kind: Schema.String,
            address: Schema.String,
            attempts: Uint32,
          }),
          discriminator: { tag: "field-equals", val: { fieldName: "kind", literal: "mail" } },
        },
        {
          tag: "queue",
          schema: Schema.Struct({ kind: Schema.String, queueName: Schema.String }),
          discriminator: { tag: "field-equals", val: { fieldName: "kind", literal: "queue" } },
        },
      ]),
      { defaultValue: { kind: "mail", address: "ops@example.test", attempts: 3 } },
    ),
  },
}

describe("portable static config", () => {
  beforeEach(async () => {
    await __resetAgents()
    __resetGetConfigValueImpl()
    __setCaller(principal)
  })

  it.effect("exports schema-equivalent declarations and defaults from the independent corpus", () =>
    Effect.gen(function* () {
      for (const [name, fields] of Object.entries(schemaFields)) {
        const compiled = yield* Config.compileConfig(fields, name)
        const expected = corpus.schemas[name]
        expect(compiled.leaves.map((leaf) => leaf.path)).toEqual(
          expected.declarations.map((declaration: any) => declaration.path),
        )
        for (const [index, leaf] of compiled.leaves.entries()) {
          const declaration = expected.declarations[index]
          const graph = {
            defs: new Map<string, { body: SchemaType }>(
              (expected.graph.defs ?? []).map((definition: any) => [
                definition.id,
                { body: corpusType(definition.body) },
              ]),
            ),
            root: corpusType(declaration.value_type),
          }
          expect(
            schemaGraphsEquivalent(leaf.declarationGraph, graph),
            `${name}/${leaf.path.join("/")}`,
          ).toBe(true)
          expect(leaf.source).toBe("local")
          expect(
            leaf.defaultValue === undefined
              ? undefined
              : SchemaRef.fromImmutableGraph(
                  leaf.declarationGraph,
                  leaf.declarationGraph.root,
                ).unpackJson(leaf.defaultValue),
          ).toEqual(
            declaration.default_value === undefined
              ? undefined
              : JSON.parse(declaration.default_value),
          )
        }
      }
      const compiled = yield* Config.compileConfig(
        {
          absent: Config.static(Schema.NullOr(Schema.String)),
          explicit: Config.static(Schema.NullOr(Schema.String), { defaultValue: null }),
        },
        "null",
      )
      expect(compiled.declarations([0, 1]).map((declaration) => declaration.defaultValue)).toEqual([
        undefined,
        schemaValueToWit(v.option(undefined)),
      ])
      const agent = guest
        .discoverAgentTypes()
        .find((agent) => agent.typeName === "EffectStaticDefaultsAgent")!
      const reference = yield* StaticDefaultsConfig.__compile()
      expect(
        agent.config.map((declaration) =>
          declaration.defaultValue === undefined
            ? undefined
            : new SchemaRef(agent.schema, declaration.valueType).unpackJson(
                declaration.defaultValue,
              ),
        ),
      ).toEqual(
        corpus.schemas.reference.declarations.map((declaration: any) =>
          declaration.default_value === undefined
            ? undefined
            : JSON.parse(declaration.default_value),
        ),
      )
      for (const [index, declaration] of agent.config.entries()) {
        expect(declaration.path).toEqual(reference.leaves[index]!.path)
        expect(
          schemaGraphsEquivalent(
            schemaGraphFromWit({ ...agent.schema, root: declaration.valueType }),
            reference.leaves[index]!.declarationGraph,
          ),
        ).toBe(true)
      }
    }),
  )

  it.effect(
    "decodes every successful static corpus result without resolving or remerging it in the SDK",
    () =>
      Effect.gen(function* () {
        for (const test of corpus.staticCases) {
          if (test.expected === undefined || schemaFields[test.schema] === undefined) continue
          const compiled = yield* Config.compileConfig(schemaFields[test.schema]!, test.id)
          for (const leaf of compiled.leaves) {
            const expected = test.expected[leaf.path[0]!]
            const ref = new SchemaRef(leaf.codec.schemaGraph)
            const tree = ref.packJson(expected)
            const value = yield* leaf.codec.decode(tree) as Effect.Effect<
              unknown,
              Schema.SchemaError
            >
            expect(
              ref.unpackJson(
                yield* leaf.codec.encode(value) as Effect.Effect<any, Schema.SchemaError>,
              ),
              test.id,
            ).toEqual(expected)
          }
        }
      }),
  )

  it.effect("projects ordinary and secret config graphs with the same naming rules", () =>
    Effect.gen(function* () {
      const fields = {
        API_KEY: Schema.Array(Schema.Struct({ HTTPServer: Schema.String })),
        credentials: Schema.Redacted(Schema.Struct({ baseURL: Schema.String })),
      }
      const compiled = yield* Config.compileConfig(fields, "native names")
      expect(compiled.leaves.map((leaf) => leaf.path)).toEqual([["apiKey"], ["credentials"]])
      const local = compiled.leaves[0]!
      const localValue = [{ HTTPServer: "native" }]
      const encoded = yield* local.codec.encode(localValue) as Effect.Effect<
        any,
        Schema.SchemaError
      >
      expect(new SchemaRef(local.codec.schemaGraph).unpackJson(encoded)).toEqual([
        { httpServer: "native" },
      ])
      expect(
        yield* local.codec.decode(encoded) as Effect.Effect<unknown, Schema.SchemaError>,
      ).toEqual(localValue)
      const secret = compiled.leaves[1]!
      const secretValue = yield* secret.codec.encode({ baseURL: "native" }) as Effect.Effect<
        any,
        Schema.SchemaError
      >
      expect(new SchemaRef(secret.codec.schemaGraph).unpackJson(secretValue)).toEqual({
        baseUrl: "native",
      })
      expect(
        (yield* Effect.result(
          Config.compileConfig(
            {
              values: Schema.Array(
                Schema.Struct({ API_KEY: Schema.String, apiKey: Schema.String }),
              ),
            },
            "collision",
          ),
        ))._tag,
      ).toBe("Failure")
    }),
  )

  it.effect("discovers independently compiled recursive static leaves", () =>
    Effect.gen(function* () {
      interface CountNode {
        readonly count: number
        readonly next: CountNode | null
      }
      const CountNode: Schema.Codec<CountNode> = Schema.suspend(() =>
        Schema.Struct({ count: Uint32, next: Schema.NullOr(CountNode) }),
      )
      const Settings = Config.defineConfig("Recursive.Leaves", {
        labels: Config.static(Node),
        counts: Config.static(CountNode),
      })
      defineAgent({
        name: "RecursiveLeavesAgent",
        id: {},
        config: Settings,
        methods: {},
      }).implement({ init: () => Effect.void, methods: () => ({}) })
      const compiled = yield* Settings.__compile()
      const values = yield* Config.encodeOverrides(compiled, {
        labels: { displayName: "outer", next: { displayName: "inner", next: null } },
        counts: { count: 29, next: { count: 7, next: null } },
      })
      const metadata = guest
        .discoverAgentTypes()
        .find((agent) => agent.typeName === "RecursiveLeavesAgent")!
      for (const value of values) {
        const declaration = metadata.config.find((entry) => entry.path[0] === value.path[0])!
        expect(
          new SchemaRef(metadata.schema, declaration.valueType).unpackJson(value.value.value),
        ).toEqual(
          value.path[0] === "labels"
            ? { displayName: "outer", next: { displayName: "inner", next: null } }
            : { count: 29, next: { count: 7, next: null } },
        )
      }
    }),
  )

  it.effect("rejects projection-induced field-absent collisions without a default", () =>
    Effect.gen(function* () {
      const Choice = DiscriminatedUnion([
        {
          tag: "selected",
          schema: Schema.Struct({ foo_bar: Schema.String }),
          discriminator: { tag: "field-equals", val: { fieldName: "foo_bar", literal: "x" } },
        },
        {
          tag: "fallback",
          schema: Schema.Struct({ fooBar: Schema.String }),
          discriminator: { tag: "field-absent", val: "foo_bar" },
        },
      ])
      const result = yield* Effect.result(
        Config.compileConfig({ choice: Config.static(Choice) }, "collision"),
      )
      expect(result._tag).toBe("Failure")
      if (result._tag === "Failure") expect(result.failure).toBeInstanceOf(UnsupportedSchemaError)
    }),
  )

  it.effect(
    "projects example metadata and case names without changing native schemas or data keys",
    () =>
      Effect.gen(function* () {
        const Child = Schema.Struct({ HTTPServer: Schema.String }).pipe(
          Schema.annotate({ examples: [{ HTTPServer: "HTTPServer" }] }),
        )
        const Example = Schema.Struct({
          NestedValue: Child,
          Entries: MapSchema(Schema.String, Child),
          Mode: Schema.Literals(["SEND_MAIL", "NO_TOKEN"]),
        })
        const expected = {
          nestedValue: { httpServer: "unchanged" },
          entries: [["API_KEY", { httpServer: "SEND_MAIL" }]],
          mode: "sendMail",
        }
        const CanonicalExample = Example.pipe(
          metadata({
            examples: [
              JSON.stringify({
                NestedValue: { HTTPServer: "unchanged" },
                Entries: [["API_KEY", { HTTPServer: "SEND_MAIL" }]],
                Mode: "SEND_MAIL",
              }),
            ],
          }),
        )
        const Variant = Schema.Union([
          Schema.TaggedStruct("SEND_MAIL", { HTTPServer: Schema.String }),
          Schema.TaggedStruct("NO_TOKEN", {}),
        ]).pipe(metadata({ examples: ['{"SEND_MAIL":{"HTTPServer":"SEND_MAIL"}}'] }))
        const Union = DiscriminatedUnion([
          {
            tag: "mail",
            schema: Child,
            discriminator: {
              tag: "field-equals",
              val: { fieldName: "HTTPServer", literal: "HTTPServer" },
            },
          },
          {
            tag: "fallback",
            schema: Schema.String,
            discriminator: { tag: "prefix", val: "fallback:" },
          },
        ])
        const ordinary = yield* compile(CanonicalExample)
        const before = JSON.stringify(ordinary.graph.root.metadata.examples)
        const compiled = yield* Config.compileConfig(
          {
            HTTP2Server: Config.static(CanonicalExample),
            delivery: Config.static(Variant),
            route: Config.static(Union),
          },
          "examples",
        )
        expect(compiled.leaves[0]!.path).toEqual(["http2Server"])
        const graph = compiled.leaves[0]!.declarationGraph
        const example = JSON.parse(graph.root.metadata.examples[0]!)
        expect(example).toEqual(expected)
        const ref = SchemaRef.fromImmutableGraph(graph, graph.root)
        expect(ref.validateJson(example).success).toBe(true)
        if (graph.root.body.tag !== "record") throw new Error("expected a record")
        const nested = graph.root.body.fields[0]!.body
        expect(nested.metadata.examples.map((text) => JSON.parse(text))).toEqual([
          { httpServer: "HTTPServer" },
        ])
        expect(
          SchemaRef.fromImmutableGraph(graph, nested).validateJson(
            JSON.parse(nested.metadata.examples[0]!),
          ).success,
        ).toBe(true)
        const choice = compiled.leaves[1]!.declarationGraph
        expect(choice.root.metadata.examples.map((text) => JSON.parse(text))).toEqual([
          { sendMail: { httpServer: "SEND_MAIL" } },
        ])
        expect(
          SchemaRef.fromImmutableGraph(choice, choice.root).validateJson(
            JSON.parse(choice.root.metadata.examples[0]!),
          ).success,
        ).toBe(true)
        const route = compiled.leaves[2]!.declarationGraph
        if (route.root.body.tag !== "union") throw new Error("expected a union")
        const branch = route.root.body.branches[0]!
        expect(branch.metadata.examples.map((text) => JSON.parse(text))).toEqual([
          { httpServer: "HTTPServer" },
        ])
        expect(
          SchemaRef.fromImmutableGraph(route, branch.body).validateJson(
            JSON.parse(branch.metadata.examples[0]!),
          ).success,
        ).toBe(true)
        expect(
          JSON.stringify((yield* compile(CanonicalExample)).graph.root.metadata.examples),
        ).toBe(before)
        for (const schema of [
          Schema.Literals(["API_KEY", "apiKey"]),
          Schema.Union([
            Schema.TaggedStruct("API_KEY", { count: Uint32 }),
            Schema.TaggedStruct("apiKey", {}),
          ]),
        ]) {
          expect(
            (yield* Effect.result(
              Config.compileConfig({ choice: Config.static(schema) }, "case collision"),
            ))._tag,
          ).toBe("Failure")
        }
      }),
  )

  it("rejects config examples outside the shared JSON Unicode and nesting limits", () => {
    const string = t.string()
    string.metadata.examples = ['"\\ud800"']
    expect(() => configGraph({ root: string, defs: new Map() }, "unicode")).toThrow(
      /unpaired surrogates/,
    )
    const node = t.record([field("child_nodes", t.list(t.ref("Node")))])
    const graph = { root: node, defs: new Map([["Node", { body: node }]]) }
    const nested = (levels: number): JsonValue =>
      levels === 0 ? { child_nodes: [] } : { child_nodes: [nested(levels - 1)] }
    graph.root.metadata.examples = [JSON.stringify(nested(64))]
    expect(() => configGraph(graph, "deep")).toThrow(/JSON nesting exceeds maximum depth/)
    graph.root.metadata.examples = [JSON.stringify(nested(2))]
    const projected = configGraph(graph, "shallow")
    expect(SchemaRef.fromImmutableGraph(projected, projected.root).toJsonSchema()).toHaveProperty(
      "examples",
      [{ childNodes: [{ childNodes: [{ childNodes: [] }] }] }],
    )
    string.metadata.examples = ['"\\ud83d\\ude00"']
    const valid = configGraph({ root: string, defs: new Map() }, "unicode")
    expect(SchemaRef.fromImmutableGraph(valid, valid.root).toJsonSchema()).toHaveProperty(
      "examples",
      ["😀"],
    )
  })

  it.effect("normalizes config cases without applying declaration-path grammar", () =>
    Effect.gen(function* () {
      const Format = Schema.Literals(["image/png", "image/jpeg", "1.0", "2.0"])
      const Delivery = Schema.Union([
        Schema.TaggedStruct("image/png", { HTTPServer: Schema.String }),
        Schema.TaggedStruct("1.0", {}),
      ])
      const compiled = yield* Config.compileConfig(
        { format: Format, delivery: Config.static(Delivery) },
        "case names",
      )
      const entries = yield* Config.encodeOverrides(compiled, {
        format: "image/png",
        delivery: { _tag: "image/png", HTTPServer: "image/png" },
      })
      expect(
        entries.map((entry) => new SchemaRef(entry.value.graph).unpackJson(entry.value.value)),
      ).toEqual(["imagePng", { imagePng: { httpServer: "image/png" } }])
      const numeric = yield* Config.encodeOverrides(compiled, {
        format: "1.0",
        delivery: { _tag: "1.0" },
      })
      expect(
        numeric.map((entry) => new SchemaRef(entry.value.graph).unpackJson(entry.value.value)),
      ).toEqual(["10", "10"])
      expect((yield* compile(Format)).graph.root.body).toEqual({
        tag: "enum",
        cases: ["image/png", "image/jpeg", "1.0", "2.0"],
      })
      const invalid: Config.ConfigFields[] = [
        { "image/png": Format },
        { format: Schema.Literals(["image/png", "image-png"]) },
        {
          delivery: Schema.Union([
            Schema.TaggedStruct("image/png", { value: Schema.String }),
            Schema.TaggedStruct("image-png", {}),
          ]),
        },
      ]
      for (const fields of invalid) {
        expect(
          (yield* Effect.result(Config.compileConfig(fields, "invalid case names")))._tag,
        ).toBe("Failure")
      }
    }),
  )

  it.effect("normalizes Unicode config cases with the canonical lowerCamelCase contract", () =>
    Effect.gen(function* () {
      const cases = [
        ["中文", "中文"],
        ["日本語", "日本語"],
        ["ÉTAT_CODE", "étatCode"],
        ["ПриветМир", "приветМир"],
        ["HTTP2Server", "http2Server"],
        ["image/png", "imagePng"],
        ["1.0", "10"],
        ["XΣXΣ", "xσxς"],
        ["Σ", "ς"],
        ["foo_Σ", "fooΣ"],
        ["𐐀𐐨Case", "𐐨𐐨Case"],
        ["İSTANBUL", "i̇stanbul"],
        ["中文HTTPServer", "中文httpServer"],
      ] as const
      const nativeNames = cases.map(([native]) => native)
      const Choices = Schema.Literals(nativeNames)
      const Delivery = Schema.Union(
        nativeNames.map((name) => Schema.TaggedStruct(name, { HTTPServer: Schema.String })),
      )
      const ordinary = yield* compile(Delivery)
      const compiled = yield* Config.compileConfig(
        {
          choice: Choices,
          staticChoice: Config.static(Choices, { defaultValue: "中文" }),
          delivery: Delivery,
          staticDelivery: Config.static(Delivery, {
            defaultValue: { _tag: "日本語", HTTPServer: "unchanged" },
          }),
        },
        "Unicode cases",
      )
      for (const [native, canonical] of cases) {
        const delivery = { _tag: native, HTTPServer: "unchanged" }
        const entries = yield* Config.encodeOverrides(compiled, {
          choice: native,
          staticChoice: native,
          delivery,
          staticDelivery: delivery,
        })
        expect(
          entries.map((entry) => new SchemaRef(entry.value.graph).unpackJson(entry.value.value)),
        ).toEqual([
          canonical,
          canonical,
          { [canonical]: { httpServer: "unchanged" } },
          { [canonical]: { httpServer: "unchanged" } },
        ])
      }
      expect((yield* compile(Choices)).graph.root.body).toEqual({ tag: "enum", cases: nativeNames })
      expect((yield* compile(Delivery)).graph).toEqual(ordinary.graph)
      if (ordinary.graph.root.body.tag !== "variant") throw new Error("expected a variant")
      expect(ordinary.graph.root.body.cases.map((entry) => entry.name)).toEqual(nativeNames)
      const invalid: Config.ConfigFields[] = [
        { 中文: Choices },
        { group: Schema.Struct({ 日本語: Choices }) },
        { choice: Schema.Literals(["ÉTAT", "état"]) },
        {
          delivery: Schema.Union([
            Schema.TaggedStruct("ÉTAT", { count: Uint32 }),
            Schema.TaggedStruct("état", {}),
          ]),
        },
      ]
      for (const fields of invalid) {
        expect(
          (yield* Effect.result(Config.compileConfig(fields, "invalid Unicode names")))._tag,
        ).toBe("Failure")
      }
    }),
  )

  it.effect("bounds static defaults as JSON without rejecting valid values", () =>
    Effect.gen(function* () {
      for (const defaultValue of ["\ud800", "\udc00", "😀"]) {
        const result = yield* Config.compileConfig(
          { value: Config.static(Schema.String, { defaultValue }) },
          "default Unicode boundary",
        ).pipe(Effect.result)
        expect(result._tag).toBe(defaultValue === "😀" ? "Success" : "Failure")
        if (result._tag === "Failure") {
          expect(result.failure.reason).toMatch(/unpaired.*surrogate/)
        }
      }
      interface Node {
        readonly children: ReadonlyArray<Node>
      }
      const Node: Schema.Codec<Node> = Schema.suspend(() =>
        Schema.Struct({ children: Schema.Array(Node) }),
      )
      const nested = (depth: number): Node => ({
        children: depth === 0 ? [] : [nested(depth - 1)],
      })
      for (const [depth, expected] of [
        [62, "Success"],
        [63, "Failure"],
      ] as const) {
        const result = yield* Config.compileConfig(
          { value: Config.static(Node, { defaultValue: nested(depth) }) },
          "default JSON depth boundary",
        ).pipe(Effect.result)
        expect(result._tag).toBe(expected)
        if (result._tag === "Failure") {
          expect(result.failure.reason).toMatch(/JSON nesting exceeds maximum depth/)
        }
      }
    }),
  )

  it.effect("projects config names without changing native values or method schemas", () =>
    Effect.gen(function* () {
      const Delivery = DiscriminatedUnion([
        {
          tag: "queue",
          schema: Schema.Struct({ delivery_kind: Schema.String, queue_name: Schema.String }),
          discriminator: {
            tag: "field-equals",
            val: { fieldName: "delivery_kind", literal: "queue" },
          },
        },
      ])
      const native = { delivery_kind: "queue", queue_name: "limits.support_default" }
      interface NativeNode {
        readonly display_name: string
        readonly next: NativeNode | null
      }
      const Recursive: Schema.Codec<NativeNode> = Schema.suspend(() =>
        Schema.Struct({ display_name: Schema.String, next: Schema.NullOr(Recursive) }),
      )
      const tree = { display_name: "outer", next: { display_name: "inner", next: null } }
      const Settings = Config.defineConfig("Native.Names", {
        max_chars: Config.static(Uint32, { defaultValue: 19 }),
        delivery: Config.static(Delivery, { defaultValue: native }),
        tree: Config.static(Recursive, { defaultValue: tree }),
      })
      defineAgent({
        name: "NativeNamesAgent",
        id: {},
        config: Settings,
        methods: {
          echo: method({ input: { value: Delivery }, success: Delivery }),
          echoTree: method({ input: { value: Recursive }, success: Recursive }),
        },
      }).implement({
        init: () => Effect.void,
        methods: () => ({
          echo: ({ value }) => Effect.succeed(value),
          echoTree: ({ value }) => Effect.succeed(value),
        }),
      })
      const compiled = yield* Settings.__compile()
      expect(compiled.leaves.map((leaf) => leaf.path)).toEqual([
        ["maxChars"],
        ["delivery"],
        ["tree"],
      ])
      expect(
        SchemaRef.fromImmutableGraph(
          compiled.leaves[1]!.declarationGraph,
          compiled.leaves[1]!.declarationGraph.root,
        ).unpackJson(compiled.leaves[1]!.defaultValue!),
      ).toEqual({
        deliveryKind: "queue",
        queueName: "limits.support_default",
      })
      const entries = yield* Config.encodeOverrides(compiled, {
        max_chars: 0,
        delivery: native,
        tree,
      })
      expect(entries.map((entry) => entry.path)).toEqual([["maxChars"], ["delivery"], ["tree"]])
      const owner = {}
      const shape = yield* compiled.buildShape().pipe(
        Effect.provideService(ConfigOwner, owner),
        Effect.provide(
          Layer.succeed(
            ConfigClient,
            ConfigClient.of({
              getConfigValue: (path) => {
                expect(path[0]).toBe("maxChars")
                return entries[0]!.value.value
              },
            }),
          ),
        ),
      ) as Effect.Effect<{ max_chars: Effect.Effect<number, Config.ConfigError> }>
      expect(yield* shape.max_chars.pipe(Effect.provideService(ConfigOwner, owner))).toBe(0)
      const metadata = guest
        .discoverAgentTypes()
        .find((agent) => agent.typeName === "NativeNamesAgent")!
      const declaration = metadata.config.find((field) => field.path[0] === "delivery")!
      const configRef = new SchemaRef({ ...metadata.schema, root: declaration.valueType })
      expect(configRef.unpackJson(entries[1]!.value.value)).toEqual({
        deliveryKind: "queue",
        queueName: "limits.support_default",
      })
      const output = metadata.methods.find((method) => method.name === "echo")!.outputSchema
      if (output.tag !== "single") throw new Error("expected an echo result schema")
      expect(
        new SchemaRef({ ...metadata.schema, root: output.val }).unpackJson(entries[1]!.value.value),
      ).toEqual(native)
      const treeDeclaration = metadata.config.find((field) => field.path[0] === "tree")!
      expect(
        new SchemaRef(metadata.schema, treeDeclaration.valueType).unpackJson(
          entries[2]!.value.value,
        ),
      ).toEqual({
        displayName: "outer",
        next: { displayName: "inner", next: null },
      })
      const treeOutput = metadata.methods.find((method) => method.name === "echoTree")!.outputSchema
      if (treeOutput.tag !== "single") throw new Error("expected a recursive result schema")
      expect(
        new SchemaRef(metadata.schema, treeOutput.val).unpackJson(entries[2]!.value.value),
      ).toEqual(tree)
      const result = yield* Effect.result(
        Config.compileConfig(
          {
            max_chars: Config.static(Uint32),
            maxChars: Config.static(Uint32),
          },
          "collision",
        ),
      )
      expect(result._tag).toBe("Failure")
    }),
  )

  it.effect(
    "encodes whole-value creation overrides and preserves positional absence and exact names",
    () =>
      Effect.gen(function* () {
        const compiled = yield* StaticDefaultsConfig.__compile()
        const overrides = { settings: { label: "creation", count: 59 }, slots: [11, null, "third"] }
        const entries = yield* Config.encodeOverrides(compiled, overrides)
        expect(entries.map((entry) => entry.path)).toEqual([["settings"], ["slots"]])
        expect(
          entries.map((entry) => new SchemaRef(entry.value.graph).unpackJson(entry.value.value)),
        ).toEqual(Object.values(overrides))
        expect(
          (yield* Effect.result(Config.encodeOverrides(compiled, { Settings: overrides.settings })))
            ._tag,
        ).toBe("Failure")
      }),
  )

  it.effect(
    "rejects invalid data defaults, capabilities, reserved names and nonportable schema factories",
    () =>
      Effect.gen(function* () {
        let calls = 0
        const factory = Schema.String.pipe(
          Schema.withConstructorDefault(
            Effect.sync(() => {
              calls++
              return "hidden"
            }),
          ),
        )
        const invalid: Config.ConfigFields[] = [
          { count: Config.static(Uint32, { defaultValue: -1 }) },
          { count: Config.static(Schema.Number, { defaultValue: Infinity }) },
          { count: Config.static(Schema.Number, { defaultValue: NaN }) },
          { count: Config.static(Uint32, { defaultValue: (() => 1) as never }) },
          { $reserved: Config.static(Schema.String) },
          {
            value: Config.static(
              Schema.Struct({ nested: Schema.Struct({ $config: Schema.String }) }),
            ),
          },
          { value: Config.static(Schema.NullOr(Schema.Array(Schema.Redacted(Schema.String)))) },
          { value: Config.static(Schema.Struct({ nested: factory })) },
        ]
        for (const fields of invalid) {
          const result = yield* Effect.result(Config.compileConfig(fields, "invalid"))
          expect(result._tag).toBe("Failure")
          if (result._tag === "Failure")
            expect(result.failure).toBeInstanceOf(UnsupportedSchemaError)
        }
        expect(calls).toBe(0)
      }),
  )

  it.effect(
    "constructs explicit owner Layers, reads current captures and rejects a retained service for another",
    () =>
      Effect.gen(function* () {
        const Settings = Config.defineConfig("Static.Layer", {
          maxChars: Config.static(Int32, { defaultValue: 19 }),
        })
        const compiled = yield* Settings.__compile()
        const owner = {}
        const other = {}
        let supplied = 0
        const host = Layer.succeed(
          ConfigClient,
          ConfigClient.of({
            getConfigValue: () => {
              return Effect.runSync(
                compiled.leaves[0]!.codec.encode(supplied) as Effect.Effect<any, any>,
              )
            },
          }),
        )
        const layer = Settings.layer.pipe(Layer.provide(host), Layer.provide(SecretsLive))
        const get = Effect.gen(function* () {
          const settings = yield* Settings
          return yield* settings.maxChars
        }).pipe(Effect.provide(layer))
        expect(yield* get.pipe(Effect.provideService(ConfigOwner, owner))).toBe(0)
        supplied = 7
        expect(yield* get.pipe(Effect.provideService(ConfigOwner, owner))).toBe(7)
        expect(yield* get.pipe(Effect.provideService(ConfigOwner, other))).toBe(7)
        const retained = yield* Settings.pipe(
          Effect.provide(layer),
          Effect.provideService(ConfigOwner, owner),
        )
        expect(yield* retained.maxChars.pipe(Effect.provideService(ConfigOwner, owner))).toBe(7)
        supplied = 13
        expect(yield* retained.maxChars.pipe(Effect.provideService(ConfigOwner, owner))).toBe(7)
        const wrongOwner = yield* Effect.result(
          retained.maxChars.pipe(Effect.provideService(ConfigOwner, other)),
        )
        expect(wrongOwner._tag).toBe("Failure")
        expect((yield* Effect.result(retained.maxChars))._tag).toBe("Failure")
        expect((yield* Effect.result(get))._tag).toBe("Failure")
      }),
  )

  it.effect(
    "does not fall back to a code default when the host fails or supplies an invalid value",
    () =>
      Effect.gen(function* () {
        const Settings = Config.defineConfig("Static.NoFallback", {
          count: Config.static(Uint32, { defaultValue: 31 }),
        })
        for (const getConfigValue of [
          () => {
            throw new Error("broken supplied selector")
          },
          () => schemaValueToWit(v.string("invalid supplied value")),
        ]) {
          const read = Effect.gen(function* () {
            const settings = yield* Settings
            return yield* settings.count
          }).pipe(
            Effect.provide(
              Settings.layer.pipe(
                Layer.provide(Layer.succeed(ConfigClient, ConfigClient.of({ getConfigValue }))),
                Layer.provide(SecretsLive),
              ),
            ),
            Effect.provideService(ConfigOwner, {}),
          )
          const result = yield* Effect.result(read)
          expect(result._tag).toBe("Failure")
          if (result._tag === "Failure") expect(result.failure).toBeInstanceOf(Config.ConfigError)
        }
      }),
  )

  it.effect(
    "accepts literal constructor defaults without executing them or exporting fallbacks",
    () =>
      Effect.gen(function* () {
        let calls = 0
        const literal = Schema.Literal("Mail").pipe(
          Schema.withConstructorDefault(
            Effect.sync(() => {
              calls++
              throw new Error("constructor default must not run")
            }),
          ),
        )
        for (const tagged of [
          Schema.TaggedStruct("Mail", { count: Uint32 }),
          Schema.Struct({ _tag: literal, count: Uint32 }),
        ]) {
          const compiled = yield* Config.compileConfig(
            { delivery: Config.static(tagged) },
            "tagged",
          )
          const leaf = compiled.leaves[0]!
          expect(leaf.defaultValue).toBeUndefined()
          const valid = { _tag: "Mail", count: 7 }
          const tree = yield* leaf.codec.encode(valid) as Effect.Effect<any, Schema.SchemaError>
          expect(
            yield* leaf.codec.decode(tree) as Effect.Effect<unknown, Schema.SchemaError>,
          ).toEqual(valid)
          for (const invalid of [
            { count: 7 },
            { _tag: "Other", count: 7 },
            { _tag: "Mail", count: "bad" },
          ]) {
            expect(
              (yield* Effect.result(
                leaf.codec.encode(invalid) as Effect.Effect<any, Schema.SchemaError>,
              ))._tag,
            ).toBe("Failure")
          }
          const owner = {}
          let supplied = tree
          const shape = yield* compiled
            .buildShape()
            .pipe(
              Effect.provideService(ConfigOwner, owner),
              Effect.provideService(
                ConfigClient,
                ConfigClient.of({ getConfigValue: () => supplied }),
              ),
            ) as Effect.Effect<{ delivery: Effect.Effect<unknown, Config.ConfigError> }>
          expect(yield* shape.delivery.pipe(Effect.provideService(ConfigOwner, owner))).toEqual(
            valid,
          )
          supplied = schemaValueToWit(v.record([v.string("Other"), v.u32(7)]))
          const fresh = yield* compiled
            .buildShape()
            .pipe(
              Effect.provideService(ConfigOwner, owner),
              Effect.provideService(
                ConfigClient,
                ConfigClient.of({ getConfigValue: () => supplied }),
              ),
            ) as Effect.Effect<{ delivery: Effect.Effect<unknown, Config.ConfigError> }>
          expect(
            (yield* Effect.result(fresh.delivery.pipe(Effect.provideService(ConfigOwner, owner))))
              ._tag,
          ).toBe("Failure")
        }
        expect(calls).toBe(0)
      }),
  )

  it("runs the real fixture's dispatcher with host-supplied corpus captures across owners", async () => {
    const compiled = await Effect.runPromise(StaticDefaultsConfig.__compile())
    let values: Record<string, JsonValue> = corpus.staticCases[0].expected
    let reads = 0
    __setGetConfigValueImpl((path) => {
      reads++
      const leaf = compiled.leaves.find((leaf) => leaf.path.join("/") === path.join("/"))!
      return new SchemaRef(leaf.codec.schemaGraph).packJson(values[path[0]!]!)
    })
    const id = () => schemaValueToWit(v.record([v.string("owner")]))
    const read = async (method = "read") => {
      const result = schemaValueFromWit((await guest.invoke(method, empty()))!)
      if (result.tag !== "string") throw new Error("expected JSON string")
      return JSON.parse(result.value)
    }
    await guest.initialize("EffectStaticDefaultsAgent", id())
    expect(await read()).toEqual(corpus.staticCases[0].expected)
    const snapshot = await saveSnapshot.save()
    expect(new TextDecoder().decode(snapshot.payload)).not.toContain("code-default")
    await __resetAgents()
    __setEnvironment([["GOLEM_AGENT_TYPE", "EffectStaticDefaultsAgent"]])
    await loadSnapshot.load(snapshot, id())
    expect(await read()).toEqual(corpus.staticCases[0].expected)
    const materializedReads = reads
    values = corpus.staticCases[3].expected
    expect(await read()).toEqual(corpus.staticCases[0].expected)
    expect(reads).toBe(materializedReads)
    expect(await read("freshRead")).toEqual(values)
    const constructor = schemaValueFromWit((await guest.invoke("constructorRead", empty()))!)
    if (constructor.tag !== "string") throw new Error("expected JSON string")
    expect(JSON.parse(constructor.value)).toEqual(corpus.staticCases[0].expected)
    await __resetAgents()
    await guest.initialize("EffectStaticDefaultsAgent", id())
    expect(await read()).toEqual(values)
    expect(reads).toBeGreaterThan(materializedReads)
  })

  it("rejects a retained Layer through the public dispatcher after owner replacement", async () => {
    const Settings = Config.defineConfig("Static.Retained", { count: Config.static(Uint32) })
    let retained: typeof Settings.layer | undefined
    defineAgent({
      name: "RetainedStaticConfig",
      id: {},
      config: Settings,
      methods: { read: method({ input: {}, success: Uint32 }) },
    }).implement({
      init: () =>
        Effect.gen(function* () {
          retained ??= Layer.succeed(Settings, yield* Settings.pipe(Effect.provide(Settings.layer)))
          return yield* Settings.pipe(Effect.provide(retained))
        }),
      methods: (settings) => ({ read: () => settings.count }),
    })
    __setGetConfigValueImpl(() => schemaValueToWit(v.u32(11)))
    await guest.initialize("RetainedStaticConfig", empty())
    expect(schemaValueFromWit((await guest.invoke("read", empty()))!)).toEqual(v.u32(11))
    await __resetAgents()
    await guest.initialize("RetainedStaticConfig", empty())
    await expect(guest.invoke("read", empty())).rejects.toBeDefined()
  })
})
