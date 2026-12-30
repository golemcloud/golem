import { Effect, Schema } from "effect"
import type { MacAlgorithm, SignatureEncoding } from "golem:secrets/verify-mac@0.1.0"
import type { Secret } from "./Capability.js"
import { SecretsClient } from "./host/SecretsClient.js"
import { assertCapabilityReady } from "./internal/schema-model/capabilityTransaction.js"
import { SECRET_INTERNAL } from "./internal/schema-model/secretInternal.js"
import { borrowGuestSecretHandle } from "./internal/schema-model/secretHandle.js"
import { compile, type UnsupportedSchemaError } from "./WitCodec.js"

export type { MacAlgorithm, SignatureEncoding }

/** Failure from using a secret through the host. @since 1.6.0 @category errors */
export class SecretsHostError {
  readonly _tag = "SecretsHostError"
  readonly message: string

  constructor(readonly cause: unknown) {
    this.message = `SecretsHostError: ${cause instanceof Error ? cause.message : String(cause)}`
  }
}

/** Reveal an opaque secret using its declared payload schema. @since 1.6.0 @category secrets */
export const reveal = <S extends Schema.Top>(
  secret: Secret,
  schema: S,
): Effect.Effect<
  S["Type"],
  SecretsHostError | Schema.SchemaError | UnsupportedSchemaError,
  SecretsClient | S["DecodingServices"]
> =>
  Effect.gen(function* () {
    yield* Effect.try({
      try: () => assertCapabilityReady(secret),
      catch: (cause) => new SecretsHostError(cause),
    })
    const codec = yield* compile(schema)
    const host = yield* SecretsClient
    const value = yield* Effect.tryPromise({
      try: () =>
        borrowGuestSecretHandle(SECRET_INTERNAL, secret, (raw) =>
          host.reveal(raw, codec.schemaGraph),
        ),
      catch: (cause) => new SecretsHostError(cause),
    })
    return yield* codec.decode(value)
  })

/**
 * A message and its signature. Text messages are checked as UTF-8. A text signature needs its
 * `encoding`; a `Uint8Array` signature is the raw MAC.
 *
 * @since 1.6.0
 * @category secrets
 */
export type VerifyMacOptions = {
  readonly algorithm: MacAlgorithm
  readonly message: string | Uint8Array
} & (
  | { readonly signature: string; readonly encoding: SignatureEncoding }
  | { readonly signature: Uint8Array; readonly encoding?: undefined }
)

/**
 * Check the signature of a message with the current value of a secret, without exposing the key to
 * the agent. Succeeds with `false` for a signature that does not match, does not decode, or has
 * another length. The agent needs `hold` on the secret, and does not need `reveal`.
 *
 * @since 1.6.0
 * @category secrets
 */
export const verifyMac = (
  secret: Secret,
  options: VerifyMacOptions,
): Effect.Effect<boolean, SecretsHostError, SecretsClient> =>
  Effect.gen(function* () {
    const host = yield* SecretsClient
    return yield* Effect.tryPromise({
      try: () => {
        const { algorithm, message, signature, encoding } = options
        if (typeof signature === "string" && encoding === undefined) {
          throw new TypeError("A text signature needs an encoding: 'hex' or 'base64'")
        }
        return borrowGuestSecretHandle(SECRET_INTERNAL, secret, (raw) =>
          host.verifyMac(raw, algorithm, utf8(message), utf8(signature), encoding),
        )
      },
      catch: (cause) => new SecretsHostError(cause),
    })
  })

const utf8 = (value: string | Uint8Array): Uint8Array =>
  typeof value === "string" ? new TextEncoder().encode(value) : value
