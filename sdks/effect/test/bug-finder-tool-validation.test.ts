import { beforeEach, describe, expect, it, vi } from "vitest"
import { Cause, Effect, Fiber, Schema, Stream } from "effect"
import * as ToolSchema from "../src/Schema.js"
import { client, type ToolTransport } from "../src/Tool.js"
import { compile } from "../src/WitCodec.js"
import { ToolClient } from "../src/host/ToolClient.js"
import { c, registeredTools, resetTools, toolDefinition } from "../src/internal/tool/model.js"
import { t } from "../src/internal/schema-model/model.js"
import { schemaGraphToWit } from "../src/internal/schema-model/wit.js"
import {
  resetMiddlewares,
  toolMiddlewareGuest,
  universal,
} from "../src/internal/tool/middleware.js"
import { byteItems } from "./tool-middleware-test-support.js"
import { withCaller } from "./mocks/golem-agent-invocation-context.js"

const reverseObjectKeys = (value: unknown): unknown => {
  if (Array.isArray(value)) return value.map(reverseObjectKeys)
  if (value === null || typeof value !== "object") return value
  return Object.fromEntries(
    Object.entries(value)
      .reverse()
      .map(([key, child]) => [key, reverseObjectKeys(child)]),
  )
}

describe("tool metadata WIT validation", () => {
  const emptyParameters = () => {
    const codec = Effect.runSync(compile(Schema.Struct({})))
    return { graph: codec.schemaGraph, value: Effect.runSync(codec.encode({})) }
  }

  beforeEach(() => {
    resetTools()
    resetMiddlewares()
  })

  it("declares the default result formatter and selects the first custom formatter", () => {
    toolDefinition("implicit")
      .body((body) => body.returns(Schema.String))
      .implement({ implicit: () => Effect.succeed("ok") })
    toolDefinition("custom")
      .body((body) => body.returns(Schema.String, { formatters: ["table", "json"] }))
      .implement({ custom: () => Effect.succeed("ok") })
    const results = registeredTools().map((tool) => tool.wire.commands.nodes[0].body!.result!)
    expect(results[0].formatters.map((formatter) => formatter.name)).toEqual(["default"])
    expect(results[0].defaultFormatter).toBe("default")
    expect(results[1].defaultFormatter).toBe("table")
    expect(() =>
      toolDefinition("empty")
        .body((body) => body.returns(Schema.String, { formatters: [] }))
        .implement({ empty: () => Effect.succeed("ok") }),
    ).toThrow(/default formatter/)
  })

  it.each([-1, 0.5, 2 ** 32, Number.NaN, Number.POSITIVE_INFINITY])(
    "rejects count-flag maximum %s outside the canonical u32 range",
    (max) => {
      const definition = toolDefinition("invalid-count").body((body) =>
        body.countFlag("verbose", { max }),
      )

      expect(() => definition.implement({ invalidCount: () => undefined as never })).toThrow()
    },
  )

  it.each([0, 0xffffffff])("accepts count-flag boundary maximum %s", (max) => {
    const definition = toolDefinition("valid-count").body((body) =>
      body.countFlag("verbose", { max }),
    )
    expect(() => definition.implement({ validCount: () => undefined as never })).not.toThrow()
  })

  it("encodes canonical WIT argument classes regardless of builder insertion and does not wrap tail items twice", () => {
    const definition = toolDefinition("ordered").body((body) =>
      body
        .flag("force")
        .option("include", Schema.String, { repeatable: { delimited: "," } })
        .tail("files", Schema.String)
        .positional("pattern", Schema.String),
    )
    definition.implement({ ordered: () => Effect.void })

    const wire = registeredTools()[0].wire
    const body = wire.commands.nodes[0].body!
    expect(body.positionals.fixed.map((x) => x.name)).toEqual(["pattern"])
    expect(body.positionals.tail?.name).toBe("files")
    expect(body.options.map((x) => x.long)).toEqual(["include"])
    expect(body.flags.map((x) => x.long)).toEqual(["force"])
    const tailType = wire.schema.typeNodes[body.positionals.tail!.itemType].body
    expect(tailType.tag).toBe("string-type")
    expect(body.options[0].shape.tag).toBe("repeatable-list")
  })

  it("encodes optional scalars, delimited lists, repeatable maps, and defaults asymmetrically", () => {
    const definition = toolDefinition("option-shapes").body((body) =>
      body
        .positional("source", Schema.String, { default: "stdin" })
        .option("color", Schema.String, { optionalScalar: true, default: "auto" })
        .option("include", Schema.String, { repeatable: "delimited", delim: "," })
        .option("define", ToolSchema.Map(Schema.String, Schema.Number), {
          repeatable: "either",
          delim: ",",
          duplicateKeyPolicy: "last-wins",
          default: new Map([["a", 1]]),
        }),
    )
    definition.implement({ optionShapes: () => Effect.void })

    const body = registeredTools()[0].wire.commands.nodes[0].body!
    expect(body.positionals.fixed[0].default_).toBeDefined()
    expect(body.options.map((option) => option.shape.tag)).toEqual([
      "optional-scalar",
      "repeatable-list",
      "repeatable-map",
    ])
    expect(body.options[0].default_).toBeDefined()
    expect(body.options[1].shape).toMatchObject({
      tag: "repeatable-list",
      val: { repetition: { tag: "delimited", val: "," } },
    })
    expect(body.options[2].shape).toMatchObject({
      tag: "repeatable-map",
      val: {
        repetition: { tag: "either", val: "," },
        duplicateKeyPolicy: "last-wins",
      },
    })
    expect(body.options[2].default_).toBeDefined()
  })

  it("publishes globals on their command and validates inherited collisions and constraint references", () => {
    const valid = toolDefinition("global-tool")
      .body((body) => body.globalOption("profile", Schema.String))
      .command("run", (command) =>
        command.body((body) =>
          body.positional("target", Schema.String).constraint(c.requiresAll(c.present("profile"))),
        ),
      )
    valid.implement({ globalTool: () => Effect.void, run: () => Effect.void })
    expect(registeredTools()[0].wire.commands.nodes[0].globals.options[0].long).toBe("profile")

    resetTools()
    const invalid = toolDefinition("collision")
      .body((body) => body.globalFlag("verbose", { short: "v" }))
      .command("run", (command) => command.body((body) => body.flag("verbose")))
    expect(() =>
      invalid.implement({ collision: () => Effect.void, run: () => Effect.void }),
    ).toThrow(/duplicate argument/)
  })

  it("runs a custom client with Effect streams and cancels the transport when interrupted", async () => {
    const seen: number[] = []
    const cancel = vi.fn()
    const transport: ToolTransport = {
      start: (_tool, path, _input, stdin) =>
        Effect.gen(function* () {
          expect(path).toEqual([])
          if (stdin)
            yield* Effect.promise(async () => {
              for await (const item of stdin) if (item.tag === "ok") seen.push(...item.val)
            })
          return {
            result: Effect.never,
            cancel: Effect.sync(cancel),
            detach: Effect.void,
          }
        }),
    }
    const definition = toolDefinition("streaming").body((body) => body.input())
    const runtime = client(definition, { transport })
    await Effect.runPromise(
      Effect.gen(function* () {
        const fiber = yield* Effect.forkChild(
          runtime({} as never, { stdin: Stream.make(Uint8Array.of(3, 5, 8)) }),
        )
        yield* Effect.sleep("10 millis")
        yield* Fiber.interrupt(fiber)
      }),
    )
    expect(seen).toEqual([3, 5, 8])
    expect(cancel).toHaveBeenCalledOnce()
  })

  it("pumps live stdin concurrently with result observation and finishes the writer", async () => {
    const chunks: number[][] = []
    let finish!: () => void
    const finished = new Promise<void>((resolve) => {
      finish = resolve
    })
    const cancel = vi.fn()
    const writer = {
      write: async (bytes: Uint8Array) => {
        chunks.push([...bytes])
      },
      finish: vi.fn(async () => {
        finish()
      }),
      fail: vi.fn(async () => {}),
    }
    const source = {}
    const invoke = vi.fn((_path, _value, input) => {
      expect(input).toBe(source)
      return {
        get: async () => {
          await finished
          return {}
        },
        cancel,
      }
    })
    const host = ToolClient.of({
      getAllTools: async () => [],
      getTool: async () => undefined,
      createStdinFromStream: () => {
        throw new Error("must use concurrent writer pump")
      },
      createStdin: async () => [writer, source, { wait: () => new Promise(() => {}) }],
      createOutput: () => {
        throw new Error("no stdout declared")
      },
      rpc: () => ({ asyncInvokeAndAwait: invoke }) as never,
      createRpc: () => ({ asyncInvokeAndAwait: invoke }) as never,
    })
    const definition = toolDefinition("pumped").body((body) => body.input({ required: true }))
    await Effect.runPromise(
      client(definition)(
        {},
        {
          stdin: Stream.make(Uint8Array.of(3, 8), new Uint8Array(), Uint8Array.of(13)),
        },
      ).pipe(Effect.provideService(ToolClient, host)),
    )
    expect(chunks).toEqual([[3, 8], [13]])
    expect(writer.finish).toHaveBeenCalledOnce()
    expect(writer.fail).not.toHaveBeenCalled()
    expect(cancel).not.toHaveBeenCalled()
  })

  it("drains declared stdout even when no callback is supplied", async () => {
    let released = false
    const transport: ToolTransport = {
      start: () =>
        Effect.succeed({
          stdout: (async function* () {
            yield { tag: "ok", val: Uint8Array.of(1) } as const
            released = true
          })(),
          result: Effect.promise(
            () =>
              new Promise((resolve) => {
                const poll = () => (released ? resolve({ result: undefined }) : setTimeout(poll, 0))
                poll()
              }),
          ),
          cancel: Effect.void,
          detach: Effect.void,
        }),
    }
    const definition = toolDefinition("backpressured").body((body) => body.output())
    await Effect.runPromise(client(definition, { transport })({}))
    expect(released).toBe(true)
  })

  it("settles stdout and preserves the structured result failure", async () => {
    let stdoutSettled = false
    const transport: ToolTransport = {
      start: () =>
        Effect.succeed({
          stdout: (async function* () {
            try {
              yield { tag: "err", val: { tag: "failed", val: "stdout failed" } } as const
            } finally {
              stdoutSettled = true
            }
          })(),
          result: Effect.fail({ tag: "denied", val: "result failed" } as const),
          cancel: Effect.void,
          detach: Effect.void,
        }),
    }
    const definition = toolDefinition("settle-both").body((body) => body.output())
    const failure = client(definition, { transport })({}).pipe(Effect.flip)

    await expect(Effect.runPromise(failure)).resolves.toMatchObject({
      phase: "invoke",
      cause: { tag: "denied", val: "result failed" },
    })
    expect(stdoutSettled).toBe(true)
  })

  it("normalizes stdout callback failures", async () => {
    const transport: ToolTransport = {
      start: () =>
        Effect.succeed({
          stdout: (async function* () {
            yield { tag: "ok", val: Uint8Array.of(1) } as const
          })(),
          result: Effect.succeed({ result: undefined }),
          cancel: Effect.void,
          detach: Effect.void,
        }),
    }
    const definition = toolDefinition("failed-sink").body((body) => body.output())
    const failure = client(definition, { transport })(
      {},
      { stdout: () => Effect.fail("sink failed") },
    ).pipe(Effect.flip)

    await expect(Effect.runPromise(failure)).resolves.toMatchObject({
      phase: "stream",
      cause: "sink failed",
    })
  })

  it("settles delayed stderr when the stdout callback fails", async () => {
    let stderrSettled = false
    const transport: ToolTransport = {
      start: () =>
        Effect.succeed({
          stdout: (async function* () {
            yield { tag: "ok", val: Uint8Array.of(1) } as const
          })(),
          stderr: (async function* () {
            try {
              await new Promise((resolve) => setTimeout(resolve, 10))
              yield { tag: "ok", val: Uint8Array.of(2) } as const
            } finally {
              stderrSettled = true
            }
          })(),
          result: Effect.succeed({ result: undefined }),
          cancel: Effect.void,
          detach: Effect.void,
        }),
    }
    const definition = toolDefinition("failed-stdout-settles-stderr").body((body) =>
      body.output().stderr(),
    )
    const failure = client(definition, { transport })(
      {},
      { stdout: () => Effect.fail("stdout sink failed") },
    ).pipe(Effect.flip)

    await expect(Effect.runPromise(failure)).resolves.toMatchObject({
      phase: "stream",
      cause: "stdout sink failed",
    })
    expect(stderrSettled).toBe(true)
  })

  it("settles delayed stdout when the stderr callback fails", async () => {
    let stdoutSettled = false
    const transport: ToolTransport = {
      start: () =>
        Effect.succeed({
          stdout: (async function* () {
            try {
              await new Promise((resolve) => setTimeout(resolve, 10))
              yield { tag: "ok", val: Uint8Array.of(1) } as const
            } finally {
              stdoutSettled = true
            }
          })(),
          stderr: (async function* () {
            yield { tag: "ok", val: Uint8Array.of(2) } as const
          })(),
          result: Effect.succeed({ result: undefined }),
          cancel: Effect.void,
          detach: Effect.void,
        }),
    }
    const definition = toolDefinition("failed-stderr-settles-stdout").body((body) =>
      body.output().stderr(),
    )
    const failure = client(definition, { transport })(
      {},
      { stderr: () => Effect.fail("stderr sink failed") },
    ).pipe(Effect.flip)

    await expect(Effect.runPromise(failure)).resolves.toMatchObject({
      phase: "stream",
      cause: "stderr sink failed",
    })
    expect(stdoutSettled).toBe(true)
  })

  it("drains backpressured stdout after its callback fails", async () => {
    let released = false
    const cancel = vi.fn()
    const transport: ToolTransport = {
      start: () =>
        Effect.succeed({
          stdout: (async function* () {
            yield { tag: "ok", val: Uint8Array.of(1) } as const
            released = true
          })(),
          result: Effect.promise(
            () =>
              new Promise((resolve) => {
                const poll = () => (released ? resolve({ result: undefined }) : setTimeout(poll, 0))
                poll()
              }),
          ),
          cancel: Effect.sync(cancel),
          detach: Effect.void,
        }),
    }
    const definition = toolDefinition("failed-backpressured-sink").body((body) => body.output())
    const failure = client(definition, { transport })(
      {},
      { stdout: () => Effect.fail("sink failed") },
    ).pipe(Effect.flip)

    await expect(Effect.runPromise(failure)).resolves.toMatchObject({
      phase: "stream",
      cause: "sink failed",
    })
    expect(released).toBe(true)
    expect(cancel).toHaveBeenCalledOnce()
  })

  it("drains backpressured stdout after its callback defects", async () => {
    let released = false
    const cancel = vi.fn()
    const transport: ToolTransport = {
      start: () =>
        Effect.succeed({
          stdout: (async function* () {
            yield { tag: "ok", val: Uint8Array.of(1) } as const
            released = true
          })(),
          result: Effect.promise(
            () =>
              new Promise((resolve) => {
                const poll = () => (released ? resolve({ result: undefined }) : setTimeout(poll, 0))
                poll()
              }),
          ),
          cancel: Effect.sync(cancel),
          detach: Effect.void,
        }),
    }
    const definition = toolDefinition("defective-backpressured-sink").body((body) => body.output())
    const invocation = Effect.runPromiseExit(
      client(definition, { transport })({}, { stdout: () => Effect.die("sink defect") }),
    )

    const outcome = await Promise.race([
      invocation,
      new Promise<"timed out">((resolve) => setTimeout(() => resolve("timed out"), 100)),
    ])
    expect(outcome).not.toBe("timed out")
    if (outcome === "timed out") throw new Error(outcome)
    expect(outcome._tag).toBe("Failure")
    if (outcome._tag === "Failure") {
      expect(
        outcome.cause.reasons.some(
          (reason) => Cause.isDieReason(reason) && reason.defect === "sink defect",
        ),
      ).toBe(true)
    }
    expect(released).toBe(true)
    expect(cancel).toHaveBeenCalledOnce()
  })

  it("gives missing and malformed structured results precedence over stdout failure", async () => {
    const output = Schema.String
    const wrong = Effect.runSync(compile(Schema.Number))
    const terminals = [
      {},
      {
        result: {
          graph: wrong.schemaGraph,
          value: Effect.runSync(wrong.encode(1)),
        },
      },
    ]
    for (const terminal of terminals) {
      const transport: ToolTransport = {
        start: () =>
          Effect.succeed({
            stdout: (async function* () {
              yield { tag: "err", val: { tag: "failed", val: "stdout failed" } } as const
            })(),
            result: Effect.succeed(terminal),
            cancel: Effect.void,
            detach: Effect.void,
          }),
      }
      const definition = toolDefinition("invalid-result").body((body) =>
        body.output().returns(output),
      )
      const failure = client(definition, { transport })({}).pipe(Effect.flip)

      await expect(Effect.runPromise(failure)).resolves.toMatchObject({ phase: "result" })
    }
  })

  it("accepts a typed result with a structurally equivalent named graph", async () => {
    const declared = Schema.String
    const encoded = Effect.runSync(compile(declared))
    const remoteGraph = schemaGraphToWit({
      defs: new Map([["remote-string", { body: t.string() }]]),
      root: t.ref("remote-string"),
    })
    const transport: ToolTransport = {
      start: () =>
        Effect.succeed({
          result: Effect.succeed({
            result: {
              graph: remoteGraph,
              value: Effect.runSync(encoded.encode("accepted despite the graph mismatch")),
            },
          }),
          cancel: Effect.void,
          detach: Effect.void,
        }),
    }
    const definition = toolDefinition("mismatched-result-graph").body((body) =>
      body.returns(declared),
    )

    await expect(Effect.runPromise(client(definition, { transport })({}))).resolves.toBe(
      "accepted despite the graph mismatch",
    )
  })

  it("accepts a typed result whose graph object keys are reordered", async () => {
    const encoded = Effect.runSync(compile(Schema.Struct({ value: Schema.String })))
    const transport: ToolTransport = {
      start: () =>
        Effect.succeed({
          result: Effect.succeed({
            result: {
              graph: reverseObjectKeys(encoded.schemaGraph) as typeof encoded.schemaGraph,
              value: Effect.runSync(encoded.encode({ value: "ok" })),
            },
          }),
          cancel: Effect.void,
          detach: Effect.void,
        }),
    }
    const definition = toolDefinition("reordered-result-graph").body((body) =>
      body.returns(Schema.Struct({ value: Schema.String })),
    )

    await expect(Effect.runPromise(client(definition, { transport })({}))).resolves.toEqual({
      value: "ok",
    })
  })

  it("reports stdout failure when a valid result graph has reordered object keys", async () => {
    const resultSchema = Schema.Struct({ value: Schema.String })
    const encoded = Effect.runSync(compile(resultSchema))
    const transport: ToolTransport = {
      start: () =>
        Effect.succeed({
          stdout: (async function* () {
            yield { tag: "err", val: { tag: "failed", val: "stdout failed" } } as const
          })(),
          result: Effect.succeed({
            result: {
              graph: reverseObjectKeys(encoded.schemaGraph) as typeof encoded.schemaGraph,
              value: Effect.runSync(encoded.encode({ value: "ok" })),
            },
          }),
          cancel: Effect.void,
          detach: Effect.void,
        }),
    }
    const definition = toolDefinition("reordered-result-graph-with-failed-stdout").body((body) =>
      body.output().returns(resultSchema),
    )

    const failure = client(definition, { transport })({}).pipe(Effect.flip)
    await expect(Effect.runPromise(failure)).resolves.toMatchObject({
      phase: "stream",
      cause: { tag: "failed", val: "stdout failed" },
    })
  })

  it("forwards an explicit discovery lookup name to the transport", async () => {
    const start = vi.fn(() =>
      Effect.succeed({
        result: Effect.succeed({ result: undefined }),
        cancel: Effect.void,
        detach: Effect.void,
      }),
    )
    const definition = toolDefinition("presented-name").body((body) => body)
    await Effect.runPromise(
      client(definition, { transport: { start }, lookupName: "registered-leaf" })({}),
    )
    expect(start).toHaveBeenCalledWith(
      "registered-leaf",
      [],
      expect.anything(),
      undefined,
      false,
      false,
    )
  })

  it("decodes same-shaped host custom errors by authoritative name", async () => {
    const failure = Schema.String
    const definition = toolDefinition("fallible").body((body) =>
      body.error("bad-request", failure).error("unavailable", failure),
    )
    const encoded = Effect.runSync(compile(failure))
    const remoteGraph = schemaGraphToWit({
      defs: new Map([["remote-string", { body: t.string() }]]),
      root: t.ref("remote-string"),
    })
    const transport: ToolTransport = {
      start: () =>
        Effect.succeed({
          result: Effect.fail({
            tag: "remote-tool-error",
            val: {
              tag: "custom-error",
              val: {
                name: "unavailable",
                payload: {
                  graph: remoteGraph,
                  value: Effect.runSync(encoded.encode("no")),
                },
              },
            },
          }),
          cancel: Effect.void,
          detach: Effect.void,
        }),
    }
    const exit = await Effect.runPromiseExit(client(definition, { transport })({}))
    expect(exit._tag).toBe("Failure")
    if (exit._tag === "Failure") {
      expect(String(exit.cause)).toContain("unavailable")
      expect(String(exit.cause)).not.toContain("bad-request")
    }
  })

  it("keeps universal middleware stdin Effect-native and rejects escaped underlying handles", async () => {
    let escaped: Parameters<Parameters<typeof universal>[0]["handler"]>[1] | undefined
    universal({
      name: "audit",
      parameters: Schema.Struct({}),
      handler: (invocation, underlying) =>
        Effect.gen(function* () {
          escaped = underlying
          expect(invocation.stdin).toBeDefined()
          expect(yield* Stream.runCollect(invocation.stdin!)).toHaveLength(2)
          return { result: undefined }
        }),
    })
    const metadata = registeredTools()[0]?.wire ?? {
      version: "0.1.0",
      commands: { nodes: [] },
      schema: { root: 0, typeNodes: [] },
    }
    await withCaller({ tag: "anonymous" }, () =>
      toolMiddlewareGuest.invokeToolMiddleware(
        "audit",
        "target",
        metadata,
        emptyParameters(),
        [],
        { graph: metadata.schema, value: { node: 0 } as never },
        byteItems(
          (async function* () {
            yield 1
            yield 2
          })(),
        ),
        undefined,
        undefined,
        {
          invoke: async () => [
            { get: async () => undefined, cancel: vi.fn() },
            undefined,
            undefined,
          ],
        } as never,
      ),
    )
    const exit = await Effect.runPromiseExit(
      escaped!.invoke([], { graph: metadata.schema, value: { node: 0 } as never }),
    )
    expect(exit._tag).toBe("Failure")
  })

  it("closes middleware-owned stdin and discarded underlying stdout", async () => {
    const stdinReturn = vi.fn(
      async (): Promise<IteratorResult<number>> => ({
        done: true,
        value: undefined,
      }),
    )
    const stdoutReturn = vi.fn(
      async (): Promise<IteratorResult<number>> => ({
        done: true,
        value: undefined,
      }),
    )
    const iterable = (return_: typeof stdinReturn): AsyncIterableIterator<number> => ({
      next: async () => new Promise<IteratorResult<number>>(() => {}),
      return: return_,
      [Symbol.asyncIterator]() {
        return this
      },
    })
    const unit = Effect.runSync(compile(Schema.Void))
    const typedUnit = {
      graph: unit.schemaGraph,
      value: Effect.runSync(unit.encode(undefined)),
    }
    universal({
      name: "cleanup",
      parameters: Schema.Struct({}),
      handler: (_invocation, underlying) =>
        Effect.scoped(Effect.as(underlying.start([], typedUnit), {})),
    })
    const cancel = vi.fn()
    const dispose = vi.fn()
    await withCaller({ tag: "anonymous" }, () =>
      toolMiddlewareGuest.invokeToolMiddleware(
        "cleanup",
        "target",
        {
          version: "0.1.0",
          requiresFilesystem: false,
          commands: { nodes: [] },
          schema: { root: 0, typeNodes: [], defs: [] },
        },
        emptyParameters(),
        [],
        typedUnit,
        byteItems(iterable(stdinReturn)),
        undefined,
        undefined,
        {
          invoke: async () => [
            { get: async () => undefined, cancel, [Symbol.dispose]: dispose },
            byteItems(iterable(stdoutReturn)),
            undefined,
          ],
        } as never,
      ),
    )
    expect(stdinReturn).toHaveBeenCalledOnce()
    expect(stdoutReturn).toHaveBeenCalledOnce()
    expect(dispose).toHaveBeenCalledOnce()
    expect(cancel).not.toHaveBeenCalled()
  })
})
