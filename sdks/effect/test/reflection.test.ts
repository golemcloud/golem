import { describe, expect, it } from "@effect/vitest"
import { Effect, Fiber, Layer, Result } from "effect"
import { vi } from "vitest"
import type * as AgentHost from "golem:agent/host@2.0.0"
import type * as AgentCommon from "golem:agent/common@2.0.0"
import type * as CoreTypes from "golem:core/types@2.0.0"
import * as Client from "../src/Client.js"
import { bind as bindDynamic } from "../src/DynamicClient.js"
import { AgentHostClient } from "../src/host/AgentHostClient.js"
import { RpcHostError, type RpcConnection } from "../src/host/RpcClient.js"
import { getAgentType, getAgentTypeByAgentId, getAllAgentTypes } from "../src/Reflection.js"
import { SchemaRef } from "../src/SchemaRef.js"
import { emptyMetadata, field, t, v, type SchemaGraph } from "../src/internal/schema-model/model.js"
import { schemaGraphToWit, schemaValueToWit } from "../src/internal/schema-model/wit.js"
import { createScopeCard } from "../src/internal/scopeCard.js"
import {
  agentIdFor,
  fakeRpcInvocation,
  hostAgentIdFor,
  hostInvocationMetadata,
  sdkInvocationMetadata,
} from "./invocation-metadata.js"
import { rpcLayer } from "./rpc-fake.js"

const metadata = emptyMetadata()
const recursive: SchemaGraph = {
  defs: new Map([
    [
      "node",
      {
        name: "Node",
        body: t.record([field("label", t.string()), field("next", t.option(t.ref("node")))]),
      },
    ],
  ]),
  root: t.ref("node"),
}

const registration = (): AgentHost.RegisteredAgentType => {
  const schema = schemaGraphToWit(recursive)
  const stringIndex = schema.typeNodes.length
  schema.typeNodes.push({ body: { tag: "string-type" }, metadata })
  return {
    agentType: {
      typeName: "Recursive",
      kind: "regular",
      description: "recursive reflected agent",
      sourceLanguage: "typescript",
      mode: "durable",
      serial: true,
      schema,
      constructor: {
        description: "constructor",
        inputSchema: {
          tag: "parameters",
          val: [{ name: "name", source: { tag: "user-supplied" }, schema: stringIndex, metadata }],
        },
      },
      methods: [
        {
          name: "walk",
          description: "walk",
          httpEndpoint: [],
          inputSchema: {
            tag: "parameters",
            val: [
              { name: "node", source: { tag: "user-supplied" }, schema: schema.root, metadata },
            ],
          },
          outputSchema: { tag: "single", val: stringIndex },
        },
      ],
      dependencies: [],
      snapshotting: { tag: "disabled" },
      config: [],
    },
  }
}

const hostLayer = (registered?: AgentHost.RegisteredAgentType) =>
  Layer.succeed(
    AgentHostClient,
    AgentHostClient.of({
      getAgentType: async () => registered,
      getAgentTypeByAgentId: async () => registered,
      getAllAgentTypes: async () => (registered === undefined ? [] : [registered]),
    } as never),
  )

describe("reflection", () => {
  it("packs, unpacks, validates, renders, and deeply freezes recursive schemas", () => {
    const ref = new SchemaRef(schemaGraphToWit(recursive))
    const json = { label: "first", next: { label: "last", next: null } }
    expect(ref.unpackJson(ref.packJson(json))).toEqual(json)
    expect(ref.validateJson({ label: "missing-next" })).toMatchObject({ success: true })
    expect(ref.unpackJson(ref.packJson({ label: "missing-next" }))).toEqual({
      label: "missing-next",
      next: null,
    })
    expect(ref.validateValue(ref.packJson(json))).toMatchObject({ success: true })
    expect(ref.toJsonSchema()).toMatchObject({ $schema: expect.any(String) })
    expect(Object.isFrozen(ref.graph)).toBe(true)
    expect(() => (ref.graph.defs as Map<string, unknown>).set("bad", {})).toThrow("immutable")
  })

  it.effect("returns optional discovery and concrete reflected schemas", () =>
    Effect.gen(function* () {
      expect(yield* getAgentType("missing")).toBeUndefined()
      const found = yield* getAgentType("Recursive").pipe(Effect.provide(hostLayer(registration())))
      expect(found?.name).toBe("Recursive")
      expect(
        found?.method("walk")?.input.validateJson({ node: { label: "x", next: null } }),
      ).toMatchObject({ success: true })
      expect(Object.isFrozen(found?.methods)).toBe(true)
      expect(found?.constructorInput.graph.defs).toBe(found?.method("walk")?.input.graph.defs)
      expect(found?.constructorInput.graph.root).toBe(found?.constructorInput.root)
      expect(found?.method("walk")?.output?.graph.root).toBe(found?.method("walk")?.output?.root)
      expect(found?.constructorInput.graph.defs).toBe(found?.method("walk")?.output?.graph.defs)
    }).pipe(Effect.provide(hostLayer())),
  )

  it.effect("surfaces discovery traps and malformed schema graphs as typed failures", () =>
    Effect.gen(function* () {
      const trapped = Layer.succeed(AgentHostClient, {
        getAgentType: async () => {
          throw new Error("host unavailable")
        },
        getAllAgentTypes: async () => {
          throw new Error("host unavailable")
        },
      } as never)
      expect(
        yield* getAgentType("Recursive").pipe(Effect.provide(trapped), Effect.result),
      ).toMatchObject({ _tag: "Failure", failure: { _tag: "ReflectionHostError" } })
      expect(yield* getAllAgentTypes.pipe(Effect.provide(trapped), Effect.result)).toMatchObject({
        _tag: "Failure",
        failure: { _tag: "ReflectionHostError" },
      })

      const malformed = registration()
      malformed.agentType.methods[0]!.outputSchema = { tag: "single", val: 999 }
      expect(
        yield* getAgentType("Recursive").pipe(Effect.provide(hostLayer(malformed)), Effect.result),
      ).toMatchObject({ _tag: "Failure", failure: { _tag: "ReflectionSchemaError" } })
    }),
  )

  it.effect("discovers by agent ID and enumerates types without opening RPC connections", () =>
    Effect.gen(function* () {
      expect(yield* getAgentTypeByAgentId(agentIdFor("missing"))).toBeUndefined()
      expect(yield* getAllAgentTypes).toEqual([])
      const host = Layer.succeed(AgentHostClient, {
        getAgentTypeByAgentId: async (id: CoreTypes.AgentId) => {
          expect(id).toEqual(hostAgentIdFor("instance"))
          return registration()
        },
        getAllAgentTypes: async () => [registration()],
      } as never)
      const found = yield* getAgentTypeByAgentId(agentIdFor("instance")).pipe(Effect.provide(host))
      expect(found?.name).toBe("Recursive")
      expect(found?.method("walk")?.name).toBe("walk")
      const all = yield* getAllAgentTypes.pipe(Effect.provide(host))
      expect(all.map((type) => type.name)).toEqual(["Recursive"])
      expect(Object.isFrozen(all)).toBe(true)
    }).pipe(Effect.provide(hostLayer())),
  )

  it.effect("reports the serial flag of the registered type", () => {
    const nonSerial = registration()
    nonSerial.agentType.serial = false
    const host = Layer.succeed(AgentHostClient, {
      getAllAgentTypes: async () => [registration(), nonSerial],
    } as never)
    return Effect.gen(function* () {
      const all = yield* getAllAgentTypes
      expect(all.map((type) => type.serial)).toEqual([true, false])
    }).pipe(Effect.provide(host))
  })

  it.effect("maps lifecycle factories to upsert, create and getById by mode", () => {
    const raw = registration()
    raw.agentType.mode = "ephemeral"
    const opens: Array<readonly [string, string, unknown]> = []
    let dropped = 0
    const connection = (id: CoreTypes.AgentId) =>
      ({
        agentId: () => Promise.resolve(id),
        drop: () => {
          dropped++
        },
      }) as unknown as RpcConnection
    const rpc = rpcLayer({
      upsert: (name, input) =>
        Effect.sync(() => {
          expect(input.valueNodes).toContainEqual({ tag: "string-value", val: "unique" })
          opens.push(["upsert", name, undefined])
          return connection(hostAgentIdFor("upserted"))
        }),
      create: (name, input, options) =>
        Effect.sync(() => {
          expect(input.valueNodes).toContainEqual({ tag: "string-value", val: "unique" })
          opens.push(["create", name, options])
          return {
            connection: connection(hostAgentIdFor("created")),
            agentId: hostAgentIdFor("created"),
          }
        }),
      getById: (name, id) =>
        Effect.sync(() => {
          opens.push(["getById", name, id])
          return connection(id)
        }),
    })
    const host = Layer.succeed(AgentHostClient, {
      getAgentType: async () => raw,
    } as never)
    return Effect.gen(function* () {
      const ephemeral = (yield* getAgentType("Recursive"))!
      if (ephemeral.mode !== "ephemeral") throw new Error("expected ephemeral mode")
      expect(Object.keys(ephemeral.client).sort()).toEqual(["upsert", "upsertValue"])
      yield* Effect.scoped(
        Effect.gen(function* () {
          const client = yield* ephemeral.client.upsert({ name: "unique" })
          expect("agentId" in client).toBe(false)
        }),
      )
      expect(
        yield* Client.bind(agentIdFor("ephemeral"), ephemeral).pipe(Effect.scoped, Effect.result),
      ).toMatchObject({ _tag: "Failure", failure: { _tag: "ClientBindingError" } })

      raw.agentType.mode = "durable"
      const durable = (yield* getAgentType("Recursive"))!
      if (durable.mode !== "durable") throw new Error("expected durable mode")
      const ids = yield* Effect.scoped(
        Effect.gen(function* () {
          const upserted = yield* durable.client.upsert({ name: "unique" })
          const created = yield* durable.client.create({ name: "unique" })
          const keyed = yield* durable.client.create(
            { name: "unique" },
            { keyed: true, env: { MODE: "test" } },
          )
          const found = yield* durable.client.getById(agentIdFor("existing"))
          const bound = yield* Client.bind(agentIdFor("bound"), durable)
          return yield* Effect.all([
            upserted.agentId,
            created.agentId,
            keyed.agentId,
            found.agentId,
            bound.agentId,
          ])
        }),
      )
      expect(ids).toEqual([
        agentIdFor("upserted"),
        agentIdFor("created"),
        agentIdFor("created"),
        agentIdFor("existing"),
        agentIdFor("bound"),
      ])
      expect(opens).toEqual([
        ["upsert", "Recursive", undefined],
        ["upsert", "Recursive", undefined],
        ["create", "Recursive", { keyed: false, agentConfig: [], env: [] }],
        ["create", "Recursive", { keyed: true, agentConfig: [], env: [["MODE", "test"]] }],
        ["getById", "Recursive", hostAgentIdFor("existing")],
        ["getById", "Recursive", hostAgentIdFor("bound")],
      ])
      expect(dropped).toBe(6)

      const conflict = { tag: "conflict", val: "the key is current" } as const
      expect(
        yield* durable.client.create({ name: "unique" }, { keyed: true }).pipe(
          Effect.scoped,
          Effect.provide(
            rpcLayer({
              create: () => Effect.fail(new RpcHostError(conflict, "WasmRpc.create")),
            }),
          ),
          Effect.result,
        ),
      ).toMatchObject({ _tag: "Failure", failure: { _tag: "RpcCallError", cause: conflict } })
    }).pipe(Effect.provide(Layer.mergeAll(host, rpc)))
  })

  it.effect("preserves canonical defaults and their owning schemas in discovery", () => {
    const raw = registration()
    const valueType = raw.agentType.schema.root
    const optionalType = raw.agentType.schema.typeNodes.length
    raw.agentType.schema.typeNodes.push({
      body: { tag: "option-type", val: valueType },
      metadata,
    })
    const defaultValue = schemaValueToWit(
      v.record([
        v.string("configured"),
        v.option(v.record([v.string("last"), v.option(undefined)])),
      ]),
    )
    raw.agentType.config = [
      { path: ["service.config", "tree"], source: "local", valueType, defaultValue },
      { path: ["absent"], source: "local", valueType: optionalType },
      {
        path: ["explicitNull"],
        source: "local",
        valueType: optionalType,
        defaultValue: schemaValueToWit(v.option(undefined)),
      },
    ]
    return Effect.gen(function* () {
      const identity = agentIdFor("recursive")
      const discoveries = [
        (yield* getAgentType("Recursive"))!,
        (yield* getAgentTypeByAgentId(identity))!,
        (yield* getAllAgentTypes)[0]!,
      ]
      for (const reflected of discoveries) {
        expect(
          reflected.config.map(({ path, source, defaultValue }) => ({
            path,
            source,
            defaultValue,
          })),
        ).toEqual([
          { path: ["service.config", "tree"], source: "local", defaultValue },
          { path: ["absent"], source: "local", defaultValue: undefined },
          {
            path: ["explicitNull"],
            source: "local",
            defaultValue: schemaValueToWit(v.option(undefined)),
          },
        ])
        const declaration = reflected.config[0]!
        expect(declaration.schema.graph.defs).toBe(reflected.constructorInput.graph.defs)
        expect(declaration.schema.unpackJson(declaration.defaultValue!)).toEqual({
          label: "configured",
          next: { label: "last", next: null },
        })
        expect(Object.isFrozen(declaration)).toBe(true)
        declaration.defaultValue!.valueNodes.pop()
        expect(declaration.defaultValue).toEqual(defaultValue)
      }
    }).pipe(Effect.provide(hostLayer(raw)))
  })

  it.effect("validates reflected config before opening a scoped RPC connection", () => {
    const raw = registration()
    const valueType = raw.agentType.schema.typeNodes.length - 1
    raw.agentType.config = [
      { path: ["greeting"], source: "local", valueType },
      { path: ["apiKey"], source: "secret", valueType },
    ]
    const connections: ReadonlyArray<AgentCommon.TypedAgentConfigValue>[] = []
    const rpc = rpcLayer({
      create: (_name, _input, options) =>
        Effect.sync(() => {
          connections.push(options.agentConfig)
          return {
            connection: { drop: () => undefined } as RpcConnection,
            agentId: hostAgentIdFor("created"),
          }
        }),
    })
    const host = Layer.succeed(AgentHostClient, {
      getAgentType: async () => raw,
    } as never)
    return Effect.gen(function* () {
      const reflected = (yield* getAgentType("Recursive"))!
      if (reflected.mode !== "durable") throw new Error("expected durable mode")
      expect(reflected.config[0]?.schema.graph.root).toBe(reflected.config[0]?.schema.root)
      for (const config of [
        [{ path: ["unknown"], value: "x" }],
        [{ path: ["apiKey"], value: "x" }],
        [{ path: ["greeting"], value: 42 }],
      ])
        expect(
          yield* Effect.scoped(
            reflected.client.create({ name: "one" }, { config }).pipe(Effect.result),
          ),
        ).toMatchObject({ _tag: "Failure" })
      expect(connections).toHaveLength(0)

      yield* Effect.scoped(
        reflected.client.create(
          { name: "one" },
          { config: [{ path: ["greeting"], value: "hello" }] },
        ),
      )
      yield* Effect.scoped(
        reflected.client.createValue(reflected.constructorInput.packJson({ name: "two" }), {
          keyed: true,
          config: [{ path: ["greeting"], value: reflected.config[0]!.schema.packJson("hello") }],
        }),
      )
      expect(connections).toHaveLength(2)
      expect(connections.map((entries) => entries.map((entry) => entry.path))).toEqual([
        [["greeting"]],
        [["greeting"]],
      ])
    }).pipe(Effect.provide(Layer.merge(host, rpc)))
  })

  it.effect(
    "validates reflected inputs and outputs and releases pending dynamic calls on interruption",
    () =>
      Effect.gen(function* () {
        const events: string[] = []
        let pending = false
        let output: CoreTypes.SchemaValueTree = {
          root: 0,
          valueNodes: [{ tag: "string-value", val: "answer" }],
        }
        const invocationMetadata = hostInvocationMetadata("actual-id")
        const connection: RpcConnection = {
          agentId: () => Promise.resolve(hostAgentIdFor("actual-id")),
          invokeAndAwait: (_method, _input, _scopeCard, signal) => {
            events.push("call")
            signal.addEventListener("abort", () => events.push("abort"), { once: true })
            return pending
              ? new Promise(() => {})
              : Promise.resolve({ metadata: invocationMetadata, result: output })
          },
          trigger: async () => fakeRpcInvocation("actual-id", output, events),
          schedule: async () => fakeRpcInvocation("actual-id", output, events),
          drop: () => {
            events.push("connection-drop")
          },
        }
        const rpc = rpcLayer({
          upsert: () => Effect.succeed(connection),
          getById: () => Effect.succeed(connection),
        })
        const host = Layer.succeed(AgentHostClient, {
          getAgentType: async () => registration(),
          getAgentTypeByAgentId: async () => registration(),
        } as never)
        yield* Effect.scoped(
          Effect.gen(function* () {
            const type = (yield* getAgentType("Recursive"))!
            if (type.mode !== "durable") throw new Error("expected durable mode")
            const client = yield* type.client.upsert({ name: "unique" })
            const method = yield* client.method("walk")
            expect(Result.isFailure(yield* Effect.result(method.invoke({ node: {} })))).toBe(true)
            expect(events).toEqual([])
            expect(yield* method.invoke({ node: { label: "first", next: null } })).toEqual({
              metadata: sdkInvocationMetadata("actual-id"),
              value: "answer",
            })
            output = { root: 0, valueNodes: [{ tag: "bool-value", val: true }] }
            expect(
              yield* Effect.result(method.invoke({ node: { label: "first", next: null } })),
            ).toMatchObject({ _tag: "Failure", failure: { _tag: "RemoteOutputError" } })
            const scheduled = yield* method.schedule(
              { seconds: 123n, nanoseconds: 4 },
              { node: { label: "first", next: null } },
            )
            expect(scheduled.id).toEqual(sdkInvocationMetadata("actual-id").invocationId)
            expect(yield* Effect.result(scheduled.awaitResult)).toMatchObject({
              _tag: "Failure",
              failure: { _tag: "RemoteOutputError" },
            })
            const secret = { [Symbol.dispose]: vi.fn() }
            output = { root: 0, valueNodes: [{ tag: "secret-value", val: secret as never }] }
            expect(
              Result.isFailure(
                yield* Effect.result(method.invoke({ node: { label: "first", next: null } })),
              ),
            ).toBe(true)
            expect(secret[Symbol.dispose]).toHaveBeenCalledOnce()
            const later = { [Symbol.dispose]: vi.fn() }
            output = { root: 0, valueNodes: [{ tag: "secret-value", val: later as never }] }
            const refused = yield* method.trigger({ node: { label: "first", next: null } }).pipe(
              Effect.flatMap((invocation) => Effect.result(invocation.awaitResult)),
              Effect.scoped,
            )
            expect(Result.isFailure(refused)).toBe(true)
            expect(later[Symbol.dispose]).toHaveBeenCalledOnce()
            output = { root: 0, valueNodes: [{ tag: "string-value", val: "later" }] }
            const triggered = yield* method.trigger({ node: { label: "first", next: null } })
            expect(yield* triggered.awaitResult).toBe("later")
            expect(yield* scheduled.cancel).toBe(true)
          }).pipe(Effect.provide(Layer.mergeAll(host, rpc))),
        )
        expect(events.slice(-4)).toEqual([
          "handle-cancel",
          "handle-drop",
          "handle-drop",
          "connection-drop",
        ])
        events.length = 0
        pending = true
        const fiber = yield* Effect.scoped(
          Effect.gen(function* () {
            const client = yield* bindDynamic(agentIdFor("opaque-id"))
            expect(client.actorId).toBe(client.agentId)
            return yield* client.method("walk").invoke({ root: 0, valueNodes: [] })
          }),
        ).pipe(Effect.provide(Layer.mergeAll(host, rpc)), Effect.forkChild)
        while (!events.includes("call")) yield* Effect.yieldNow
        yield* Fiber.interrupt(fiber)
        expect(events).toEqual(["call", "abort", "connection-drop"])
      }),
  )

  it.effect("attaches a per-call scope card to reflected awaited calls only", () =>
    Effect.gen(function* () {
      const scopeCards: Array<unknown> = []
      const raw = { scope: 1 } as unknown as CoreTypes.PermissionCard
      const scope = createScopeCard(raw)
      const invocationMetadata = hostInvocationMetadata("actual-id")
      const connection = {
        invokeAndAwait: (_name: string, _input: unknown, scopeCard: unknown) => {
          scopeCards.push(scopeCard)
          return Promise.resolve({
            metadata: invocationMetadata,
            result: { root: 0, valueNodes: [{ tag: "string-value", val: "answer" }] },
          })
        },
        trigger: (_name: string, _input: unknown, ...rest: unknown[]) => {
          expect(rest).toEqual([])
          return Promise.resolve(fakeRpcInvocation("actual-id"))
        },
        drop: () => {},
      } as unknown as RpcConnection
      const rpc = rpcLayer({ upsert: () => Effect.succeed(connection) })
      const host = Layer.succeed(AgentHostClient, {
        getAgentType: async () => registration(),
      } as never)
      yield* Effect.scoped(
        Effect.gen(function* () {
          const type = (yield* getAgentType("Recursive"))!
          if (type.mode !== "durable") throw new Error("expected durable mode")
          const client = yield* type.client.upsert({ name: "unique" })
          const method = yield* client.method("walk")
          const node = { node: { label: "first", next: null } }
          yield* method.invoke(node, { scopeCard: scope })
          yield* method.invoke(node)
          yield* method.trigger(node)
        }).pipe(Effect.provide(Layer.mergeAll(host, rpc))),
      )
      expect(scopeCards).toEqual([raw, undefined])
    }),
  )
})
