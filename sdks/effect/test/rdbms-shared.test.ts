import { expect, it } from "@effect/vitest"
import { Effect, Semaphore } from "effect"
import { acquireResultStream, sqlErrorFor } from "../src/internal/rdbmsShared.js"

it.effect("drops the result stream before releasing the connection permit", () =>
  Effect.gen(function* () {
    const lock = yield* Semaphore.make(1)
    const permitAvailableAtDrop: boolean[] = []
    const stream = {
      [Symbol.dispose]() {
        permitAvailableAtDrop.push(Effect.runSync(lock.takeIfAvailable(1)))
      },
    }

    yield* Effect.scoped(
      acquireResultStream(
        lock,
        () => Promise.resolve(stream),
        (cause) => sqlErrorFor()(cause, "Failed to open result stream", "executeStream"),
      ),
    )

    expect(permitAvailableAtDrop).toEqual([false])
    expect(yield* lock.takeIfAvailable(1)).toBe(true)
  }),
)
