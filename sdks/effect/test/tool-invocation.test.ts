import { describe, expect, it, vi } from "vitest"
import { Deferred, Effect, Exit, Fiber, Schema, Scope, Stream } from "effect"
import type * as Core from "golem:core/types@2.0.0"
import { client, toolDefinition, liveToolStart } from "../src/Tool.js"
import { ToolClient } from "../src/host/ToolClient.js"
import * as InvocationId from "../src/InvocationId.js"
import { compile } from "../src/WitCodec.js"
import * as ToolSchema from "../src/Schema.js"
import { createToolClientRuntime } from "../src/BridgeTool.js"
import { withUnsentToolInput } from "../src/internal/tool/invocation.js"
import {
  createGuestPermissionCardHandle,
  peekGuestPermissionCardHandle,
} from "../src/internal/schema-model/permissionCardHandle.js"
import { PERMISSION_CARD_INTERNAL } from "../src/internal/schema-model/permissionCardInternal.js"
import { SchemaValueStream } from "golem:core/types@2.0.0"
import { schemaGraphFromWit } from "../src/internal/schema-model/wit.js"
import { v } from "../src/internal/schema-model/model.js"
import { currentImportSignal, __takeDroppedImports } from "./mocks/wasm-rquickjs-import-abort.js"

const uuid = { highBits: 1n, lowBits: 2n }
const payload: Core.TypedSchemaValue = {
  graph: Effect.runSync(compile(Schema.String)).schemaGraph,
  value: { root: 0, valueNodes: [{ tag: "string-value", val: "done" }] },
}
const input: Core.TypedSchemaValue = {
  graph: Effect.runSync(compile(Schema.Struct({}))).schemaGraph,
  value: { root: 0, valueNodes: [{ tag: "record-value", val: [] }] },
}

describe("accepted tool invocations", () => {
  it.each([
    "protocol-error",
    "denied",
    "not-found",
    "remote-internal-error",
    "conflict",
    "cancelled",
    "reentrant-call",
    "resource-exhausted",
  ] as const)("dispatches the outer %s terminal through the tool client", async (tag) => {
    const error = { tag, val: "terminal details" }
    const raw = {
      id: () => ({ owner: { tag: "tool", val: "probe" }, id: uuid }),
      await_: async () => {
        throw error
      },
      [Symbol.dispose]: vi.fn(),
    }
    const method = client(toolDefinition("probe").body((body) => body.returns(Schema.Void)))
    const failure = await Effect.runPromise(
      Effect.scoped(
        Effect.gen(function* () {
          const handle = yield* method.trigger({})
          return yield* Effect.flip(handle.awaitResult)
        }),
      ).pipe(
        Effect.provideService(
          ToolClient,
          ToolClient.of({
            rpc: () => ({ trigger: async () => raw }),
          } as never),
        ),
      ),
    )
    expect(failure).toMatchObject({ _tag: "ToolClientError", cause: error })
    expect(raw[Symbol.dispose]).toHaveBeenCalledOnce()
  })

  it.each(
    ["rpc", "stdin", "host"].flatMap((failure) =>
      [false, true].map((bridge) => ({ failure, bridge })),
    ),
  )(
    "restores unsent cards only before import: $failure bridge=$bridge",
    async ({ failure, bridge }) => {
      const raw = { [Symbol.dispose]: vi.fn() }
      const card = createGuestPermissionCardHandle(
        PERMISSION_CARD_INTERNAL,
        raw as never,
        "concrete",
      )
      const fail = () => {
        throw new Error("setup failed")
      }
      const host = ToolClient.of({
        rpc:
          failure === "rpc"
            ? fail
            : () => ({
                trigger: async () => {
                  throw new Error("host rejection")
                },
              }),
        createStdinFromStream: fail,
      } as never)
      const method = client(
        toolDefinition("probe").body((body) => body.positional("card", ToolSchema.PermissionCard)),
      )
      const codec = Effect.runSync(compile(Schema.Struct({ card: ToolSchema.PermissionCard })))
      const program: Effect.Effect<unknown, unknown, ToolClient | Scope.Scope> = bridge
        ? createToolClientRuntime("probe").accept!(
            [],
            {
              graph: schemaGraphFromWit(codec.schemaGraph),
              value: v.record([v.permissionCard(card)]),
            },
            failure === "stdin" ? Stream.make(new Uint8Array([1])) : undefined,
            undefined,
            () => Effect.void,
            fail,
          )
        : method.trigger(
            { card },
            failure === "stdin" ? Stream.make(new Uint8Array([1])) : undefined,
          )
      const exit = await Effect.runPromiseExit(
        Effect.scoped(program).pipe(Effect.provideService(ToolClient, host)),
      )
      expect(exit._tag).toBe("Failure")
      expect(raw[Symbol.dispose]).not.toHaveBeenCalled()
      if (failure === "host") {
        expect(String(exit)).toContain("host rejection")
        expect(peekGuestPermissionCardHandle(PERMISSION_CARD_INTERNAL, card)).toBeUndefined()
      } else expect(peekGuestPermissionCardHandle(PERMISSION_CARD_INTERNAL, card)).toBe(raw)
    },
  )

  it("closes unsent streams on post-encode interruption and never imports", async () => {
    const close = vi.fn(async () => ({ done: true as const, value: undefined }))
    const stream = await SchemaValueStream.wrap(
      { [Symbol.asyncIterator]: () => ({ next: vi.fn(), return: close }) },
      Promise.resolve(undefined),
    )
    const dispose = vi.fn()
    Object.assign(stream, { [Symbol.dispose]: dispose })
    const imported = vi.fn()
    await Effect.runPromise(
      Effect.gen(function* () {
        const encoded = yield* Deferred.make<void>()
        const task = yield* Effect.forkChild(
          withUnsentToolInput(
            Effect.succeed({ root: 0, valueNodes: [{ tag: "stream-value", val: stream }] }),
            () =>
              Deferred.succeed(encoded, undefined).pipe(
                Effect.andThen(Effect.never),
                Effect.tap(() => Effect.sync(imported)),
              ),
          ),
        )
        yield* Deferred.await(encoded)
        yield* Fiber.interrupt(task)
      }),
    )
    expect(imported).not.toHaveBeenCalled()
    expect(close).toHaveBeenCalledOnce()
    expect(dispose).toHaveBeenCalledOnce()
  })

  it.each([false, true])(
    "transfers valid declared-error cards to the caller, reconstructed=%s",
    async (reconstructed) => {
      const resource = { [Symbol.dispose]: vi.fn() }
      const payload: Core.TypedSchemaValue = {
        graph: Effect.runSync(compile(ToolSchema.PermissionCard)).schemaGraph,
        value: { root: 0, valueNodes: [{ tag: "permission-card-handle", val: resource as never }] },
      }
      const raw = {
        id: () => ({ owner: { tag: "tool", val: "probe" }, id: uuid }),
        await_: async () => {
          throw {
            tag: "remote-tool-error",
            val: { tag: "custom-error", val: { name: "failed", payload } },
          }
        },
        [Symbol.dispose]: vi.fn(),
      }
      const method = client(
        toolDefinition("probe").body((body) => body.error("failed", ToolSchema.PermissionCard)),
      )
      const host = ToolClient.of({
        rpc: () => ({ trigger: async () => raw }),
        getInvocation: () => raw,
      } as never)
      await Effect.runPromise(
        Effect.scoped(
          Effect.gen(function* () {
            const handle = yield* reconstructed
              ? method.getInvocation({
                  toolName: "probe",
                  uuid: "00000000-0000-0001-0000-000000000002",
                } as never)
              : method.trigger({})
            const failure = yield* Effect.flip(handle.awaitResult)
            expect(failure).toMatchObject({ _tag: "ToolFailure", name: "failed" })
            if (!("value" in failure)) throw new Error("missing declared payload")
            expect(
              peekGuestPermissionCardHandle(PERMISSION_CARD_INTERNAL, failure.value as never),
            ).toBe(resource)
          }),
        ).pipe(Effect.provideService(ToolClient, host)),
      )
      expect(resource[Symbol.dispose]).not.toHaveBeenCalled()
    },
  )

  it.each<{ owner: Core.InvocationOwner; resourceRead: boolean }>([
    { owner: { tag: "agent", val: { uuid } }, resourceRead: false },
    { owner: { tag: "tool", val: "nested-tool-name" }, resourceRead: false },
    { owner: { tag: "agent", val: { uuid } }, resourceRead: true },
    { owner: { tag: "tool", val: "nested-tool-name" }, resourceRead: true },
  ])(
    "retains a host-issued $owner.tag owner with resource-read $resourceRead",
    async ({ owner, resourceRead }) => {
      const raw = {
        id: () => ({ owner, id: uuid }),
        status: async () => "completed",
        await_: async () => ({ tag: "tool", val: payload.value }),
        cancel: async () => false,
        [Symbol.dispose]: vi.fn(),
      }
      const trigger = vi.fn(async () => raw)
      const schedule = vi.fn(async () => raw)
      const getInvocation = vi.fn(() => raw)
      const host = ToolClient.of({ rpc: () => ({ trigger, schedule }), getInvocation } as never)
      const definition = toolDefinition("probe").body((body) => body.returns(Schema.String))
      const method = client(resourceRead ? definition.resource({ payload: "result" }) : definition)
      const at = { seconds: 10n, nanoseconds: 20 }
      await Effect.runPromise(
        Effect.scoped(
          Effect.gen(function* () {
            const handle = yield* method.trigger({})
            const parsed = yield* InvocationId.parse(InvocationId.format(handle.id))
            expect(parsed).toEqual(handle.id)
            expect(yield* handle.awaitResult).toBe("done")
            expect(yield* handle.status).toBe("completed")
            expect(yield* handle.cancel).toBe(false)
            const scheduled = yield* method.schedule(at, {})
            expect(yield* scheduled.awaitResult).toBe("done")
            expect(schedule).toHaveBeenCalledWith(at, [], expect.anything())
            const rebuilt = yield* method.getInvocation(parsed)
            expect(yield* rebuilt.awaitResult).toBe("done")
            expect(getInvocation).toHaveBeenCalledWith({ owner, id: uuid })
          }),
        ).pipe(Effect.provideService(ToolClient, host)),
      )
      expect(raw[Symbol.dispose]).toHaveBeenCalledTimes(3)
    },
  )

  it.each([
    { name: "a missing value", output: { tag: "tool", val: undefined }, returns: true },
    { name: "an unexpected value", output: { tag: "tool", val: payload.value }, returns: false },
    { name: "an agent output", output: { tag: "agent", val: payload.value }, returns: true },
  ])("refuses $name", async ({ output, returns }) => {
    const raw = {
      id: () => ({ owner: { tag: "tool", val: "probe" }, id: uuid }),
      await_: async () => output,
      [Symbol.dispose]: vi.fn(),
    }
    const method = client(
      toolDefinition("probe").body((body) => (returns ? body.returns(Schema.String) : body)),
    )
    const failure = await Effect.runPromise(
      Effect.scoped(
        Effect.gen(function* () {
          const handle = yield* method.trigger({})
          return yield* Effect.flip(handle.awaitResult)
        }),
      ).pipe(
        Effect.provideService(
          ToolClient,
          ToolClient.of({ rpc: () => ({ trigger: async () => raw }) } as never),
        ),
      ),
    )
    expect(failure).toMatchObject(
      output.tag === "agent"
        ? { _tag: "ToolClientError", cause: { tag: "protocol-error" } }
        : { _tag: "ToolClientError", phase: "result" },
    )
  })

  it.each(["failed", "missing"])(
    "keeps declared errors unchanged when resource-read notFound is %s",
    async (notFound) => {
      const raw = {
        id: () => ({ owner: { tag: "tool", val: "probe" }, id: uuid }),
        await_: async (): Promise<Core.InvocationOutput> => {
          throw {
            tag: "remote-tool-error",
            val: {
              tag: "custom-error",
              val: { name: "failed", payload },
            },
          }
        },
        [Symbol.dispose]: vi.fn(),
      }
      const host = ToolClient.of({ rpc: () => ({ trigger: async () => raw }) } as never)
      const method = client(
        toolDefinition("probe")
          .resource({ payload: "result", notFound })
          .body((body) =>
            body
              .returns(Schema.String)
              .error("missing", Schema.String)
              .error("failed", Schema.String),
          ),
      )
      const failure = await Effect.runPromise(
        Effect.scoped(
          Effect.gen(function* () {
            const handle = yield* method.trigger({})
            return yield* Effect.flip(handle.awaitResult)
          }),
        ).pipe(Effect.provideService(ToolClient, host)),
      )
      expect(failure).toEqual({ _tag: "ToolFailure", name: "failed", value: "done" })
      expect(raw[Symbol.dispose]).toHaveBeenCalledOnce()
    },
  )

  it.each(["tool", "agent"])(
    "disposes an %s output that a generated client rejects",
    async (tag) => {
      const resource = { [Symbol.dispose]: vi.fn() }
      const value = { root: 0, valueNodes: [{ tag: "secret-value", val: resource }] }
      const raw = {
        id: () => ({ owner: { tag: "tool", val: "probe" }, id: uuid }),
        await_: async () => ({ tag, val: value }),
        [Symbol.dispose]: vi.fn(),
      }
      const runtime = createToolClientRuntime("probe")
      await Effect.runPromise(
        Effect.scoped(
          Effect.gen(function* () {
            const handle = yield* runtime.accept!(
              [],
              { graph: schemaGraphFromWit(input.graph), value: v.record([]) },
              undefined,
              undefined,
              () =>
                Effect.fail({
                  tag: "rpc" as const,
                  error: { tag: "protocol-error" as const, val: "unexpected tool result" },
                }),
              () => {
                throw new Error("unexpected error")
              },
            )
            yield* Effect.flip(handle.awaitResult)
          }),
        ).pipe(
          Effect.provideService(
            ToolClient,
            ToolClient.of({ rpc: () => ({ trigger: async () => raw }) } as never),
          ),
        ),
      )
      expect(resource[Symbol.dispose]).toHaveBeenCalledOnce()
    },
  )

  it("decodes a declared error on an accepted invocation", async () => {
    const raw = {
      id: () => ({ owner: { tag: "tool", val: "probe" }, id: uuid }),
      await_: async () => {
        throw {
          tag: "remote-tool-error",
          val: {
            tag: "custom-error",
            val: { name: "failed", payload },
          },
        }
      },
      [Symbol.dispose]: vi.fn(),
    }
    const host = ToolClient.of({ rpc: () => ({ trigger: async () => raw }) } as never)
    const method = client(
      toolDefinition("probe").body((body) =>
        body.returns(Schema.Void).error("failed", Schema.String),
      ),
    )
    const failure = await Effect.runPromise(
      Effect.scoped(
        Effect.gen(function* () {
          const handle = yield* method.trigger({})
          return yield* Effect.flip(handle.awaitResult)
        }),
      ).pipe(Effect.provideService(ToolClient, host)),
    )
    expect(failure).toEqual({ _tag: "ToolFailure", name: "failed", value: "done" })
    expect(raw[Symbol.dispose]).toHaveBeenCalledOnce()
  })

  it("starts the native import eagerly and explicit cancel drops that subtask", async () => {
    __takeDroppedImports()
    let signal: ReturnType<typeof currentImportSignal>
    const invokeAndAwait = vi.fn(() => {
      signal = currentImportSignal()
      return new Promise<never>(() => {})
    })
    const host = ToolClient.of({ rpc: () => ({ invokeAndAwait }) } as never)
    await Effect.runPromise(
      Effect.scoped(
        Effect.gen(function* () {
          const started = yield* liveToolStart("probe", [], input, undefined, false, false)
          yield* Effect.promise(() =>
            vi.waitFor(() => expect(invokeAndAwait).toHaveBeenCalledOnce()),
          )
          yield* started.cancel
          expect(signal?.aborted).toBe(true)
          expect(yield* Effect.flip(started.result)).toEqual({
            tag: "cancelled",
            val: "tool invocation cancelled",
          })
          expect(__takeDroppedImports()).toBe(1)
        }),
      ).pipe(Effect.provideService(ToolClient, host)),
    )
  })

  it("an interrupt during attachment creation leaves the created endpoints with an owner", async () => {
    let finishCreation!: () => void
    const created = new Promise<void>((resolve) => (finishCreation = resolve))
    const target = { [Symbol.dispose]: vi.fn() }
    const createOutput = vi.fn(async () => {
      await created
      return [target, {}]
    })
    const invokeAndAwait = vi.fn(() => new Promise<never>(() => {}))
    const host = ToolClient.of({ rpc: () => ({ invokeAndAwait }), createOutput } as never)
    await Effect.runPromise(
      Effect.gen(function* () {
        const fiber = yield* Effect.forkChild(
          Effect.scoped(liveToolStart("probe", [], input, undefined, true, false)).pipe(
            Effect.provideService(ToolClient, host),
          ),
        )
        yield* Effect.promise(() => vi.waitFor(() => expect(createOutput).toHaveBeenCalledOnce()))
        const interrupted = yield* Effect.forkChild(Fiber.interrupt(fiber))
        // The interrupt reaches the start while creation is still masked.
        yield* Effect.promise(() => new Promise((resolve) => setTimeout(resolve, 10)))
        finishCreation()
        yield* Fiber.join(interrupted)
      }),
    )
    // The interrupted start either releases the endpoint before it submits the call, or submits
    // it, so that the host owns it and the abort cancels the call.
    await vi.waitFor(() =>
      expect(target[Symbol.dispose].mock.calls.length + invokeAndAwait.mock.calls.length).toBe(1),
    )
    if (invokeAndAwait.mock.calls.length === 1) {
      expect(invokeAndAwait.mock.calls[0]).toContain(target)
    }
  })

  it("a failed attachment creation releases the endpoints that opened before it", async () => {
    const target = { [Symbol.dispose]: vi.fn() }
    const createOutput = vi
      .fn()
      .mockResolvedValueOnce([target, {}])
      .mockRejectedValueOnce(new Error("no second output"))
    const invokeAndAwait = vi.fn()
    const host = ToolClient.of({ rpc: () => ({ invokeAndAwait }), createOutput } as never)
    const exit = await Effect.runPromiseExit(
      Effect.scoped(liveToolStart("probe", [], input, undefined, true, true)).pipe(
        Effect.provideService(ToolClient, host),
      ),
    )
    expect(Exit.isFailure(exit)).toBe(true)
    expect(invokeAndAwait).not.toHaveBeenCalled()
    expect(target[Symbol.dispose]).toHaveBeenCalledOnce()
  })

  it("can cancel before the native import starts", async () => {
    const invokeAndAwait = vi.fn()
    const host = ToolClient.of({ rpc: () => ({ invokeAndAwait }) } as never)
    await Effect.runPromise(
      Effect.scoped(
        Effect.gen(function* () {
          const started = yield* liveToolStart("probe", [], input, undefined, false, false)
          yield* started.cancel
          expect(yield* Effect.flip(started.result)).toEqual({
            tag: "cancelled",
            val: "tool invocation cancelled",
          })
          expect(invokeAndAwait).not.toHaveBeenCalled()
        }),
      ).pipe(Effect.provideService(ToolClient, host)),
    )
  })
})
