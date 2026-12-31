/**
 * Effect-idiomatic façade over `golem:websocket/client@1.5.0`.
 *
 * The Golem host exposes a durable WebSocket client (a resource type
 * with `connect / send / receive / receive-with-timeout / close /
 * subscribe`). This module bridges that resource to the canonical
 * Effect v4 {@link https://github.com/Effect-TS/effect | Socket}
 * abstraction (`effect/socket`), so user code can plug
 * Golem-backed websockets into the same `Stream` / `Channel`
 * combinators used against the browser- / Node-backed adapters.
 *
 * Wire-compatible with the official `golem-rust.WebsocketConnection`
 * helper: every `subscribe()` → `receive()` round-trip is a single
 * oplog entry, and `closed` is treated as terminal (subsequent
 * `receive()` calls fail with the stored close info).
 *
 * **Lifecycle model.** {@link connect} is **eager** and **scoped** —
 * the underlying host `WebsocketConnection` is acquired immediately
 * and released by the surrounding `Scope`. The returned
 * {@link Socket.Socket}'s `writer` is suspended on an internal latch
 * until a `run*` call (or a {@link makeChannel} wiring) is active;
 * issuing writes before the read loop has been started will **block
 * indefinitely** with the current implementation. The recommended
 * pattern is therefore to fork the read loop first, then acquire the
 * writer.
 *
 * **`openTimeout`** is currently a documented no-op. Connection acquisition
 * yields until the host handshake completes or fails.
 *
 * **Example** (fork the read loop, then write)
 *
 * ```ts
 * import { Effect, Fiber } from "effect"
 * import { Socket } from "effect/socket"
 * import { Websocket } from "@golemcloud/effect-golem"
 *
 * const drain = Effect.scoped(
 *   Effect.gen(function* () {
 *     const sock = yield* Websocket.connect("wss://echo.example/ws", {
 *       headers: [["Authorization", "Bearer token"]],
 *     })
 *     const pull = yield* Socket.readerString(sock)
 *     // Fork the read loop first — `writer` is gated on an active reader,
 *     // so writing before this fork would suspend forever.
 *     const reader = yield* Effect.forkChild(
 *       Effect.forever(Effect.flatMap(pull, (lines) => Effect.logInfo("recv").pipe(
 *         Effect.annotateLogs({ lines }),
 *       ))),
 *     )
 *     const write = yield* sock.writer
 *     yield* write.write("hello")
 *     yield* write.write(new Socket.CloseEvent(1000, "bye"))
 *     yield* Fiber.join(reader)
 *   }),
 * )
 * ```
 *
 * **Example** (as a `Channel`)
 *
 * ```ts
 * const channel = Websocket.makeChannel("wss://echo.example/ws")
 * ```
 *
 * @since 1.5.0
 */

import type { NonEmptyReadonlyArray } from "effect/Array"
import * as Channel from "effect/Channel"
import * as Context from "effect/Context"
import * as Deferred from "effect/Deferred"
import type * as Duration from "effect/Duration"
import * as Effect from "effect/Effect"
import * as Latch from "effect/Latch"
import * as Layer from "effect/Layer"
import * as Scope from "effect/Scope"
import { Socket } from "effect/socket"
import type * as WsClient from "golem:websocket/client@1.5.0"
import { WebsocketClient } from "./host/WebsocketClient.js"
import { WebSocketMessage } from "./WitTypes.js"

/**
 * A WebSocket message: a `string` is a text message and a `Uint8Array` is a
 * binary message.
 *
 * @since 2.0.0
 * @category models
 */
export type Message = string | Uint8Array

/**
 * The schema of a {@link Message}. On a `webSocket` route, each item of an
 * `AgentStream(Websocket.Message)` is one text or binary message of the
 * connection when this is the only item stream in its direction. With several,
 * each message is the JSON envelope `{"stream": name, "item": value}`.
 *
 * @since 2.0.0
 * @category schemas
 */
export const Message: typeof WebSocketMessage = WebSocketMessage

// ---------------------------------------------------------------------------
// Error mapping (golem:websocket error → Socket.SocketError)
// ---------------------------------------------------------------------------

/**
 * Local shadow of `golem:websocket/client@1.5.0.error`. Tag union is
 * derived from the WIT type, so a new variant in the regenerated d.ts
 * shows up here as a missing case in {@link mapToSocketError}'s switch
 * (caught by `noImplicitReturns`).
 */
interface TaggedWsError {
  readonly tag: WsClient.Error["tag"]
  readonly val?: unknown
}

const WS_TAGS = new Set<WsClient.Error["tag"]>([
  "connection-failure",
  "send-failure",
  "receive-failure",
  "protocol-error",
  "session-lost",
  "egress-auth",
  "closed",
  "other",
])

const isTaggedWsError = (e: unknown): e is TaggedWsError => {
  if (e === null || typeof e !== "object") return false
  const obj = e as { tag?: unknown }
  return typeof obj.tag === "string" && WS_TAGS.has(obj.tag as TaggedWsError["tag"])
}

const extractWsError = (e: unknown): TaggedWsError | undefined => {
  if (isTaggedWsError(e)) return e
  if (e instanceof Error) {
    const payload = (e as unknown as { payload?: unknown }).payload
    if (isTaggedWsError(payload)) return payload
    const cause = (e as unknown as { cause?: unknown }).cause
    if (isTaggedWsError(cause)) return cause
  }
  return undefined
}

/**
 * Build a JSON-friendly cause value for the `Schema.Defect` slot on
 * `SocketOpenError` / `SocketWriteError` / `SocketReadError`. We
 * deliberately avoid wrapping primitives in `Error(...)`, because the
 * built-in `Error` type's `.message` is not enumerable and so
 * `JSON.stringify(cause)` would lose the originating string in
 * tests / logs.
 */
const ensureCause = (e: unknown): unknown => {
  if (e === undefined || e === null) return "unknown error"
  if (typeof e === "string" || typeof e === "number" || typeof e === "boolean") return e
  if (e instanceof Error) {
    // Serialize the relevant Error fields so JSON.stringify doesn't
    // collapse to "{}".
    return { name: e.name, message: e.message }
  }
  return e
}

const errorForCallSite = (
  fallback: "open" | "send" | "receive",
  raw: unknown,
): Socket.SocketError => {
  switch (fallback) {
    case "open":
      return new Socket.SocketError({
        reason: new Socket.SocketOpenError({ kind: "Unknown", cause: ensureCause(raw) }),
      })
    case "send":
      return new Socket.SocketError({
        reason: new Socket.SocketWriteError({ cause: ensureCause(raw) }),
      })
    case "receive":
      return new Socket.SocketError({
        reason: new Socket.SocketReadError({ cause: ensureCause(raw) }),
      })
  }
}

const mapToSocketError = (
  cause: unknown,
  fallback: "open" | "send" | "receive",
): Socket.SocketError => {
  const tagged = extractWsError(cause)
  if (tagged !== undefined) {
    switch (tagged.tag) {
      // Inherently call-site-bound tags emitted by exactly one host
      // entrypoint — keep their classification regardless of where
      // they bubble up from.
      case "connection-failure":
        return new Socket.SocketError({
          reason: new Socket.SocketOpenError({
            kind: "Unknown",
            cause: ensureCause(tagged.val),
          }),
        })
      case "send-failure":
        return new Socket.SocketError({
          reason: new Socket.SocketWriteError({
            cause: ensureCause(tagged.val),
          }),
        })
      case "receive-failure":
        return new Socket.SocketError({
          reason: new Socket.SocketReadError({
            cause: ensureCause(tagged.val),
          }),
        })
      // Ambiguous tags: the host can emit `protocol-error` or
      // `other` from connect / send / receive alike. Defer the
      // classification to the failing call site so a transport-level
      // protocol violation observed during `connect(...)` does NOT
      // get mis-reported as a `SocketReadError`, etc.
      case "protocol-error":
      case "other":
        return errorForCallSite(fallback, tagged.val)
      case "session-lost":
        return errorForCallSite(fallback === "open" ? "receive" : fallback, { _tag: "SessionLost" })
      case "egress-auth":
        return errorForCallSite(fallback, tagged)
      case "closed": {
        const info = tagged.val as { code?: number; reason?: string } | undefined
        return new Socket.SocketError({
          reason: new Socket.SocketCloseError({
            code: info?.code ?? 1000,
            closeReason: info?.reason,
          }),
        })
      }
    }
  }
  // Unknown shape — classify by failing call site.
  return errorForCallSite(fallback, cause)
}

// ---------------------------------------------------------------------------
// Public options
// ---------------------------------------------------------------------------

/**
 * Payloadless reconstruction-loss marker.
 * @since 1.6.0
 * @category models
 */
export interface SessionLost {
  readonly _tag: "SessionLost"
}

/**
 * Recognize reconstruction loss in a socket error, including decoded errors.
 * @since 1.6.0
 * @category guards
 */
export const isSessionLost = (
  error: unknown,
): error is {
  readonly _tag: "SocketError"
  readonly reason: {
    readonly _tag: "SocketReadError" | "SocketWriteError"
    readonly cause: SessionLost
  }
} => {
  if (
    typeof error !== "object" ||
    error === null ||
    !("_tag" in error) ||
    error._tag !== "SocketError" ||
    !("reason" in error)
  )
    return false
  const reason = error.reason
  if (
    typeof reason !== "object" ||
    reason === null ||
    !("_tag" in reason) ||
    (reason._tag !== "SocketReadError" && reason._tag !== "SocketWriteError") ||
    !("cause" in reason)
  )
    return false
  const cause = reason.cause
  return (
    typeof cause === "object" && cause !== null && "_tag" in cause && cause._tag === "SessionLost"
  )
}

/**
 * Options for {@link connect}, {@link layer}, {@link makeChannel}.
 *
 * - `headers` is forwarded verbatim to the host's
 *   `WebsocketConnection.connect(url, headers)` call. Use this slot to
 *   supply auth tokens, `Sec-WebSocket-Protocol` (subprotocols), etc.
 * - `openTimeout` is accepted for API parity with
 *   `Socket.makeWebSocket` but is not currently consulted: the Golem
 *   host handshake completes or fails without a separate "open" event.
 *
 * @since 1.5.0
 * @category models
 */
export interface ConnectOptions {
  /**
   * Reconstruction behavior after recovery. Absence sends no policy, so the host default
   * `report-connection-loss` applies: after reconstruction the next operation fails with a
   * `SessionLost` cause (see {@link isSessionLost}). Choose `reconnect-automatically` only when
   * the peer accepts a new session in place of the lost one.
   * @since 1.6.0
   * @category models
   */
  readonly reconstructionPolicy?: WsClient.ReconstructionPolicy | undefined
  readonly headers?: ReadonlyArray<readonly [string, string]> | undefined
  readonly closeCodeIsError?: ((code: number) => boolean) | undefined
  readonly openTimeout?: Duration.Input | undefined
}

/** A Golem socket writer that retains the pre-RC callable convenience API. */
export interface Writer extends Socket.Writer {
  (chunk: Uint8Array | string | Socket.CloseEvent): Effect.Effect<void, Socket.SocketError>
}

/** An Effect socket with Golem's compatibility helpers. */
export interface GolemSocket extends Omit<Socket.Socket, "writer"> {
  readonly writer: Effect.Effect<Writer, never, Scope.Scope>
  readonly runString: <A = void, E = never, R = never>(
    handler: (chunk: string) => Effect.Effect<A, E, R> | void,
  ) => Effect.Effect<void, Socket.SocketError | E, Scope.Scope | R>
}

const toHostHeaders = (
  headers: ReadonlyArray<readonly [string, string]> | undefined,
): [string, string][] | undefined =>
  headers === undefined ? undefined : headers.map(([k, v]) => [k, v] as [string, string])

// ---------------------------------------------------------------------------
// fromConnection — turn an effect that produces a WebsocketConnection
// into a Socket (the lower-level building block).
// ---------------------------------------------------------------------------

/**
 * Build a {@link Socket.Socket} from an Effect that acquires a Golem
 * `WebsocketConnection`. Lower-level than {@link connect}; useful when
 * you want full control over the resource lifecycle (e.g. reusing a
 * persisted connection across invocations).
 *
 * @since 1.5.0
 * @category constructors
 */
export const fromConnection = <RO>(
  acquire: Effect.Effect<WsClient.WebsocketConnection, Socket.SocketError, RO>,
  options?: { readonly closeCodeIsError?: ((code: number) => boolean) | undefined } | undefined,
): Effect.Effect<GolemSocket, never, Exclude<RO, Scope.Scope>> =>
  Effect.withFiber((fiber) => {
    let currentWS: WsClient.WebsocketConnection | undefined
    let currentClose: Deferred.Deferred<never, Socket.SocketError> | undefined
    const latch = Latch.makeUnsafe(false)
    const acquireServices = fiber.context as Context.Context<RO>

    const reader = Effect.acquireRelease(
      Effect.gen(function* () {
        const scope = yield* Effect.scope
        const ws = yield* Scope.provide(acquire, scope)
        const close = yield* Deferred.make<never, Socket.SocketError>()
        currentWS = ws
        currentClose = close
        yield* latch.open
        return { ws, close }
      }).pipe(
        Effect.updateContext((input: Context.Context<Scope.Scope>) =>
          Context.merge(acquireServices, input),
        ),
      ),
      ({ close }) =>
        Deferred.fail(
          close,
          new Socket.SocketError({
            reason: new Socket.SocketCloseError({ code: 1000, closeReason: "reader released" }),
          }),
        ).pipe(
          Effect.asVoid,
          Effect.ensuring(
            Effect.sync(() => {
              latch.closeUnsafe()
              currentWS = undefined
              currentClose = undefined
            }),
          ),
        ),
    ).pipe(
      Effect.map(
        ({ ws, close }): Socket.Reader => ({
          pull: Effect.raceFirst(
            Effect.tryPromise({
              try: async () => {
                const msg = await ws.receive()
                const data: string | Uint8Array = msg.tag === "text" ? msg.val : msg.val
                return [data] as NonEmptyReadonlyArray<string | Uint8Array>
              },
              catch: (cause) => mapToSocketError(cause, "receive"),
            }),
            Deferred.await(close),
          ),
          upgrade: Socket.SocketUpgradeError.unsupported,
        }),
      ),
    )

    const write = (chunk: Uint8Array | string | Socket.CloseEvent) =>
      latch.whenOpen(
        Effect.suspend(() => {
          const ws = currentWS!
          const close = currentClose
          if (Socket.isCloseEvent(chunk)) {
            // A local close ends the read side at once. The reader races the host receive with
            // this deferred, and nothing else wakes it when the peer is silent, so it must not
            // wait for the host close handshake, which can stall, or depend on this write
            // running to completion. A session lost during the handshake fails only the write.
            const closeError = new Socket.SocketError({
              reason: new Socket.SocketCloseError({
                code: chunk.code,
                closeReason: chunk.reason,
              }),
            })
            return Effect.uninterruptibleMask((restore) =>
              (close === undefined ? Effect.void : Deferred.fail(close, closeError)).pipe(
                Effect.andThen(
                  restore(
                    Effect.tryPromise({
                      try: () => ws.close(chunk.code, chunk.reason),
                      catch: (cause) => mapToSocketError(cause, "send"),
                    }),
                  ),
                ),
                Effect.catch((error) => (isSessionLost(error) ? Effect.fail(error) : Effect.void)),
              ),
            )
          }
          return Effect.tryPromise({
            try: () => {
              if (typeof chunk === "string") {
                return ws.send({ tag: "text", val: chunk })
              } else {
                return ws.send({ tag: "binary", val: chunk })
              }
            },
            catch: (cause) => mapToSocketError(cause, "send"),
          })
        }),
      )

    const callableWriter = Object.assign(write, {
      write,
      writeAll: (chunks: NonEmptyReadonlyArray<Uint8Array | string>) =>
        Effect.forEach(chunks, write, { discard: true }),
    }) as Writer
    const writer = Effect.succeed(callableWriter)

    const socket = Socket.make({ reader, writer })
    const runString: GolemSocket["runString"] = (handler) =>
      Effect.gen(function* () {
        const pull = yield* Socket.readerString(socket)
        while (true) {
          const chunks = yield* pull
          for (const chunk of chunks) {
            const result = handler(chunk)
            if (Effect.isEffect(result)) yield* result
          }
        }
      }).pipe(
        Effect.catch((error) =>
          error instanceof Socket.SocketError &&
          error.reason._tag === "SocketCloseError" &&
          options?.closeCodeIsError?.(error.reason.code) === false
            ? Effect.void
            : Effect.fail(error),
        ),
      )

    return Effect.succeed(Object.assign(socket, { writer, runString }) as GolemSocket)
  })

// ---------------------------------------------------------------------------
// connect — the high-level constructor most users want.
// ---------------------------------------------------------------------------

/**
 * Connect to a WebSocket server at `url` (`ws://` or `wss://`).
 *
 * The returned Effect is scoped: the underlying host
 * `WebsocketConnection` is acquired immediately and a finalizer that
 * issues `close(1000, undefined)` is registered on the surrounding
 * `Scope`. Wrap with `Effect.scoped` to acquire and release in one
 * go, or compose into a longer-lived scope to share the connection
 * across multiple `Socket.run*` invocations.
 *
 * Failure cases:
 *
 * - `connection-failure` from the host → `SocketError(SocketOpenError)`
 * - any other thrown error during `connect(...)` → `SocketError(SocketOpenError)`
 *
 * Wire-compatible with `golem-rust.WebsocketConnection::connect(...)`.
 *
 * @since 1.5.0
 * @category constructors
 */
export const connect = (
  url: string,
  options?: ConnectOptions,
): Effect.Effect<GolemSocket, Socket.SocketError, Scope.Scope | WebsocketClient> =>
  Effect.gen(function* () {
    const client = yield* WebsocketClient
    // Acquisition remains uninterruptible until the scope owns the connection.
    // A pending interruption then runs its registered finalizer.
    const ws = yield* Effect.acquireRelease(
      Effect.tryPromise({
        try: () =>
          client.connect(
            url,
            toHostHeaders(options?.headers),
            options?.reconstructionPolicy ?? undefined,
          ),
        catch: (cause) => mapToSocketError(cause, "open"),
      }),
      (ws) =>
        Effect.promise(async () => {
          try {
            await ws.close(1000, undefined)
          } catch {
            // swallow — the connection may already be closed
          }
        }),
    )
    return yield* fromConnection(Effect.succeed(ws), options)
  })

// ---------------------------------------------------------------------------
// layer — Layer<Socket, SocketError>
// ---------------------------------------------------------------------------

/**
 * `Layer<Socket.Socket, SocketError>` that connects to `url` on
 * activation and provides the resulting socket to the layer scope.
 * Equivalent to `Socket.layerWebSocket(...)` in the canonical
 * browser/Node setup.
 *
 * @since 1.5.0
 * @category layers
 */
export const layer = (
  url: string,
  options?: ConnectOptions,
): Layer.Layer<Socket.Socket, Socket.SocketError, WebsocketClient> =>
  Layer.effect(Socket.Socket)(connect(url, options))

// ---------------------------------------------------------------------------
// makeChannel — build a duplex Channel directly.
// ---------------------------------------------------------------------------

/**
 * Build a duplex `Channel` whose:
 *
 * - **outputs** are non-empty arrays of `Uint8Array` decoded from the
 *   inbound websocket frames;
 * - **inputs** are non-empty arrays of `Uint8Array | string |
 *   Socket.CloseEvent` to send outbound (close events trigger
 *   `WebsocketConnection.close(...)`);
 * - **errors** are `SocketError | IE`.
 *
 * Equivalent to `Socket.makeWebSocketChannel(url, options)` in the
 * canonical browser/Node setup. Combine with
 * `Stream.fromChannel(...)` / `Stream.pipeThroughChannel(...)` for
 * stream-based pipelines.
 *
 * @since 1.5.0
 * @category constructors
 */
export const makeChannel = <IE = never>(
  url: string,
  options?: ConnectOptions,
): Channel.Channel<
  NonEmptyReadonlyArray<Uint8Array>,
  Socket.SocketError | IE,
  void,
  NonEmptyReadonlyArray<Uint8Array | string | Socket.CloseEvent>,
  IE,
  unknown,
  WebsocketClient
> => Channel.unwrap(Effect.scoped(Effect.map(connect(url, options), Socket.toChannelWith<IE>())))
