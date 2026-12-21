import { beforeEach, describe, expect, it } from "@effect/vitest"
import { Effect, Layer, Schema } from "effect"
import * as Golem from "../src/index.js"
import * as Actor from "../src/Actor.js"
import * as ActorIdentity from "../src/ActorIdentity.js"
import * as Actors from "../src/Actors.js"
import * as FunctionApi from "../src/Function.js"
import * as FunctionReflection from "../src/FunctionReflection.js"
import * as BridgeFunction from "../src/BridgeFunction.js"
import * as SelfActorId from "../src/SelfActorId.js"
import * as ToolReflection from "../src/ToolReflection.js"

describe("actor and function terminology", () => {
  beforeEach(() => Actor.__resetActors())

  it("shares every exported terminology-bearing runtime value", () => {
    for (const module of [
      Golem.Agent,
      Golem.Agents,
      Golem.AgentIdentity,
      Golem.Client,
      Golem.DynamicClient,
      Golem.Ids,
      Golem.Principal,
      Golem.SelfAgentId,
      Golem.Bridge,
      Golem.BridgeTool,
      Golem.WitTypes,
      Golem.Schema,
      Golem.Tool,
      Golem.Reflection,
      ToolReflection,
      Golem.Http,
      Golem.Permissions,
      Golem.Middleware,
    ]) {
      const exports = module as unknown as Record<string, unknown>
      for (const [name, value] of Object.entries(exports)) {
        const synonym = name
          .replaceAll("Agent", "Actor")
          .replaceAll("agent", "actor")
          .replaceAll("Tool", "Function")
          .replaceAll("tool", "function")
        if (synonym !== name) expect(exports[synonym], name).toBe(value)
      }
    }
    expect(Actor.defineActor).toBe(Golem.defineAgent)
    expect(ActorIdentity.ActorIdentityError).toBe(Golem.AgentIdentity.AgentIdentityError)
    expect(Actors.getActors).toBe(Golem.Agents.getAgents)
    expect(FunctionApi.FunctionInvokeError).toBe(Golem.Tool.ToolInvokeError)
    expect(FunctionReflection.FunctionCommand).toBe(ToolReflection.ToolCommand)
    expect(BridgeFunction.FunctionTransport).toBe(FunctionApi.ToolTransport)
    expect(SelfActorId.SelfActorId).toBe(Golem.SelfAgentId.SelfAgentId)
  })

  it("mixes authoring spellings without a second registration or changed user name", () => {
    const spec = Golem.defineActor({
      name: "UserAgentTool",
      id: {},
      methods: { read: Golem.method({ input: {}, success: Schema.Number }) },
    })
    expect(spec.actorId).toBe(spec.agentId)
    const implemented: Golem.Actor.ImplementedActor<
      Record<never, never>,
      typeof spec.methods,
      "durable"
    > = spec.implement({
      init: () => Effect.succeed(42),
      methods: (value) => ({ read: () => Effect.succeed(value) }),
    })
    expect(implemented.actorId).toBe(implemented.agentId)
    expect(Actor.dispatchDiscoverActorTypes().map((entry) => entry.typeName)).toEqual([
      "UserAgentTool",
    ])
    expect(Actor.dispatchDiscoverActorTypes()).toEqual(Golem.Agent.dispatchDiscoverAgentTypes())
    const client = Golem.defineActorClient({ name: spec.name, id: {}, methods: spec.methods })
    expect(client.actorId).toBe(client.agentId)
    for (const surface of [spec, implemented, client]) {
      expect(Object.getOwnPropertyDescriptor(surface, "actorId")?.enumerable).toBe(false)
      expect(Object.keys(surface)).not.toContain("actorId")
      expect({ ...surface }).not.toHaveProperty("actorId")
    }
    const ephemeral = Golem.defineAgentClient({
      name: "Ephemeral",
      mode: "ephemeral",
      id: {},
      methods: {},
    })
    const typecheck = () => {
      // @ts-expect-error Ephemeral actor identity still requires a phantom ID.
      ephemeral.actorId({})
      ephemeral.actorId({}, "00000000-0000-0000-0000-000000000000")
    }
    void typecheck
  })

  it("provides the same Effect service under either function spelling", () => {
    const transport: FunctionApi.FunctionTransport = {
      start: () => Effect.die("not invoked"),
    }
    expect(
      Effect.runSync(
        FunctionApi.ToolTransport.pipe(
          Effect.provide(Layer.succeed(FunctionApi.FunctionTransport, transport)),
        ),
      ),
    ).toBe(transport)
    expect(FunctionApi.ok(1)).toEqual({ _tag: "ToolSuccess", value: 1 })
    expect(FunctionApi.err("Oops", 1)).toEqual({ _tag: "ToolFailure", name: "Oops", value: 1 })
    const error = new FunctionApi.FunctionClientError("input", "bad")
    expect(error).toBeInstanceOf(Golem.Tool.ToolClientError)
    expect(error._tag).toBe("ToolClientError")
  })

  it("preserves identifier records, holder tags, retry keys and error tags", () => {
    const schemaId: Golem.Ids.ActorId = Schema.decodeUnknownSync(Golem.Ids.ActorId)({
      componentId: { uuid: { highBits: 0n, lowBits: 1n } },
      agentId: "x",
    })
    expect(schemaId.agentId).toBe("x")
    const id = { componentId: { uuid: { highBits: 0n, lowBits: 1n } }, agentId: "x" }
    expect(Golem.Permissions.Holder.actor(id)).toEqual(Golem.Permissions.Holder.agent(id))
    expect(Golem.Retry.Props.targetActorType).toBe("target-agent-type")
    const unknown = new Golem.Reflection.UnknownMethodError("UserAgent", "read")
    expect(unknown.actorType).toBe(unknown.agentType)
    expect(unknown._tag).toBe("UnknownMethodError")
    const snapshot = new Golem.Snapshot.SnapshotDatabaseNotDeclaredError("UserAgent", "db")
    expect(snapshot.actorName).toBe(snapshot.agentName)
  })
})
