import { Deferred, Effect, Fiber, Schema, Stream } from "effect"
import { Buffer } from "node:buffer"
import { execFile, spawnSync } from "node:child_process"
import "./concurrent-stream.js"
import {
  defineAgent,
  defineConfig,
  InvocationId,
  method,
  Quota,
  Websocket,
  WitTypes,
} from "@golemcloud/effect-golem"
import { ChunkMEffectStreamingClient } from "chunk-m-effect-streaming-tool-guest-client"
import { client as matrixCore } from "matrix-core-tool-guest-client"
import { client as matrixPermissionIssuer } from "matrix-permission-issuer-tool-guest-client"
import { client as matrixResource } from "matrix-resource-tool-guest-client"

declare module "@golemcloud/effect-golem/BridgeTool" {
  export type AgentStream<T> = Stream.Stream<T, unknown>
}

// Runs the bound `streaming` tool through node:child_process: `produce 3 2` streams chunks 0, 1
// and 2 of two bytes each, and an unknown command is a usage error from the shared parser.
const childProcessToolObservation = async (): Promise<string> => {
  const hex = (bytes: Uint8Array) => Buffer.from(bytes).toString("hex")
  const sync = spawnSync("streaming", ["produce", "3", "2"])
  const asynchronous = await new Promise<string>((resolve, reject) => {
    execFile("streaming", ["produce", "3", "2"], { encoding: "buffer" }, (error, stdout) =>
      error ? reject(error) : resolve(hex(stdout)))
  })
  const usage = spawnSync("streaming", ["no-such-command"])
  return `sync=${sync.status}:${hex(sync.stdout)};async=${asynchronous};usage=${usage.status}`
}

defineAgent({
  name: "WebsocketRecoveryProbe",
  id: { name: Schema.String },
  methods: {
    recover: method({
      input: { oldUrl: Schema.String, replacementUrl: Schema.String },
      success: Schema.Tuple([Schema.Boolean, Schema.Boolean, Schema.String]),
    }),
  },
}).implement({
  init: () => Effect.void,
  methods: () => ({
    recover: ({ oldUrl, replacementUrl }) => Effect.gen(function* () {
      let initializationJoined = false
      const error = yield* Effect.flip(Effect.scoped(Effect.gen(function* () {
        const socket = yield* Websocket.connect(oldUrl, { reconstructionPolicy: "report-connection-loss" })
        const reader = yield* Effect.forkChild(socket.runString<void, never, never>(() => {}))
        const initialize = Effect.gen(function* () {
          const writer = yield* socket.writer
          yield* writer.write("initialize-old")
          yield* Effect.never
          yield* writer.write("must-not-forward")
        }).pipe(Effect.ensuring(Effect.sync(() => { initializationJoined = true })))
        yield* Effect.raceFirst(Fiber.join(reader), initialize)
      })))
      if (!Websocket.isSessionLost(error)) return yield* Effect.fail(error)
      if (!initializationJoined) return yield* Effect.fail(new Error("old initialization is still running"))
      const greeting = yield* Effect.scoped(Effect.gen(function* () {
        const socket = yield* Websocket.connect(replacementUrl, { reconstructionPolicy: "report-connection-loss" })
        const received = yield* Deferred.make<string>()
        yield* Effect.forkChild(socket.runString<void, never, never>((text) =>
          Deferred.succeed(received, text).pipe(Effect.asVoid)))
        const writer = yield* socket.writer
        yield* writer.write("initialize-new")
        return yield* Deferred.await(received)
      }))
      return [true, initializationJoined, greeting] as const
    }),
  }),
})

class MatrixResourceConfig extends defineConfig("EffectToolStreamingCaller.Config", {
  secret: Schema.Redacted(Schema.String),
}) {}

const MatrixObservation = Schema.Struct({
  provider: Schema.String,
  command: Schema.String,
  normalizedSource: Schema.String,
  weightedSize: WitTypes.Int64,
  labelSummary: Schema.String,
  principal: Schema.String,
  ownerAgentId: Schema.String,
  errorField: Schema.String,
  errorReason: Schema.String,
  errorRetryable: Schema.Boolean,
})

const MatrixResourceObservation = Schema.Struct({
  secretFirstProvider: Schema.String,
  secretSecondProvider: Schema.String,
  secretFirstRevealed: Schema.Boolean,
  secretSecondRevealed: Schema.Boolean,
  secretPrincipal: Schema.String,
  secretOwnerAgentId: Schema.String,
  quotaProvider: Schema.String,
  quotaReserved: Schema.Boolean,
  quotaReturnedUsable: Schema.Boolean,
  quotaOriginalConsumed: Schema.Boolean,
  quotaPrincipal: Schema.String,
  quotaOwnerAgentId: Schema.String,
  permissionSupported: Schema.Boolean,
  permissionProvider: Schema.String,
  permissionSameIdentity: Schema.Boolean,
  permissionOriginalConsumed: Schema.Boolean,
  permissionPrincipal: Schema.String,
  permissionOwnerAgentId: Schema.String,
  typedValues: Schema.Array(WitTypes.Uint32),
})

const emptyResourceObservation = (): typeof MatrixResourceObservation.Type => ({
  secretFirstProvider: "",
  secretSecondProvider: "",
  secretFirstRevealed: false,
  secretSecondRevealed: false,
  secretPrincipal: "",
  secretOwnerAgentId: "",
  quotaProvider: "",
  quotaReserved: false,
  quotaReturnedUsable: false,
  quotaOriginalConsumed: false,
  quotaPrincipal: "",
  quotaOwnerAgentId: "",
  permissionSupported: false,
  permissionProvider: "",
  permissionSameIdentity: false,
  permissionOriginalConsumed: false,
  permissionPrincipal: "",
  permissionOwnerAgentId: "",
  typedValues: [],
})

const ChunkMRuntimeObservation = Schema.Struct({
  successStdout: Schema.Array(WitTypes.Uint8),
  successBytesRead: WitTypes.Uint64,
  successOutcome: Schema.String,
  errorStdout: Schema.Array(WitTypes.Uint8),
  errorTerminal: Schema.String,
})

const successRequest = {
  source: "matrix.sample",
  dimensions: { width: 3, height: 5 },
  labels: ["north", "east", "south"],
}

const rejectedRequest = {
  source: "reject.me",
  dimensions: { width: 2, height: 11 },
  labels: ["not", "used"],
}

defineAgent({
  name: "EffectToolStreamingCaller",
  id: { name: Schema.String },
  config: MatrixResourceConfig,
  methods: {
    matrix_core_observation: method({ input: {}, success: MatrixObservation }),
    accepted_matrix_start: method({
      input: {},
      success: Schema.Array(Schema.String),
    }),
    accepted_matrix_observe: method({
      input: { ids: Schema.Array(Schema.String) },
      success: MatrixObservation,
    }),
    matrix_resource_observation: method({
      input: {},
      success: MatrixResourceObservation,
    }),
    matrix_secret_observation: method({
      input: {},
      success: MatrixResourceObservation,
    }),
    matrix_quota_observation: method({
      input: {},
      success: MatrixResourceObservation,
    }),
    matrix_permission_observation: method({
      input: {},
      success: MatrixResourceObservation,
    }),
    matrix_typed_stream_observation: method({
      input: {},
      success: MatrixResourceObservation,
    }),
    chunk_m_runtime_observation: method({
      input: {},
      success: ChunkMRuntimeObservation,
    }),
    chunk_m_cancellation_observation: method({
      input: {},
      success: Schema.String,
    }),
    child_process_tool_observation: method({ input: {}, success: Schema.String }),
  },
}).implement({
  init: () => Effect.void,
  methods: () => ({
    child_process_tool_observation: () => Effect.promise(childProcessToolObservation),
    matrix_core_observation: () =>
      Effect.gen(function* () {
        const artifact = matrixCore.artifact()
        const success = yield* artifact.inspect(successRequest, 7n)
        const failure = yield* artifact.inspect(rejectedRequest, 13n).pipe(Effect.flip)
        if (failure.tag !== "tool" || failure.error.tag !== "Rejected") {
          return yield* Effect.die(`expected rejected matrix-core error, got ${failure.tag}`)
        }
        return {
          ...success,
          errorField: failure.error.value.field,
          errorReason: failure.error.value.reason,
          errorRetryable: failure.error.value.retryable,
        }
      }).pipe(Effect.scoped, Effect.orDie),
    accepted_matrix_start: () =>
      Effect.gen(function* () {
        const artifact = matrixCore.artifact()
        const success = yield* artifact.$triggerinspect(successRequest, 7n)
        const rejected = yield* artifact.$scheduleinspect(
          { seconds: 0n, nanoseconds: 0 },
          rejectedRequest,
          13n,
        )
        const future = yield* artifact.$scheduleinspect(
          { seconds: 4102444800n, nanoseconds: 0 },
          successRequest,
          7n,
        )
        if (!(yield* future.cancel)) return yield* Effect.die("future invocation was not cancelled")
        return yield* Effect.forEach([success, rejected, future], (handle) =>
          Effect.gen(function* () {
            const text = InvocationId.format(handle.id)
            const parsed = yield* InvocationId.parse(text)
            if (InvocationId.format(parsed) !== text)
              return yield* Effect.die("invocation ID did not round trip")
            return text
          }),
        )
      }).pipe(Effect.scoped, Effect.orDie),
    accepted_matrix_observe: ({ ids }) =>
      Effect.gen(function* () {
        if (ids.length !== 3) return yield* Effect.die("expected three invocation IDs")
        const parsed = yield* Effect.forEach(ids, (text) =>
          InvocationId.parse(text).pipe(
            Effect.tap((id) =>
              InvocationId.format(id) === text
                ? Effect.void
                : Effect.die("invocation ID did not round trip"),
            ),
          ),
        )
        const artifact = matrixCore.artifact()
        const successHandle = yield* artifact.$getinspectInvocation(parsed[0]!)
        const rejected = yield* artifact.$getinspectInvocation(parsed[1]!)
        const cancelled = yield* artifact.$getinspectInvocation(parsed[2]!)
        const success = yield* successHandle.awaitResult
        const repeated = yield* successHandle.awaitResult
        if (!Object.entries(success).every(([key, value]) => Reflect.get(repeated, key) === value))
          return yield* Effect.die("completed success changed")
        let observed: { field: string; reason: string; retryable: boolean } | undefined
        for (let attempt = 0; attempt < 2; attempt++) {
          const failure = yield* rejected.awaitResult.pipe(Effect.flip)
          if (!("tag" in failure) || failure.tag !== "tool" || failure.error.tag !== "Rejected")
            return yield* Effect.die("expected rejected matrix-core error")
          const value = failure.error.value
          if (
            observed &&
            (observed.field !== value.field ||
              observed.reason !== value.reason ||
              observed.retryable !== value.retryable)
          )
            return yield* Effect.die("completed declared error changed")
          observed = value
          const cancellation = yield* cancelled.awaitResult.pipe(Effect.flip)
          if (!("tag" in cancellation) || cancellation.tag !== "rpc" || cancellation.error.tag !== "cancelled")
            return yield* Effect.die("expected typed cancellation")
        }
        for (const handle of [successHandle, rejected, cancelled])
          if (yield* handle.cancel)
            return yield* Effect.die("terminal invocation was cancelled again")
        if (!observed) return yield* Effect.die("missing declared error")
        return {
          ...success,
          errorField: observed.field,
          errorReason: observed.reason,
          errorRetryable: observed.retryable,
        }
      }).pipe(Effect.scoped, Effect.orDie),
    matrix_secret_observation: () =>
      Effect.gen(function* () {
        const config = yield* MatrixResourceConfig
        const secret = yield* config.secret.borrow
        const first = yield* matrixResource.secret().exchange(secret)
        const second = yield* matrixResource.secret().exchange(first.secret)
        return {
          ...emptyResourceObservation(),
          secretFirstProvider: first.provider,
          secretSecondProvider: second.provider,
          secretFirstRevealed: first.revealed,
          secretSecondRevealed: second.revealed,
          secretPrincipal: second.principal,
          secretOwnerAgentId: second.ownerAgentId,
        }
      }).pipe(Effect.scoped, Effect.orDie),
    matrix_quota_observation: () =>
      Effect.gen(function* () {
        const original = yield* Quota.acquireQuotaToken("matrix-capacity", 2n)
        const quota = yield* matrixResource.quota().exchange(original)
        const quotaOriginalConsumed = yield* Quota.withReservation(
          original,
          0n,
          () => Effect.succeed({ used: 0n, value: false }),
        ).pipe(
          Effect.as(false),
          Effect.catch(() => Effect.succeed(true)),
        )
        const quotaReturnedUsable = yield* Quota.withReservation(
          quota.token,
          0n,
          () => Effect.succeed({ used: 0n, value: true }),
        ).pipe(Effect.catch(() => Effect.succeed(false)))
        return {
          ...emptyResourceObservation(),
          quotaProvider: quota.provider,
          quotaReserved: quota.reserved,
          quotaReturnedUsable,
          quotaOriginalConsumed,
          quotaPrincipal: quota.principal,
          quotaOwnerAgentId: quota.ownerAgentId,
        }
      }).pipe(Effect.scoped, Effect.orDie),
    matrix_permission_observation: () =>
      Effect.gen(function* () {
        const issued = yield* matrixPermissionIssuer.issue()
        if (issued.issuer !== "rust") {
          return yield* Effect.die(`expected rust permission issuer, got ${issued.issuer}`)
        }
        const permission = yield* matrixResource.permissions().exchange(issued.card)
        if (
          issued.principal !== permission.principal ||
          issued.ownerAgentId !== permission.ownerAgentId
        ) {
          return yield* Effect.die("permission issuer and exchange evidence did not match")
        }
        const permissionOriginalConsumed = yield* matrixResource
          .permissions()
          .exchange(issued.card)
          .pipe(
            Effect.as(false),
            Effect.catch((error) =>
              error.tag === "rpc" ? Effect.succeed(true) : Effect.fail(error),
            ),
          )
        return {
          ...emptyResourceObservation(),
          permissionSupported: true,
          permissionProvider: permission.provider,
          permissionSameIdentity: permissionOriginalConsumed,
          permissionOriginalConsumed,
          permissionPrincipal: permission.principal,
          permissionOwnerAgentId: permission.ownerAgentId,
        }
      }).pipe(Effect.scoped, Effect.orDie),
    matrix_typed_stream_observation: () =>
      Effect.gen(function* () {
        const typed = yield* matrixResource.typed().transform(Stream.fromIterable([2, 5, 9]))
        const typedValues = (yield* (typed as Stream.Stream<number, unknown>).pipe(
          Stream.runCollect,
          Effect.map(Array.from),
        )) as number[]
        return { ...emptyResourceObservation(), typedValues }
      }).pipe(Effect.scoped, Effect.orDie),
    matrix_resource_observation: () =>
      Effect.gen(function* () {
        const typed = yield* matrixResource.typed().transform(Stream.fromIterable([2, 5, 9]))
        const typedValues = (yield* (typed as Stream.Stream<number, unknown>).pipe(
          Stream.runCollect,
          Effect.map(Array.from),
        )) as number[]

        return {
          secretFirstProvider: "",
          secretSecondProvider: "",
          secretFirstRevealed: false,
          secretSecondRevealed: false,
          secretPrincipal: "",
          secretOwnerAgentId: "",
          quotaProvider: "",
          quotaReserved: false,
          quotaReturnedUsable: false,
          quotaOriginalConsumed: false,
          quotaPrincipal: "",
          quotaOwnerAgentId: "",
          permissionSupported: false,
          permissionProvider: "",
          permissionSameIdentity: false,
          permissionOriginalConsumed: false,
          permissionPrincipal: "",
          permissionOwnerAgentId: "",
          typedValues,
        }
      }).pipe(Effect.scoped, Effect.orDie),
    chunk_m_runtime_observation: () =>
      Effect.gen(function* () {
        const client = ChunkMEffectStreamingClient.create()
        const successInvocation = yield* client.chunk_m_effect_streaming(
          "success",
          Stream.fromIterable([new Uint8Array([1, 2, 3]), new Uint8Array([250, 251])]),
        )
        const [success, successChunks] = yield* Effect.all(
          [successInvocation.result, successInvocation.stdout!.pipe(Stream.runCollect)],
          { concurrency: "unbounded" },
        )
        const successStdout: number[] = successChunks.flatMap((chunk) => Array.from(chunk))

        const errorInvocation = yield* client.chunk_m_effect_streaming(
          "declared-error",
          Stream.succeed(new Uint8Array([9, 8, 7])),
        )
        const [errorTerminal, errorChunks] = yield* Effect.all(
          [
            errorInvocation.result.pipe(
              Effect.match({
                onSuccess: () => "unexpected-success",
                onFailure: (failure) =>
                  failure.tag === "tool" &&
                  failure.error.tag === "Rejected" &&
                  failure.error.value.reason === "expected"
                    ? "declared:expected"
                    : `unexpected:${String(failure)}`,
              }),
            ),
            errorInvocation.stdout!.pipe(Stream.runCollect),
          ],
          { concurrency: "unbounded" },
        )
        const errorStdout: number[] = errorChunks.flatMap((chunk) => Array.from(chunk))

        return {
          successStdout,
          successBytesRead: success.bytesRead,
          successOutcome: success.outcome,
          errorStdout,
          errorTerminal,
        }
      }).pipe(Effect.scoped, Effect.orDie),
    chunk_m_cancellation_observation: () =>
      Effect.scoped(
        Effect.gen(function* () {
          const client = ChunkMEffectStreamingClient.create()
          const invocation = yield* client.chunk_m_effect_streaming("cancel", Stream.never)
          const pull = yield* Stream.toPull(invocation.stdout!)
          yield* pull
          yield* invocation.cancel
          return "invocation-cancelled"
        }),
      ).pipe(Effect.orDie),
  }),
})
