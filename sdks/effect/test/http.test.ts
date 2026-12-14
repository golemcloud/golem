import { describe, it, expect, beforeEach } from "@effect/vitest"
import { Cause, Effect, Option, Schema, Stream } from "effect"
import { defineAgent, registerAgent, __resetAgents } from "../src/Agent.js"
import { method } from "../src/Method.js"
import { InvocationContext } from "../src/InvocationContext.js"
import { AgentStream } from "../src/WitTypes.js"
import * as Wit from "../src/WitTypes.js"
import { guest } from "../src/internal/guest.js"
import {
  agentType,
  agentVersion,
  compileEndpoint,
  compileMount,
  custom,
  del,
  endpoint,
  get,
  head,
  HttpRouteError,
  isQueryOrHeaderBindableSchema,
  isStringBindableSchema,
  literal,
  mount,
  options as opt,
  parseEndpointPath,
  parseMountPath,
  patch,
  pathVar,
  agentId,
  post,
  put,
  restVar,
  trace,
  connect,
  withAuth,
  withCors,
  withDurableStreams,
  withHeader,
  withHeaders,
  withPhantomAgent,
  withWebhookSuffix,
  validateAgentHttp,
} from "../src/Http.js"
import { multimodal } from "../src/Multimodal.js"
import { UnstructuredText } from "../src/Unstructured.js"

/**
 * Run an Effect that is expected to fail and extract its typed error from
 * the cause. Misuse (success exit, or a cause without a typed failure)
 * surfaces as an `Error` in the typed-failure channel so the surrounding
 * `it.effect(...)` test fails cleanly.
 */
const runFail = <A, E>(eff: Effect.Effect<A, E>): Effect.Effect<E, Error> =>
  Effect.gen(function* () {
    const exit = yield* Effect.exit(eff)
    if (exit._tag === "Success") {
      return yield* Effect.fail(
        new Error(`expected failure, got success: ${JSON.stringify(exit.value)}`),
      )
    }
    const opt = Cause.findErrorOption(exit.cause)
    if (Option.isNone(opt)) {
      return yield* Effect.fail(
        new Error(`failure cause without typed errors: ${JSON.stringify(exit.cause)}`),
      )
    }
    return opt.value as E
  })

/**
 * Run `defineAgent` and expect that the registration was rejected
 * with an `HttpRouteError` whose rendered reason matches the given
 * pattern. `defineAgent` no longer throws synchronously on validation
 * failure — failures are stashed and re-emitted from
 * `discoverAgentTypes()` as a typed `AgentError` so the Golem CLI can
 * present them as proper diagnostics. This helper drives that path:
 * call the thunk (which may itself synchronously throw on shapes that
 * the parser rejects pre-registration, e.g. malformed `Http.mount`
 * paths), then call `guest.discoverAgentTypes()` and assert that
 * either the synchronous throw OR the deferred `AgentError.val`
 * carries the expected reason. The deferred path is reset in
 * `beforeEach` via `__resetAgents()`.
 */
const expectRouteError = async (thunk: () => unknown, pattern: RegExp): Promise<void> => {
  let caught: unknown
  try {
    thunk()
  } catch (e) {
    caught = e
  }
  if (caught === undefined) {
    try {
      await guest.discoverAgentTypes()
    } catch (e) {
      caught = e
    }
  }
  if (caught === undefined) {
    throw new Error(`expected HttpRouteError matching ${pattern}, got success`)
  }
  // The wrapper's string form embeds the cause; that's enough for
  // robust matching across Effect versions. The deferred path uses
  // the WIT `agent-error.invalid-type` variant whose `val` is a
  // `Cause.pretty`-rendered string — that string contains the
  // `HttpRouteError.reason`, so the same pattern matches.
  const text =
    (caught as { reason?: string }).reason ??
    (caught as { val?: string }).val ??
    (caught as { message?: string }).message ??
    String(caught)
  if (!pattern.test(text)) {
    throw new Error(
      `expected HttpRouteError matching ${pattern}, got: ${text} (full: ${String(caught)})`,
    )
  }
}

describe("Http parser — parseMountPath", () => {
  it.effect("accepts a single slash", () =>
    Effect.gen(function* () {
      expect(yield* parseMountPath("/")).toEqual([])
    }),
  )

  it.effect("parses literal segments", () =>
    Effect.gen(function* () {
      expect(yield* parseMountPath("/api")).toEqual([{ _tag: "Literal", value: "api" }])
    }),
  )

  it.effect("parses literal + path-variable segments", () =>
    Effect.gen(function* () {
      expect(yield* parseMountPath("/api/{tenant}")).toEqual([
        { _tag: "Literal", value: "api" },
        { _tag: "PathVar", name: "tenant" },
      ])
    }),
  )

  it.effect("parses system variables", () =>
    Effect.gen(function* () {
      expect(yield* parseMountPath("/{agent-type}/x")).toEqual([
        { _tag: "SystemVar", name: "agent-type" },
        { _tag: "Literal", value: "x" },
      ])
    }),
  )

  it.effect("parses multiple variables in order", () =>
    Effect.gen(function* () {
      expect(yield* parseMountPath("/a/b/{c}/{agent-version}")).toEqual([
        { _tag: "Literal", value: "a" },
        { _tag: "Literal", value: "b" },
        { _tag: "PathVar", name: "c" },
        { _tag: "SystemVar", name: "agent-version" },
      ])
    }),
  )

  it.effect("rejects query strings in mount paths", () =>
    Effect.gen(function* () {
      const err = yield* runFail(parseMountPath("/x?q={q}"))
      expect((err as HttpRouteError).reason).toMatch(/may not include a query string/)
    }),
  )

  it.effect("rejects catch-all segments in mount paths", () =>
    Effect.gen(function* () {
      const err = yield* runFail(parseMountPath("/x/{*rest}"))
      expect((err as HttpRouteError).reason).toMatch(/catch-all/)
    }),
  )

  it.effect("rejects trailing slashes", () =>
    Effect.gen(function* () {
      const err = yield* runFail(parseMountPath("/x/"))
      expect((err as HttpRouteError).reason).toMatch(/must not end with '\/'/)
    }),
  )

  it.effect("rejects paths without a leading slash", () =>
    Effect.gen(function* () {
      const err = yield* runFail(parseMountPath("x"))
      expect((err as HttpRouteError).reason).toMatch(/must start with '\/'/)
    }),
  )

  it.effect("rejects empty variable names", () =>
    Effect.gen(function* () {
      const err = yield* runFail(parseMountPath("/{}"))
      expect((err as HttpRouteError).reason).toMatch(/empty variable name/)
    }),
  )

  it.effect("rejects mixed literal+var segments", () =>
    Effect.gen(function* () {
      // `a-{b}` starts with 'a' and ends with '}' — the parser rejects
      // it as "unbalanced" (which is the first symptom). Either label
      // describes the same malformed segment.
      const err = yield* runFail(parseMountPath("/a-{b}"))
      expect((err as HttpRouteError).reason).toMatch(/unbalanced|mixes literal text with/)
    }),
  )

  it.effect("rejects literal-prefixed-var segments after a brace open", () =>
    Effect.gen(function* () {
      // A segment that *starts* with '{' but contains additional '{' or
      // '}' chars hits the "mixes literal text with" rule.
      const err = yield* runFail(parseMountPath("/{a}b"))
      expect((err as HttpRouteError).reason).toMatch(/unbalanced|mixes literal text with/)
    }),
  )

  it.effect("rejects unbalanced braces", () =>
    Effect.gen(function* () {
      const err = yield* runFail(parseMountPath("/a/{b/c"))
      expect((err as HttpRouteError).reason).toMatch(/unbalanced/)
    }),
  )
})

describe("Http parser — parseEndpointPath", () => {
  it.effect("accepts a single slash", () =>
    Effect.gen(function* () {
      expect(yield* parseEndpointPath("/")).toEqual({ path: [], query: [] })
    }),
  )

  it.effect("parses path variables", () =>
    Effect.gen(function* () {
      const r = yield* parseEndpointPath("/items/{id}")
      expect(r.path).toEqual([
        { _tag: "Literal", value: "items" },
        { _tag: "PathVar", name: "id" },
      ])
      expect(r.query).toEqual([])
    }),
  )

  it.effect("parses catch-all (last segment)", () =>
    Effect.gen(function* () {
      const r = yield* parseEndpointPath("/items/{id}/{*sub}")
      expect(r.path).toEqual([
        { _tag: "Literal", value: "items" },
        { _tag: "PathVar", name: "id" },
        { _tag: "RestVar", name: "sub" },
      ])
    }),
  )

  it.effect("parses inline query bindings", () =>
    Effect.gen(function* () {
      const r = yield* parseEndpointPath("/search?q={query}&n={n}")
      expect(r.path).toEqual([{ _tag: "Literal", value: "search" }])
      expect(r.query).toEqual([
        { queryParam: "q", varName: "query" },
        { queryParam: "n", varName: "n" },
      ])
    }),
  )

  it.effect("rejects catch-all in non-last position", () =>
    Effect.gen(function* () {
      const err = yield* runFail(parseEndpointPath("/{*rest}/x"))
      expect((err as HttpRouteError).reason).toMatch(/LAST path segment/)
    }),
  )

  it.effect("rejects duplicate query keys", () =>
    Effect.gen(function* () {
      const err = yield* runFail(parseEndpointPath("/x?a={x}&a={y}"))
      expect((err as HttpRouteError).reason).toMatch(/duplicate query parameter/)
    }),
  )

  it.effect("rejects malformed query (no braces around value)", () =>
    Effect.gen(function* () {
      const err = yield* runFail(parseEndpointPath("/x?key=value"))
      expect((err as HttpRouteError).reason).toMatch(/value must be '\{varName\}'/)
    }),
  )

  it.effect("rejects empty query parameter name", () =>
    Effect.gen(function* () {
      const err = yield* runFail(parseEndpointPath("/x?={y}"))
      expect((err as HttpRouteError).reason).toMatch(/empty query parameter name/)
    }),
  )

  it.effect("rejects multiple '?' separators", () =>
    Effect.gen(function* () {
      const err = yield* runFail(parseEndpointPath("/x?a={b}?c={d}"))
      expect((err as HttpRouteError).reason).toMatch(/more than one '\?'/)
    }),
  )
})

describe("Http compileMount / compileEndpoint", () => {
  it("compiles a fully-featured mount", () => {
    const m = mount("/api/{tenant}", {
      auth: true,
      cors: ["*", "https://acme.com"],
      phantomAgent: true,
      webhookSuffix: "/hooks/{tenant}",
    })
    const w = compileMount(m)
    expect(w.pathPrefix).toEqual([
      { tag: "segment", val: { tag: "literal", val: "api" } },
      { tag: "segment", val: { tag: "path-variable", val: { variableName: "tenant" } } },
    ])
    expect(w.authDetails).toEqual({ required: true })
    expect(w.phantomAgent).toBe(true)
    expect(w.corsOptions).toEqual({ allowedPatterns: ["*", "https://acme.com"] })
    expect(w.webhookSuffix).toEqual([
      { tag: "segment", val: { tag: "literal", val: "hooks" } },
      { tag: "segment", val: { tag: "path-variable", val: { variableName: "tenant" } } },
    ])
    expect(w.staticBindings).toEqual([])
    expect(w.filesystemBindings).toEqual([])
    expect(w.openapiProviderMethod).toBeUndefined()
  })

  it("omits authDetails when auth is not requested", () => {
    const w = compileMount(mount("/x/{a}", {}))
    expect(w.authDetails).toBeUndefined()
    expect(w.phantomAgent).toBe(false)
  })

  it("compiles a fully-featured endpoint", () => {
    const e = get("/items/{id}?q={query}", {
      headers: { "X-Tenant": "tenant" } as const,
      auth: false,
      cors: ["https://x"],
    })
    const w = compileEndpoint(e)
    expect(w.httpMethod).toEqual({ tag: "method", val: { tag: "get" } })
    expect(w.pathSuffix).toEqual([
      { tag: "segment", val: { tag: "literal", val: "items" } },
      { tag: "segment", val: { tag: "path-variable", val: { variableName: "id" } } },
    ])
    expect(w.queryVars).toEqual([{ queryParamName: "q", variableName: "query" }])
    expect(w.headerVars).toEqual([{ headerName: "X-Tenant", variableName: "tenant" }])
    expect(w.authDetails).toEqual({ required: false })
    expect(w.corsOptions).toEqual({ allowedPatterns: ["https://x"] })
  })

  it("compiles system-variable segments", () => {
    const w = compileEndpoint(endpoint("GET", "/{agent-type}/{agent-version}/x"))
    expect(w.pathSuffix).toEqual([
      { tag: "system-variable", val: "agent-type" },
      { tag: "system-variable", val: "agent-version" },
      { tag: "segment", val: { tag: "literal", val: "x" } },
    ])
  })

  it("compiles catch-all segments", () => {
    const w = compileEndpoint(endpoint("GET", "/files/{*path}"))
    expect(w.pathSuffix).toEqual([
      { tag: "segment", val: { tag: "literal", val: "files" } },
      { tag: "segment", val: { tag: "remaining-path-variable", val: { variableName: "path" } } },
    ])
  })

  it("compiles a custom HTTP verb", () => {
    const w = compileEndpoint(custom("PROPFIND", "/x"))
    expect(w.httpMethod).toEqual({ tag: "method", val: { tag: "custom", val: "PROPFIND" } })
  })

  it("maps each verb shorthand to the correct WIT tag", () => {
    expect(compileEndpoint(get("/x")).httpMethod).toEqual({ tag: "method", val: { tag: "get" } })
    expect(compileEndpoint(head("/x")).httpMethod).toEqual({ tag: "method", val: { tag: "head" } })
    expect(compileEndpoint(post("/x")).httpMethod).toEqual({ tag: "method", val: { tag: "post" } })
    expect(compileEndpoint(put("/x")).httpMethod).toEqual({ tag: "method", val: { tag: "put" } })
    expect(compileEndpoint(del("/x")).httpMethod).toEqual({ tag: "method", val: { tag: "delete" } })
    expect(compileEndpoint(patch("/x")).httpMethod).toEqual({
      tag: "method",
      val: { tag: "patch" },
    })
    expect(compileEndpoint(opt("/x")).httpMethod).toEqual({
      tag: "method",
      val: { tag: "options" },
    })
    expect(compileEndpoint(trace("/x")).httpMethod).toEqual({
      tag: "method",
      val: { tag: "trace" },
    })
    expect(compileEndpoint(connect("/x")).httpMethod).toEqual({
      tag: "method",
      val: { tag: "connect" },
    })
  })

  it("escape-hatch segment constructors round-trip", () => {
    expect(literal("a")).toEqual({ _tag: "Literal", value: "a" })
    expect(pathVar("x")).toEqual({ _tag: "PathVar", name: "x" })
    expect(restVar("y")).toEqual({ _tag: "RestVar", name: "y" })
    expect(agentType()).toEqual({ _tag: "SystemVar", name: "agent-type" })
    expect(agentVersion()).toEqual({ _tag: "SystemVar", name: "agent-version" })
  })

  it("validates public route mode spellings before emitting WIT metadata", () => {
    for (const [mode, expected] of [
      ["durableStreams", "durable-streams"],
      ["plain", "plain"],
      ["sse", "sse"],
      ["webSocket", "web-socket"],
      [undefined, undefined],
    ] as const) {
      expect(compileEndpoint(get("/events", { mode })).mode).toBe(expected)
    }
    for (const mode of ["websocket", "SSE", "durable-streams", "web-socket", "", null, 0, {}]) {
      expect(() => compileEndpoint(get("/events", { mode: mode as never }))).toThrow(TypeError)
    }
  })

  it("endpoint with no auth option emits undefined authDetails (inherits)", () => {
    const w = compileEndpoint(get("/x"))
    expect(w.authDetails).toBeUndefined()
    expect(w.durableStreams).toBeUndefined()
    expect(w.mode).toBeUndefined()
    expect(compileEndpoint(get("/events", { mode: "sse" })).mode).toBe("sse")
  })

  it("compiles full durable-stream options to the WIT metadata shape", () => {
    expect(
      compileEndpoint(
        post("/process", {
          durableStreams: {
            slots: [
              { source: "input", slot: "input", name: "messages" },
              {
                source: "output",
                slot: "$result",
                name: "results",
                contentType: "application/vnd.golem.events",
              },
            ],
            load: {
              maxConcurrentReadersPerStream: 8,
              maxAppendRequestsPerSecondPerStream: 25,
            },
          },
        }),
      ).durableStreams,
    ).toEqual({
      slots: [
        { source: { tag: "input", val: "input" }, name: "messages", contentType: undefined },
        {
          source: { tag: "output", val: "$result" },
          name: "results",
          contentType: "application/vnd.golem.events",
        },
      ],
      load: {
        maxConcurrentReadersPerStream: 8,
        maxAppendRequestsPerSecondPerStream: 25,
      },
    })
  })
})

describe("Http isStringBindableSchema", () => {
  it("accepts primitive scalars", () => {
    expect(isStringBindableSchema(Schema.String)).toBe(true)
    expect(isStringBindableSchema(Schema.Number)).toBe(true)
    expect(isStringBindableSchema(Schema.BigInt)).toBe(true)
    expect(isStringBindableSchema(Schema.Boolean)).toBe(true)
  })

  it("accepts literal schemas", () => {
    expect(isStringBindableSchema(Schema.Literal("a"))).toBe(true)
    expect(isStringBindableSchema(Schema.Literal(1))).toBe(true)
  })

  it("accepts refined/branded scalars", () => {
    const Refined = Schema.String.pipe(Schema.brand("UserId"))
    expect(isStringBindableSchema(Refined)).toBe(true)
  })

  it("rejects structs and arrays", () => {
    expect(isStringBindableSchema(Schema.Struct({ a: Schema.String }))).toBe(false)
    expect(isStringBindableSchema(Schema.Array(Schema.String))).toBe(false)
  })
})

describe("Http isQueryOrHeaderBindableSchema", () => {
  it("accepts primitive scalars and arrays of primitives", () => {
    expect(isQueryOrHeaderBindableSchema(Schema.String)).toBe(true)
    expect(isQueryOrHeaderBindableSchema(Schema.Array(Schema.String))).toBe(true)
    expect(isQueryOrHeaderBindableSchema(Schema.Array(Schema.Number))).toBe(true)
    expect(isQueryOrHeaderBindableSchema(Schema.Array(Schema.BigInt))).toBe(true)
    expect(isQueryOrHeaderBindableSchema(Schema.Array(Schema.Boolean))).toBe(true)
    expect(isQueryOrHeaderBindableSchema(Schema.Array(Schema.Literals(["open", "closed"])))).toBe(
      true,
    )
  })

  it("preserves optional primitive query and header schemas", () => {
    expect(isQueryOrHeaderBindableSchema(Schema.NullOr(Schema.Number))).toBe(true)
    expect(isQueryOrHeaderBindableSchema(Schema.NullOr(Schema.Boolean))).toBe(true)
    expect(isQueryOrHeaderBindableSchema(Schema.UndefinedOr(Schema.String))).toBe(true)
  })

  it("rejects nested, record-element, optional-element, union-element, and non-empty arrays", () => {
    expect(isQueryOrHeaderBindableSchema(Schema.Array(Schema.Array(Schema.String)))).toBe(false)
    expect(
      isQueryOrHeaderBindableSchema(Schema.Array(Schema.Struct({ value: Schema.String }))),
    ).toBe(false)
    expect(isQueryOrHeaderBindableSchema(Schema.Array(Schema.NullOr(Schema.String)))).toBe(false)
    expect(
      isQueryOrHeaderBindableSchema(Schema.Array(Schema.Union([Schema.String, Schema.Number]))),
    ).toBe(false)
    expect(isQueryOrHeaderBindableSchema(Schema.NonEmptyArray(Schema.String))).toBe(false)
  })
})

describe("Http defineAgent integration", () => {
  beforeEach(async () => {
    await __resetAgents()
  })

  it("validates erased query schemas against their compiled wire shapes", async () => {
    const cases = [
      [Schema.Array(Schema.String), true],
      [Schema.UndefinedOr(Schema.Array(Schema.Number)), true],
      [Schema.Union([Schema.Null, Schema.String]), true],
      [Schema.Union([Schema.Undefined, Schema.Array(Schema.Number)]), true],
      [Wit.Map(Schema.String, Schema.Number), true],
      [Schema.NullOr(Wit.Map(Schema.String, Schema.Boolean)), true],
      [Schema.Tuple([Schema.String, Schema.Number]), false],
      [Wit.Variant({ text: Schema.String, count: Schema.Number }), false],
      [Schema.Array(Schema.Array(Schema.String)), false],
      [Wit.Text(), false],
      [Schema.Array(Wit.Text()), false],
    ] as const
    for (const [index, [schema, accepted]] of cases.entries()) {
      for (const explicit of [false, true]) {
        await __resetAgents()
        const name = `QueryShapeCase${index}${explicit ? "Explicit" : "Implicit"}`
        const register = () =>
          defineAgent({
            name,
            id: {},
            http: mount("/query-shapes"),
            methods: {
              read: method({
                input: { value: schema as Schema.Top },
                success: Schema.String,
                http: [explicit ? post("/read?q={value}") : del("/read")],
              }),
            },
          }).implement({
            init: () => Effect.void,
            methods: () => Effect.succeed({ read: () => Effect.succeed("ok") }),
          })
        if (accepted) {
          register()
          const types = await guest.discoverAgentTypes()
          expect(
            types.find((t) => t.typeName === name)!.methods[0]!.httpEndpoint[0]!.queryVars,
          ).toHaveLength(explicit ? 1 : 0)
        } else {
          await expectRouteError(
            register,
            explicit ? /not bindable from a query/ : /cannot bind implicit query/,
          )
        }
      }
    }
  })

  it("publishes declared modes without resolving streaming defaults", async () => {
    defineAgent({
      name: "DeclaredRouteModes",
      id: {},
      http: mount("/route-modes"),
      methods: {
        events: method({
          input: {},
          success: AgentStream(Schema.String),
          http: [get("/events", { mode: "sse" })],
        }),
        inferred: method({
          input: {},
          success: AgentStream(Schema.String),
          http: [get("/inferred")],
        }),
      },
    }).implement({
      init: () => Effect.void,
      methods: () =>
        Effect.succeed({
          events: () => Effect.succeed(Stream.empty),
          inferred: () => Effect.succeed(Stream.empty),
        }),
    })
    const types = await guest.discoverAgentTypes()
    const methods = types.find((type) => type.typeName === "DeclaredRouteModes")!.methods
    expect(methods.find((method) => method.name === "events")!.httpEndpoint[0].mode).toBe("sse")
    expect(
      methods.find((method) => method.name === "inferred")!.httpEndpoint[0].mode,
    ).toBeUndefined()
  })

  it("publishes required ID bindings, create paths and files without constructor URL inputs", async () => {
    for (const source of ["path", "query"] as const) {
      const name = `Selected_${source}`
      defineAgent({
        name,
        id: { customer: Schema.Struct({ name: Schema.String }) },
        http: mount(source === "path" ? "/c/{instance}" : "/c", {
          agentIdBinding: agentId[source]("instance"),
          createRoute: "/{agent-type}/create",
          exposeFiles: [{ route: "/a", path: "/a" }],
        }),
        methods: { read: method({ input: {}, success: Schema.String, http: [get("/read")] }) },
      }).implement({
        init: () => Effect.void,
        methods: () => Effect.succeed({ read: () => Effect.succeed("ok") }),
      })
      const types = await guest.discoverAgentTypes()
      const metadata = types.find((t) => t.typeName === name)!.httpMount!
      expect(metadata.agentIdBinding).toEqual({
        tag: source,
        val: { name: "instance" },
      })
      expect(metadata.createRoute).toEqual([
        { tag: "system-variable", val: "agent-type" },
        { tag: "segment", val: { tag: "literal", val: "create" } },
      ])
      expect(metadata.filesystemBindings).toHaveLength(1)
    }
  })

  it("exempts only the declared capture and rejects conflicting selector bindings", async () => {
    const check = (
      http: import("../src/Http.js").MountDef<string, string>,
      ep: import("../src/Http.js").EndpointDef<string> = post("/read"),
      params: Record<string, typeof Schema.String> = {},
    ) =>
      Effect.runPromise(
        runFail(
          validateAgentHttp({
            agentName: "Selected",
            mount: http,
            constructorParamNames: [],
            nonStringBindableConstructorParams: new Set(),
            stringBindableConstructorParams: new Set(),
            methods: [
              {
                name: "read",
                params,
                endpoints: [ep],
                nonStringBindableParams: new Set(),
                stringBindableParams: new Set(),
                queryOrHeaderBindableParams: new Set(),
                queryBindableParams: new Set(),
                streamParams: new Set(),
                usesStreams: false,
              },
            ],
          }),
        ),
      ).then((error) => error.reason)
    await expect(
      check(mount("/c" as string, { agentIdBinding: agentId.path("instance") })),
    ).resolves.toMatch(/ownership/)
    await expect(
      check(mount("/c/{instance}/{other}" as string, { agentIdBinding: agentId.path("instance") })),
    ).resolves.toMatch(/other/)
    await expect(
      check(mount("/c/{instance}" as string, { agentIdBinding: agentId.query("instance") })),
    ).resolves.toMatch(/constructor/)
    await expect(
      check({ ...mount("/c", { agentIdBinding: agentId.query("instance") }), phantomAgent: true }),
    ).resolves.toMatch(/phantomAgent/)
    await expect(check({ ...mount("/c"), createRoute: [] })).resolves.toMatch(/create route/)
    await expect(
      check({
        ...mount("/c", { agentIdBinding: agentId.query("instance") }),
        createRoute: [pathVar("instance")],
      }),
    ).resolves.toMatch(/create route/)
    await expect(
      check(
        mount("/c", { agentIdBinding: agentId.query("instance") }),
        post("/read?instance={value}"),
      ),
    ).resolves.toMatch(/conflicts/)
    for (const ep of [get("/read"), head("/read"), del("/read")]) {
      await expect(
        check(mount("/c", { agentIdBinding: agentId.query("instance") }), ep, {
          instance: Schema.String,
        }),
      ).resolves.toMatch(/conflicts/)
    }
    await expect(
      check(
        mount("/c", { agentIdBinding: agentId.query("offset") }),
        get("/read", { durableStreams: { slots: [] } }),
      ),
    ).resolves.toMatch(/conflicts/)
  })

  it("reserves query ID controls for inferred streams but not explicit SSE or plain routes", async () => {
    for (const name of ["offset", "cursor", "live"]) {
      for (const output of [false, true]) {
        for (const mode of [undefined, "durableStreams", "sse"] as const) {
          if (!output && mode === "sse") continue
          const registration = registerAgent(
            {
              name: `StreamId_${name}_${output}_${mode}`,
              id: {},
              http: mount("/c", { agentIdBinding: agentId.query(name) }),
              methods: {
                events: method({
                  input: output ? {} : { uploads: AgentStream(Schema.String) },
                  success: output ? AgentStream(Schema.String) : Schema.String,
                  http: [get("/events", { mode })],
                }),
              },
            },
            {
              init: () => Effect.void,
              methods: () => Effect.succeed({ events: () => Effect.die("not invoked") }),
            },
          )
          if (mode === "sse") {
            await Effect.runPromise(registration)
          } else {
            const error = await Effect.runPromise(runFail(registration))
            expect((error as HttpRouteError).reason).toMatch(/conflicts/)
          }
        }
      }
      await Effect.runPromise(
        registerAgent(
          {
            name: `PlainId_${name}`,
            id: {},
            http: mount("/c", { agentIdBinding: agentId.query(name) }),
            methods: { read: method({ input: {}, success: Schema.String, http: [get("/read")] }) },
          },
          {
            init: () => Effect.void,
            methods: () => Effect.succeed({ read: () => Effect.succeed("ok") }),
          },
        ),
      )
    }
  })

  it("rejects ID selection on ephemeral agents during registration", async () => {
    const error = await Effect.runPromise(
      runFail(
        registerAgent(
          {
            name: "EphemeralIdMount",
            mode: "ephemeral",
            id: {},
            http: mount("/c", { agentIdBinding: agentId.query("instance") }),
            methods: {},
          },
          {
            init: () => Effect.void,
            methods: () => Effect.succeed({}),
          },
        ),
      ),
    )
    expect(error).toBeInstanceOf(HttpRouteError)
    expect((error as HttpRouteError).reason).toMatch(/regular durable/)
  })

  it("reserves query IDs from implicit input but preserves body, header and distinct query inputs", async () => {
    const http = mount("/c", { agentIdBinding: agentId.query("instance") })
    const error = await Effect.runPromise(
      runFail(
        registerAgent(
          {
            name: "ConflictingImplicitId",
            id: { customer: Schema.String },
            http,
            methods: {
              read: method({
                input: { instance: Schema.String },
                success: Schema.String,
                http: [get("/read")],
              }),
            },
          },
          {
            init: () => Effect.void,
            methods: () => Effect.succeed({ read: () => Effect.succeed("ok") }),
          },
        ),
      ),
    )
    expect((error as HttpRouteError).reason).toMatch(/conflicts/)
    await Effect.runPromise(
      registerAgent(
        {
          name: "DistinctIdInputs",
          id: { customer: Schema.String },
          http,
          methods: {
            query: method({
              input: { search: Schema.String },
              success: Schema.String,
              http: [get("/query")],
            }),
            body: method({
              input: { instance: Schema.String },
              success: Schema.String,
              http: [post("/body")],
            }),
            header: method({
              input: { instance: Schema.String },
              success: Schema.String,
              http: [get("/header").pipe(withHeader("X-Instance", "instance"))],
            }),
          },
        },
        {
          init: () => Effect.void,
          methods: () =>
            Effect.succeed({
              query: () => Effect.succeed("ok"),
              body: () => Effect.succeed("ok"),
              header: () => Effect.succeed("ok"),
            }),
        },
      ),
    )
    expect(
      (await guest.discoverAgentTypes()).find((t) => t.typeName === "DistinctIdInputs"),
    ).toBeDefined()
  })

  it.effect("populates httpMount and httpEndpoint on the registered AgentType", () =>
    Effect.gen(function* () {
      defineAgent({
        name: "Counter1",
        description: "test counter",
        promptHint: "use this counter",
        id: { name: Schema.String },
        http: mount("/counters/{name}", { cors: ["*"], auth: true }),
        methods: {
          value: method({
            input: {},
            success: Schema.Number,
            description: "current value",
            http: [get("/value")],
          }),
          add: method({
            input: { by: Schema.Number },
            success: Schema.Number,
            http: [post("/add"), get("/add?by={by}")],
          }),
        },
      }).implement({
        init: () => Effect.void,
        methods: () =>
          Effect.succeed({
            value: () => Effect.succeed(0),
            add: ({ by }) => Effect.succeed(by),
          }),
      })

      const types = yield* Effect.sync(() => guest.discoverAgentTypes())
      const a = types.find((t) => t.typeName === "Counter1")!
      expect(a.description).toBe("test counter")
      expect(a.constructor.promptHint).toBe("use this counter")
      expect(a.httpMount).toBeDefined()
      expect(a.httpMount!.pathPrefix).toEqual([
        { tag: "segment", val: { tag: "literal", val: "counters" } },
        { tag: "segment", val: { tag: "path-variable", val: { variableName: "name" } } },
      ])
      expect(a.httpMount!.corsOptions.allowedPatterns).toEqual(["*"])
      expect(a.httpMount!.authDetails).toEqual({ required: true })

      const valueMethod = a.methods.find((m) => m.name === "value")!
      expect(valueMethod.description).toBe("current value")
      expect(valueMethod.httpEndpoint).toHaveLength(1)
      expect(valueMethod.httpEndpoint[0]!.httpMethod).toEqual({
        tag: "method",
        val: { tag: "get" },
      })
      expect(valueMethod.httpEndpoint[0]!.pathSuffix).toEqual([
        { tag: "segment", val: { tag: "literal", val: "value" } },
      ])

      const addMethod = a.methods.find((m) => m.name === "add")!
      expect(addMethod.httpEndpoint).toHaveLength(2)
      expect(addMethod.httpEndpoint.map((e) => e.httpMethod)).toEqual([
        { tag: "method", val: { tag: "post" } },
        { tag: "method", val: { tag: "get" } },
      ])
      expect(addMethod.httpEndpoint[1]!.queryVars).toEqual([
        { queryParamName: "by", variableName: "by" },
      ])
    }),
  )

  it.effect("agents without HTTP routes have httpMount: undefined and empty httpEndpoint", () =>
    Effect.gen(function* () {
      defineAgent({
        name: "NoHttp",
        id: {},
        methods: {
          ping: method({ input: {}, success: Schema.Void }),
        },
      }).implement({
        init: () => Effect.void,
        methods: () => Effect.succeed({ ping: () => Effect.void }),
      })
      const types = yield* Effect.sync(() => guest.discoverAgentTypes())
      const a = types.find((t) => t.typeName === "NoHttp")!
      expect(a.httpMount).toBeUndefined()
      expect(a.methods[0]!.httpEndpoint).toEqual([])
    }),
  )

  it("rejects an agent that declares method endpoints without a mount", async () => {
    await expectRouteError(
      () =>
        // @ts-expect-error — when any method declares `http`, the
        // agent's `http: Http.mount(...)` field is now a type-level
        // requirement. The directive asserts the compile-time check
        // fires; the runtime check below remains as defence-in-depth.
        defineAgent({
          name: "MissingMount",
          id: {},
          methods: {
            value: method({ input: {}, success: Schema.Number, http: [get("/v")] }),
          },
        }).implement({
          init: () => Effect.void,
          methods: () => Effect.succeed({ value: () => Effect.succeed(0) }),
        }),
      /declares HTTP endpoints but no mount/,
    )
  })

  it("rejects a mount path-var that does not match a constructor param", async () => {
    await expectRouteError(
      () =>
        defineAgent({
          name: "BadMountVar",
          id: { name: Schema.String },
          http: mount("/x/{nonExistent}") as never,
          methods: {},
        }).implement({ init: () => Effect.void, methods: () => Effect.succeed({}) }),
      /does not match any constructor parameter/,
    )
  })

  it("rejects when a constructor param is not covered by the mount path", async () => {
    await expectRouteError(
      () =>
        defineAgent({
          name: "UncoveredCtor",
          id: { name: Schema.String, region: Schema.String },
          http: mount("/x/{name}") as never,
          methods: {},
        }).implement({ init: () => Effect.void, methods: () => Effect.succeed({}) }),
      /'region' is not covered by a mount path variable/,
    )
  })

  it("rejects a non-string-bindable constructor param bound to a mount path variable", async () => {
    await expectRouteError(
      () =>
        defineAgent({
          name: "StructCtor",
          id: {
            name: Schema.String,
            region: Schema.Struct({ code: Schema.String }),
          },
          http: mount("/x/{name}/{region}") as never,
          methods: {},
        }).implement({ init: () => Effect.void, methods: () => Effect.succeed({}) }),
      /constructor parameter 'region' has a schema that is not bindable from a path variable/,
    )
  })

  it("accepts a branded string constructor param bound to a mount path variable", () => {
    const Region = Schema.String.pipe(Schema.brand("Region"))
    expect(() =>
      defineAgent({
        name: "BrandedCtor",
        id: { name: Schema.String, region: Region },
        http: mount("/x/{name}/{region}"),
        methods: {},
      }).implement({ init: () => Effect.void, methods: () => Effect.succeed({}) }),
    ).not.toThrow()
  })

  it("rejects an endpoint path-var that does not match a method param", async () => {
    await expectRouteError(
      () =>
        defineAgent({
          name: "BadEndpointVar",
          id: {},
          http: mount("/x"),
          methods: {
            getOne: method({
              input: {} as Record<string, never>,
              success: Schema.String,
              http: [get("/items/{nope}")] as never,
            }),
          },
        }).implement({
          init: () => Effect.void,
          methods: () => Effect.succeed({ getOne: () => Effect.succeed("") } as never),
        }),
      /does not match any method parameter/,
    )
  })

  it("rejects a parameter bound from BOTH path and query", async () => {
    // The compile-time `NoDuplicateBindings` helper also rejects this
    // combination; the `as never` cast bypasses the type check so this
    // test continues to exercise the runtime defence (`seenSources`)
    // in `validateEndpoint`.
    await expectRouteError(
      () =>
        defineAgent({
          name: "DualBind",
          id: {},
          http: mount("/x"),
          methods: {
            op: method({
              input: { id: Schema.String },
              success: Schema.String,
              http: [get("/items/{id}?id={id}")] as never,
            }),
          },
        }).implement({
          init: () => Effect.void,
          methods: () => Effect.succeed({ op: ({ id }) => Effect.succeed(id) }),
        }),
      /bound from both/,
    )
  })

  it("rejects duplicate headers (case-insensitive)", async () => {
    // The compile-time `NoCaseFoldDuplicates` helper also catches
    // this; the `as never` cast bypasses the type pre-filter so the
    // runtime defence-in-depth check is exercised.
    await expectRouteError(
      () =>
        defineAgent({
          name: "DupHeaders",
          id: {},
          http: mount("/x"),
          methods: {
            op: method({
              input: { a: Schema.String, b: Schema.String },
              success: Schema.String,
              http: [get("/items", { headers: { "X-Foo": "a", "x-foo": "b" } as const }) as never],
            }),
          },
        }).implement({
          init: () => Effect.void,
          methods: () => Effect.succeed({ op: ({ a, b }) => Effect.succeed(`${a}/${b}`) }),
        }),
      /duplicate header/,
    )
  })

  it("rejects an implicit record query input on GET", async () => {
    await expectRouteError(
      () =>
        defineAgent({
          name: "GetWithBody",
          id: {},
          http: mount("/x"),
          methods: {
            op: method({
              input: { payload: Schema.Struct({ value: Schema.String }) },
              success: Schema.String,
              // @ts-expect-error records need a body method
              http: [get("/op")],
            }),
          },
        }).implement({
          init: () => Effect.void,
          methods: () => Effect.succeed({ op: ({ payload }) => Effect.succeed(payload.value) }),
        }),
      /cannot bind implicit query input 'payload'/,
    )
  })

  it("rejects a non-string-bindable param bound from a path variable", async () => {
    await expectRouteError(
      () =>
        defineAgent({
          name: "BadBindShape",
          id: {},
          http: mount("/x"),
          methods: {
            op: method({
              input: { obj: Schema.Struct({ a: Schema.String }) },
              success: Schema.String,
              http: [post("/items/{obj}")],
            }),
          },
        }).implement({
          init: () => Effect.void,
          methods: () => Effect.succeed({ op: ({ obj }) => Effect.succeed(JSON.stringify(obj)) }),
        }),
      /not bindable from a path variable/,
    )
  })

  it("rejects a collection param bound from a path variable", async () => {
    await expectRouteError(
      () =>
        defineAgent({
          name: "CollectionPathBind",
          id: {},
          http: mount("/x"),
          methods: {
            op: method({
              input: { values: Schema.Array(Schema.String) },
              success: Schema.String,
              // @ts-expect-error — collections are query/header-only;
              // retain the runtime validation as defence-in-depth.
              http: [post("/items/{values}")],
            }),
          },
        }).implement({
          init: () => Effect.void,
          methods: () => Effect.succeed({ op: ({ values }) => Effect.succeed(values.join(",")) }),
        }),
      /not bindable from a path variable/,
    )
  })

  it("rejects unsupported collection shapes from query parameters", async () => {
    await expectRouteError(
      () =>
        defineAgent({
          name: "NestedCollectionQueryBind",
          id: {},
          http: mount("/x"),
          methods: {
            op: method({
              input: { values: Schema.Array(Schema.Array(Schema.String)) },
              success: Schema.String,
              // @ts-expect-error — nested collections are not host-bindable;
              // retain the runtime validation as defence-in-depth.
              http: [get("/items?value={values}")],
            }),
          },
        }).implement({
          init: () => Effect.void,
          methods: () => Effect.succeed({ op: () => Effect.succeed("") }),
        }),
      /not bindable from a query parameter/,
    )
  })

  it("rejects record-element collections from headers", async () => {
    await expectRouteError(
      () =>
        defineAgent({
          name: "RecordCollectionHeaderBind",
          id: {},
          http: mount("/x"),
          methods: {
            op: method({
              input: { values: Schema.Array(Schema.Struct({ value: Schema.String })) },
              success: Schema.String,
              // @ts-expect-error — record elements are not host-bindable;
              // retain the runtime validation as defence-in-depth.
              http: [get("/items", { headers: { "X-Value": "values" } as const })],
            }),
          },
        }).implement({
          init: () => Effect.void,
          methods: () => Effect.succeed({ op: () => Effect.succeed("") }),
        }),
      /not bindable from a header/,
    )
  })

  it("rejects an unstructured param bound from a path variable", async () => {
    await expectRouteError(
      () =>
        defineAgent({
          name: "UnstructuredBind",
          id: {},
          http: mount("/x"),
          methods: {
            op: method({
              input: { text: UnstructuredText() },
              success: Schema.String,
              // @ts-expect-error — the type-level pre-filter rejects
              // ElementSpec params from path bindings; the runtime
              // validator below still fires for defense-in-depth.
              http: [post("/items/{text}")],
            }),
          },
        }).implement({
          init: () => Effect.void,
          methods: () => Effect.succeed({ op: () => Effect.succeed("") }),
        }),
      /multimodal\/unstructured/,
    )
  })

  it("rejects a multimodal param bound from a path variable", async () => {
    await expectRouteError(
      () =>
        defineAgent({
          name: "MultimodalBind",
          id: {},
          http: mount("/x"),
          methods: {
            op: method({
              input: { mm: multimodal({ chunk: UnstructuredText() }) },
              success: Schema.String,
              // @ts-expect-error — the type-level pre-filter rejects
              // Multimodal params from path bindings; the runtime
              // validator below still fires for defense-in-depth.
              http: [post("/items/{mm}")],
            }),
          },
        }).implement({
          init: () => Effect.void,
          methods: () => Effect.succeed({ op: () => Effect.succeed("") }),
        }),
      /multimodal\/unstructured/,
    )
  })

  it.effect("accepts string-bindable params bound from path / query / header", () =>
    Effect.gen(function* () {
      defineAgent({
        name: "GoodBindings",
        id: { tenant: Schema.String },
        http: mount("/api/{tenant}"),
        methods: {
          find: method({
            input: { id: Schema.String, q: Schema.String, traceId: Schema.String },
            success: Schema.String,
            http: [get("/items/{id}?q={q}", { headers: { "X-Trace": "traceId" } as const })],
          }),
        },
      }).implement({
        init: () => Effect.void,
        methods: () =>
          Effect.succeed({
            find: ({ id, q, traceId }) => Effect.succeed(`${id}/${q}/${traceId}`),
          }),
      })
      const types = yield* Effect.sync(() => guest.discoverAgentTypes())
      const a = types.find((t) => t.typeName === "GoodBindings")!
      const find = a.methods[0]!
      expect(find.httpEndpoint).toHaveLength(1)
      expect(find.httpEndpoint[0]!.headerVars).toEqual([
        { headerName: "X-Trace", variableName: "traceId" },
      ])
      expect(find.httpEndpoint[0]!.queryVars).toEqual([{ queryParamName: "q", variableName: "q" }])
    }),
  )

  it.effect("accepts primitive arrays bound from repeated query and header values", () =>
    Effect.gen(function* () {
      defineAgent({
        name: "CollectionBindings",
        id: {},
        http: mount("/api"),
        methods: {
          find: method({
            input: {
              tags: Schema.Array(Schema.String),
              scores: Schema.Array(Schema.Number),
            },
            success: Schema.String,
            http: [
              get("/items?tag={tags}", {
                headers: { "X-Score": "scores" } as const,
              }),
            ],
          }),
        },
      }).implement({
        init: () => Effect.void,
        methods: () =>
          Effect.succeed({
            find: ({ tags, scores }) => Effect.succeed(`${tags.join(",")}/${scores.join(",")}`),
          }),
      })
      const types = yield* Effect.sync(() => guest.discoverAgentTypes())
      const find = types.find((t) => t.typeName === "CollectionBindings")!.methods[0]!
      expect(find.httpEndpoint[0]!.queryVars).toEqual([
        { queryParamName: "tag", variableName: "tags" },
      ])
      expect(find.httpEndpoint[0]!.headerVars).toEqual([
        { headerName: "X-Score", variableName: "scores" },
      ])
    }),
  )
})

describe("Http pipeable combinators — endpoints", () => {
  it("Http.get(...) is pipeable (has a `.pipe` method)", () => {
    const ep = get("/x")
    expect(typeof ep.pipe).toBe("function")
  })

  it("`.pipe(withAuth(true))` overrides authRequired without mutating the input", () => {
    const base = get("/x")
    const withAuthEp = base.pipe(withAuth(true))
    expect(base.authRequired).toBeUndefined()
    expect(withAuthEp.authRequired).toBe(true)
  })

  it("`.pipe(withAuth(false))` matches `endpoint(verb, path, { auth: false })`", () => {
    const piped = get("/x").pipe(withAuth(false))
    const literal = get("/x", { auth: false })
    expect(compileEndpoint(piped)).toEqual(compileEndpoint(literal))
  })

  it("`.pipe(withCors(...))` replaces (does not append) the cors list", () => {
    const piped = get("/x", { cors: ["a"] }).pipe(withCors("b", "c"))
    expect(piped.cors).toEqual(["b", "c"])
    const literal = get("/x", { cors: ["b", "c"] })
    expect(compileEndpoint(piped)).toEqual(compileEndpoint(literal))
  })

  it("`.pipe(withDurableStreams(...))` matches literal endpoint options", () => {
    const durableStreams = {
      slots: [{ source: "output" as const, slot: "$result" }],
      load: { maxConcurrentReadersPerStream: 0 },
    }
    const piped = post("/x").pipe(withDurableStreams(durableStreams))
    const literal = endpoint("POST", "/x", { durableStreams })
    expect(compileEndpoint(piped)).toEqual(compileEndpoint(literal))
    expect(compileEndpoint(piped).durableStreams).toMatchObject({
      load: { maxConcurrentReadersPerStream: 0 },
    })
  })

  it("`.pipe(withHeader(name, varName))` appends one header binding", () => {
    const piped = get("/x").pipe(withHeader("X-Trace", "traceId"))
    expect(piped.headerVars).toEqual([{ header: "X-Trace", varName: "traceId" }])
  })

  it("`.pipe(withHeader(...))` widens the EndpointVars phantom (compile-time check)", () => {
    // Build with one path var and pipe in two extra header bindings;
    // the resulting spec must accept all three names as `keyof Params`
    // when wired into a method. This exercises the type-level union
    // widening in `withHeader` / `withHeaders`.
    method({
      input: {
        id: Schema.String,
        traceId: Schema.String,
        idempotencyKey: Schema.String,
      },
      success: Schema.String,
      http: [
        get("/items/{id}").pipe(
          withHeader("X-Trace", "traceId"),
          withHeader("X-Idem", "idempotencyKey"),
        ),
      ],
    })
  })

  it("`.pipe(withHeaders({...}))` appends multiple header bindings", () => {
    const piped = get("/x").pipe(
      withHeaders({ "X-Trace": "traceId", "X-Idem": "idempotencyKey" } as const),
    )
    expect(piped.headerVars).toEqual([
      { header: "X-Trace", varName: "traceId" },
      { header: "X-Idem", varName: "idempotencyKey" },
    ])
  })

  it("multiple combinators chain in `.pipe(...)` and produce the same WIT output as the literal form", () => {
    const piped = post("/items/{id}").pipe(
      withHeader("X-Trace", "traceId"),
      withCors("https://x.com"),
      withAuth(true),
    )
    const literal = post("/items/{id}", {
      headers: { "X-Trace": "traceId" } as const,
      cors: ["https://x.com"],
      auth: true,
    })
    expect(compileEndpoint(piped)).toEqual(compileEndpoint(literal))
  })

  it.effect("registers authenticated GET and HEAD that read the invocation context", () =>
    Effect.gen(function* () {
      const AdminData = Schema.Struct({ secret: Schema.String })
      defineAgent({
        name: "AuthenticatedAdmin",
        id: {},
        http: mount("/api"),
        methods: {
          admin: method({
            input: {},
            success: AdminData,
            http: [get("/admin", { auth: true }), head("/admin", { auth: true })],
          }),
          mixed: method({
            input: {
              id: Schema.String,
              q: Schema.String,
              token: Schema.String,
            },
            success: AdminData,
            http: [
              get("/admin/{id}?q={q}", { auth: true }).pipe(withHeader("X-Token", "token")),
              head("/admin/{id}?q={q}", { auth: true }).pipe(withHeader("X-Token", "token")),
            ],
          }),
        },
      }).implement({
        init: () => Effect.void,
        methods: () => ({
          admin: () =>
            Effect.map(InvocationContext, (context) => ({
              secret: context.caller.immediate.kind,
            })),
          mixed: ({ id, q, token }) =>
            Effect.map(InvocationContext, (context) => ({
              secret: `${context.caller.immediate.kind}:${id}:${q}:${token}`,
            })),
        }),
      })
      const types = yield* Effect.sync(() => guest.discoverAgentTypes())
      const agent = types.find((t) => t.typeName === "AuthenticatedAdmin")!
      expect(agent).toBeDefined()
      for (const method of agent.methods) {
        expect(method.inputSchema.tag).toBe("parameters")
        if (method.inputSchema.tag !== "parameters") throw new Error("expected parameters")
        expect(method.inputSchema.val.map((field) => [field.name, field.source.tag])).toEqual(
          method.name === "admin"
            ? []
            : [
                ["id", "user-supplied"],
                ["q", "user-supplied"],
                ["token", "user-supplied"],
              ],
        )
        expect(method.httpEndpoint).toHaveLength(2)
        for (const endpoint of method.httpEndpoint) {
          expect(endpoint.authDetails).toEqual({ required: true })
          expect(endpoint.headerVars).toEqual(
            method.name === "admin" ? [] : [{ headerName: "X-Token", variableName: "token" }],
          )
        }
      }
    }),
  )

  it.effect("piped endpoints work end-to-end inside defineAgent.methods[].http", () =>
    Effect.gen(function* () {
      defineAgent({
        name: "PipedEndpoints",
        id: { tenant: Schema.String },
        http: mount("/api/{tenant}"),
        methods: {
          find: method({
            input: { id: Schema.String, traceId: Schema.String },
            success: Schema.String,
            http: [get("/items/{id}").pipe(withHeader("X-Trace", "traceId"), withAuth(true))],
          }),
        },
      }).implement({
        init: () => Effect.void,
        methods: () =>
          Effect.succeed({
            find: ({ id, traceId }) => Effect.succeed(`${id}/${traceId}`),
          }),
      })
      const types = yield* Effect.sync(() => guest.discoverAgentTypes())
      const a = types.find((t) => t.typeName === "PipedEndpoints")!
      const find = a.methods[0]!
      expect(find.httpEndpoint).toHaveLength(1)
      expect(find.httpEndpoint[0]!.authDetails).toEqual({ required: true })
      expect(find.httpEndpoint[0]!.headerVars).toEqual([
        { headerName: "X-Trace", variableName: "traceId" },
      ])
    }),
  )
})

describe("Http pipeable combinators — mounts", () => {
  beforeEach(async () => {
    await __resetAgents()
  })

  it("Http.mount(...) is pipeable (has a `.pipe` method)", () => {
    const m = mount("/api/{tenant}")
    expect(typeof m.pipe).toBe("function")
  })

  it("`.pipe(withAuth(true))` overrides authRequired without mutating the input", () => {
    const base = mount("/api/{tenant}")
    const withAuthMount = base.pipe(withAuth(true))
    expect(base.authRequired).toBe(false)
    expect(withAuthMount.authRequired).toBe(true)
  })

  it("`.pipe(withCors(...))` replaces the cors list", () => {
    const piped = mount("/api/{tenant}", { cors: ["a"] }).pipe(withCors("b", "c"))
    expect(piped.cors).toEqual(["b", "c"])
  })

  it("`.pipe(withPhantomAgent(true))` flips the phantom-agent flag", () => {
    const piped = mount("/api/{tenant}").pipe(withPhantomAgent(true))
    expect(piped.phantomAgent).toBe(true)
  })

  it("`.pipe(withWebhookSuffix('/x'))` parses the suffix the same as the literal form", () => {
    const piped = mount("/api/{tenant}").pipe(withWebhookSuffix("/inbox"))
    const literal = mount("/api/{tenant}", { webhookSuffix: "/inbox" })
    expect(compileMount(piped)).toEqual(compileMount(literal))
  })

  it("multi-combinator chain produces the same WIT output as the literal form", () => {
    const piped = mount("/api/{tenant}").pipe(
      withAuth(true),
      withCors("https://x.com"),
      withPhantomAgent(true),
      withWebhookSuffix("/inbox"),
    )
    const literal = mount("/api/{tenant}", {
      auth: true,
      cors: ["https://x.com"],
      phantomAgent: true,
      webhookSuffix: "/inbox",
    })
    expect(compileMount(piped)).toEqual(compileMount(literal))
  })

  it("pipeable webhook-suffix path variables are still validated against constructor params", async () => {
    await expectRouteError(
      () =>
        defineAgent({
          name: "PipedBadWebhook",
          id: { tenant: Schema.String },
          // @ts-expect-error — `WebhookVarsValid` also catches this at
          // compile time. This test exercises the runtime
          // defence-in-depth path; the cast bypasses the static check
          // that would otherwise fire first.
          http: mount("/api/{tenant}").pipe(withWebhookSuffix("/{nope}")),
          methods: {},
        }).implement({ init: () => Effect.void, methods: () => Effect.succeed({}) }),
      /webhook-suffix path variable 'nope'/,
    )
  })

  it.effect("piped mounts work end-to-end inside defineAgent.http", () =>
    Effect.gen(function* () {
      defineAgent({
        name: "PipedMount",
        id: { tenant: Schema.String },
        http: mount("/api/{tenant}").pipe(withAuth(true), withCors("https://x.com")),
        methods: {
          find: method({
            input: {},
            success: Schema.String,
            http: [get("/items")],
          }),
        },
      }).implement({
        init: () => Effect.void,
        methods: () => Effect.succeed({ find: () => Effect.succeed("ok") }),
      })
      const types = yield* Effect.sync(() => guest.discoverAgentTypes())
      const a = types.find((t) => t.typeName === "PipedMount")!
      expect(a.httpMount?.authDetails).toEqual({ required: true })
      expect(a.httpMount?.corsOptions).toEqual({ allowedPatterns: ["https://x.com"] })
    }),
  )
})
