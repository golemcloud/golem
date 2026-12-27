/** Effect-native Golem tool definitions, clients, and guest runtime. @since 1.6.0 */
export * from "./internal/tool/model.js"
export { toolGuest } from "./internal/tool/runtime.js"

import type * as Common from "golem:tool/common@0.1.0"
import type * as Host from "golem:tool/host@0.1.0"
import { withSignal } from "wasm-rquickjs:import-abort"
import { Cause, Context, Deferred, Duration, Effect, Exit, Schema, Scope, Stream } from "effect"
import { AbortableStreamIterable } from "./internal/abortableStreamIterable.js"
import { ToolClient } from "./host/ToolClient.js"
import { toolInvocation, withUnsentToolInput } from "./internal/tool/invocation.js"
import { ToolResultDecoder } from "./internal/tool/resultDecoder.js"
import type { Invocation, InvocationId } from "./InvocationId.js"
import { parseUuid } from "golem:core/types@2.0.0"
import { agentIdToWit } from "./internal/agentId.js"
import {
  type BodyModel,
  canonicalInputFields,
  type CommandModel,
  type ToolDefinition,
  registerToolClientFactory,
} from "./internal/tool/model.js"
import { compile } from "./WitCodec.js"
import { withCapabilityTransaction } from "./internal/schema-model/capabilityTransaction.js"
import { schemaValueFromWit } from "./internal/schema-model/wit.js"
import {
  decodedToolFailure,
  discardRejectedPayload,
} from "./internal/tool/discardRejectedPayload.js"
import { makeResultObserver, wholeToolCall } from "./internal/tool/resultObserver.js"

export { ToolClient } from "./host/ToolClient.js"

/** Convert a kebab-case protocol name to its TypeScript client spelling. @since 1.6.0 @category models */
export type CamelCase<S extends string> = S extends `${infer H}-${infer T}`
  ? `${H}${Capitalize<CamelCase<T>>}`
  : S

/** A failure while preparing, transporting, or decoding a tool invocation. @since 1.6.0 @category errors */
export class ToolClientError extends Error {
  readonly _tag = "ToolClientError"
  constructor(
    readonly phase: "input" | "invoke" | "declared-error" | "result" | "stream",
    readonly cause: unknown,
  ) {
    super(`Tool client ${phase} failed: ${String(cause)}`)
  }
}

/** Invocation returned by an injectable transport. Async iterables stay behind this seam. @since 1.6.0 @category models */
export interface TransportInvocation {
  readonly result: Effect.Effect<Common.InvocationResult, unknown>
  readonly stdout?: AsyncIterable<Host.ByteStreamItem>
  readonly stderr?: AsyncIterable<Host.ByteStreamItem>
  readonly cancel: Effect.Effect<void>
  readonly detach: Effect.Effect<void>
}

/** Injectable low-level transport used by local typed clients. @since 1.6.0 @category models */
export interface ToolTransport {
  readonly start: (
    tool: string,
    path: readonly string[],
    input: Common.TypedSchemaValue,
    stdin: AsyncIterable<Host.ByteStreamItem> | undefined,
    stdout: boolean,
    stderr: boolean,
  ) => Effect.Effect<TransportInvocation, unknown>
}

/** Context tag for overriding the generated-client tool transport. @since 1.6.0 @category services */
export const ToolTransport = Context.Service<ToolTransport>("effect-golem/ToolTransport")

/** Application-level input and output streams. @since 1.6.0 @category models */
export interface Streams {
  readonly stdin?: Stream.Stream<Uint8Array, ToolClientError>
  readonly stdout?: (
    stream: Stream.Stream<Uint8Array, ToolClientError>,
  ) => Effect.Effect<void, unknown>
  readonly stderr?: (
    stream: Stream.Stream<Uint8Array, ToolClientError>,
  ) => Effect.Effect<void, unknown>
}

/** Typed client options. @since 1.6.0 @category models */
export interface ClientOptions {
  readonly transport?: ToolTransport
  /** Registered leaf name used for host lookup when it differs from metadata identity. */
  readonly lookupName?: string
}

type Input<B extends BodyModel> = {
  readonly [K in keyof B["fields"] as undefined extends B["fields"][K]["Type"]
    ? never
    : CamelCase<string & K>]: B["fields"][K]["Type"]
} & {
  readonly [K in keyof B["fields"] as undefined extends B["fields"][K]["Type"]
    ? CamelCase<string & K>
    : never]?: B["fields"][K]["Type"]
}
type Output<B extends BodyModel> = B["output"] extends Schema.Top ? B["output"]["Type"] : void
type DeclaredError<B extends BodyModel> = B["errors"][number] extends infer E
  ? E extends { readonly name: infer N extends string; readonly schema: infer S extends Schema.Top }
    ? import("./internal/tool/model.js").ToolFailure<N, S["Type"]>
    : never
  : never
type ClientNode<M extends CommandModel, R = never> = (M["body"] extends BodyModel
  ? ((
      input: Input<M["body"]>,
      streams?: Streams,
    ) => Effect.Effect<Output<M["body"]>, ToolClientError | DeclaredError<M["body"]>, R>) & {
      readonly trigger: (
        input: Input<M["body"]>,
        stdin?: Stream.Stream<Uint8Array>,
      ) => Effect.Effect<
        Invocation<Output<M["body"]>, ToolClientError | DeclaredError<M["body"]>>,
        ToolClientError,
        ToolClient | Scope.Scope
      >
      readonly schedule: (
        at: Host.Datetime,
        input: Input<M["body"]>,
      ) => Effect.Effect<
        Invocation<Output<M["body"]>, ToolClientError | DeclaredError<M["body"]>>,
        ToolClientError,
        ToolClient | Scope.Scope
      >
      readonly getInvocation: (
        id: InvocationId,
      ) => Effect.Effect<
        Invocation<Output<M["body"]>, ToolClientError | DeclaredError<M["body"]>>,
        ToolClientError,
        ToolClient | Scope.Scope
      >
    }
  : object) & {
  readonly [K in keyof M["children"] as CamelCase<string & K>]: ClientNode<M["children"][K], R>
}
/** Client projected from a tool definition. @since 1.6.0 @category models */
export type Client<D extends ToolDefinition<any, any>, R = never> = ClientNode<D["model"], R>

const streamItems = (source: Stream.Stream<Uint8Array, ToolClientError>) =>
  Stream.map(source, (val): Host.ByteStreamItem => ({ tag: "ok", val }))

const decodeByteStream = (source: AsyncIterable<Host.ByteStreamItem>) =>
  Stream.fromAsyncIterable(source, (cause) => new ToolClientError("stream", cause)).pipe(
    Stream.mapEffect((item) =>
      item.tag === "ok"
        ? Effect.succeed(item.val)
        : Effect.fail(new ToolClientError("stream", item.val)),
    ),
  )

const drainByteStream = (source: AsyncIterable<Host.ByteStreamItem>) =>
  Stream.runDrain(decodeByteStream(source))

/** Start a scoped invocation using the contextual tool host. @since 1.6.0 @category constructors */
export const liveToolStart = (
  tool: string,
  path: readonly string[],
  input: Common.TypedSchemaValue,
  stdin: AsyncIterable<Host.ByteStreamItem> | undefined,
  withStdout: boolean,
  withStderr: boolean,
  reflected = false,
) =>
  Effect.gen(function* () {
    const host = yield* ToolClient
    const rpc = yield* Effect.try({
      try: () => (reflected ? host.createRpc(tool) : host.rpc(tool)),
      catch: (cause) => new ToolClientError("invoke", cause),
    })
    // The endpoints, the submission that owns them and the finalizer that releases an unobserved
    // submission are set up while masked, so an interrupt never leaves endpoints without an owner.
    let observed = false
    const { inputEndpoints, stdout, stderr, future } = yield* Effect.uninterruptible(
      Effect.gen(function* () {
        // Until the submission takes them, the start owns the input and every endpoint it opened.
        const releaseUnsent = async (endpoints: readonly unknown[]) => {
          for (const endpoint of endpoints) {
            try {
              ;(endpoint as { [Symbol.dispose]?: () => void } | undefined)?.[Symbol.dispose]?.()
            } catch {
              // Continue releasing unsent attachments.
            }
          }
          await Effect.runPromise(discardRejectedPayload(input, Effect.fail(undefined))).catch(
            () => undefined,
          )
        }
        const { inputEndpoints, stdout, stderr } = yield* Effect.tryPromise({
          try: async () => {
            let inputEndpoints: Awaited<ReturnType<typeof host.createStdin>> | undefined
            let stdout: Awaited<ReturnType<typeof host.createOutput>> | undefined
            let stderr: Awaited<ReturnType<typeof host.createOutput>> | undefined
            try {
              inputEndpoints = stdin ? await host.createStdin() : undefined
              stdout = withStdout ? await host.createOutput() : undefined
              stderr = withStderr ? await host.createOutput() : undefined
            } catch (cause) {
              await releaseUnsent([...(inputEndpoints ?? []), stdout?.[0], stderr?.[0]])
              throw cause
            }
            return { inputEndpoints, stdout, stderr }
          },
          catch: (cause) => new ToolClientError("invoke", cause),
        })
        const controller = new AbortController()
        const pending = Promise.resolve().then(async () => {
          if (controller.signal.aborted) {
            await releaseUnsent([inputEndpoints?.[1], stdout?.[0], stderr?.[0]])
            throw controller.signal.reason
          }
          return withSignal(controller.signal, () =>
            rpc.invokeAndAwait([...path], input, inputEndpoints?.[1], stdout?.[0], stderr?.[0]),
          )
        })
        const future = {
          get: () => pending,
          cancel: () => controller.abort({ tag: "cancelled", val: "tool invocation cancelled" }),
        }
        // Until the result observer owns the invocation, closing the scope cancels it: before
        // submission the endpoints are released, after it the host cancels the call. Nothing
        // awaits the cancelled submission, so the finalizer also consumes its rejection.
        yield* Effect.addFinalizer(() =>
          Effect.sync(() => {
            if (!observed) {
              pending.catch(() => undefined)
              future.cancel()
            }
          }),
        )
        return { inputEndpoints, stdout, stderr, future }
      }),
    )
    if (inputEndpoints && stdin) {
      const [writer, , closed] = inputEndpoints
      const pump = decodeByteStream(stdin).pipe(
        Stream.filter((chunk) => chunk.length > 0),
        Stream.runForEach((chunk) =>
          Effect.tryPromise({ try: () => writer.write(chunk), catch: (cause) => cause }),
        ),
        Effect.andThen(Effect.tryPromise({ try: () => writer.finish(), catch: (cause) => cause })),
        Effect.catch((cause) =>
          Effect.promise(() => writer.fail({ tag: "failed", val: String(cause) })).pipe(
            Effect.ignoreCause,
          ),
        ),
      )
      yield* Effect.forkScoped(
        Effect.raceFirst(
          pump,
          Effect.promise(() => closed.wait()),
        ).pipe(Effect.ignoreCause),
      )
    }
    const observer = yield* makeResultObserver(future, async (result, error) => {
      const remote = remoteToolError(error)
      const payload =
        result?.result ?? (remote?.tag === "custom-error" ? remote.val.payload : undefined)
      await Effect.runPromise(discardRejectedPayload(payload, Effect.fail(undefined))).catch(
        () => undefined,
      )
    })
    observed = true
    yield* Effect.addFinalizer(() => observer.detach.pipe(Effect.ignoreCause))
    return {
      ...observer,
      stdout: stdout?.[1],
      stderr: stderr?.[1],
    }
  })

const cachedCompile = <S extends Schema.Top>(schema: S) =>
  Effect.runSync(
    Effect.cachedWithTTL(
      Effect.map(compile(schema), (compiled) => ({
        ...compiled,
        decodeModel: Schema.decodeEffect(compiled.codec),
      })),
      (exit) => (Exit.hasInterrupts(exit) ? Duration.zero : Duration.infinity),
    ),
  )

/** Construct an Effect client from a local definition. @since 1.6.0 @category constructors */
export function client<D extends ToolDefinition<any, any>>(
  definition: D,
  options: ClientOptions & { readonly transport: ToolTransport },
): Client<D>
export function client<D extends ToolDefinition<any, any>>(
  definition: D,
  options?: ClientOptions,
): Client<D, ToolClient>
export function client<D extends ToolDefinition<any, any>>(
  definition: D,
  options: ClientOptions = {},
): Client<D, ToolClient> {
  const commands: CompiledToolCommand[] = []
  const collect = (model: CommandModel, path: string[]) => {
    if (model.body) {
      const fields = canonicalInputFields(definition, path)!
      commands.push({
        path,
        fields: Object.keys(fields),
        stdout: !!model.body.stdout,
        stderr: !!model.body.stderr,
        input: cachedCompile(Schema.Struct(fields)),
        output: model.body.output ? cachedCompile(model.body.output) : undefined,
        errors: model.body.errors.map((entry) => ({
          name: entry.name,
          codec: cachedCompile(entry.schema),
        })),
      })
    }
    for (const child of Object.values(model.children)) collect(child, [...path, child.name])
  }
  collect(definition.model, [])
  return clientCompiled(definition.name, commands, options)
}

type ClientWireCodec = Effect.Success<ReturnType<typeof cachedCompile<any>>>

interface CompiledToolCommand {
  readonly path: readonly string[]
  readonly fields: readonly string[]
  readonly stdout: boolean
  readonly stderr: boolean
  readonly input: Effect.Effect<ClientWireCodec, unknown, any>
  readonly output?: Effect.Effect<ClientWireCodec, unknown, any>
  readonly errors: readonly { name: string; codec: Effect.Effect<ClientWireCodec, unknown, any> }[]
}

function clientCompiled(
  name: string,
  commands: readonly CompiledToolCommand[],
  options: ClientOptions = {},
): any {
  const start: (
    tool: string,
    path: readonly string[],
    input: Common.TypedSchemaValue,
    stdin: AsyncIterable<Host.ByteStreamItem> | undefined,
    stdout: boolean,
    stderr: boolean,
  ) => Effect.Effect<TransportInvocation, unknown, ToolClient | Scope.Scope> =
    options.transport?.start ?? liveToolStart
  const call = (command: CompiledToolCommand, input: Record<string, unknown>, streams?: Streams) =>
    Effect.scoped(
      Effect.gen(function* () {
        const codec = yield* command.input.pipe(
          Effect.mapError((cause) => new ToolClientError("input", cause)),
        )
        const canonicalInput = Object.fromEntries(
          command.fields.flatMap((name) => {
            const inputName = name.replace(/-([a-z0-9])/g, (_, c: string) => c.toUpperCase())
            return Object.hasOwn(input, inputName) ? [[name, input[inputName]]] : []
          }),
        )
        const value = yield* codec
          .encodeAsync(canonicalInput)
          .pipe(Effect.mapError((cause) => new ToolClientError("input", cause)))
        const stdin = streams?.stdin
          ? new AbortableStreamIterable(streamItems(streams.stdin), yield* Effect.context<never>())
          : undefined
        if (stdin) yield* Effect.addFinalizer(() => Effect.promise(() => stdin.close()))
        return yield* wholeToolCall(
          start(
            options.lookupName ?? name,
            command.path,
            { graph: codec.schemaGraph, value },
            stdin,
            command.stdout,
            command.stderr,
          ).pipe(Effect.mapError((cause) => new ToolClientError("invoke", cause))),
          (started) =>
            Effect.gen(function* () {
              yield* Effect.addFinalizer(() => started.detach.pipe(Effect.ignoreCause))
              if (command.stdout && !started.stdout)
                return yield* Effect.fail(
                  new ToolClientError("stream", "required stdout is missing"),
                )
              if (command.stderr && !started.stderr)
                return yield* Effect.fail(
                  new ToolClientError("stream", "required stderr is missing"),
                )
              const stdoutIterator = started.stdout?.[Symbol.asyncIterator]()
              const stdout = stdoutIterator
                ? { [Symbol.asyncIterator]: () => stdoutIterator }
                : undefined
              const stderrIterator = started.stderr?.[Symbol.asyncIterator]()
              const stderr = stderrIterator
                ? { [Symbol.asyncIterator]: () => stderrIterator }
                : undefined
              const consumeOutput = (
                output: AsyncIterable<Host.ByteStreamItem> | undefined,
                consume: Streams["stdout"] | Streams["stderr"],
              ) =>
                output
                  ? consume
                    ? consume(decodeByteStream(output)).pipe(
                        Effect.catchCause((cause) =>
                          cause.reasons.some(Cause.isInterruptReason)
                            ? Effect.failCause(cause)
                            : drainByteStream(output).pipe(
                                Effect.ignore,
                                Effect.andThen(Effect.failCause(cause)),
                              ),
                        ),
                      )
                    : drainByteStream(output)
                  : Effect.void
              const consumed = yield* Deferred.make<readonly Exit.Exit<void, unknown>[]>()
              const consume = Effect.all(
                [
                  consumeOutput(stdout, streams?.stdout),
                  consumeOutput(stderr, streams?.stderr),
                ].map((output) =>
                  Effect.exit(
                    output.pipe(
                      Effect.mapError((cause) =>
                        cause instanceof ToolClientError
                          ? cause
                          : new ToolClientError("stream", cause),
                      ),
                    ),
                  ),
                ),
                { concurrency: "unbounded" },
              ).pipe(Effect.tap((exits) => Deferred.succeed(consumed, exits)))
              const consumeSucceeded = Deferred.await(consumed).pipe(
                Effect.flatMap((exits) => {
                  const failure = exits.find(Exit.isFailure)
                  return failure && Exit.isFailure(failure)
                    ? Effect.failCause(failure.cause)
                    : Effect.void
                }),
              )
              const invocationResult = started.result.pipe(
                Effect.catchIf(
                  (): boolean => true,
                  (cause: unknown) => {
                    const toolError = remoteToolError(cause)
                    if (toolError?.tag === "custom-error") {
                      const declared = command.errors.find(
                        (entry) => entry.name === toolError.val.name,
                      )
                      if (!declared)
                        return discardRejectedPayload(
                          toolError.val.payload,
                          Deferred.await(consumed),
                        ).pipe(
                          Effect.andThen(
                            Effect.fail(
                              new ToolClientError("declared-error", {
                                tag: "unknown-error",
                                name: toolError.val.name,
                                payload: toolError.val.payload,
                              }),
                            ),
                          ),
                        )
                      return discardRejectedPayload(
                        toolError.val.payload,
                        Effect.gen(function* () {
                          const codec = yield* declared.codec.pipe(
                            Effect.mapError(
                              (error) => new ToolClientError("declared-error", error),
                            ),
                          )
                          if (!sameWireGraph(codec.schemaGraph, toolError.val.payload.graph))
                            return yield* Effect.fail(
                              new ToolClientError(
                                "declared-error",
                                `custom error '${declared.name}' schema does not match`,
                              ),
                            )
                          return yield* withCapabilityTransaction((transaction) =>
                            Effect.gen(function* () {
                              const model = yield* Effect.try(() =>
                                schemaValueFromWit(toolError.val.payload.value, transaction),
                              ).pipe(
                                Effect.mapError(
                                  (error) => new ToolClientError("declared-error", error),
                                ),
                              )
                              const decoded = yield* codec
                                .decodeModel(model)
                                .pipe(
                                  Effect.mapError(
                                    (error) => new ToolClientError("declared-error", error),
                                  ),
                                )
                              yield* Deferred.await(consumed)
                              return decoded
                            }),
                          )
                        }),
                      ).pipe(
                        Effect.flatMap((value) =>
                          Effect.fail({
                            _tag: "ToolFailure",
                            name: declared.name,
                            value,
                          } as const),
                        ),
                      )
                    }
                    return Effect.fail(new ToolClientError("invoke", cause))
                  },
                ),
              )
              const decodedResult = invocationResult.pipe(
                Effect.flatMap((result) =>
                  discardRejectedPayload(
                    result.result,
                    Effect.gen(function* () {
                      if (result.stdout !== undefined || result.stderr !== undefined)
                        return yield* Effect.fail(
                          new ToolClientError(
                            "result",
                            "tool returned output attachments in its result",
                          ),
                        )
                      if (!command.output) {
                        if (result.result !== undefined)
                          return yield* Effect.fail(
                            new ToolClientError("result", "unexpected remote result"),
                          )
                        return yield* consumeSucceeded
                      }
                      if (!result.result)
                        return yield* Effect.fail(new ToolClientError("result", "missing result"))
                      const output = yield* command.output.pipe(
                        Effect.mapError((cause) => new ToolClientError("result", cause)),
                      )
                      return yield* withCapabilityTransaction((transaction) =>
                        Effect.gen(function* () {
                          const model = yield* Effect.try(() =>
                            schemaValueFromWit(result.result!.value, transaction),
                          ).pipe(Effect.mapError((cause) => new ToolClientError("result", cause)))
                          const decoded = yield* output
                            .decodeModel(model)
                            .pipe(Effect.mapError((cause) => new ToolClientError("result", cause)))
                          yield* consumeSucceeded
                          return decoded
                        }),
                      )
                    }),
                  ),
                ),
              )
              const [, resultExit] = yield* Effect.all(
                [consume, Effect.exit(decodedResult)] as const,
                { concurrency: "unbounded" },
              )
              if (Exit.isFailure(resultExit)) {
                yield* started.cancel
                return yield* Effect.failCause(resultExit.cause)
              }
              return resultExit.value
            }),
        )
      }),
    )

  const nodes = new Map<string, any>()
  for (const command of commands) {
    const decode = (
      terminal: import("golem:core/types@2.0.0").Result<
        Common.TypedSchemaValue | undefined,
        import("golem:core/types@2.0.0").RpcError
      >,
    ): Effect.Effect<any, any, any> => {
      const error = terminal.tag === "err" ? remoteToolError(terminal.val) : undefined
      const declared =
        error?.tag === "custom-error"
          ? command.errors.find((entry) => entry.name === error.val.name)
          : undefined
      const payload =
        terminal.tag === "ok"
          ? terminal.val
          : error?.tag === "custom-error"
            ? error.val.payload
            : undefined
      return discardRejectedPayload(
        payload,
        Effect.gen(function* () {
          if (terminal.tag === "err" && (!declared || error?.tag !== "custom-error"))
            return yield* Effect.fail(new ToolClientError("invoke", terminal.val))
          const codecEffect = terminal.tag === "err" ? declared!.codec : command.output
          if (!codecEffect) {
            if (payload)
              return yield* Effect.fail(new ToolClientError("result", "unexpected remote result"))
            return undefined
          }
          if (!payload) return yield* Effect.fail(new ToolClientError("result", "missing result"))
          const codec = yield* codecEffect
          if (!sameWireGraph(codec.schemaGraph, payload.graph))
            return yield* Effect.fail(new ToolClientError("result", "remote schema does not match"))
          const value = yield* withCapabilityTransaction((transaction) =>
            Effect.try(() => schemaValueFromWit(payload.value, transaction)).pipe(
              Effect.flatMap(codec.decodeModel),
            ),
          )
          if (terminal.tag === "err")
            return yield* Effect.fail(
              decodedToolFailure({ _tag: "ToolFailure", name: declared!.name, value }),
            )
          return value
        }).pipe(
          Effect.mapError((cause) =>
            cause instanceof ToolClientError ||
            (typeof cause === "object" &&
              cause !== null &&
              "_tag" in cause &&
              cause._tag === "ToolFailure")
              ? cause
              : new ToolClientError("result", cause),
          ),
        ),
      )
    }
    let declaredResult: ToolResultDecoder | undefined
    const resultDecoder = Effect.map(command.output ?? Effect.succeed(undefined), (codec) => {
      declaredResult ??= new ToolResultDecoder(() => codec?.schemaGraph)
      return declaredResult
    })
    const accept = (
      input: Record<string, unknown>,
      at?: Host.Datetime,
      stdin?: Stream.Stream<Uint8Array>,
    ) =>
      Effect.gen(function* () {
        const host = yield* ToolClient
        const codec = yield* command.input
        const expected = yield* resultDecoder
        const canonical = Object.fromEntries(
          command.fields.map((field) => [
            field,
            input[field.replace(/-([a-z0-9])/g, (_, c: string) => c.toUpperCase())],
          ]),
        )
        return yield* withUnsentToolInput(codec.encodeAsync(canonical), (value, transfer) =>
          Effect.gen(function* () {
            const source = stdin
              ? yield* Stream.toAsyncIterableEffect(
                  Stream.map(stdin, (val): Host.ByteStreamItem => ({ tag: "ok", val })),
                )
              : undefined
            const rpc = host.rpc(options.lookupName ?? name)
            return yield* toolInvocation(
              Effect.tryPromise({
                try: () => {
                  const endpoint = !at && source ? host.createStdinFromStream(source) : undefined
                  transfer()
                  return at
                    ? rpc.schedule(at, [...command.path], { graph: codec.schemaGraph, value })
                    : rpc.trigger([...command.path], { graph: codec.schemaGraph, value }, endpoint)
                },
                catch: (cause) => new ToolClientError("invoke", cause),
              }),
              expected,
              decode,
            )
          }),
        )
      })
    const method = (input: Record<string, unknown>, streams?: Streams) =>
      call(command, input, streams)
    Object.assign(method, {
      trigger: (input: Record<string, unknown>, stdin?: Stream.Stream<Uint8Array>) =>
        accept(input, undefined, stdin),
      schedule: (at: Host.Datetime, input: Record<string, unknown>) => accept(input, at),
      getInvocation: (id: InvocationId) =>
        Effect.gen(function* () {
          const host = yield* ToolClient
          return yield* toolInvocation(
            Effect.try({
              try: () =>
                host.getInvocation!({
                  owner:
                    id.toolName === undefined
                      ? { tag: "agent", val: agentIdToWit(id.agentId) }
                      : { tag: "tool", val: id.toolName },
                  id: parseUuid(id.uuid),
                }),
              catch: (cause) => new ToolClientError("invoke", cause),
            }),
            yield* resultDecoder,
            decode,
          )
        }),
    })
    nodes.set(command.path.join("/"), method)
  }
  if (!nodes.has("")) nodes.set("", {})
  for (const command of commands) {
    for (let i = 0; i < command.path.length; i++) {
      const parent = command.path.slice(0, i).join("/")
      const path = command.path.slice(0, i + 1).join("/")
      if (!nodes.has(path)) nodes.set(path, {})
      const name = command.path[i]!.replace(/-([a-z0-9])/g, (_, c: string) => c.toUpperCase())
      nodes.get(parent)[name] = nodes.get(path)
    }
  }
  return nodes.get("")
}

registerToolClientFactory(client)

/** A caller-owned typed subset of a remote tool's commands. @since 1.6.0 @category models */
export interface ToolClientDefinition<D extends ToolDefinition<any, any>> {
  readonly name?: string
  readonly definition: D
  readonly client: (
    targetName?: string,
    options?: Omit<ClientOptions, "lookupName">,
  ) => Client<D, ToolClient>
}

/** Bind a typed command subset optimistically, without discovery. @since 1.6.0 @category constructors */
export const toolClientDefinition = <D extends ToolDefinition<any, any>>(
  definition: D,
  name?: string,
): ToolClientDefinition<D> =>
  Object.freeze({
    name,
    definition,
    client: (targetName?: string, options: Omit<ClientOptions, "lookupName"> = {}) => {
      const lookupName = name ?? targetName
      if (!lookupName)
        throw new TypeError("a nameless tool client definition requires a target name")
      return client(definition, { ...options, lookupName })
    },
  })

const isToolError = (value: unknown): value is Common.ToolError =>
  typeof value === "object" && value !== null && "tag" in value
const remoteToolError = (value: unknown): Common.ToolError | undefined => {
  if (typeof value !== "object" || value === null || !("tag" in value)) return undefined
  const tagged = value as { readonly tag: unknown; readonly val?: unknown }
  if (tagged.tag === "custom-error" && isToolError(value)) return value
  if (tagged.tag !== "remote-tool-error") return undefined
  return isToolError(tagged.val) ? tagged.val : undefined
}
const sameWireGraph = (left: unknown, right: unknown): boolean =>
  JSON.stringify(left, (_key, value) => (typeof value === "bigint" ? `${value}n` : value)) ===
  JSON.stringify(right, (_key, value) => (typeof value === "bigint" ? `${value}n` : value))
/** Function models, clients, and shared runtime hooks. @since 1.6.0 @category models */
export {
  toolGuest as functionGuest,
  ToolClient as FunctionClient,
  ToolClientError as FunctionClientError,
  ToolTransport as FunctionTransport,
  liveToolStart as liveFunctionStart,
  type ToolClientDefinition as FunctionClientDefinition,
  toolClientDefinition as functionClientDefinition,
  registeredTools as registeredFunctions,
  resetTools as resetFunctions,
  type ToolErrorCase as FunctionErrorCase,
  type ToolSuccess as FunctionSuccess,
  type ToolFailure as FunctionFailure,
  ToolInvokeError as FunctionInvokeError,
  type ToolDefinition as FunctionDefinition,
  registerToolClientFactory as registerFunctionClientFactory,
  type ErasedToolImplementation as ErasedFunctionImplementation,
  type ToolImplementation as FunctionImplementation,
  type ImplementedTool as ImplementedFunction,
  toolDefinition as functionDefinition,
} from "./Tool.js"
