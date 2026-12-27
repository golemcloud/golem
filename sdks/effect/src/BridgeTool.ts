/** Runtime support for exact graph-backed generated tool bridges. @since 1.6.0 */
import type * as Host from "golem:tool/host@0.1.0"
import type { RpcError } from "golem:core/types@2.0.0"
import type * as Common from "golem:tool/common@0.1.0"
import { Effect, Exit, Option, Result, Scope, Stream } from "effect"
import * as Bridge from "./Bridge.js"
import { ToolClient } from "./host/ToolClient.js"
import { toolInvocation, withUnsentToolInput } from "./internal/tool/invocation.js"
import type { Invocation, InvocationId } from "./InvocationId.js"
import { parseUuid } from "golem:core/types@2.0.0"
import { agentIdToWit } from "./internal/agentId.js"
export type { Invocation, InvocationId } from "./InvocationId.js"
export type Datetime = Host.Datetime
import { liveToolStart, ToolClientError, ToolTransport } from "./Tool.js"
import { schemaGraphsEquivalent, type TypedSchemaValue } from "./internal/schema-model/model.js"
import { schemaValueMatches } from "./internal/reflection/schemaValidation.js"
import { bindResultDetach, resultDetach, wholeToolCall } from "./internal/tool/resultObserver.js"
import { ToolResultDecoder } from "./internal/tool/resultDecoder.js"
import { CollectionOwnership } from "./internal/tool/collectionOwnership.js"
import {
  decodedToolFailure,
  discardRejectedPayload,
} from "./internal/tool/discardRejectedPayload.js"
import {
  schemaGraphFromWit,
  restoreEncodedCapabilitiesOnAbort,
  schemaGraphToWit,
  schemaValueToWitAsync,
} from "./internal/schema-model/wit.js"

export * from "./Bridge.js"
export { schemaGraphToWit, ToolResultDecoder, ToolTransport }
export type { ToolTransport as ToolTransportShape } from "./Tool.js"

/** Effect input stream accepted by generated clients. @since 1.6.0 @category streams */
export type ToolInputStream<E = never, R = never> = Stream.Stream<Uint8Array, E, R>
/** Low-level result returned by a tool invocation. @since 1.6.0 @category models */
export interface ToolInvocationResult {
  readonly result?: Common.TypedSchemaValue
}
/** Runtime error preserved by generated clients. @since 1.6.0 @category errors */
export type ToolRuntimeError<E> =
  | { readonly tag: "rpc"; readonly error: RpcError }
  | { readonly tag: "tool"; readonly error: E }
/** Host and lifetime requirements of a generated invocation. @since 1.6.0 @category models */
export type ToolRequirements = ToolClient

/** Independently settled result and output channels from a collected invocation. @since 1.6.0 @category models */
export interface CollectedToolInvocation<A, ResultError, OutputError = ResultError> {
  readonly result: Result.Result<A, ResultError>
  readonly stdout: Result.Result<Uint8Array | undefined, OutputError>
  readonly stderr: Result.Result<Uint8Array | undefined, OutputError>
}

/** Started streaming invocation exposed by generated clients. @since 1.6.0 @category streams */
export interface StartedToolInvocation<A, E, R = never> {
  readonly stdout?: Stream.Stream<Uint8Array, ToolRuntimeError<E>>
  readonly stderr?: Stream.Stream<Uint8Array, ToolRuntimeError<E>>
  readonly result: Effect.Effect<A, ToolRuntimeError<E>, R>
  readonly cancel: Effect.Effect<void>
  /** Stop result delivery without cancelling the invocation or outputs. */
  readonly detach: Effect.Effect<void>
  readonly collect: Effect.Effect<CollectedToolInvocation<A, ToolRuntimeError<E>>, never, R>
}

/** Runtime seam consumed by generated clients. @since 1.6.0 @category models */
export interface ToolClientRuntime {
  accept?<T, E>(
    path: readonly string[],
    input: TypedSchemaValue,
    stdin: ToolInputStream<unknown, any> | undefined,
    at: Host.Datetime | undefined,
    resultDecoder: ToolResultDecoder,
    decode: (result: ToolInvocationResult) => Effect.Effect<T, ToolRuntimeError<E>>,
    onError: (error: unknown) => never,
  ): Effect.Effect<
    Invocation<T, ToolRuntimeError<E>>,
    ToolRuntimeError<E>,
    ToolClient | Scope.Scope
  >
  getInvocation?<T, E>(
    id: InvocationId,
    resultDecoder: ToolResultDecoder,
    decode: (result: ToolInvocationResult) => Effect.Effect<T, ToolRuntimeError<E>>,
    onError: (error: unknown) => never,
  ): Effect.Effect<
    Invocation<T, ToolRuntimeError<E>>,
    ToolRuntimeError<E>,
    ToolClient | Scope.Scope
  >
  start<E>(
    path: readonly string[],
    input: TypedSchemaValue,
    stdin: ToolInputStream<unknown, any> | undefined,
    stdout: boolean,
    stderr: boolean,
  ): Effect.Effect<
    {
      readonly stdout?: Stream.Stream<Uint8Array, ToolRuntimeError<E>>
      readonly stderr?: Stream.Stream<Uint8Array, ToolRuntimeError<E>>
      readonly result: Effect.Effect<ToolInvocationResult, ToolRuntimeError<E>>
      readonly cancel: Effect.Effect<void>
      readonly detach: Effect.Effect<void>
    },
    ToolRuntimeError<E>,
    ToolClient | Scope.Scope
  >
}

const protocol = (context: string, error: unknown): ToolRuntimeError<never> => ({
  tag: "rpc",
  error: {
    tag: "protocol-error",
    val: `${context}${error instanceof Error ? `: ${error.message}` : ""}`,
  },
})

const runtimeError = <E>(context: string, error: unknown): ToolRuntimeError<E> => {
  const cause = error instanceof ToolClientError ? error.cause : error
  return isRpcError(cause)
    ? { tag: "rpc", error: cause }
    : (protocol(context, error) as ToolRuntimeError<E>)
}

const byteStream = <E>(source: AsyncIterator<Host.ByteStreamItem>, channel: "stdout" | "stderr") =>
  Stream.fromAsyncIterable({ [Symbol.asyncIterator]: () => source }, (error) =>
    protocol(`tool ${channel} failed`, error),
  ).pipe(
    Stream.mapEffect((item) =>
      item.tag === "ok"
        ? Effect.succeed(item.val)
        : Effect.fail(protocol(`tool ${channel} failed`, item.val)),
    ),
  ) as Stream.Stream<Uint8Array, ToolRuntimeError<E>>

/** Adapt the contextual Effect tool transport to the exact generated-client runtime. @since 1.6.0 @category constructors */
export const createToolClientRuntime = (tool: string, reflected = false): ToolClientRuntime => ({
  accept: (path, input, stdin, at, resultDecoder, decode, onError) =>
    Effect.gen(function* () {
      const host = yield* ToolClient
      return yield* withUnsentToolInput(
        Effect.tryPromise({
          try: (signal) =>
            restoreEncodedCapabilitiesOnAbort(signal, schemaValueToWitAsync(input.value, signal)),
          catch: (error) => protocol("failed to encode tool input", error),
        }),
        (value, transfer) =>
          Effect.gen(function* () {
            const source = stdin
              ? yield* Stream.toAsyncIterableEffect(
                  Stream.map(stdin, (val): Host.ByteStreamItem => ({ tag: "ok", val })),
                )
              : undefined
            const rpc = reflected ? host.createRpc(tool) : host.rpc(tool)
            return yield* toolInvocation(
              Effect.tryPromise({
                try: () => {
                  const wire = { graph: schemaGraphToWit(input.graph), value }
                  const endpoint = !at && source ? host.createStdinFromStream(source) : undefined
                  transfer()
                  return at
                    ? rpc.schedule(at, [...path], wire)
                    : rpc.trigger([...path], wire, endpoint)
                },
                catch: (error) => runtimeError<never>("tool acceptance failed", error),
              }),
              resultDecoder,
              (terminal) =>
                terminal.tag === "ok"
                  ? decode({ result: terminal.val })
                  : Effect.try({
                      try: () => onError(terminal.val),
                      catch: (error) => error as ToolRuntimeError<never>,
                    }),
            ).pipe(Effect.mapError((error) => runtimeError<never>("tool acceptance failed", error)))
          }),
      )
    }),
  getInvocation: (id, resultDecoder, decode, onError) =>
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
          catch: (error) => runtimeError<never>("invocation lookup failed", error),
        }),
        resultDecoder,
        (terminal) =>
          terminal.tag === "ok"
            ? decode({ result: terminal.val })
            : Effect.try({
                try: () => onError(terminal.val),
                catch: (error) => error as ToolRuntimeError<never>,
              }),
      ).pipe(Effect.mapError((error) => runtimeError<never>("invocation lookup failed", error)))
    }),
  start: <E>(
    path: readonly string[],
    input: TypedSchemaValue,
    stdin: ToolInputStream<unknown, any> | undefined,
    stdout: boolean,
    stderr: boolean,
  ) =>
    Effect.gen(function* () {
      const transport = yield* Effect.serviceOption(ToolTransport)
      const inputStream = stdin
        ? yield* Stream.toAsyncIterableEffect(
            Stream.map(stdin, (val): Host.ByteStreamItem => ({ tag: "ok", val })),
          )
        : undefined
      const wireInput = {
        graph: schemaGraphToWit(input.graph),
        value: yield* Effect.tryPromise({
          try: (signal) =>
            restoreEncodedCapabilitiesOnAbort(signal, schemaValueToWitAsync(input.value, signal)),
          catch: (error) => protocol("failed to encode tool input", error),
        }),
      }
      const invocation = yield* Effect.acquireRelease(
        Option.isSome(transport)
          ? transport.value
              .start(tool, path, wireInput, inputStream, stdout, stderr)
              .pipe(Effect.mapError((error) => runtimeError<E>("tool invocation failed", error)))
          : liveToolStart(tool, path, wireInput, inputStream, stdout, stderr, reflected).pipe(
              Effect.mapError((error) => runtimeError<E>("tool invocation failed", error)),
            ),
        (started) => started.detach.pipe(Effect.ignoreCause),
      )
      const detach = invocation.detach
      const cancel = bindResultDetach(invocation.cancel, detach)
      const stdoutIterator = invocation.stdout?.[Symbol.asyncIterator]()
      const stderrIterator = invocation.stderr?.[Symbol.asyncIterator]()
      yield* Effect.addFinalizer(() =>
        Effect.all(
          [stdoutIterator, stderrIterator].map((iterator) =>
            Effect.promise(async () => {
              await iterator?.return?.()
            }).pipe(Effect.ignoreCause),
          ),
          { concurrency: "unbounded" },
        ),
      )
      return {
        stdout: stdoutIterator ? byteStream<E>(stdoutIterator, "stdout") : undefined,
        stderr: stderrIterator ? byteStream<E>(stderrIterator, "stderr") : undefined,
        result: invocation.result.pipe(
          Effect.tap((result) =>
            Effect.serviceOption(CollectionOwnership).pipe(
              Effect.map((owner) => {
                if (Option.isSome(owner)) owner.value.retain(result.result)
              }),
            ),
          ),
          Effect.map((result) => ({ result: result.result })),
          Effect.mapError((error) => runtimeError<E>("tool result failed", error)),
          Effect.tapError((error) =>
            Effect.serviceOption(CollectionOwnership).pipe(
              Effect.map((owner) => {
                if (
                  Option.isSome(owner) &&
                  error.tag === "rpc" &&
                  error.error.tag === "remote-tool-error" &&
                  error.error.val.tag === "custom-error"
                )
                  owner.value.retain(error.error.val.val.payload)
              }),
            ),
          ),
        ),
        cancel,
        detach,
      }
    }),
})

/** Create the generated root client. Transport overrides are supplied with `Effect.provideService`. @since 1.6.0 @category constructors */
export const client = <C>(root: { create(runtime: ToolClientRuntime): C }, tool: string): C =>
  root.create(createToolClientRuntime(tool))

/** Collect a structured result and both optional outputs without imposing failure precedence. @since 1.6.0 @category streams */
export const collectToolInvocation = <
  A,
  ResultError,
  OutputError,
  ResultRequirements,
  StdoutRequirements,
  StderrRequirements,
>(
  result: Effect.Effect<A, ResultError, ResultRequirements>,
  stdout: Stream.Stream<Uint8Array, OutputError, StdoutRequirements> | undefined,
  stderr: Stream.Stream<Uint8Array, OutputError, StderrRequirements> | undefined,
): Effect.Effect<
  CollectedToolInvocation<A, ResultError, OutputError>,
  never,
  ResultRequirements | StdoutRequirements | StderrRequirements
> => {
  const collectOutput = <R>(stream: Stream.Stream<Uint8Array, OutputError, R> | undefined) =>
    stream === undefined
      ? Effect.succeed(undefined)
      : Stream.runCollect(stream).pipe(Effect.map(concatBytes))
  return Effect.suspend(() => {
    const payloads = new Set<Common.TypedSchemaValue>()
    const discards = new Set<() => Promise<void>>()
    return Effect.scoped(
      Effect.all(
        [
          Effect.result(result),
          Effect.result(collectOutput(stdout)),
          Effect.result(collectOutput(stderr)),
        ],
        { concurrency: "unbounded" },
      ),
    ).pipe(
      Effect.map(([result, stdout, stderr]) => ({ result, stdout, stderr })),
      Effect.provideService(CollectionOwnership, {
        retain: (payload) => {
          if (payload) payloads.add(payload)
        },
        retainDiscard: (discard) => {
          discards.add(discard)
        },
      }),
      Effect.onExit((exit) =>
        Effect.all([
          Effect.forEach(payloads, (payload) =>
            discardRejectedPayload(payload, exit).pipe(Effect.ignoreCause),
          ),
          Effect.forEach(discards, (discard) =>
            Exit.isFailure(exit) ? Effect.promise(discard).pipe(Effect.ignoreCause) : Effect.void,
          ),
        ]),
      ),
    )
  })
}

/** Construct a streaming generated invocation. @since 1.6.0 @category constructors */
export const startedToolInvocation = <A, E, R>(
  stdout: Stream.Stream<Uint8Array, ToolRuntimeError<E>> | undefined,
  stderr: Stream.Stream<Uint8Array, ToolRuntimeError<E>> | undefined,
  result: Effect.Effect<A, ToolRuntimeError<E>, R>,
  cancel: Effect.Effect<void>,
): StartedToolInvocation<A, E, R> => ({
  stdout,
  stderr,
  result,
  cancel,
  detach: resultDetach(cancel),
  collect: wholeToolCall(Effect.succeed({ cancel }), () =>
    collectToolInvocation(result, stdout, stderr),
  ),
})

const concatBytes = (chunks: ReadonlyArray<Uint8Array>): Uint8Array => {
  const result = new Uint8Array(chunks.reduce((size, chunk) => size + chunk.length, 0))
  let offset = 0
  for (const chunk of chunks) {
    result.set(chunk, offset)
    offset += chunk.length
  }
  return result
}

/** Check the exact graph shape before generated decoding. @since 1.6.0 @category codecs */
export const typedSchemaValueConforms = (expected: Bridge.SchemaGraph, actual: TypedSchemaValue) =>
  schemaGraphsEquivalent(expected, actual.graph) &&
  schemaValueMatches(expected, expected.root, actual.value)

/** Lift and decode a typed wire value under one capability transaction. @since 1.6.0 @category codecs */
export const decodeTypedSchemaValue = <A>(
  wire: Common.TypedSchemaValue,
  decode: (value: TypedSchemaValue) => A,
): A => {
  let graph: Bridge.SchemaGraph
  try {
    graph = schemaGraphFromWit(wire.graph)
  } catch (error) {
    return Bridge.decodeWire(wire.value, () => {
      throw error
    })
  }
  return Bridge.decodeWire(wire.value, (value) => decode({ graph, value: value! }))
}

/** Identify a WIT RPC error. @since 1.6.0 @category errors */
export const isRpcError = (value: unknown): value is RpcError =>
  typeof value === "object" && value !== null && "tag" in value

/** Split declared custom failures from transport failures. @since 1.6.0 @category errors */
export const splitToolRpcError = <E>(
  error: RpcError,
  decode: (name: string, payload: TypedSchemaValue) => E,
): ToolRuntimeError<E> => {
  if (error.tag !== "remote-tool-error" || error.val.tag !== "custom-error")
    return { tag: "rpc", error }
  const custom = error.val.val
  return decodedToolFailure({
    tag: "tool",
    error: decodeTypedSchemaValue(custom.payload, (payload) => decode(custom.name, payload)),
  })
}
/** Function bridge models and shared transport. @since 1.6.0 @category models */
export {
  ToolTransport as FunctionTransport,
  type ToolTransportShape as FunctionTransportShape,
  type ToolInputStream as FunctionInputStream,
  type ToolInvocationResult as FunctionInvocationResult,
  type ToolRuntimeError as FunctionRuntimeError,
  type ToolRequirements as FunctionRequirements,
  type CollectedToolInvocation as CollectedFunctionInvocation,
  type StartedToolInvocation as StartedFunctionInvocation,
  type ToolClientRuntime as FunctionClientRuntime,
  createToolClientRuntime as createFunctionClientRuntime,
  ToolResultDecoder as FunctionResultDecoder,
  collectToolInvocation as collectFunctionInvocation,
  startedToolInvocation as startedFunctionInvocation,
  splitToolRpcError as splitFunctionRpcError,
} from "./BridgeTool.js"
