package golem.concurrent

import scala.concurrent.{ExecutionContext, Future, Promise}
import scala.util.Try

/**
 * Serializes critical sections, retaining exclusive access across Future
 * boundaries. A section releases the mutex on success, failed Future or
 * synchronous exception. The mutex is not reentrant. Pass a body that starts
 * its work only when evaluated.
 */
final class Mutex {
  private var tail: Future[Unit] = Future.unit

  def withLock[A](body: => Future[A])(implicit ec: ExecutionContext): Future[A] = {
    val scoped   = GolemExecutionContext.wrap(ec)
    val previous = tail
    val released = Promise[Unit]()
    tail = released.future
    previous.flatMap { _ =>
      val result = Try(body).fold(Future.failed, identity)
      result.transform { outcome =>
        released.success(())
        outcome
      }(scoped)
    }(scoped)
  }
}
