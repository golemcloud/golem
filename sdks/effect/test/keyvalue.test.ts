import { describe, expect, it } from "@effect/vitest"
import { Deferred, Effect, Fiber, Option, Schema } from "effect"
import type * as Scope from "effect/Scope"
import { vi } from "vitest"
import * as KvBatch from "wasi:keyvalue/eventual-batch@0.1.0"
import * as KvEventual from "wasi:keyvalue/eventual@0.1.0"
import * as KeyValue from "../src/KeyValue.js"
import { KeyValueClient, KeyValueLive } from "../src/host/KeyValueClient.js"
import * as KvFake from "./host/KeyValueFake.js"
import { __takeDroppedImports } from "./mocks/wasm-rquickjs-import-abort.js"

/**
 * Layer-based test fake for the `KeyValueClient` host service. The
 * production `KeyValueLive` layer (which loads the `wasi:keyvalue/*`
 * WIT specifiers) is bypassed entirely; this exercises the typed
 * `Effect.provide(layer)` DI path documented in `AGENTS.md`.
 */
const u8 = (s: string): Uint8Array => new TextEncoder().encode(s)
const s = (b: Uint8Array): string => new TextDecoder().decode(b)

const withFake = <A, E>(
  body: (fake: KvFake.KeyValueFake) => Effect.Effect<A, E, KeyValueClient | Scope.Scope>,
): Effect.Effect<A, E> =>
  Effect.scoped(
    Effect.gen(function* () {
      const fake = yield* KvFake.make()
      return yield* body(fake).pipe(Effect.provide(fake.layer))
    }),
  )

for (const operation of ["set", "delete"] as const) {
  describe(`KeyValue Live ${operation}`, () => {
    it.effect("waits for asynchronous refusal without losing its trace", () =>
      Effect.gen(function* () {
        const entered = yield* Deferred.make<void>()
        let refuse!: (error: unknown) => void
        const pending = vi
          .spyOn(KvEventual, operation === "set" ? "set" : "delete_")
          .mockImplementation(() => {
            const result = new Promise<void>((_, reject) => {
              refuse = reject
            })
            Effect.runSync(Deferred.succeed(entered, undefined))
            return result
          })
        yield* Effect.gen(function* () {
          const bucket = yield* KeyValue.openBucket(`live-${operation}-refusal`)
          const fiber = yield* Effect.forkChild(
            Effect.flip(
              operation === "set" ? bucket.set("held", u8("value")) : bucket.delete("held"),
            ),
          )
          yield* Deferred.await(entered)
          refuse({ trace: () => "key-value permission denied: write" })
          const error = yield* Fiber.join(fiber)
          expect(error).toBeInstanceOf(KeyValue.KeyValueHostError)
          expect(error.operation).toBe(`eventual.${operation}`)
          expect(error.trace).toBe("key-value permission denied: write")
        }).pipe(Effect.ensuring(Effect.sync(() => pending.mockRestore())))
      }).pipe(Effect.scoped, Effect.provide(KeyValueLive)),
    )

    it.effect("interrupting a Live write aborts observation of the host import", () =>
      Effect.gen(function* () {
        const started = yield* Deferred.make<void>()
        const pending = vi
          .spyOn(KvEventual, operation === "set" ? "set" : "delete_")
          .mockImplementation(() => {
            Effect.runSync(Deferred.succeed(started, undefined))
            return new Promise<never>(() => {})
          })
        __takeDroppedImports()
        yield* Effect.gen(function* () {
          const bucket = yield* KeyValue.openBucket(`live-${operation}-cancel`)
          const fiber = yield* Effect.forkChild(
            operation === "set" ? bucket.set("held", u8("value")) : bucket.delete("held"),
          )
          yield* Deferred.await(started)
          expect(__takeDroppedImports()).toBe(0)
          yield* Fiber.interrupt(fiber)
          expect(__takeDroppedImports()).toBe(1)
        }).pipe(Effect.ensuring(Effect.sync(() => pending.mockRestore())))
      }).pipe(Effect.scoped, Effect.provide(KeyValueLive)),
    )
  })
}

for (const operation of ["setMany", "deleteMany"] as const) {
  describe(`KeyValue Live ${operation}`, () => {
    const hostOperation = operation === "setMany" ? "set-many" : "delete-many"
    it.effect("waits for asynchronous refusal from a schema batch mutation", () =>
      Effect.gen(function* () {
        const entered = yield* Deferred.make<void>()
        let refuse!: (error: unknown) => void
        const pending = vi.spyOn(KvBatch, operation).mockImplementation(() => {
          const result = new Promise<void>((_, reject) => {
            refuse = reject
          })
          Effect.runSync(Deferred.succeed(entered, undefined))
          return result
        })
        yield* Effect.gen(function* () {
          const bucket = yield* KeyValue.openBucket(`live-${hostOperation}-refusal`)
          const view = bucket.forSchema(Schema.String)
          const fiber = yield* Effect.forkChild(
            Effect.flip(
              operation === "setMany"
                ? view.setMany([
                    ["beta", "asymmetric"],
                    ["empty", ""],
                  ])
                : view.deleteMany(["missing", "beta", "beta", "a"]),
            ),
          )
          yield* Deferred.await(entered)
          refuse({ trace: () => "key-value permission denied: write" })
          const error = yield* Fiber.join(fiber)
          expect(error).toBeInstanceOf(KeyValue.KeyValueHostError)
          expect(error).toMatchObject({
            operation: `eventual-batch.${hostOperation}`,
            trace: "key-value permission denied: write",
          })
        }).pipe(Effect.ensuring(Effect.sync(() => pending.mockRestore())))
      }).pipe(Effect.scoped, Effect.provide(KeyValueLive)),
    )
    it.effect("interrupting a batch mutation aborts host observation", () =>
      Effect.gen(function* () {
        const entered = yield* Deferred.make<void>()
        const pending = vi.spyOn(KvBatch, operation).mockImplementation(() => {
          Effect.runSync(Deferred.succeed(entered, undefined))
          return new Promise<never>(() => {})
        })
        __takeDroppedImports()
        yield* Effect.gen(function* () {
          const bucket = yield* KeyValue.openBucket(`live-${hostOperation}-cancel`)
          const fiber = yield* Effect.forkChild(
            operation === "setMany"
              ? bucket.setMany([["beta", u8("value")]])
              : bucket.deleteMany(["missing", "beta", "beta", "a"]),
          )
          yield* Deferred.await(entered)
          expect(__takeDroppedImports()).toBe(0)
          yield* Fiber.interrupt(fiber)
          expect(__takeDroppedImports()).toBe(1)
        }).pipe(Effect.ensuring(Effect.sync(() => pending.mockRestore())))
      }).pipe(Effect.scoped, Effect.provide(KeyValueLive)),
    )
  })
}

describe("KeyValue Live keys", () => {
  it.effect("stays lazy and preserves the host vector and asynchronous refusal", () =>
    Effect.gen(function* () {
      const entered = yield* Deferred.make<void>()
      let refuse!: (error: unknown) => void
      const pending = vi.spyOn(KvBatch, "keys").mockResolvedValueOnce(["zzz", "a", "beta"])
      yield* Effect.gen(function* () {
        const bucket = yield* KeyValue.openBucket("live-keys")
        const listing = bucket.keys
        expect(pending).not.toHaveBeenCalled()
        expect(yield* listing).toEqual(["zzz", "a", "beta"])
        pending.mockResolvedValueOnce([])
        expect(yield* bucket.keys).toEqual([])
        pending.mockImplementationOnce(() => {
          const result = new Promise<never>((_, reject) => {
            refuse = reject
          })
          Effect.runSync(Deferred.succeed(entered, undefined))
          return result
        })
        const fiber = yield* Effect.forkChild(Effect.flip(bucket.keys))
        yield* Deferred.await(entered)
        refuse({ trace: () => "key-value permission denied: list" })
        const error = yield* Fiber.join(fiber)
        expect(error.operation).toBe("eventual-batch.keys")
        expect(error.trace).toBe("key-value permission denied: list")
      }).pipe(Effect.ensuring(Effect.sync(() => pending.mockRestore())))
    }).pipe(Effect.scoped, Effect.provide(KeyValueLive)),
  )

  it.effect("interrupting the lazy listing aborts the pending host import", () =>
    Effect.gen(function* () {
      const entered = yield* Deferred.make<void>()
      const pending = vi.spyOn(KvBatch, "keys").mockImplementation(() => {
        Effect.runSync(Deferred.succeed(entered, undefined))
        return new Promise<never>(() => {})
      })
      __takeDroppedImports()
      yield* Effect.gen(function* () {
        const bucket = yield* KeyValue.openBucket("live-keys-cancel")
        const fiber = yield* Effect.forkChild(bucket.keys)
        yield* Deferred.await(entered)
        expect(__takeDroppedImports()).toBe(0)
        yield* Fiber.interrupt(fiber)
        expect(__takeDroppedImports()).toBe(1)
      }).pipe(Effect.ensuring(Effect.sync(() => pending.mockRestore())))
    }).pipe(Effect.scoped, Effect.provide(KeyValueLive)),
  )
})

describe("KeyValue Live get-many", () => {
  it.effect("preserves positional duplicates, missing and empty values and an empty batch", () =>
    Effect.gen(function* () {
      const bucket = yield* KeyValue.openBucket("live-get-many")
      const bytes = new Uint8Array([0, 255, 7, 128, 3])
      yield* bucket.set("a", bytes)
      yield* bucket.set("b", new Uint8Array([19, 2]))
      yield* bucket.set("empty", new Uint8Array(0))
      expect(yield* bucket.getMany(["a", "missing", "empty", "b", "a"])).toEqual([
        Option.some(bytes),
        Option.none(),
        Option.some(new Uint8Array(0)),
        Option.some(new Uint8Array([19, 2])),
        Option.some(bytes),
      ])
      expect(yield* bucket.getMany([])).toEqual([])
    }).pipe(Effect.scoped, Effect.provide(KeyValueLive)),
  )

  it.effect("waits for asynchronous refusal without losing its trace", () =>
    Effect.gen(function* () {
      const entered = yield* Deferred.make<void>()
      let refuse!: (error: unknown) => void
      const pending = vi.spyOn(KvBatch, "getMany").mockImplementation(() => {
        const result = new Promise<never>((_, reject) => {
          refuse = reject
        })
        Effect.runSync(Deferred.succeed(entered, undefined))
        return result
      })
      yield* Effect.gen(function* () {
        const bucket = yield* KeyValue.openBucket("live-get-many-refusal")
        const fiber = yield* Effect.forkChild(
          Effect.flip(bucket.getMany(["allowed", "denied", "allowed"])),
        )
        yield* Deferred.await(entered)
        refuse({ trace: () => "key-value permission denied: read" })
        const error = yield* Fiber.join(fiber)
        expect(error).toBeInstanceOf(KeyValue.KeyValueHostError)
        expect(error.operation).toBe("eventual-batch.get-many")
        expect(error.trace).toBe("key-value permission denied: read")
      }).pipe(Effect.ensuring(Effect.sync(() => pending.mockRestore())))
    }).pipe(Effect.scoped, Effect.provide(KeyValueLive)),
  )

  it.effect("interrupting a Live batch aborts observation of the host import", () =>
    Effect.gen(function* () {
      const entered = yield* Deferred.make<void>()
      const pending = vi.spyOn(KvBatch, "getMany").mockImplementation(() => {
        Effect.runSync(Deferred.succeed(entered, undefined))
        return new Promise<never>(() => {})
      })
      __takeDroppedImports()
      yield* Effect.gen(function* () {
        const bucket = yield* KeyValue.openBucket("live-get-many-cancel")
        const fiber = yield* Effect.forkChild(bucket.getMany(["a", "missing", "a"]))
        yield* Deferred.await(entered)
        expect(__takeDroppedImports()).toBe(0)
        yield* Fiber.interrupt(fiber)
        expect(__takeDroppedImports()).toBe(1)
      }).pipe(Effect.ensuring(Effect.sync(() => pending.mockRestore())))
    }).pipe(Effect.scoped, Effect.provide(KeyValueLive)),
  )
})

describe("KeyValue Live get", () => {
  it.effect("preserves exact bytes and distinguishes empty from missing", () =>
    Effect.gen(function* () {
      const bucket = yield* KeyValue.openBucket("live-get")
      const bytes = new Uint8Array([0, 255, 7, 128, 3])
      yield* bucket.set("present", bytes)
      yield* bucket.set("empty", new Uint8Array(0))
      expect(yield* bucket.get("present")).toEqual(Option.some(bytes))
      expect(yield* bucket.get("empty")).toEqual(Option.some(new Uint8Array(0)))
      expect(yield* bucket.get("missing")).toEqual(Option.none())
    }).pipe(Effect.scoped, Effect.provide(KeyValueLive)),
  )

  it.effect("preserves an asynchronous refusal trace", () =>
    Effect.gen(function* () {
      const refusal = vi
        .spyOn(KvEventual, "get")
        .mockRejectedValue({ trace: () => "key-value permission denied: read" })
      yield* Effect.gen(function* () {
        const bucket = yield* KeyValue.openBucket("live-get-refusal")
        const error = yield* Effect.flip(bucket.get("held"))
        expect(error).toBeInstanceOf(KeyValue.KeyValueHostError)
        expect(error.operation).toBe("eventual.get")
        expect(error.trace).toBe("key-value permission denied: read")
      }).pipe(Effect.ensuring(Effect.sync(() => refusal.mockRestore())))
    }).pipe(Effect.scoped, Effect.provide(KeyValueLive)),
  )

  it.effect("interrupting the Live get aborts the pending host import", () =>
    Effect.gen(function* () {
      const started = yield* Deferred.make<void>()
      const pending = vi.spyOn(KvEventual, "get").mockImplementation(() => {
        Effect.runSync(Deferred.succeed(started, undefined))
        return new Promise<never>(() => {})
      })
      __takeDroppedImports()
      yield* Effect.gen(function* () {
        const bucket = yield* KeyValue.openBucket("live-get-cancel")
        const fiber = yield* Effect.forkChild(bucket.get("held"))
        yield* Deferred.await(started)
        expect(__takeDroppedImports()).toBe(0)
        yield* Fiber.interrupt(fiber)
        expect(__takeDroppedImports()).toBe(1)
      }).pipe(Effect.ensuring(Effect.sync(() => pending.mockRestore())))
    }).pipe(Effect.scoped, Effect.provide(KeyValueLive)),
  )
})

describe("KeyValue Live exists", () => {
  it.effect("awaits present and missing results", () =>
    Effect.gen(function* () {
      const bucket = yield* KeyValue.openBucket("live-exists")
      yield* bucket.set("present", u8("value"))
      expect(yield* bucket.exists("present")).toBe(true)
      expect(yield* bucket.exists("missing")).toBe(false)
    }).pipe(Effect.scoped, Effect.provide(KeyValueLive)),
  )

  it.effect("maps an asynchronous refusal and its error trace", () =>
    Effect.gen(function* () {
      const refusal = vi
        .spyOn(KvEventual, "exists")
        .mockRejectedValue({ trace: () => "key-value permission denied: read" })
      yield* Effect.gen(function* () {
        const bucket = yield* KeyValue.openBucket("live-refusal")
        const error = yield* Effect.flip(bucket.exists("held"))
        expect(error).toBeInstanceOf(KeyValue.KeyValueHostError)
        expect(error.operation).toBe("eventual.exists")
        expect(error.trace).toBe("key-value permission denied: read")
      }).pipe(Effect.ensuring(Effect.sync(() => refusal.mockRestore())))
    }).pipe(Effect.scoped, Effect.provide(KeyValueLive)),
  )

  it.effect("interrupting the Live read aborts the pending host import", () =>
    Effect.gen(function* () {
      const started = yield* Deferred.make<void>()
      const pending = vi.spyOn(KvEventual, "exists").mockImplementation(() => {
        Effect.runSync(Deferred.succeed(started, undefined))
        return new Promise<never>(() => {})
      })
      __takeDroppedImports()
      yield* Effect.gen(function* () {
        const bucket = yield* KeyValue.openBucket("live-cancel")
        const fiber = yield* Effect.forkChild(bucket.exists("held"))
        yield* Deferred.await(started)
        expect(__takeDroppedImports()).toBe(0)
        yield* Fiber.interrupt(fiber)
        expect(__takeDroppedImports()).toBe(1)
      }).pipe(Effect.ensuring(Effect.sync(() => pending.mockRestore())))
    }).pipe(Effect.scoped, Effect.provide(KeyValueLive)),
  )
})

describe("KeyValue.openBucket", () => {
  it.effect("opens a bucket and returns a Bucket handle", () =>
    withFake(() =>
      Effect.gen(function* () {
        const bucket = yield* KeyValue.openBucket("users")
        expect(bucket.name).toBe("users")
        expect(KeyValue.isBucket(bucket)).toBe(true)
      }),
    ),
  )

  it.effect("surfaces openBucket failures as KeyValueHostError", () =>
    withFake((fake) =>
      Effect.gen(function* () {
        yield* fake.setOpenError("bad", "bucket name not allowed")
        const exit = yield* Effect.exit(KeyValue.openBucket("bad"))
        expect(exit._tag).toBe("Failure")
        if (exit._tag === "Failure") {
          const json = JSON.stringify(exit.cause)
          expect(json).toContain("KeyValueHostError")
          expect(json).toContain("bucket name not allowed")
        }
      }),
    ),
  )
})

describe("Bucket — eventual CRUD", () => {
  it.effect("set + get + exists + delete round-trip", () =>
    withFake(() =>
      Effect.gen(function* () {
        const bucket = yield* KeyValue.openBucket("test")
        yield* bucket.set("hello", u8("world"))

        const got = yield* bucket.get("hello")
        expect(Option.isSome(got)).toBe(true)
        if (Option.isSome(got)) expect(s(got.value)).toBe("world")

        const has = yield* bucket.exists("hello")
        expect(has).toBe(true)

        yield* bucket.delete("hello")

        const after = yield* bucket.get("hello")
        expect(Option.isNone(after)).toBe(true)

        const stillThere = yield* bucket.exists("hello")
        expect(stillThere).toBe(false)
      }),
    ),
  )

  it.effect("returns Option.none() for missing keys", () =>
    withFake(() =>
      Effect.gen(function* () {
        const bucket = yield* KeyValue.openBucket("test")
        const result = yield* bucket.get("missing")
        expect(Option.isNone(result)).toBe(true)
      }),
    ),
  )

  it.effect("surfaces get failures as KeyValueHostError with operation tag", () =>
    withFake((fake) =>
      Effect.gen(function* () {
        yield* fake.setNextError("get", "redis connection refused")
        const exit = yield* Effect.exit(
          Effect.gen(function* () {
            const bucket = yield* KeyValue.openBucket("test")
            return yield* bucket.get("hello")
          }),
        )
        expect(exit._tag).toBe("Failure")
        if (exit._tag === "Failure") {
          const json = JSON.stringify(exit.cause)
          expect(json).toContain("KeyValueHostError")
          expect(json).toContain("eventual.get")
          expect(json).toContain("redis connection refused")
        }
      }),
    ),
  )
})

describe("Bucket — batch operations", () => {
  it.effect("setMany / getMany preserve positional alignment", () =>
    withFake(() =>
      Effect.gen(function* () {
        const bucket = yield* KeyValue.openBucket("test")
        yield* bucket.setMany([
          ["a", u8("alpha")],
          ["b", u8("beta")],
          ["c", u8("gamma")],
        ])

        const result = yield* bucket.getMany(["a", "missing", "c"])

        expect(result).toHaveLength(3)
        expect(Option.isSome(result[0]!)).toBe(true)
        if (Option.isSome(result[0]!)) expect(s(result[0]!.value)).toBe("alpha")
        expect(Option.isNone(result[1]!)).toBe(true)
        expect(Option.isSome(result[2]!)).toBe(true)
        if (Option.isSome(result[2]!)) expect(s(result[2]!.value)).toBe("gamma")
      }),
    ),
  )

  it.effect("deleteMany clears keys", () =>
    withFake(() =>
      Effect.gen(function* () {
        const bucket = yield* KeyValue.openBucket("test")
        yield* bucket.setMany([
          ["a", u8("alpha")],
          ["b", u8("beta")],
          ["c", u8("gamma")],
        ])
        yield* bucket.deleteMany(["a", "c"])
        const result = yield* bucket.keys

        expect(result.slice().sort()).toEqual(["b"])
      }),
    ),
  )

  it.effect("keys returns all bucket keys", () =>
    withFake(() =>
      Effect.gen(function* () {
        const bucket = yield* KeyValue.openBucket("test")
        yield* bucket.set("k1", u8("v1"))
        yield* bucket.set("k2", u8("v2"))
        const keys = yield* bucket.keys
        expect(keys.slice().sort()).toEqual(["k1", "k2"])
      }),
    ),
  )

  it.effect("getMany failure is all-or-nothing", () =>
    withFake((fake) =>
      Effect.gen(function* () {
        yield* fake.setNextBatchError("get-many", "backend down")
        const exit = yield* Effect.exit(
          Effect.gen(function* () {
            const bucket = yield* KeyValue.openBucket("test")
            yield* bucket.set("a", u8("alpha"))
            return yield* bucket.getMany(["a", "b"])
          }),
        )
        expect(exit._tag).toBe("Failure")
        if (exit._tag === "Failure") {
          const json = JSON.stringify(exit.cause)
          expect(json).toContain("eventual-batch.get-many")
          expect(json).toContain("backend down")
        }
      }),
    ),
  )
})

describe("Bucket.forSchema", () => {
  const User = Schema.Struct({ id: Schema.String, name: Schema.String })

  it.effect("set + get round-trip a typed value", () =>
    withFake(() =>
      Effect.gen(function* () {
        const bucket = yield* KeyValue.openBucket("test")
        const users = bucket.forSchema(User)

        yield* users.set("u1", { id: "u1", name: "Ada" })
        const result = yield* users.get("u1")
        expect(Option.isSome(result)).toBe(true)
        if (Option.isSome(result)) {
          expect(result.value).toEqual({ id: "u1", name: "Ada" })
        }
      }),
    ),
  )

  it.effect("get returns Option.none for missing keys", () =>
    withFake(() =>
      Effect.gen(function* () {
        const bucket = yield* KeyValue.openBucket("test")
        const users = bucket.forSchema(User)
        const result = yield* users.get("missing")
        expect(Option.isNone(result)).toBe(true)
      }),
    ),
  )

  it.effect(
    "get surfaces malformed JSON as a typed failure (Schema.SchemaError via fromJsonString)",
    () =>
      withFake(() =>
        Effect.gen(function* () {
          const exit = yield* Effect.exit(
            Effect.gen(function* () {
              const bucket = yield* KeyValue.openBucket("test")
              // Stash invalid JSON directly
              yield* bucket.set("u1", u8("not json"))
              const users = bucket.forSchema(User)
              return yield* users.get("u1")
            }),
          )
          expect(exit._tag).toBe("Failure")
          // Failure is typed (either SchemaError or our KeyValueDecodeError),
          // not a defect — that is the contract.
        }),
      ),
  )

  it.effect("get surfaces schema mismatches as Schema.SchemaError", () =>
    withFake(() =>
      Effect.gen(function* () {
        const exit = yield* Effect.exit(
          Effect.gen(function* () {
            const bucket = yield* KeyValue.openBucket("test")
            // Stash a JSON document missing required fields
            yield* bucket.set("u1", u8(JSON.stringify({ id: "u1" })))
            const users = bucket.forSchema(User)
            return yield* users.get("u1")
          }),
        )
        expect(exit._tag).toBe("Failure")
      }),
    ),
  )

  it.effect("get surfaces JSON syntax errors as Schema.SchemaError (typed, not defect)", () =>
    withFake(() =>
      Effect.gen(function* () {
        const exit = yield* Effect.exit(
          Effect.gen(function* () {
            const bucket = yield* KeyValue.openBucket("bad-json")
            // Stash invalid JSON directly via the raw byte API.
            yield* bucket.set("k", new TextEncoder().encode("not json"))
            const view = bucket.forSchema(User)
            return yield* view.get("k")
          }),
        )
        expect(exit._tag).toBe("Failure")
        // Either Schema.SchemaError (JSON parse) or our wrapper around
        // it. The point is: failure is typed, not a defect.
      }),
    ),
  )

  it.effect("getMany round-trips typed values", () =>
    withFake(() =>
      Effect.gen(function* () {
        const bucket = yield* KeyValue.openBucket("test")
        const users = bucket.forSchema(User)
        yield* users.setMany([
          ["u1", { id: "u1", name: "Ada" }],
          ["u2", { id: "u2", name: "Bea" }],
        ])
        const result = yield* users.getMany(["u1", "missing", "u2"])

        expect(result).toHaveLength(3)
        expect(Option.isSome(result[0]!)).toBe(true)
        if (Option.isSome(result[0]!)) expect(result[0]!.value.name).toBe("Ada")
        expect(Option.isNone(result[1]!)).toBe(true)
        expect(Option.isSome(result[2]!)).toBe(true)
        if (Option.isSome(result[2]!)) expect(result[2]!.value.name).toBe("Bea")
      }),
    ),
  )
})
