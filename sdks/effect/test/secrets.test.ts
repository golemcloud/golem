import { describe, expect, it } from "@effect/vitest"
import { Effect, Layer, Schema } from "effect"
import type { Secret as RawSecret } from "golem:core/types@2.0.0"
import * as Secrets from "../src/Secrets.js"
import * as WitTypes from "../src/WitTypes.js"
import { SecretsClient, type SecretsClientShape } from "../src/host/SecretsClient.js"
import { compile } from "../src/WitCodec.js"

type VerifyMacCall = Parameters<SecretsClientShape["verifyMac"]>

const bytes = (text: string) => new TextEncoder().encode(text)

const hostWith = (verifyMac: SecretsClientShape["verifyMac"]) =>
  Layer.succeed(
    SecretsClient,
    SecretsClient.of({
      reveal: () => Promise.reject(new Error("verifyMac must not reveal the key")),
      verifyMac,
      id: () => ({}) as never,
      metadata: () => ({}) as never,
    }),
  )

const receivedSecret = (raw: RawSecret) =>
  Effect.gen(function* () {
    const codec = yield* compile(WitTypes.Secret(Schema.String))
    return yield* codec.decode({ root: 0, valueNodes: [{ tag: "secret-value", val: raw }] })
  })

describe("Secrets.verifyMac", () => {
  it.effect("passes the handle, bytes and encoding to the host and returns its verdict", () =>
    Effect.gen(function* () {
      const raw = {} as RawSecret
      const secret = yield* receivedSecret(raw)
      const message = Uint8Array.of(0xff, 0)
      const signature = Uint8Array.of(1, 0x80)
      for (const verdict of [true, false]) {
        const calls: Array<VerifyMacCall> = []
        const host = hostWith((...call) => {
          calls.push(call)
          return Promise.resolve(verdict)
        })
        const text = yield* Secrets.verifyMac(secret, {
          algorithm: "hmac-sha1",
          message: "Zoë",
          signature: "q83v",
          encoding: "base64",
        }).pipe(Effect.provide(host))
        const binary = yield* Secrets.verifyMac(secret, {
          algorithm: "hmac-sha256",
          message,
          signature,
        }).pipe(Effect.provide(host))
        expect([text, binary]).toEqual([verdict, verdict])
        expect(calls).toEqual([
          [raw, "hmac-sha1", bytes("Zoë"), bytes("q83v"), "base64"],
          [raw, "hmac-sha256", message, signature, undefined],
        ])
      }
    }),
  )

  it.effect("fails for a refused key and for text without an encoding", () =>
    Effect.gen(function* () {
      const secret = yield* receivedSecret({} as RawSecret)
      let calls = 0
      const host = hostWith(() => {
        calls += 1
        return Promise.reject(new Error("hold denied"))
      })
      const refused = yield* Secrets.verifyMac(secret, {
        algorithm: "hmac-sha256",
        message: "payload",
        signature: "00",
        encoding: "hex",
      }).pipe(Effect.provide(host), Effect.flip)
      expect(refused.message).toContain("hold denied")

      const untyped = { algorithm: "hmac-sha256", message: "payload", signature: "00" }
      const invalid = yield* Secrets.verifyMac(
        secret,
        untyped as unknown as Secrets.VerifyMacOptions,
      ).pipe(Effect.provide(host), Effect.flip)
      expect(invalid.message).toContain("A text signature needs an encoding")
      expect(calls).toBe(1)
    }),
  )
})
