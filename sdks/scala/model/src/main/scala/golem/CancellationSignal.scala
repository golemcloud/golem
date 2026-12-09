package golem

import scala.concurrent.{ExecutionContext, Future, Promise}

/**
 * A cooperative cancellation request. Ignoring it does not stop an operation.
 */
trait CancellationSignal {
  def aborted: Boolean

  /** The stable cancellation reason, or null before cancellation. */
  def reason: Throwable

  final def throwIfAborted(): Unit = if (aborted) throw reason

  /**
   * Registers a listener, delivering immediately if aborted. Returns an
   * idempotent removal.
   */
  def onAbort(listener: () => Unit): () => Unit

  /**
   * Rejects with the cancellation reason if cancellation wins. The operation
   * itself continues unless it separately supports cancellation. An already
   * completed operation retains its result.
   */
  final def race[A](operation: Future[A])(implicit ec: ExecutionContext): Future[A] =
    operation.value match {
      case Some(_) => operation
      case None    =>
        val result = Promise[A]()
        val remove = onAbort { () => result.tryFailure(reason); () }
        operation.onComplete { outcome =>
          result.tryComplete(outcome)
          remove()
        }
        result.future.onComplete(_ => remove())
        result.future
    }
}

object CancellationSignal {

  /** Synthetic contexts have no host cancellation request. */
  val never: CancellationSignal = new CancellationSignal {
    def aborted: Boolean                          = false
    def reason: Throwable                         = null
    def onAbort(listener: () => Unit): () => Unit = () => ()
  }
}
