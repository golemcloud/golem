import { describe, expect, it } from "@effect/vitest"
import { Context, Effect, Layer, Schema, SchemaGetter } from "effect"
import type { SchemaValueTree, Secret as RawSecret } from "golem:core/types@2.0.0"
import { vi } from "vitest"
import * as Secrets from "../src/Secrets.js"
import * as WitTypes from "../src/WitTypes.js"
import { SecretsClient } from "../src/host/SecretsClient.js"
import { GuestSecretHandle } from "../src/internal/schema-model/secretHandle.js"
import { compile, decodeFromWire, toWitCodec } from "../src/WitCodec.js"

describe("secret capability validation", () => {
  it.effect("reveals using the payload decoder service from the caller", () =>
    Effect.gen(function* () {
      class Prefix extends Context.Service<Prefix, string>()("test/RevealPrefix") {}
      const payload = Schema.String.pipe(
        Schema.decodeTo(Schema.String, {
          decode: SchemaGetter.transformEffect((value) =>
            Effect.map(Prefix, (prefix) => `${prefix}:${value}`),
          ),
          encode: SchemaGetter.transform((value) => value),
        }),
      )
      const codec = yield* toWitCodec(WitTypes.Secret(Schema.String))
      const secret = yield* decodeFromWire(codec.codec, {
        root: 0,
        valueNodes: [{ tag: "secret-value", val: {} as RawSecret }],
      })
      let reveals = 0
      const host = Layer.succeed(
        SecretsClient,
        SecretsClient.of({
          reveal: async () => {
            reveals++
            return { root: 0, valueNodes: [{ tag: "string-value", val: "stored" }] }
          },
          id: () => ({}) as never,
          metadata: () => ({}) as never,
          verifyMac: () => Promise.reject(new Error("verifyMac is not used here")),
        }),
      )
      for (const prefix of ["first", "second"]) {
        const value = yield* Secrets.reveal(secret, payload).pipe(
          Effect.provide(host),
          Effect.provideService(Prefix, prefix),
        )
        expect(value).toBe(`${prefix}:stored`)
      }
      expect(reveals).toBe(2)
    }),
  )

  it.each([false, true])(
    "refuses transfer during reveal and releases the borrow after rejection=%s",
    async (fail) => {
      const raw = {} as RawSecret
      const codec = Effect.runSync(compile(WitTypes.Secret(Schema.String)))
      const secret = await Effect.runPromise(
        codec.decode({ root: 0, valueNodes: [{ tag: "secret-value", val: raw }] }),
      )
      let resolve!: (tree: SchemaValueTree) => void
      let reject!: (error: Error) => void
      let started!: () => void
      const admitted = new Promise<void>((yes) => {
        started = yes
      })
      const host = Layer.succeed(
        SecretsClient,
        SecretsClient.of({
          reveal: () => {
            started()
            return new Promise((yes, no) => {
              resolve = yes
              reject = no
            })
          },
          id: () => ({}) as never,
          metadata: () => ({}) as never,
          verifyMac: () => Promise.reject(new Error("verifyMac is not used here")),
        }),
      )
      const pending = Effect.runPromise(
        Secrets.reveal(secret, Schema.String).pipe(Effect.provide(host)),
      )
      await admitted
      const refused = await Effect.runPromise(Effect.result(codec.encode(secret)))
      expect(refused._tag).toBe("Failure")
      if (fail) {
        const checked = expect(pending).rejects.toThrow()
        reject(new Error("unavailable"))
        await checked
      } else {
        resolve({ root: 0, valueNodes: [{ tag: "string-value", val: "classified" }] })
        await expect(pending).resolves.toBe("classified")
      }
      const returned = await Effect.runPromise(codec.encode(secret))
      expect(returned.valueNodes[0]).toEqual({ tag: "secret-value", val: raw })
    },
  )

  it("decodes a foreign secret wire node across bundled SDK module copies", async () => {
    vi.resetModules()
    const foreignTypes = await import("../src/WitTypes.js")
    const foreignCodecModule = await import("../src/WitCodec.js")
    const foreignCodec = Effect.runSync(
      foreignCodecModule.compile(foreignTypes.Secret(Schema.String)),
    )

    vi.resetModules()
    const localCodecModule = await import("../src/WitCodec.js")
    const raw = {} as RawSecret
    const wire: SchemaValueTree = {
      root: 0,
      valueNodes: [{ tag: "secret-value", val: raw }],
    }

    const decoded = await Effect.runPromise(
      localCodecModule.decodeFromWire(foreignCodec.codec, wire),
    )
    const returned = await Effect.runPromise(foreignCodec.encode(decoded))
    expect(returned.valueNodes[0]).toEqual({ tag: "secret-value", val: raw })
  })

  it.effect("does not reveal a secret before its enclosing decode commits", () =>
    Effect.gen(function* () {
      const raw = {} as RawSecret
      const wire: SchemaValueTree = {
        root: 0,
        valueNodes: [{ tag: "secret-value", val: raw }],
      }
      let revealCalls = 0
      const host = Layer.succeed(
        SecretsClient,
        SecretsClient.of({
          reveal: async () => {
            revealCalls++
            return { root: 0, valueNodes: [{ tag: "string-value", val: "classified" }] }
          },
          id: () => ({}) as never,
          metadata: () => ({}) as never,
          verifyMac: () => Promise.reject(new Error("verifyMac is not used here")),
        }),
      )
      const base = yield* toWitCodec(WitTypes.Secret(Schema.String))
      const validating = base.codec.pipe(
        Schema.decodeTo(
          Schema.declare((u): u is GuestSecretHandle => u instanceof GuestSecretHandle),
          {
            decode: SchemaGetter.transformEffect((secret) =>
              Effect.gen(function* () {
                const attempted = yield* Effect.result(Secrets.reveal(secret, Schema.String))
                expect(attempted._tag).toBe("Failure")
                return secret
              }),
            ),
            encode: SchemaGetter.transform((secret) => secret),
          },
        ),
      )

      yield* decodeFromWire(validating, wire).pipe(Effect.provide(host))
      expect(revealCalls).toBe(0)
    }),
  )
})
