/** Effect-native runtime used by generated guest agent bridges. @since 1.6.0 */
import { Effect, Schema, SchemaGetter, Scope, Stream } from "effect"
import { nonEnumerableAliases } from "./internal/nonEnumerableAliases.js"
import type * as CoreTypes from "golem:core/types@2.0.0"
import type { AgentId } from "./AgentId.js"
import {
  connectionAgentId,
  type InvocationMetadata,
  type RemoteCallError as ClientRemoteCallError,
} from "./Client.js"
import * as Datetime from "./Datetime.js"
import { RpcClient, type RpcConnection, type RpcHostError } from "./host/RpcClient.js"
import { agentIdToWit } from "./internal/agentId.js"
import {
  agentStreamFromHandle as fromStreamHandle,
  agentStreamToHandle as toStreamHandle,
} from "./internal/agentStream.js"
import type { Invocation } from "./InvocationId.js"
import {
  awaitInvocation,
  scheduleInvocation,
  triggerInvocation,
  wrapHostThrow,
} from "./internal/rpc.js"
import { withCapabilityAdoptionTransaction } from "./internal/schema-model/capabilityTransaction.js"
import type { GuestScopeCard } from "./internal/scopeCard.js"
import {
  assignGuestPermissionCardHandleKind,
  type GuestPermissionCardHandle,
  isGuestPermissionCardHandle,
  isGuestPermissionCardHandleOfKind,
  type PermissionCardKind,
} from "./internal/schema-model/permissionCardHandle.js"
import { PERMISSION_CARD_INTERNAL } from "./internal/schema-model/permissionCardInternal.js"
import { retainCapabilityAdoption } from "./internal/tool/collectionOwnership.js"
import { discardSchemaValueTree } from "./internal/tool/discardRejectedPayload.js"
import type { GuestSecretHandle } from "./internal/schema-model/secretHandle.js"
import type { SchemaGraph, SchemaValue, TypedSchemaValue } from "./internal/schema-model/model.js"
import {
  restoreEncodedCapabilitiesOnAbort,
  schemaValueFromWit,
  schemaValueToWitAsync,
  typedSchemaValueToWit,
} from "./internal/schema-model/wit.js"
import { QuotaTokenSchema, type QuotaToken } from "./Quota.js"
import {
  unstructuredBinaryFromValue,
  unstructuredBinaryToValue,
  unstructuredTextFromValue,
  unstructuredTextToValue,
  type BinaryReferenceValue,
  type TextReferenceValue,
} from "./Unstructured.js"

/** Re-exported schema model used by generated bridge source. @since 1.6.0 @category models */
export * from "./internal/schema-model/model.js"

/** Structural codec emitted for each generated source schema. @since 1.6.0 @category codecs */
export interface SchemaCodec<T = any> {
  readonly graph: SchemaGraph
  readonly toValue: (value: T) => SchemaValue
  readonly fromValue: (value: SchemaValue) => T
}

/** Secret capability used in generated schemas. @since 1.6.0 @category capabilities */
export type SecretHandle = GuestSecretHandle
/**
 * Concrete permission-card capability used in generated schemas (`polymorphic: false`).
 *
 * @since 1.6.0
 * @category capabilities
 */
export type PermissionCard = GuestPermissionCardHandle<"concrete">
/**
 * Template permission-card capability used in generated schemas (`polymorphic: true`).
 *
 * @since 1.6.0
 * @category capabilities
 */
export type PolymorphicPermissionCard = GuestPermissionCardHandle<"template">
/**
 * Invocation-local scope card attached to awaited generated calls. It is not a schema value.
 *
 * @since 1.6.0
 * @category capabilities
 */
export type ScopeCard = GuestScopeCard
/** Quota capability used in generated schemas. @since 1.6.0 @category capabilities */
export type { QuotaToken }
/** Schema text payload alias emitted by the generator. @since 1.6.0 @category models */
export type AgentText = string
/** Schema binary payload alias emitted by the generator. @since 1.6.0 @category models */
export type AgentBinary = Uint8Array
/** Schema quantity payload alias emitted by the generator. @since 1.6.0 @category models */
export type QuantityValue = CoreTypes.QuantityValue
/** Typed failure from bridge connection and invocation operations. @since 1.6.0 @category errors */
export type RemoteCallError = ClientRemoteCallError
/** Typed failure converting a scheduled invocation time. @since 1.6.0 @category errors */
export type DatetimeConversionError = Datetime.DatetimeConversionError

/** Plain generated-code wrapper for unstructured text references. @since 1.6.0 @category models */
export class UnstructuredText {
  private constructor(readonly value: TextReferenceValue) {}
  /** Reference discriminator. @since 1.6.0 @category models */
  get tag() {
    return this.value._tag
  }
  /** Reference payload. @since 1.6.0 @category models */
  get val() {
    return this.value.val
  }
  /** Inline language restriction. @since 1.6.0 @category models */
  get languageCode() {
    return this.value._tag === "inline" ? this.value.languageCode : undefined
  }
  /** Construct an inline text reference. @since 1.6.0 @category constructors */
  static fromInline(text: string, languageCode?: string): UnstructuredText {
    return new UnstructuredText({ _tag: "inline", val: text, languageCode })
  }
  /** Construct a URL text reference. @since 1.6.0 @category constructors */
  static fromUrl(url: string): UnstructuredText {
    return new UnstructuredText({ _tag: "url", val: url })
  }
  /** Decode a schema value. @since 1.6.0 @category conversions */
  static fromSchemaValue(
    context: string,
    value: SchemaValue,
    languages: readonly string[],
  ): UnstructuredText {
    return new UnstructuredText(unstructuredTextFromValue(context, value, languages))
  }
  /** Encode this reference as a schema value. @since 1.6.0 @category conversions */
  static toSchemaValue(value: UnstructuredText): SchemaValue {
    return unstructuredTextToValue(value.value)
  }
}
/** Generated unstructured text type. @since 1.6.0 @category models */
export type UnstructuredTextType<LC extends readonly string[] = readonly string[]> =
  UnstructuredText & { readonly __languages?: LC }

/** Plain generated-code wrapper for unstructured binary references. @since 1.6.0 @category models */
export class UnstructuredBinary {
  private constructor(readonly value: BinaryReferenceValue) {}
  /** Reference discriminator. @since 1.6.0 @category models */
  get tag() {
    return this.value._tag
  }
  /** Reference payload. @since 1.6.0 @category models */
  get val() {
    return this.value.val
  }
  /** Inline MIME restriction. @since 1.6.0 @category models */
  get mimeType() {
    return this.value._tag === "inline" ? this.value.mimeType : undefined
  }
  /** Construct an inline binary reference. @since 1.6.0 @category constructors */
  static fromInline(bytes: Uint8Array, mimeType?: string): UnstructuredBinary {
    return new UnstructuredBinary({ _tag: "inline", val: bytes, mimeType })
  }
  /** Construct a URL binary reference. @since 1.6.0 @category constructors */
  static fromUrl(url: string): UnstructuredBinary {
    return new UnstructuredBinary({ _tag: "url", val: url })
  }
  /** Decode a schema value. @since 1.6.0 @category conversions */
  static fromSchemaValue(
    context: string,
    value: SchemaValue,
    mimeTypes: readonly string[],
  ): UnstructuredBinary {
    return new UnstructuredBinary(unstructuredBinaryFromValue(context, value, mimeTypes))
  }
  /** Encode this reference as a schema value. @since 1.6.0 @category conversions */
  static toSchemaValue(value: UnstructuredBinary): SchemaValue {
    return unstructuredBinaryToValue(value.value)
  }
}
/** Generated unstructured binary type. @since 1.6.0 @category models */
export type UnstructuredBinaryType<MT extends readonly string[] | string = string> =
  UnstructuredBinary & { readonly __mimeTypes?: MT }

const effectCodec = <T>(codec: SchemaCodec<T>): Schema.Codec<T, SchemaValue> =>
  Schema.declare((_): _ is SchemaValue => true).pipe(
    Schema.decodeTo(
      Schema.declare((_): _ is T => true),
      {
        decode: SchemaGetter.transform(codec.fromValue),
        encode: SchemaGetter.transform(codec.toValue),
      },
    ),
  )

/** Transfer a native stream into a generated schema value. @since 1.6.0 @category streams */
export const agentStreamToHandle = <T, E, R>(
  stream: Stream.Stream<T, E, R>,
  codec: SchemaCodec<T>,
) => toStreamHandle(stream, effectCodec(codec))
/** Lift a generated schema stream while retaining its source item codec. @since 1.6.0 @category streams */
export const agentStreamFromHandle = <T>(
  handle: Parameters<typeof fromStreamHandle>[0],
  codec: SchemaCodec<T>,
): Stream.Stream<T, unknown> => fromStreamHandle(handle, effectCodec(codec))

/** Adopt capabilities atomically while constructing a schema value. @since 1.6.0 @category conversions */
export { withCapabilityAdoptionTransaction }
/** Encode an optional generated value. @since 1.6.0 @category conversions */
export const encodeOption = <T>(
  value: T | undefined,
  encode: (value: T) => SchemaValue,
): SchemaValue => ({ tag: "option", value: value === undefined ? undefined : encode(value) })
/** Decode an optional generated value. @since 1.6.0 @category conversions */
export const decodeOption = <T>(
  value: SchemaValue,
  decode: (value: SchemaValue) => T,
): T | undefined => {
  if (value.tag !== "option") throw new Error(`Expected option, received ${value.tag}`)
  return value.value === undefined ? undefined : decode(value.value)
}
/** Encode named flags in wire order. @since 1.6.0 @category conversions */
export const encodeFlags = (
  value: Record<string, boolean>,
  names: readonly (readonly [string, string])[],
): SchemaValue => ({ tag: "flags", flags: names.map(([property]) => value[property] ?? false) })
/** Decode named flags from wire order. @since 1.6.0 @category conversions */
export const decodeFlags = <T extends Record<string, boolean>>(
  value: SchemaValue,
  target: T,
  names: readonly (readonly [string, string])[],
): T => {
  if (value.tag !== "flags" || value.flags.length !== names.length)
    throw new Error("Invalid flags schema value")
  names.forEach(([property], index) => {
    ;(target as Record<string, boolean>)[property] = value.flags[index]!
  })
  return target
}

/** Convert a UTC ISO instant to a schema datetime. @since 1.6.0 @category conversions */
export const datetimeFromISOString = (value: string): CoreTypes.Datetime => {
  const match = /^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2}):(\d{2})(?:\.(\d{1,9}))?Z$/.exec(value)
  if (!match) throw new Error(`Invalid UTC datetime '${value}'`)
  const whole = `${match[1]}-${match[2]}-${match[3]}T${match[4]}:${match[5]}:${match[6]}`
  const milliseconds = Date.parse(`${whole}Z`)
  if (!Number.isFinite(milliseconds) || new Date(milliseconds).toISOString().slice(0, 19) !== whole)
    throw new Error(`Invalid datetime '${value}'`)
  return {
    seconds: BigInt(milliseconds / 1000),
    nanoseconds: Number((match[7] ?? "").padEnd(9, "0") || 0),
  }
}
/** Convert a schema datetime to canonical UTC ISO. @since 1.6.0 @category conversions */
export const datetimeToISOString = (value: CoreTypes.Datetime): string => {
  if (
    !Number.isInteger(value.nanoseconds) ||
    value.nanoseconds < 0 ||
    value.nanoseconds >= 1_000_000_000
  )
    throw new Error("Datetime nanoseconds out of range")
  const base = new Date(Number(value.seconds * 1000n)).toISOString().replace(".000Z", "")
  const fraction =
    value.nanoseconds === 0
      ? ""
      : `.${String(value.nanoseconds).padStart(9, "0").replace(/0+$/, "")}`
  return `${base}${fraction}Z`
}

/** Encode an Effect quota token as a schema capability. @since 1.6.0 @category conversions */
export const quotaTokenToSchemaValue = (value: QuotaToken): SchemaValue => ({
  tag: "quota-token",
  handle: Schema.encodeUnknownSync(QuotaTokenSchema)(value),
})
/** Decode an Effect quota token from a schema capability. @since 1.6.0 @category conversions */
export const quotaTokenFromSchemaValue = (value: SchemaValue): QuotaToken => {
  if (value.tag !== "quota-token") throw new Error(`Expected quota-token, received ${value.tag}`)
  return Schema.decodeUnknownSync(QuotaTokenSchema)(value.handle)
}
/** Encode a secret handle as a schema capability. @since 1.6.0 @category conversions */
export const secretHandleToSchemaValue = (handle: SecretHandle): SchemaValue => ({
  tag: "secret",
  handle,
})
/** Decode a secret handle from a schema capability. @since 1.6.0 @category conversions */
export const secretHandleFromSchemaValue = (value: SchemaValue): SecretHandle => {
  if (value.tag !== "secret") throw new Error(`Expected secret, received ${value.tag}`)
  return value.handle
}
const cardToSchemaValue = (card: unknown, kind: PermissionCardKind): SchemaValue => {
  if (!isGuestPermissionCardHandleOfKind(card, kind))
    throw new Error(
      kind === "concrete"
        ? "Expected a concrete permission card"
        : "Expected a polymorphic permission card",
    )
  return { tag: "permission-card", handle: card }
}
const cardFromSchemaValue = <K extends PermissionCardKind>(
  value: SchemaValue,
  kind: K,
): GuestPermissionCardHandle<K> => {
  if (value.tag !== "permission-card")
    throw new Error(`Expected permission-card, received ${value.tag}`)
  if (!isGuestPermissionCardHandle(value.handle))
    throw new Error("permission-card value does not carry a permission card")
  return assignGuestPermissionCardHandleKind(PERMISSION_CARD_INTERNAL, value.handle, kind)
}
/**
 * Encode a concrete permission card as a schema capability. A template card is rejected.
 *
 * @since 1.6.0
 * @category conversions
 */
export const permissionCardToSchemaValue = (card: PermissionCard): SchemaValue =>
  cardToSchemaValue(card, "concrete")
/**
 * Decode a concrete permission card from a schema capability. The value must carry a card that
 * the SDK lifted from a host value; any other object is rejected. A received card becomes a
 * concrete card; a template card is rejected. The result is the same card object, not a copy.
 *
 * @since 1.6.0
 * @category conversions
 */
export const permissionCardFromSchemaValue = (value: SchemaValue): PermissionCard =>
  cardFromSchemaValue(value, "concrete")
/**
 * Encode a template permission card as a schema capability. A concrete card is rejected.
 *
 * @since 1.6.0
 * @category conversions
 */
export const polymorphicPermissionCardToSchemaValue = (
  card: PolymorphicPermissionCard,
): SchemaValue => cardToSchemaValue(card, "template")
/**
 * Decode a template permission card from a schema capability. The value must carry a card that
 * the SDK lifted from a host value; any other object is rejected. A received card becomes a
 * template card; a concrete card is rejected. The result is the same card object, not a copy.
 *
 * @since 1.6.0
 * @category conversions
 */
export const polymorphicPermissionCardFromSchemaValue = (
  value: SchemaValue,
): PolymorphicPermissionCard => cardFromSchemaValue(value, "template")

/** Config override shape consumed by generated constructors. @since 1.6.0 @category models */
export interface AgentConfigEntry {
  readonly path: readonly string[]
  readonly value: TypedSchemaValue
}
/** Awaited invocation result with host metadata. @since 1.6.0 @category models */
export interface RemoteInvocationResult<A> {
  readonly metadata: InvocationMetadata
  readonly value: A
}
/**
 * Scope-card option for awaited bridge calls. The card is borrowed for each call and stays
 * usable. A released card fails the call with `ScopeCardUnavailableError` before the input is
 * encoded; a card kept from an earlier invocation makes the host deny the call.
 *
 * @since 1.6.0
 * @category models
 */
export interface ScopeCardOptions {
  readonly scopeCard?: ScopeCard | undefined
}
/** Definition-independent generated guest RPC handle. @since 1.6.0 @category clients */
export interface RemoteAgentHandle {
  /**
   * The ID of the connected agent, read from the host. On a handle of `upsertRemoteAgent` it
   * creates the agent when it is missing. A handle of an ephemeral agent type has no ID.
   */
  readonly agentId: Effect.Effect<AgentId, RemoteCallError>
  readonly invokeAndAwait: <A>(
    name: string,
    input: SchemaValue,
    decode: (value: SchemaValue | undefined) => A,
    options?: ScopeCardOptions,
  ) => Effect.Effect<A, RemoteCallError>
  readonly invokeAndAwaitWithMetadata: <A>(
    name: string,
    input: SchemaValue,
    decode: (value: SchemaValue | undefined) => A,
    options?: ScopeCardOptions,
  ) => Effect.Effect<RemoteInvocationResult<A>, RemoteCallError>
  /**
   * Start `name` without awaiting its result, and succeed with the handle once the target has
   * durably accepted the invocation. `decode` decodes the awaited result. The current scope owns
   * the handle, and closing it only detaches. Never sends a scope card.
   */
  readonly trigger: <A>(
    name: string,
    input: SchemaValue,
    decode: (value: SchemaValue | undefined) => A,
  ) => Effect.Effect<Invocation<A>, RemoteCallError, Scope.Scope>
  /**
   * Enqueue `name` for `at`, and succeed with the handle once the target has durably accepted
   * the invocation. `decode` decodes the awaited result. The current scope owns the handle, and
   * closing it only detaches. Never sends a scope card.
   */
  readonly schedule: <A>(
    at: Datetime.Input,
    name: string,
    input: SchemaValue,
    decode: (value: SchemaValue | undefined) => A,
  ) => Effect.Effect<Invocation<A>, RemoteCallError | Datetime.DatetimeConversionError, Scope.Scope>
}

/** Host services and scope needed by generated constructors. @since 1.6.0 @category models */
export type ConnectionRequirements = RpcClient | Scope.Scope
/** Suspend generated codecs and report failures in the Effect error channel. @since 1.6.0 @category codecs */
export const attempt = <A>(body: () => A): Effect.Effect<A, RemoteCallError> =>
  Effect.try({ try: () => withCapabilityAdoptionTransaction(body), catch: wrapHostThrow })

const encode = (value: SchemaValue) =>
  Effect.tryPromise({
    try: (signal) =>
      restoreEncodedCapabilitiesOnAbort(signal, schemaValueToWitAsync(value, signal)),
    catch: wrapHostThrow,
  })

/** Lift and decode a wire result under one capability transaction. @since 1.6.0 @category codecs */
export const decodeWire = <A>(
  value: CoreTypes.SchemaValueTree | undefined,
  decode: (value: SchemaValue | undefined) => A,
): A => {
  try {
    return withCapabilityAdoptionTransaction(
      (transaction) =>
        decode(value === undefined ? undefined : schemaValueFromWit(value, transaction)),
      value === undefined ? undefined : (rollback) => retainCapabilityAdoption(value, rollback),
    )
  } catch (error) {
    if (value) void discardSchemaValueTree(value).catch(() => {})
    throw error
  }
}

/** SDK-produced remote handle with forwarding actor aliases. @since 1.6.0 @category clients */
export interface RemoteAgentHandleView extends RemoteAgentHandle {
  readonly actorId: RemoteAgentHandle["agentId"]
}

const remote = (rpc: RpcConnection): RemoteAgentHandleView => {
  const awaitWithMetadata = <A>(
    name: string,
    input: SchemaValue,
    decode: (value: SchemaValue | undefined) => A,
    options?: ScopeCardOptions,
  ) =>
    awaitInvocation(rpc, name, encode(input), options?.scopeCard).pipe(
      Effect.flatMap(({ metadata, result }) =>
        Effect.try({
          try: () => ({
            metadata,
            value: decodeWire(result, decode),
          }),
          catch: wrapHostThrow,
        }),
      ),
    )
  const decodeHandle =
    <A>(decode: (value: SchemaValue | undefined) => A) =>
    (tree: CoreTypes.SchemaValueTree | undefined) =>
      Effect.try({ try: () => decodeWire(tree, decode), catch: wrapHostThrow })
  return nonEnumerableAliases<RemoteAgentHandleView>(
    {
      agentId: connectionAgentId(rpc),
      get actorId() {
        return this.agentId
      },
      invokeAndAwait: (name, input, decode, options) =>
        Effect.map(awaitWithMetadata(name, input, decode, options), ({ value }) => value),
      invokeAndAwaitWithMetadata: awaitWithMetadata,
      trigger: <A>(
        name: string,
        input: SchemaValue,
        decode: (value: SchemaValue | undefined) => A,
      ) =>
        encode(input).pipe(
          Effect.flatMap((tree) =>
            triggerInvocation<A, never>(rpc, name, tree, decodeHandle(decode)),
          ),
        ),
      schedule: <A>(
        at: Datetime.Input,
        name: string,
        input: SchemaValue,
        decode: (value: SchemaValue | undefined) => A,
      ) =>
        Datetime.fromInput(at).pipe(
          Effect.flatMap((time) => encode(input).pipe(Effect.map((tree) => [time, tree] as const))),
          Effect.flatMap(([time, tree]) =>
            scheduleInvocation<A, never>(rpc, time, name, tree, decodeHandle(decode)),
          ),
        ),
    },
    "actorId",
  )
}

const encodeConfigs = (configs: readonly AgentConfigEntry[]) =>
  Effect.try({
    try: () =>
      withCapabilityAdoptionTransaction(() =>
        configs.map(({ path, value }) => ({
          path: [...path],
          value: typedSchemaValueToWit(value),
        })),
      ),
    catch: wrapHostThrow,
  })

const connected = (acquire: Effect.Effect<RpcConnection, RpcHostError>) =>
  Effect.map(
    Effect.acquireRelease(
      Effect.mapError(acquire, (error) => wrapHostThrow(error.cause)),
      (connection) => Effect.sync(() => connection.drop()),
    ),
    remote,
  )

/**
 * Connect to the keyed agent of the constructor input, creating it when it is missing. For an
 * ephemeral agent type, each invocation runs on a new one-shot instance.
 *
 * @since 1.6.0
 * @category clients
 */
export const upsertRemoteAgent = (
  agentTypeName: string,
  constructor: SchemaValue,
): Effect.Effect<RemoteAgentHandleView, RemoteCallError, ConnectionRequirements> =>
  Effect.gen(function* () {
    const tree = yield* encode(constructor)
    const host = yield* RpcClient
    return yield* connected(host.upsert(agentTypeName, tree))
  })

/**
 * Options of {@link createRemoteAgent}. `keyed` creates the keyed agent of the constructor input
 * and fails with a `conflict` cause when it already exists; otherwise the new agent has a new
 * ID. `configs` override local configuration values and `env` adds environment variables.
 *
 * @since 1.6.0
 * @category models
 */
export interface CreateRemoteAgentOptions {
  readonly keyed?: boolean
  readonly configs?: readonly AgentConfigEntry[]
  readonly env?: Readonly<Record<string, string>>
}

/**
 * Create a durable agent and connect to it after its successful initialization.
 *
 * @since 1.6.0
 * @category clients
 */
export const createRemoteAgent = (
  agentTypeName: string,
  constructor: SchemaValue,
  options: CreateRemoteAgentOptions = {},
): Effect.Effect<RemoteAgentHandleView, RemoteCallError, ConnectionRequirements> =>
  Effect.gen(function* () {
    const tree = yield* encode(constructor)
    const agentConfig = yield* encodeConfigs(options.configs ?? [])
    const host = yield* RpcClient
    return yield* connected(
      Effect.map(
        host.create(agentTypeName, tree, {
          keyed: options.keyed ?? false,
          agentConfig,
          env: Object.entries(options.env ?? {}),
        }),
        ({ connection }) => connection,
      ),
    )
  })

/**
 * Connect to the existing agent with the given ID. It never creates an agent: an unknown ID or
 * an ID of another agent type fails with a `not-found` cause.
 *
 * @since 1.6.0
 * @category clients
 */
export const getRemoteAgentById = (
  agentTypeName: string,
  agentId: AgentId,
): Effect.Effect<RemoteAgentHandleView, RemoteCallError, ConnectionRequirements> =>
  Effect.gen(function* () {
    const raw = yield* Effect.try({
      try: () => agentIdToWit(agentId),
      catch: (cause): RemoteCallError => ({
        _tag: "InvalidUuidError",
        value: String(agentId),
        reason: String(cause),
      }),
    })
    const host = yield* RpcClient
    return yield* connected(host.getById(agentTypeName, raw))
  })
/** Actor bridge models and stream helpers. @since 1.6.0 @category models */
export {
  type AgentText as ActorText,
  type AgentBinary as ActorBinary,
  agentStreamToHandle as actorStreamToHandle,
  agentStreamFromHandle as actorStreamFromHandle,
  type AgentConfigEntry as ActorConfigEntry,
  type RemoteAgentHandle as RemoteActorHandle,
  type RemoteAgentHandleView as RemoteActorHandleView,
  upsertRemoteAgent as upsertRemoteActor,
  type CreateRemoteAgentOptions as CreateRemoteActorOptions,
  createRemoteAgent as createRemoteActor,
  getRemoteAgentById as getRemoteActorById,
} from "./Bridge.js"
