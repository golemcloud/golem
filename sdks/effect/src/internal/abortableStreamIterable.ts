import { Cause, Context, Effect, Exit, Pull, Scope, Stream } from "effect"
import { InvocationContext } from "../InvocationContext.js"
import { interruptOnCancellation } from "./invocationContext.js"

/** An iterator whose close interrupts and joins an in-flight Effect pull before scope release. */
export class AbortableStreamIterable<A, E, R> implements AsyncIterableIterator<A> {
  private readonly scope = Scope.makeUnsafe()
  private readonly runPromise: ReturnType<typeof Effect.runPromiseWith<R>>
  private readonly invocationSignal: AbortSignal | undefined
  private pull: Effect.Effect<ReadonlyArray<A>, unknown, R> | undefined
  private current: Iterator<A> | undefined
  private pending: AbortController | undefined
  private execution: Promise<unknown> | undefined
  private closePromise: Promise<void> | undefined

  constructor(
    private readonly stream: Stream.Stream<A, E, R>,
    context: Context.Context<R>,
    private readonly dispose?: (exit: Exit.Exit<unknown, unknown>) => Promise<void>,
  ) {
    this.runPromise = Effect.runPromiseWith(context)
    this.invocationSignal = Context.getOrUndefined(context, InvocationContext)?.signal
  }

  [Symbol.asyncIterator](): AsyncIterableIterator<A> {
    return this
  }

  async next(): Promise<IteratorResult<A>> {
    if (this.closePromise) return { done: true, value: undefined }
    if (this.invocationSignal?.aborted) {
      const error = new Error("Stream production cancelled")
      await this.close(Exit.die(error))
      throw error
    }
    const buffered = this.current?.next()
    if (buffered && !buffered.done) return buffered
    this.current = undefined
    const controller = new AbortController()
    this.pending = controller
    try {
      if (!this.pull) {
        const acquisition = this.runPromise(
          interruptOnCancellation(
            Stream.toPull(this.stream).pipe(Scope.provide(this.scope)),
            this.invocationSignal,
            new Error("Stream production cancelled"),
          ),
          { signal: controller.signal },
        )
        this.execution = acquisition
        this.pull = await acquisition
        if (this.closePromise) return { done: true, value: undefined }
      }
      const pulling = this.runPromise(
        Effect.exit(
          interruptOnCancellation(
            Pull.catchDone(this.pull, () => Effect.succeed<ReadonlyArray<A>>([])),
            this.invocationSignal,
            new Error("Stream production cancelled"),
          ),
        ),
        { signal: controller.signal },
      )
      this.execution = pulling
      const exit = await pulling
      if (Exit.isFailure(exit)) {
        if (this.pending === controller) this.pending = undefined
        await this.close(exit)
        throw Cause.squash(exit.cause)
      }
      const chunk = exit.value
      if (this.pending === controller) this.pending = undefined
      if (chunk.length === 0) {
        await this.close(Exit.void)
        return { done: true, value: undefined }
      }
      this.current = chunk[Symbol.iterator]()
      return this.current.next()
    } catch (error) {
      if (this.pending === controller) this.pending = undefined
      if (controller.signal.aborted) {
        await this.close()
        return { done: true, value: undefined }
      }
      await this.close(Exit.die(error))
      throw error
    } finally {
      if (this.pending === controller) this.pending = undefined
    }
  }

  return(): Promise<IteratorResult<A>> {
    return this.close().then(() => ({ done: true, value: undefined }))
  }

  close(exit: Exit.Exit<unknown, unknown> = Exit.interrupt()): Promise<void> {
    if (!this.closePromise) {
      this.pending?.abort()
      this.closePromise = (async () => {
        await this.execution?.catch(() => undefined)
        try {
          await this.runPromise(Scope.close(this.scope, exit))
        } finally {
          await this.dispose?.(exit)
        }
      })()
    }
    return this.closePromise
  }
}
