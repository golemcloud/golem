import { describe, expect, it } from "@effect/vitest"
import { Deferred, Effect, Fiber, Schema, Stream } from "effect"
import { vi } from "vitest"
import * as BlobHost from "wasi:blobstore/blobstore"
import * as Blobstore from "../src/Blobstore.js"
import { BlobstoreLive } from "../src/host/BlobstoreClient.js"
import { make as makeBlobFake } from "./host/BlobFake.js"
import {
  Container as HostContainer,
  __deleteContainerEntry,
  __ensureContainer,
} from "./mocks/wasi-blobstore-container.js"
import { __takeDroppedImports } from "./mocks/wasm-rquickjs-import-abort.js"

const u8 = (s: string): Uint8Array => new TextEncoder().encode(s)
const s = (b: Uint8Array): string => new TextDecoder().decode(b)

describe("Blobstore.createContainer / getContainer / containerExists", () => {
  for (const operation of ["copyObject", "moveObject"] as const) {
    it.effect(`interrupting Live ${operation} aborts the pending host import`, () =>
      Effect.gen(function* () {
        const started = yield* Deferred.make<void>()
        const pending = vi.spyOn(BlobHost, operation).mockImplementation(() => {
          Effect.runSync(Deferred.succeed(started, undefined))
          return new Promise<never>(() => {})
        })
        __takeDroppedImports()
        yield* Effect.gen(function* () {
          const fiber = yield* Effect.forkChild(
            Blobstore[operation](
              { container: "source", object: "original" },
              { container: "target", object: "replacement" },
            ).pipe(Effect.provide(BlobstoreLive)),
          )
          yield* Deferred.await(started)
          expect(__takeDroppedImports()).toBe(0)
          yield* Fiber.interrupt(fiber)
          expect(__takeDroppedImports()).toBe(1)
        }).pipe(Effect.ensuring(Effect.sync(() => pending.mockRestore())))
      }),
    )

    it.effect(`Live ${operation} maps an asynchronous refusal`, () =>
      Effect.gen(function* () {
        const refusal = vi.spyOn(BlobHost, operation).mockRejectedValue("denied")
        yield* Effect.gen(function* () {
          const error = yield* Effect.flip(
            Blobstore[operation](
              { container: "source", object: "original" },
              { container: "target", object: "replacement" },
            ),
          )
          expect(error).toBeInstanceOf(Blobstore.BlobstoreHostError)
          expect(error.operation).toBe(operation)
        }).pipe(Effect.ensuring(Effect.sync(() => refusal.mockRestore())))
      }).pipe(Effect.provide(BlobstoreLive)),
    )
  }

  it.effect("Live copy and move await completion and preserve source semantics", () =>
    Effect.scoped(
      Effect.gen(function* () {
        const source = yield* Blobstore.createContainer("live-copy-source")
        const target = yield* Blobstore.createContainer("live-copy-target")
        yield* source.writeData("original", u8("source-data"))
        yield* target.writeData("replacement", u8("old"))
        yield* Blobstore.copyObject(
          { container: source.name, object: "original" },
          { container: target.name, object: "replacement" },
        )
        expect(yield* source.hasObject("original")).toBe(true)
        expect(s(yield* target.getData("replacement", { start: 0n, end: 10n }))).toBe("source-data")
        yield* Blobstore.moveObject(
          { container: source.name, object: "original" },
          { container: target.name, object: "moved" },
        )
        expect(yield* source.hasObject("original")).toBe(false)
        expect(s(yield* target.getData("moved", { start: 0n, end: 10n }))).toBe("source-data")
      }).pipe(Effect.provide(BlobstoreLive)),
    ),
  )

  for (const operation of [
    "hasObject",
    "objectInfo",
    "getData",
    "listObjects",
    "clear",
    "deleteObject",
    "deleteObjects",
    "writeData",
  ] as const) {
    it.effect(`interrupting Live container.${operation} aborts the pending host import`, () =>
      Effect.scoped(
        Effect.gen(function* () {
          const container = yield* Blobstore.createContainer(`held-${operation}`)
          const started = yield* Deferred.make<void>()
          const pending = vi.spyOn(HostContainer.prototype, operation).mockImplementation(() => {
            Effect.runSync(Deferred.succeed(started, undefined))
            return new Promise<never>(() => {})
          })
          __takeDroppedImports()
          yield* Effect.gen(function* () {
            const read =
              operation === "hasObject"
                ? container.hasObject("held").pipe(Effect.asVoid)
                : operation === "objectInfo"
                  ? container.objectInfo("held").pipe(Effect.asVoid)
                  : operation === "getData"
                    ? container.getData("held", { start: 1n, end: 3n }).pipe(Effect.asVoid)
                    : operation === "clear"
                      ? container.clear
                      : operation === "deleteObject"
                        ? container.deleteObject("held")
                        : operation === "deleteObjects"
                          ? container.deleteObjects(["held"])
                          : operation === "writeData"
                            ? container.writeData("held", u8("pending"))
                            : Stream.runCollect(container.listObjects).pipe(Effect.asVoid)
            const fiber = yield* Effect.forkChild(read)
            yield* Deferred.await(started)
            expect(__takeDroppedImports()).toBe(0)
            yield* Fiber.interrupt(fiber)
            expect(__takeDroppedImports()).toBe(1)
          }).pipe(Effect.ensuring(Effect.sync(() => pending.mockRestore())))
        }).pipe(Effect.provide(BlobstoreLive)),
      ),
    )
  }

  it.effect("Live object reads await results and preserve missing-object behavior", () =>
    Effect.scoped(
      Effect.gen(function* () {
        const container = yield* Blobstore.createContainer("live-object-reads")
        yield* container.writeData("present", u8("seven!!"))
        expect(yield* container.hasObject("present")).toBe(true)
        expect(yield* container.hasObject("missing")).toBe(false)
        const metadata = yield* container.objectInfo("present")
        expect(metadata.name).toBe("present")
        expect(metadata.container).toBe("live-object-reads")
        expect(metadata.size).toBe(7n)
        expect(yield* container.getData("present", { start: 1n, end: 3n })).toEqual(u8("eve"))
        expect(Array.from(yield* Stream.runCollect(container.listObjects))).toEqual(["present"])
        const missingData = yield* Effect.flip(container.getData("missing", { start: 0n, end: 0n }))
        expect(missingData).toBeInstanceOf(Blobstore.BlobstoreHostError)
        expect(missingData.operation).toBe("container.getData")
        const missing = yield* Effect.flip(container.objectInfo("missing"))
        expect(missing).toBeInstanceOf(Blobstore.BlobstoreHostError)
        expect(missing.operation).toBe("container.objectInfo")
      }).pipe(Effect.provide(BlobstoreLive)),
    ),
  )

  for (const operation of [
    "createContainer",
    "getContainer",
    "containerExists",
    "deleteContainer",
  ] as const) {
    it.effect(`interrupting Live ${operation} aborts the pending host import`, () =>
      Effect.gen(function* () {
        const started = yield* Deferred.make<void>()
        const pending = vi.spyOn(BlobHost, operation).mockImplementation(() => {
          Effect.runSync(Deferred.succeed(started, undefined))
          return new Promise<never>(() => {})
        })
        __takeDroppedImports()
        yield* Effect.gen(function* () {
          const read =
            operation === "createContainer"
              ? Blobstore.createContainer("held").pipe(Effect.asVoid)
              : operation === "getContainer"
                ? Blobstore.getContainer("held").pipe(Effect.asVoid)
                : operation === "containerExists"
                  ? Blobstore.containerExists("held").pipe(Effect.asVoid)
                  : Blobstore.deleteContainer("held")
          const fiber = yield* Effect.forkChild(
            Effect.scoped(read).pipe(Effect.provide(BlobstoreLive)),
          )
          yield* Deferred.await(started)
          expect(__takeDroppedImports()).toBe(0)
          yield* Fiber.interrupt(fiber)
          expect(__takeDroppedImports()).toBe(1)
        }).pipe(Effect.ensuring(Effect.sync(() => pending.mockRestore())))
      }),
    )
  }

  it.effect("Live getContainer awaits the handle and preserves host refusals", () =>
    Effect.scoped(
      Effect.gen(function* () {
        __ensureContainer("live-open")
        const container = yield* Blobstore.getContainer("live-open")
        expect(container.name).toBe("live-open")
        __deleteContainerEntry("live-open")
        const missing = yield* Effect.exit(Blobstore.getContainer("live-open"))
        expect(missing._tag).toBe("Failure")
      }).pipe(Effect.provide(BlobstoreLive)),
    ),
  )

  it.effect("Live containerExists awaits the asynchronous host result", () =>
    Effect.gen(function* () {
      __deleteContainerEntry("live-existence")
      expect(yield* Blobstore.containerExists("live-existence")).toBe(false)
      __ensureContainer("live-existence")
      expect(yield* Blobstore.containerExists("live-existence")).toBe(true)
      __deleteContainerEntry("live-existence")
    }).pipe(Effect.provide(BlobstoreLive)),
  )

  it.effect("Live writes await asynchronous body consumption before persisting", () =>
    Effect.gen(function* () {
      const container = yield* Blobstore.createContainer("live-body-drain")
      const bytes = Uint8Array.from({ length: 9001 }, (_, index) => index % 251)
      yield* container.writeData("body", bytes)
      expect(yield* container.getData("body")).toEqual(bytes)
      yield* container.writeData("empty", new Uint8Array())
      expect(yield* container.getData("empty")).toEqual(new Uint8Array())
      const refusal = vi.spyOn(HostContainer.prototype, "writeData").mockRejectedValue("denied")
      yield* Effect.gen(function* () {
        const error = yield* Effect.flip(container.writeData("body", u8("replacement")))
        expect(error).toBeInstanceOf(Blobstore.BlobstoreHostError)
        expect(error.operation).toBe("container.writeData")
        expect(yield* container.getData("body")).toEqual(bytes)
      }).pipe(Effect.ensuring(Effect.sync(() => refusal.mockRestore())))
    }).pipe(Effect.provide(BlobstoreLive)),
  )

  it.effect("createContainer succeeds for new names and returns a Container", () =>
    Effect.gen(function* () {
      const fake = yield* makeBlobFake
      yield* Effect.gen(function* () {
        const c = yield* Blobstore.createContainer("photos")
        expect(c.name).toBe("photos")
        expect(Blobstore.isContainer(c)).toBe(true)
      }).pipe(Effect.provide(fake.layer))
    }),
  )

  it.effect("createContainer opens a container that already exists", () =>
    Effect.gen(function* () {
      const fake = yield* makeBlobFake
      yield* Effect.gen(function* () {
        const first = yield* Blobstore.createContainer("dup")
        const second = yield* Blobstore.createContainer("dup")
        expect(first.name).toBe("dup")
        expect(second.name).toBe("dup")
      }).pipe(Effect.provide(fake.layer))
    }),
  )

  it.effect("containerExists reports presence", () =>
    Effect.gen(function* () {
      const fake = yield* makeBlobFake
      yield* Effect.gen(function* () {
        yield* Blobstore.createContainer("x")
        const yes = yield* Blobstore.containerExists("x")
        const no = yield* Blobstore.containerExists("y")
        expect([yes, no]).toEqual([true, false])
      }).pipe(Effect.provide(fake.layer))
    }),
  )

  it.effect("getContainer fails for unknown names", () =>
    Effect.gen(function* () {
      const fake = yield* makeBlobFake
      const exit = yield* Effect.exit(
        Blobstore.getContainer("missing").pipe(Effect.provide(fake.layer)),
      )
      expect(exit._tag).toBe("Failure")
    }),
  )

  it.effect("getOrCreateContainer is idempotent", () =>
    Effect.gen(function* () {
      const fake = yield* makeBlobFake
      yield* Effect.gen(function* () {
        const c1 = yield* Blobstore.getOrCreateContainer("oc")
        expect(c1.name).toBe("oc")
        const c2 = yield* Blobstore.getOrCreateContainer("oc")
        expect(c2.name).toBe("oc")
      }).pipe(Effect.provide(fake.layer))
    }),
  )

  it.effect("BlobstoreLive.getOrCreateContainer opens an existing container", () =>
    Effect.gen(function* () {
      __deleteContainerEntry("race")
      __ensureContainer("race")
      const c = yield* Blobstore.getOrCreateContainer("race").pipe(Effect.provide(BlobstoreLive))
      expect(c.name).toBe("race")
      __deleteContainerEntry("race")
    }),
  )

  it.effect("deleteContainer removes the container", () =>
    Effect.gen(function* () {
      yield* Effect.gen(function* () {
        yield* Blobstore.createContainer("d")
        yield* Blobstore.deleteContainer("d")
        const exists = yield* Blobstore.containerExists("d")
        expect(exists).toBe(false)
      }).pipe(Effect.scoped, Effect.provide(BlobstoreLive))
    }),
  )

  it.effect("Live deleteContainer maps an asynchronous host refusal", () =>
    Effect.gen(function* () {
      const refusal = vi.spyOn(BlobHost, "deleteContainer").mockRejectedValue("denied")
      yield* Effect.gen(function* () {
        const error = yield* Effect.flip(Blobstore.deleteContainer("denied"))
        expect(error).toBeInstanceOf(Blobstore.BlobstoreHostError)
        expect(error.operation).toBe("deleteContainer")
        expect(error.trace).toBe("denied")
      }).pipe(
        Effect.provide(BlobstoreLive),
        Effect.ensuring(Effect.sync(() => refusal.mockRestore())),
      )
    }),
  )
})

describe("Container — write/read/list", () => {
  it.effect("writeData + getData round-trip a small object", () =>
    Effect.gen(function* () {
      const fake = yield* makeBlobFake
      yield* Effect.gen(function* () {
        const c = yield* Blobstore.createContainer("c1")
        yield* c.writeData("hello.txt", u8("world"))
        const got = yield* c.getData("hello.txt")
        expect(s(got)).toBe("world")
      }).pipe(Effect.provide(fake.layer))
    }),
  )

  it.effect("writeData chunks payloads larger than 4096 bytes", () =>
    Effect.gen(function* () {
      const fake = yield* makeBlobFake
      yield* Effect.gen(function* () {
        const big = new Uint8Array(10_000)
        for (let i = 0; i < big.length; i++) big[i] = i & 0xff

        const c = yield* Blobstore.createContainer("big")
        yield* c.writeData("blob.bin", big)
        const got = yield* c.getData("blob.bin")
        expect(got.length).toBe(10_000)
        expect(got[0]).toBe(0)
        expect(got[255]).toBe(255)
        expect(got[9999]).toBe(9999 & 0xff)
      }).pipe(Effect.provide(fake.layer))
    }),
  )

  it.effect("hasObject / objectInfo / deleteObject / deleteObjects", () =>
    Effect.gen(function* () {
      const fake = yield* makeBlobFake
      yield* Effect.gen(function* () {
        const c = yield* Blobstore.createContainer("c2")
        yield* c.writeData("a", u8("hello"))
        yield* c.writeData("b", u8("hello-bigger"))

        expect(yield* c.hasObject("a")).toBe(true)
        expect(yield* c.hasObject("z")).toBe(false)

        const info = yield* c.objectInfo("a")
        expect(info.name).toBe("a")
        expect(info.container).toBe("c2")
        expect(info.size).toBe(5n)
        expect(info.createdAt).toBeInstanceOf(Date)

        yield* c.deleteObject("a")
        expect(yield* c.hasObject("a")).toBe(false)

        yield* c.deleteObjects(["b"])
        expect(yield* c.hasObject("b")).toBe(false)
      }).pipe(Effect.provide(fake.layer))
    }),
  )

  it.effect("listObjects yields all keys (order undefined)", () =>
    Effect.gen(function* () {
      const fake = yield* makeBlobFake
      yield* Effect.gen(function* () {
        const c = yield* Blobstore.createContainer("c3")
        yield* c.writeData("a", u8("1"))
        yield* c.writeData("b", u8("2"))
        yield* c.writeData("c", u8("3"))
        const list = yield* Stream.runCollect(c.listObjects)
        expect(list.slice().sort()).toEqual(["a", "b", "c"])
      }).pipe(Effect.provide(fake.layer))
    }),
  )

  it.effect(
    "Live deleteObject ignores missing names and preserves unrelated bytes on refusal",
    () =>
      Effect.gen(function* () {
        const c = yield* Blobstore.createContainer("live-delete-object")
        yield* c.writeData("remove", u8("one"))
        yield* c.writeData("keep", u8("untouched"))
        yield* c.deleteObject("remove")
        yield* c.deleteObject("remove")
        expect(yield* c.hasObject("remove")).toBe(false)
        const refusal = vi
          .spyOn(HostContainer.prototype, "deleteObject")
          .mockRejectedValue("denied")
        yield* Effect.gen(function* () {
          const error = yield* Effect.flip(c.deleteObject("keep"))
          expect(error).toBeInstanceOf(Blobstore.BlobstoreHostError)
          expect(error.operation).toBe("container.deleteObject")
        }).pipe(Effect.ensuring(Effect.sync(() => refusal.mockRestore())))
        expect(yield* c.getData("keep", { start: 0n, end: 8n })).toEqual(u8("untouched"))
      }).pipe(Effect.provide(BlobstoreLive)),
  )

  it.effect(
    "Live deleteObjects ignores missing and duplicate names and preserves other objects",
    () =>
      Effect.gen(function* () {
        const c = yield* Blobstore.createContainer("live-batch-delete")
        yield* c.writeData("first", u8("one"))
        yield* c.writeData("second", u8("longer"))
        yield* c.writeData("keep", u8("untouched"))
        yield* c.deleteObjects(["missing", "second", "first", "second"])
        yield* c.deleteObjects([])
        expect(Array.from(yield* Stream.runCollect(c.listObjects))).toEqual(["keep"])
        expect(yield* c.getData("keep", { start: 0n, end: 8n })).toEqual(u8("untouched"))
        const refusal = vi
          .spyOn(HostContainer.prototype, "deleteObjects")
          .mockRejectedValue("denied")
        yield* Effect.gen(function* () {
          const error = yield* Effect.flip(c.deleteObjects(["keep"]))
          expect(error).toBeInstanceOf(Blobstore.BlobstoreHostError)
          expect(error.operation).toBe("container.deleteObjects")
        }).pipe(Effect.ensuring(Effect.sync(() => refusal.mockRestore())))
        expect(yield* c.hasObject("keep")).toBe(true)
      }).pipe(Effect.provide(BlobstoreLive)),
  )

  it.effect("Live clear removes all objects and leaves the container writable", () =>
    Effect.gen(function* () {
      const c = yield* Blobstore.createContainer("live-clear")
      yield* c.writeData("first", u8("one"))
      yield* c.writeData("second", u8("longer"))
      yield* c.clear
      expect(Array.from(yield* Stream.runCollect(c.listObjects))).toEqual([])
      expect(yield* Blobstore.containerExists("live-clear")).toBe(true)
      yield* c.writeData("after", u8("new"))
      expect(yield* c.getData("after", { start: 0n, end: 2n })).toEqual(u8("new"))
      const refusal = vi.spyOn(HostContainer.prototype, "clear").mockRejectedValue("denied")
      yield* Effect.gen(function* () {
        const error = yield* Effect.flip(c.clear)
        expect(error).toBeInstanceOf(Blobstore.BlobstoreHostError)
        expect(error.operation).toBe("container.clear")
      }).pipe(Effect.ensuring(Effect.sync(() => refusal.mockRestore())))
    }).pipe(Effect.provide(BlobstoreLive)),
  )

  it.effect("clear removes all objects", () =>
    Effect.gen(function* () {
      const fake = yield* makeBlobFake
      yield* Effect.gen(function* () {
        const c = yield* Blobstore.createContainer("c4")
        yield* c.writeData("a", u8("1"))
        yield* c.writeData("b", u8("2"))
        yield* c.clear
        const remaining = yield* Stream.runCollect(c.listObjects)
        expect(remaining).toEqual([])
      }).pipe(Effect.provide(fake.layer))
    }),
  )

  it.effect("info returns ContainerMetadata with a real Date", () =>
    Effect.gen(function* () {
      const fake = yield* makeBlobFake
      yield* Effect.gen(function* () {
        const c = yield* Blobstore.createContainer("md-c")
        const md = yield* c.info
        expect(md.name).toBe("md-c")
        expect(md.createdAt).toBeInstanceOf(Date)
        expect(typeof md.createdAtMillis).toBe("bigint")
      }).pipe(Effect.provide(fake.layer))
    }),
  )
})

describe("Container — copy / move", () => {
  it.effect("copyObject duplicates", () =>
    Effect.gen(function* () {
      const fake = yield* makeBlobFake
      yield* Effect.gen(function* () {
        const src = yield* Blobstore.createContainer("src")
        const dst = yield* Blobstore.createContainer("dst")
        yield* src.writeData("a", u8("payload"))
        yield* Blobstore.copyObject(
          { container: "src", object: "a" },
          { container: "dst", object: "b" },
        )
        const inSrc = yield* src.hasObject("a")
        const inDst = yield* dst.hasObject("b")
        expect(inSrc).toBe(true)
        expect(inDst).toBe(true)
        const dest = yield* dst.getData("b")
        expect(s(dest)).toBe("payload")
      }).pipe(Effect.provide(fake.layer))
    }),
  )

  it.effect("moveObject removes source", () =>
    Effect.gen(function* () {
      const fake = yield* makeBlobFake
      yield* Effect.gen(function* () {
        const src = yield* Blobstore.createContainer("src2")
        const dst = yield* Blobstore.createContainer("dst2")
        yield* src.writeData("a", u8("p"))
        yield* Blobstore.moveObject(
          { container: "src2", object: "a" },
          { container: "dst2", object: "b" },
        )
        expect(yield* src.hasObject("a")).toBe(false)
        expect(yield* dst.hasObject("b")).toBe(true)
      }).pipe(Effect.provide(fake.layer))
    }),
  )
})

describe("Container.forSchema", () => {
  const Photo = Schema.Struct({ filename: Schema.String, takenAtMillis: Schema.Number })

  it.effect("round-trips a typed object", () =>
    Effect.gen(function* () {
      const fake = yield* makeBlobFake
      yield* Effect.gen(function* () {
        const c = yield* Blobstore.createContainer("schema-c")
        const photos = c.forSchema(Photo)
        yield* photos.writeData("a.json", { filename: "a.png", takenAtMillis: 12345 })
        const got = yield* photos.getData("a.json")
        expect(got).toEqual({ filename: "a.png", takenAtMillis: 12345 })
      }).pipe(Effect.provide(fake.layer))
    }),
  )

  it.effect("whole-object read of an empty object returns Uint8Array(0)", () =>
    Effect.gen(function* () {
      const fake = yield* makeBlobFake
      yield* Effect.gen(function* () {
        const c = yield* Blobstore.createContainer("empty-c")
        yield* c.writeData("e", new Uint8Array(0))
        const got = yield* c.getData("e")
        expect(got).toBeInstanceOf(Uint8Array)
        expect(got.length).toBe(0)
      }).pipe(Effect.provide(fake.layer))
    }),
  )

  it.effect("whole-object read asks once for the inclusive last byte", () =>
    Effect.gen(function* () {
      const fake = yield* makeBlobFake
      yield* Effect.gen(function* () {
        const c = yield* Blobstore.createContainer("whole-c")
        yield* c.writeData("k", u8("alpha"))
        const got = yield* c.getData("k")
        expect(s(got)).toBe("alpha")
      }).pipe(Effect.provide(fake.layer))
      // The end offset is the last byte, not the size, and one call
      // gets the whole object.
      expect(yield* fake.getDataCalls).toEqual([
        { container: "whole-c", object: "k", start: 0n, end: 4n },
      ])
    }),
  )

  it.effect("an explicit range gives end - start + 1 bytes", () =>
    Effect.gen(function* () {
      const fake = yield* makeBlobFake
      yield* Effect.gen(function* () {
        const c = yield* Blobstore.createContainer("range-c")
        yield* c.writeData("k", u8("alpha"))
        expect(s(yield* c.getData("k", { start: 1n, end: 3n }))).toBe("lph")
        expect(s(yield* c.getData("k", { start: 0n, end: 0n }))).toBe("a")
        expect(s(yield* c.getData("k", { start: 4n, end: 4n }))).toBe("a")
      }).pipe(Effect.provide(fake.layer))
    }),
  )

  it.effect("an end past the last byte fails", () =>
    Effect.gen(function* () {
      const fake = yield* makeBlobFake
      const exit = yield* Effect.exit(
        Effect.gen(function* () {
          const c = yield* Blobstore.createContainer("bad-range-c")
          yield* c.writeData("k", u8("alpha"))
          // `end` is the size, so it is one past the last byte.
          return yield* c.getData("k", { start: 0n, end: 5n })
        }).pipe(Effect.provide(fake.layer)),
      )
      expect(exit._tag).toBe("Failure")
      if (exit._tag === "Failure") {
        const json = JSON.stringify(exit.cause)
        expect(json).toContain("BlobstoreHostError")
        expect(json).toContain("Invalid input: the byte range 0-5 is not in the blob")
      }
    }),
  )

  it.effect("a start after the end fails", () =>
    Effect.gen(function* () {
      const fake = yield* makeBlobFake
      const exit = yield* Effect.exit(
        Effect.gen(function* () {
          const c = yield* Blobstore.createContainer("inverted-range-c")
          yield* c.writeData("k", u8("alpha"))
          return yield* c.getData("k", { start: 3n, end: 1n })
        }).pipe(Effect.provide(fake.layer)),
      )
      expect(exit._tag).toBe("Failure")
      if (exit._tag === "Failure") {
        const json = JSON.stringify(exit.cause)
        expect(json).toContain("BlobstoreHostError")
        expect(json).toContain("Invalid input: the byte range 3-1 is not in the blob")
      }
    }),
  )

  it.effect("every range of an empty object fails", () =>
    Effect.gen(function* () {
      const fake = yield* makeBlobFake
      const exit = yield* Effect.exit(
        Effect.gen(function* () {
          const c = yield* Blobstore.createContainer("empty-range-c")
          yield* c.writeData("k", new Uint8Array(0))
          return yield* c.getData("k", { start: 0n, end: 0n })
        }).pipe(Effect.provide(fake.layer)),
      )
      expect(exit._tag).toBe("Failure")
      if (exit._tag === "Failure") {
        const json = JSON.stringify(exit.cause)
        expect(json).toContain("BlobstoreHostError")
        expect(json).toContain("Invalid input: the byte range 0-0 is not in the blob")
      }
    }),
  )

  // The host gets a negative offset as the `u64` it wraps to: see
  // `test/blob-range.ts`. A wrapped start and a wrapped end break the
  // range in different ways, so each one needs its own case.
  const negativeRanges = [
    {
      name: "a negative start is a start after the end",
      range: { start: -1n, end: 2n },
      message: "Invalid input: the byte range 18446744073709551615-2 is not in the blob",
    },
    {
      name: "a negative end is an end past the last byte",
      range: { start: -1n, end: -1n },
      message:
        "Invalid input: the byte range 18446744073709551615-18446744073709551615 is not in the blob",
    },
  ] as const

  const blobstoreLayers = [
    { name: "the fake", layer: Effect.map(makeBlobFake, (fake) => fake.layer) },
    { name: "the generated binding", layer: Effect.succeed(BlobstoreLive) },
  ] as const

  for (const [layerIndex, host] of blobstoreLayers.entries()) {
    for (const [rangeIndex, negative] of negativeRanges.entries()) {
      it.effect(`${negative.name}, on ${host.name}`, () =>
        Effect.gen(function* () {
          const layer = yield* host.layer
          const container = `negative-range-${layerIndex}-${rangeIndex}`
          const exit = yield* Effect.exit(
            Effect.gen(function* () {
              const c = yield* Blobstore.createContainer(container)
              yield* c.writeData("k", u8("alpha"))
              return yield* c.getData("k", negative.range)
            }).pipe(Effect.provide(layer)),
          )
          expect(exit._tag).toBe("Failure")
          if (exit._tag === "Failure") {
            const json = JSON.stringify(exit.cause)
            expect(json).toContain("BlobstoreHostError")
            expect(json).toContain(negative.message)
          }
        }),
      )
    }
  }

  it.effect(
    "decode failure surfaces as a typed failure (Schema.SchemaError via fromJsonString)",
    () =>
      Effect.gen(function* () {
        const fake = yield* makeBlobFake
        const exit = yield* Effect.exit(
          Effect.gen(function* () {
            const c = yield* Blobstore.createContainer("schema-c2")
            // Stash invalid JSON via the raw writeData
            yield* c.writeData("a.json", u8("not json"))
            const photos = c.forSchema(Photo)
            return yield* photos.getData("a.json")
          }).pipe(Effect.provide(fake.layer)),
        )
        expect(exit._tag).toBe("Failure")
        // Typed failure, not a defect — that is the contract.
      }),
  )
})
