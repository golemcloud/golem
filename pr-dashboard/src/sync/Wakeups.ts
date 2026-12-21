import { Context, Effect, Layer, Queue, Ref } from "effect"

// Asks the sync loop for an early pass, such as after a webhook. Linear is reread on the next pass
// when a Linear webhook asked for it.
export class Wakeups extends Context.Service<Wakeups, {
  readonly queue: Queue.Queue<void>
  readonly linearDue: Ref.Ref<boolean>
  // PRs to refetch on the next pass even when GitHub's updatedAt has not changed, such as after a
  // check run finished.
  readonly stalePrs: Ref.Ref<ReadonlySet<string>>
  readonly wakeLinear: Effect.Effect<void>
  wakeGitHub(prKeys: ReadonlyArray<string>): Effect.Effect<void>
}>()("pr-dashboard/sync/Wakeups") {
  static readonly layer = Layer.effect(
    Wakeups,
    Effect.gen(function*() {
      const queue = yield* Queue.sliding<void>(1)
      const linearDue = yield* Ref.make(false)
      const stalePrs = yield* Ref.make<ReadonlySet<string>>(new Set())
      const wake = Queue.offer(queue, undefined).pipe(Effect.asVoid)
      return Wakeups.of({
        queue,
        linearDue,
        stalePrs,
        wakeLinear: Effect.andThen(Ref.set(linearDue, true), wake),
        wakeGitHub: (prKeys) =>
          Effect.andThen(Ref.update(stalePrs, (keys) => new Set([...keys, ...prKeys])), wake)
      })
    })
  )
}
