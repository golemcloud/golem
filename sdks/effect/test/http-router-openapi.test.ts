import { beforeEach, describe, expect, it, vi } from "vitest"
import { Effect, Exit, FileSystem, Layer, Path, Schema, Scope, Stream } from "effect"
import { Etag, HttpPlatform, HttpRouter } from "effect/http"
import { HttpApi, HttpApiBuilder, HttpApiEndpoint, HttpApiGroup, OpenApi } from "effect/http-api"
import * as GolemRouter from "../src/HttpRouter.js"
import { mount } from "../src/Http.js"
import { __resetAgents } from "../src/Agent.js"
import { guest } from "../src/internal/guest.js"
import { handleApplication } from "../src/internal/httpResponse.js"
import { schemaValueFromWit, schemaValueToWit } from "../src/internal/schema-model/wit.js"
import { v } from "../src/internal/schema-model/model.js"
import { GuestSchemaValueStreamHandle } from "../src/internal/schema-model/schemaValueStreamHandle.js"
import { STREAM_INTERNAL } from "../src/internal/schema-model/streamInternal.js"
import { schemaValueToWitAsync } from "../src/internal/schema-model/wit.js"
import { HttpServerResponse } from "effect/http"
import { withCaller } from "./mocks/golem-agent-invocation-context.js"
import type { StreamOutcome } from "golem:core/types@2.0.0"

const transport = vi.hoisted(() => ({
  wrap: vi.fn(async (source: AsyncIterable<unknown>, outcome: Promise<StreamOutcome>) => ({
    source,
    outcome,
  })),
  unwrap: vi.fn(
    async (stream: { source: AsyncIterable<unknown>; outcome: Promise<StreamOutcome> }) => [
      stream.source,
      stream.outcome,
    ],
  ),
}))
vi.mock("golem:core/types@2.0.0", async (original) => ({
  ...(await original<object>()),
  SchemaValueStream: transport,
}))

const Api = HttpApi.make("Catalog").add(
  HttpApiGroup.make("items").add(
    HttpApiEndpoint.get("getItem", "/items/:id", {
      params: Schema.Struct({ id: Schema.String }),
      success: Schema.Struct({ id: Schema.String, count: Schema.Int }),
    }),
  ),
)
const Handlers = HttpApiBuilder.group(Api, "items", (handlers) =>
  handlers.handle("getItem", ({ params }) => Effect.succeed({ id: params.id, count: 7 })),
)
// File access is deliberately unsupported here; HTTP static files are host-owned.
const Platform = Layer.mergeAll(
  Path.layer,
  Etag.layerWeak,
  FileSystem.layerNoop({}),
  HttpPlatform.layer.pipe(Layer.provide(FileSystem.layerNoop({}))),
)
const Routes = HttpApiBuilder.layer(Api).pipe(Layer.provide(Handlers), Layer.provide(Platform))
const principal = { tag: "anonymous" } as const
const emptyInput = () => schemaValueToWit(v.record([]))

describe("real Effect HttpApi and generated provider", () => {
  beforeEach(() => __resetAgents())

  it.each(['{"n":"invalid"}', '{"n":23}'])(
    "preserves HttpApi payload validation for %s",
    async (payload) => {
      const api = HttpApi.make("Validation").add(
        HttpApiGroup.make("items").add(
          HttpApiEndpoint.post("create", "/items", {
            payload: Schema.Struct({ n: Schema.Number }),
            success: Schema.Number,
          }),
        ),
      )
      const handlers = HttpApiBuilder.group(api, "items", (group) =>
        group.handle("create", ({ payload }) => Effect.succeed(payload.n)),
      )
      const scope = Scope.makeUnsafe()
      try {
        const response = await Effect.runPromise(
          HttpRouter.toHttpEffect(
            HttpApiBuilder.layer(api).pipe(Layer.provide(handlers), Layer.provide(Platform)),
          ).pipe(
            Effect.flatMap((app) =>
              handleApplication(
                {
                  method: "POST",
                  scheme: "https",
                  authority: "example.test",
                  path: "/catalog/items",
                  query: undefined,
                  headers: [
                    { name: "content-type", value: new TextEncoder().encode("application/json") },
                  ],
                  body: Stream.succeed(new TextEncoder().encode(payload)),
                },
                app,
                "/catalog",
              ),
            ),
            Scope.provide(scope),
          ),
        )
        expect(response.status).toBe(payload.includes("invalid") ? 400 : 200)
        const body = new TextDecoder().decode(
          await Effect.runPromise(Stream.mkUint8Array(response.body)),
        )
        if (response.status === 200) expect(JSON.parse(body)).toBe(23)
        else expect(body).toBe("")
      } finally {
        await Effect.runPromise(Scope.close(scope, Exit.void))
      }
    },
  )

  it.each(["complete", "drop", "encode-failure"])(
    "registered handler retains its factory scope through %s",
    async (mode) => {
      let released = 0,
        initialized = 0,
        uploadReads = 0,
        uploadReleases = 0
      const name = `WireRouter-${mode}`
      GolemRouter.define(name, { mount: mount("/wire") }).implement(
        Effect.gen(function* () {
          initialized++
          yield* Effect.addFinalizer(() =>
            Effect.sync(() => {
              released++
            }),
          )
          // The initialized router is itself an Effect handler.
          // oxlint-disable-next-line effecttsgo/return-effect-in-gen
          return Effect.succeed(
            HttpServerResponse.stream(Stream.succeed(new TextEncoder().encode("wire-body"))),
          )
        }),
      )
      await withCaller(principal, () => guest.initialize(name, emptyInput()))
      expect(initialized).toBe(0)
      const body = new GuestSchemaValueStreamHandle(STREAM_INTERNAL, {
        kind: "native",
        value: {
          [Symbol.asyncIterator]() {
            return {
              async next() {
                uploadReads++
                throw new Error("unused upload")
              },
              async return() {
                uploadReleases++
                return { done: true as const, value: undefined }
              },
            }
          },
        },
      })
      const input = await schemaValueToWitAsync(
        v.record([
          v.record([
            v.string("GET"),
            v.string("https"),
            v.string("example.test"),
            v.string("/wire"),
            v.option(),
            v.list([]),
            v.stream(body),
          ]),
        ]),
      )
      if (mode === "encode-failure") {
        transport.wrap.mockRejectedValueOnce(new Error("transport rejected output"))
        await expect(withCaller(principal, () => guest.invoke("handle", input))).rejects.toThrow(
          "transport rejected output",
        )
      } else {
        const wire = await withCaller(principal, () => guest.invoke("handle", input))
        expect(released).toBe(0)
        const output = schemaValueFromWit(wire!)
        if (
          output.tag !== "record" ||
          output.fields[0]!.tag !== "u16" ||
          output.fields[2]!.tag !== "stream"
        )
          throw new Error("invalid HTTP response envelope")
        expect(output.fields[0]!.value).toBe(200)
        const endpoint = output.fields[2]!.handle.take()!
        if (endpoint.kind !== "wrapped") throw new Error("expected wrapped output")
        const [rawSource] = await transport.unwrap(endpoint.value as never)
        const source = rawSource as AsyncIterable<import("golem:core/types@2.0.0").SchemaValueTree>
        const iterator = source[Symbol.asyncIterator]()
        if (mode === "complete") {
          const first = schemaValueFromWit((await iterator.next()).value!)
          expect(first).toEqual(v.list([...new TextEncoder().encode("wire-body")].map(v.u8)))
          expect((await iterator.next()).done).toBe(true)
        } else await iterator.return?.()
      }
      expect(initialized).toBe(1)
      expect(released).toBe(1)
      expect(uploadReads).toBe(0)
      expect(uploadReleases).toBe(1)
    },
  )

  it("runs the generated application and emits an independently invoked mount-relative provider", async () => {
    let generations = 0
    GolemRouter.define("CatalogRouter", {
      mount: mount("/catalog"),
      openapiProviderMethod: "describeCatalog",
      openApi: Effect.sync(() => {
        generations++
        return OpenApi.fromApi(Api)
      }),
    }).implement(HttpRouter.toHttpEffect(Routes))
    expect(generations).toBe(0)
    const metadata = guest.discoverAgentTypes().find((agent) => agent.typeName === "CatalogRouter")!
    expect(metadata.httpMount!.openapiProviderMethod).toBe("describeCatalog")
    expect(
      metadata.methods.find((method) => method.name === "describeCatalog")!.inputSchema,
    ).toEqual({ tag: "parameters", val: [] })

    const scope = Scope.makeUnsafe()
    const response = await Effect.runPromise(
      HttpRouter.toHttpEffect(Routes).pipe(
        Effect.flatMap((app) =>
          handleApplication(
            {
              method: "GET",
              scheme: "https",
              authority: "example.test",
              path: "/catalog/items/abc",
              query: undefined,
              headers: [],
              body: Stream.empty,
            },
            app,
            "/catalog",
          ),
        ),
        Scope.provide(scope),
      ),
    )
    expect(response.status).toBe(200)
    expect(
      JSON.parse(
        new TextDecoder().decode(await Effect.runPromise(Stream.mkUint8Array(response.body))),
      ),
    ).toEqual({ id: "abc", count: 7 })
    await Effect.runPromise(Scope.close(scope, Exit.void))
    expect(generations).toBe(0)

    await withCaller(principal, () => guest.initialize("CatalogRouter", emptyInput()))
    const wire = await withCaller(principal, () => guest.invoke("describeCatalog", emptyInput()))
    const value = schemaValueFromWit(wire!)
    if (value.tag !== "string") throw new Error("provider must return one string")
    const document = JSON.parse(value.value)
    expect(document.openapi).toBe("3.1.0")
    expect(Object.keys(document.paths)).toEqual(["/items/{id}"])
    expect(document.paths["/items/{id}"].get.parameters).toEqual(
      expect.arrayContaining([expect.objectContaining({ name: "id", in: "path", required: true })]),
    )
    expect(
      document.paths["/items/{id}"].get.responses["200"].content["application/json"].schema
        .properties.count.type,
    ).toBe("integer")
    expect(generations).toBe(1)
  })

  it("provider-only registration is lazy and serialization failures are invocation failures", async () => {
    let generations = 0
    GolemRouter.define("BadProvider", {
      mount: mount("/bad-provider"),
      openApi: Effect.sync(() => {
        generations++
        return { openapi: "3.0.0", info: { title: "invalid", version: "1" }, paths: {} }
      }),
    }).register()
    expect(generations).toBe(0)
    await withCaller(principal, () => guest.initialize("BadProvider", emptyInput()))
    await expect(
      withCaller(principal, () => guest.invoke("openApi", emptyInput())),
    ).rejects.toMatchObject({
      tag: "custom-error",
      val: {
        value: {
          valueNodes: expect.arrayContaining([
            { tag: "string-value", val: expect.stringContaining("openapi-document") },
          ]),
        },
      },
    })
    expect(generations).toBe(1)
  })
})
