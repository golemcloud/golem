import { beforeEach, describe, expect, it, vi } from "vitest"
import { Context, Effect, Layer, Schema, SchemaGetter, Stream } from "effect"
import { compile } from "../src/WitCodec.js"
import {
  err,
  type HandlerContext,
  resetTools,
  toolDefinition,
  ToolInvokeError,
} from "../src/Tool.js"
import { invokeRegistered } from "../src/internal/tool/runtime.js"
import * as Durability from "../src/Durability.js"
import * as Host from "./mocks/golem-durability.js"
import * as Http from "../src/Http.js"
import { compileDefinition } from "../src/internal/tool/model.js"
import { readFileSync } from "node:fs"
import * as InvocationHost from "./mocks/golem-agent-invocation-context.js"

it("encodes the shared report HTTP declarations", () => {
  const definition = toolDefinition("report", { http: Http.mount("/reports") })
    .command("generate", (c) =>
      c.http(Http.post("/generate")).body((b) => b.returns(Schema.String)),
    )
    .command("status", (c) =>
      c.http(Http.get("/status/{id}")).body((b) => b.positional("id", Schema.String)),
    )
    .command("admin", (c) =>
      c
        .http(Http.prefix("/admin"))
        .command("purge", (p) =>
          p.http(Http.delete("/purge/{id}")).body((b) => b.positional("id", Schema.String)),
        ),
    )
  const { wire } = compileDefinition(definition)
  const path = (segments: NonNullable<typeof wire.httpMount>["pathPrefix"]) =>
    "/" +
    segments
      .map((s) =>
        s.tag === "literal"
          ? s.val
          : `{${s.tag === "remaining-path-variable" ? "*" : ""}${s.val.variableName}}`,
      )
      .join("/")
  const commands: unknown[] = []
  const visit = (index: number, names: string[]) => {
    const node = wire.commands.nodes[index]!
    if (node.http?.tag === "prefix")
      commands.push({ command: names.join("."), prefix: path(node.http.val.pathSuffix) })
    if (node.http?.tag === "endpoint")
      commands.push({
        command: names.join("."),
        method: node.http.val.httpMethod.tag.toUpperCase(),
        suffix: path(node.http.val.pathSuffix),
      })
    for (const child of node.subcommands) visit(child, [...names, wire.commands.nodes[child]!.name])
  }
  visit(0, [])
  expect({ mount: path(wire.httpMount!.pathPrefix), commands }).toEqual(
    JSON.parse(
      readFileSync(new URL("../../../test-data/tool-http-report.json", import.meta.url), "utf8"),
    ),
  )
  expect(wire.commands.nodes[1]!.http).toMatchObject({ tag: "endpoint", val: { mode: undefined } })
})

it("preserves tool endpoint options and rejects agent admission", () => {
  const declaration = Http.post("/events?filter={filter}", {
    routeId: "report-events",
    mode: "durableStreams",
    headers: { "X-Trace": "trace" },
    responseHeaders: { "X-Report": "ready" },
    durableStreams: {
      slots: [{ source: "output", slot: "stdout", name: "events", contentType: "text/plain" }],
      load: { maxConcurrentReadersPerStream: 3, maxAppendRequestsPerSecondPerStream: 7 },
    },
  })
  const definition = toolDefinition("options", { http: Http.mount("/options") }).command(
    "events",
    (c) =>
      c
        .http(declaration)
        .body((b) => b.positional("filter", Schema.String).positional("trace", Schema.String)),
  )
  const endpoint = compileDefinition(definition).wire.commands.nodes[1]!.http
  expect(endpoint).toMatchObject({
    tag: "endpoint",
    val: {
      routeId: "report-events",
      mode: "durable-streams",
      headerVars: [{ headerName: "X-Trace", variableName: "trace" }],
      queryVars: [{ queryParamName: "filter", variableName: "filter" }],
      responseHeaders: [{ name: "X-Report", value: "ready" }],
      durableStreams: {
        slots: [
          { source: { tag: "output", val: "stdout" }, name: "events", contentType: "text/plain" },
        ],
        load: { maxConcurrentReadersPerStream: 3, maxAppendRequestsPerSecondPerStream: 7 },
      },
    },
  })
  expect(() => Http.compileToolHttp(Http.post("/events", { auth: true }))).toThrow("export")
  expect(() => Http.compileToolMount(Http.mount("/{agent-type}"))).toThrow("system variables")
  for (const mount of [
    Http.mount("/reports", { agentIdBinding: Http.agentId.query("instance") }),
    Http.mount("/reports/{instance}", {
      agentIdBinding: Http.agentId.path("instance"),
      createRoute: "/reports",
    }),
    { ...Http.mount("/reports"), createRoute: [] },
  ]) {
    expect(() => Http.compileToolMount(mount)).toThrow("only a path")
  }
})

const input = () => {
  const codec = Effect.runSync(compile(Schema.Struct({})))
  return {
    graph: codec.schemaGraph,
    value: Effect.runSync(codec.encode({}) as Effect.Effect<any, any>),
  }
}

const iterator = () => {
  const return_ = vi.fn(async () => ({ done: true as const, value: undefined }))
  return {
    return_,
    value: {
      next: async () => ({ done: true as const, value: undefined }),
      return: return_,
      [Symbol.asyncIterator]() {
        return this
      },
    },
  }
}

const writer = () => ({ write: vi.fn(), finish: vi.fn(), fail: vi.fn() })

describe("registered tool guest runtime", () => {
  beforeEach(resetTools)

  it("interrupts a cancelled tool, joins its finalizer, and keeps the cancelled wire outcome", async () => {
    let deliver!: () => void
    let entered!: () => void
    let finalized = false
    const started = new Promise<void>((resolve) => (entered = resolve))
    const requested = new Promise<void>((resolve) => (deliver = resolve))
    const observer = vi
      .spyOn(InvocationHost, "cancelRequested")
      .mockReturnValueOnce(Object.assign(requested, { weak: () => requested }))
    toolDefinition("cooperative-cancel")
      .body((body) => body)
      .implement({
        cooperativeCancel: (_, context) =>
          Effect.gen(function* () {
            expect(context.signal.aborted).toBe(false)
            entered()
            return yield* Effect.never
          }).pipe(
            Effect.ensuring(
              Effect.sync(() => {
                finalized = true
              }),
            ),
          ),
      })
    try {
      const result = invokeRegistered(
        "cooperative-cancel",
        [],
        input(),
        undefined,
        undefined,
        undefined,
      )
      await started
      deliver()
      await expect(result).rejects.toEqual({ tag: "cancelled" })
      expect(finalized).toBe(true)
    } finally {
      observer.mockRestore()
    }
  })

  it("uses the registered layer while encoding the output", async () => {
    class Suffix extends Context.Service<Suffix, { readonly value: string }>()("test/Suffix") {}
    const output = Schema.String.pipe(
      Schema.decodeTo(Schema.String, {
        decode: SchemaGetter.transformEffect(Effect.succeed),
        encode: SchemaGetter.transformEffect((value) =>
          Effect.gen(function* () {
            const suffix = yield* Suffix
            return `${value}${suffix.value}`
          }),
        ),
      }),
    )
    toolDefinition("layer-codec")
      .body((body) => body.returns(output))
      .implement(
        { layerCodec: () => Effect.succeed("value") },
        Layer.succeed(Suffix, { value: "!" }),
      )

    const result = await invokeRegistered(
      "layer-codec",
      [],
      input(),
      undefined,
      undefined,
      undefined,
    )
    const codec = Effect.runSync(compile(Schema.String))
    await expect(Effect.runPromise(codec.decode(result.result!.value))).resolves.toBe("value!")
  })

  it("runs custom durability in registered layer acquisition and release", async () => {
    Host.__resetAll()
    const durable = (name: string) =>
      Durability.wrapInfallible(
        {
          iface: "",
          function: name,
          functionType: Durability.FunctionType.writeRemote,
          requestSchema: Schema.Struct({}),
          success: Schema.String,
        },
        {},
        Effect.succeed(name),
      )
    toolDefinition("layer-durability")
      .body((body) => body)
      .implement(
        { layerDurability: () => Effect.void },
        Layer.effectDiscard(Effect.acquireRelease(durable("acquire"), () => durable("release"))),
      )
    await expect(
      invokeRegistered("layer-durability", [], input(), undefined, undefined, undefined),
    ).resolves.toEqual({ result: undefined })
    expect(Host.__getBeginCalls().map((call) => call.functionName)).toEqual(["acquire", "release"])
  })

  it("closes the registered layer scope after output encoding", async () => {
    let finalized = false
    class Scoped extends Context.Service<Scoped, true>()("test/Scoped") {}
    const layer = Layer.effect(
      Scoped,
      Effect.acquireRelease(Effect.succeed(true as const), () =>
        Effect.sync(() => (finalized = true)),
      ),
    )
    toolDefinition("scoped")
      .body((body) => body.returns(Schema.String))
      .implement(
        {
          scoped: () =>
            Effect.gen(function* () {
              yield* Scoped
              return "ok"
            }),
        },
        layer,
      )

    await invokeRegistered("scoped", [], input(), undefined, undefined, undefined)
    expect(finalized).toBe(true)
  })

  it("encodes a declared ToolFailure from the typed failure channel", async () => {
    toolDefinition("failure")
      .body((body) => body.error("rejected", Schema.Struct({ reason: Schema.String })))
      .implement({ failure: () => Effect.fail(err("rejected", { reason: "no" })) })

    await expect(
      invokeRegistered("failure", [], input(), undefined, undefined, undefined),
    ).rejects.toMatchObject({
      tag: "custom-error",
      val: { name: "rejected" },
    })
  })

  it("validates required and undeclared stream slots against the command body", async () => {
    const requiredHandler = vi.fn(() => Effect.void)
    toolDefinition("required-streams")
      .body((body) => body.input({ required: true }).output({ required: true }))
      .implement({ requiredStreams: requiredHandler })
    await expect(
      invokeRegistered("required-streams", [], input(), undefined, undefined, undefined),
    ).rejects.toMatchObject({ tag: "invalid-input" })
    expect(requiredHandler).not.toHaveBeenCalled()

    const absentHandler = vi.fn(() => Effect.void)
    toolDefinition("absent-streams")
      .body((body) => body)
      .implement({ absentStreams: absentHandler })
    const supplied = iterator()
    const stdout = writer()
    await expect(
      invokeRegistered("absent-streams", [], input(), supplied.value, stdout as never, undefined),
    ).rejects.toMatchObject({ tag: "invalid-input" })
    expect(absentHandler).not.toHaveBeenCalled()
    expect(supplied.return_).toHaveBeenCalledOnce()
    expect(stdout.finish).toHaveBeenCalledOnce()
  })

  it("closes unused and rejected stdin and completes early-rejected stdout once", async () => {
    toolDefinition("streams")
      .body((body) => body.input())
      .implement({ streams: () => Effect.void })
    const unused = iterator()
    await invokeRegistered("streams", [], input(), unused.value, undefined, undefined)
    expect(unused.return_).toHaveBeenCalledOnce()

    const rejected = iterator()
    const stdout = writer()
    await expect(
      invokeRegistered("streams", ["missing"], input(), rejected.value, stdout as never, undefined),
    ).rejects.toMatchObject({ tag: "invalid-command-path" })
    expect(rejected.return_).toHaveBeenCalledOnce()
    expect(stdout.finish).toHaveBeenCalledOnce()
    expect(stdout.fail).not.toHaveBeenCalled()
  })

  it("rejects an empty successful stdin chunk", async () => {
    toolDefinition("empty-stdin-chunk")
      .body((body) => body.input({ required: true }))
      .implement({
        emptyStdinChunk: (_input, context) => Stream.runDrain(context.stdin!),
      })
    const stdin = {
      async *[Symbol.asyncIterator]() {
        yield { tag: "ok" as const, val: new Uint8Array() }
      },
    }

    await expect(
      invokeRegistered("empty-stdin-chunk", [], input(), stdin, undefined, undefined),
    ).rejects.toMatchObject({ tag: "invalid-input" })
  })

  it.each([false, true])(
    "settles both output terminals before returning when one finish fails (declared error: %s)",
    async (declaredError) => {
      toolDefinition("settle-output-terminals")
        .body((body) => body.output().stderr().error("rejected", Schema.String))
        .implement({
          settleOutputTerminals: () =>
            declaredError ? Effect.fail(err("rejected", "no")) : Effect.void,
        })
      let releaseStderr!: () => void
      const stderrGate = new Promise<void>((resolve) => (releaseStderr = resolve))
      let terminalCount = 0
      let terminalStarted!: () => void
      const bothTerminalsStarted = new Promise<void>((resolve) => (terminalStarted = resolve))
      const markTerminalStarted = () => {
        terminalCount += 1
        if (terminalCount === 2) terminalStarted()
      }
      const stdout = {
        write: vi.fn(),
        finish: vi.fn(async () => {
          markTerminalStarted()
          throw new Error("stdout finish failed")
        }),
        fail: vi.fn(),
      }
      const stderr = {
        write: vi.fn(),
        finish: vi.fn(() => {
          markTerminalStarted()
          return stderrGate
        }),
        fail: vi.fn(),
      }
      let settled = false
      const invocation = invokeRegistered(
        "settle-output-terminals",
        [],
        input(),
        undefined,
        stdout as never,
        stderr as never,
      ).finally(() => (settled = true))
      await bothTerminalsStarted
      expect(stdout.finish).toHaveBeenCalledOnce()
      expect(stderr.finish).toHaveBeenCalledOnce()
      expect(settled).toBe(false)
      releaseStderr()
      if (declaredError) await expect(invocation).rejects.toMatchObject({ tag: "custom-error" })
      else await expect(invocation).resolves.toEqual({ result: undefined })
      expect(settled).toBe(true)
    },
  )

  it.each([false, true])(
    "preserves the outcome when both finishes and one release fail (%s)",
    async (declared) => {
      toolDefinition("both-finishes")
        .body((body) => body.output().stderr().error("rejected", Schema.String))
        .implement({
          bothFinishes: () => (declared ? Effect.fail(err("rejected", "no")) : Effect.void),
        })
      const outputs = [0, 1].map((index) => ({
        write: vi.fn(),
        finish: vi.fn(async () => {
          throw new Error(`finish ${index}`)
        }),
        fail: vi.fn(),
        [Symbol.dispose]: vi.fn(() => {
          if (index === 0) throw new Error("release")
        }),
      }))
      const invocation = invokeRegistered(
        "both-finishes",
        [],
        input(),
        undefined,
        outputs[0] as never,
        outputs[1] as never,
      )
      if (declared) await expect(invocation).rejects.toMatchObject({ tag: "custom-error" })
      else await expect(invocation).resolves.toEqual({ result: undefined })
      for (const output of outputs) {
        expect(output.finish).toHaveBeenCalledOnce()
        expect(output.fail).not.toHaveBeenCalled()
        expect(output[Symbol.dispose]).toHaveBeenCalledOnce()
      }
    },
  )

  it.each(["result", "error-payload", "undeclared", "exception", "defect", "cancel"])(
    "distinguishes malformed %s from handler crashes",
    async (kind) => {
      toolDefinition("boundary")
        .body((body) =>
          body.output().stderr().returns(Schema.String).error("rejected", Schema.String),
        )
        .implement({
          boundary: (() => {
            switch (kind) {
              case "result":
                return Effect.succeed(42)
              case "error-payload":
                return Effect.succeed(err("rejected", 42))
              case "undeclared":
                return Effect.succeed(err("missing", "no"))
              case "exception":
                throw new Error("handler exception")
              case "defect":
                return Effect.die(new Error("handler defect"))
              default:
                return Effect.interrupt
            }
          }) as never,
        })
      const stdout = writer()
      const stderr = writer()
      const invocation = invokeRegistered(
        "boundary",
        [],
        input(),
        undefined,
        stdout as never,
        stderr as never,
      )
      const malformed = ["result", "error-payload", "undeclared"].includes(kind)
      if (malformed) await expect(invocation).rejects.toMatchObject({ tag: "invalid-result" })
      else await expect(invocation).rejects.not.toMatchObject({ tag: "invalid-result" })
      for (const output of [stdout, stderr]) {
        expect(output.finish).toHaveBeenCalledTimes(malformed ? 1 : 0)
        expect(output.fail).toHaveBeenCalledTimes(malformed ? 0 : 1)
      }
    },
  )

  it.each(["success", "declared"])(
    "classifies %s encoder defects without catching handler defects",
    async (kind) => {
      for (const fault of ["throw", "die", "interrupt"] as const) {
        const schema = Schema.String.pipe(
          Schema.decodeTo(Schema.String, {
            decode: SchemaGetter.transformEffect(Effect.succeed),
            encode: SchemaGetter.transformEffect(() => {
              if (fault === "throw") throw new Error("encoder threw")
              return fault === "die" ? Effect.die(new Error("encoder defect")) : Effect.interrupt
            }),
          }),
        )
        resetTools()
        toolDefinition("encoder")
          .body((body) => body.output().stderr().returns(schema).error("rejected", schema))
          .implement({
            encoder: () =>
              kind === "success" ? Effect.succeed("ok") : Effect.fail(err("rejected", "no")),
          })
        const stdout = writer()
        const stderr = writer()
        const invocation = invokeRegistered(
          "encoder",
          [],
          input(),
          undefined,
          stdout as never,
          stderr as never,
        )
        if (fault === "interrupt")
          await expect(invocation).rejects.not.toMatchObject({ tag: "invalid-result" })
        else await expect(invocation).rejects.toMatchObject({ tag: "invalid-result" })
        for (const output of [stdout, stderr]) {
          expect(output.finish).toHaveBeenCalledTimes(fault === "interrupt" ? 0 : 1)
          expect(output.fail).toHaveBeenCalledTimes(fault === "interrupt" ? 1 : 0)
        }
      }
    },
  )

  it("preserves independent stream terminals, structured outcomes, and stdin cleanup", async () => {
    const terminalWriter = () => {
      const bytes: number[] = []
      let terminal: "ended" | "failed" | undefined
      return {
        bytes,
        get terminal() {
          return terminal
        },
        writer: {
          write: vi.fn(async (chunk: Uint8Array) => bytes.push(...chunk)),
          finish: vi.fn(async () => {
            terminal = "ended"
          }),
          fail: vi.fn(async () => {
            terminal = "failed"
          }),
        },
      }
    }
    const run = async (
      name: string,
      handler: (
        input: Record<string, never>,
        context: HandlerContext,
      ) => Effect.Effect<unknown, unknown, any>,
    ) => {
      toolDefinition(name)
        .body((body) =>
          body.input().output().stderr().returns(Schema.String).error("rejected", Schema.String),
        )
        .implement({
          [name.replace(/-([a-z])/g, (_, c: string) => c.toUpperCase())]: handler,
        } as never)
      const stdin = iterator()
      const stdout = terminalWriter()
      const stderr = terminalWriter()
      const outcome = await invokeRegistered(
        name,
        [],
        input(),
        stdin.value,
        stdout.writer as never,
        stderr.writer as never,
      ).then(
        (result) => ({ tag: "success" as const, result }),
        (error) => ({ tag: "failure" as const, error }),
      )
      return { outcome, stdin, stdout, stderr }
    }
    const partial = (context: any) =>
      Effect.gen(function* () {
        yield* context.stdout(Stream.make(Uint8Array.of(1), Uint8Array.of(2, 3)))
        yield* context.stderr(Stream.succeed(Uint8Array.of(9)))
      })

    const success = await run("tuple-success", (_input, context) =>
      partial(context).pipe(Effect.as("ok")),
    )
    expect(success.outcome.tag).toBe("success")
    expect(success.stdout.bytes).toEqual([1, 2, 3])
    expect(success.stderr.bytes).toEqual([9])
    expect([success.stdout.terminal, success.stderr.terminal]).toEqual(["ended", "ended"])
    expect(success.stdin.return_).toHaveBeenCalledOnce()

    const declared = await run("tuple-declared", (_input, context) =>
      partial(context).pipe(Effect.andThen(Effect.fail(err("rejected", "no")))),
    )
    expect(declared.outcome).toMatchObject({
      tag: "failure",
      error: { tag: "custom-error" },
    })
    expect(declared.stdout.bytes).toEqual([1, 2, 3])
    expect([declared.stdout.terminal, declared.stderr.terminal]).toEqual(["ended", "ended"])
    expect(declared.stdin.return_).toHaveBeenCalledOnce()

    const explicitFailure = await run("tuple-explicit-failure", (_input, context) =>
      context.stdout!(
        Stream.concat(
          Stream.succeed(Uint8Array.of(4, 5)),
          Stream.fail(
            new ToolInvokeError({ tag: "invalid-result", val: "explicit stdout failure" }),
          ),
        ),
      ).pipe(Effect.ignore, Effect.as("ok")),
    )
    expect(explicitFailure.outcome.tag).toBe("success")
    expect(explicitFailure.stdout.bytes).toEqual([4, 5])
    expect([explicitFailure.stdout.terminal, explicitFailure.stderr.terminal]).toEqual([
      "failed",
      "ended",
    ])

    const exception = await run("tuple-exception", () => Effect.die("boom"))
    expect(exception.outcome.tag).toBe("failure")
    expect([exception.stdout.terminal, exception.stderr.terminal]).toEqual(["failed", "failed"])

    const cancellation = await run("tuple-cancellation", () => Effect.interrupt)
    expect(cancellation.outcome.tag).toBe("failure")
    expect([cancellation.stdout.terminal, cancellation.stderr.terminal]).toEqual([
      "failed",
      "failed",
    ])

    const abandoned = await run("tuple-abandoned-writers", () => Effect.succeed("ok"))
    expect(abandoned.outcome.tag).toBe("success")
    expect(abandoned.stdout.bytes).toEqual([])
    expect([abandoned.stdout.terminal, abandoned.stderr.terminal]).toEqual(["ended", "ended"])
  })
})
