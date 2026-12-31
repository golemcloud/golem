package golem.concurrent

import zio.ZIO
import zio.test._

import scala.concurrent.{ExecutionContext, Future, Promise}

object MutexSpec extends ZIOSpecDefault {
  private implicit val ec: ExecutionContext = GolemExecutionContext.global

  def spec = suite("MutexSpec")(
    test("holds across waits and admits queued sections in arrival order") {
      ZIO.fromFuture { _ =>
        val mutex   = new Mutex
        val entered = Promise[Unit]()
        val release = Promise[Unit]()
        var events  = List.empty[String]
        val first   = mutex.withLock {
          events :+= "first entered"
          entered.success(())
          release.future.map(_ => events :+= "first left")
        }
        entered.future.flatMap { _ =>
          val second = mutex.withLock {
            events :+= "second"
            Future.unit
          }
          val third = mutex.withLock {
            events :+= "third"
            Future.unit
          }
          val beforeRelease = events
          release.success(())
          Future.sequence(List(first, second, third)).map(_ => (beforeRelease, events))
        }
      }.map { case (before, after) =>
        assertTrue(
          before == List("first entered"),
          after == List("first entered", "first left", "second", "third")
        )
      }
    },
    test("releases after a synchronous throw and a failed Future") {
      ZIO.fromFuture { _ =>
        val mutex  = new Mutex
        val first  = mutex.withLock[Unit](throw new IllegalStateException("sync"))
        val second = mutex.withLock[Unit](Future.failed(new IllegalArgumentException("async")))
        val third  = mutex.withLock(Future.successful(42))
        for {
          a <- first.failed
          b <- second.failed
          c <- third
        } yield (a.getMessage, b.getMessage, c)
      }.map { case (a, b, c) => assertTrue(a == "sync", b == "async", c == 42) }
    }
  )
}
