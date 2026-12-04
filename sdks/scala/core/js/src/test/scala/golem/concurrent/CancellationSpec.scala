package golem.concurrent

import golem.{CancellationSignal, FutureInterop}
import golem.concurrent.Implicits.global
import scala.concurrent.{Future, Promise}
import scala.scalajs.js
import zio._
import zio.test._

object CancellationSpec extends ZIOSpecDefault {
  def spec = suite("CancellationSpec")(
    test("inert signals preserve completed success and failure") {
      val failure = new IllegalStateException("ordinary failure")
      val success = Future.successful(42)
      val failed  = Future.failed[Int](failure)
      assertTrue(
        !CancellationSignal.never.aborted,
        CancellationSignal.never.reason == null,
        CancellationSignal.never.race(success) eq success,
        CancellationSignal.never.race(failed) eq failed
      )
    },
    test("listeners can be removed, late listeners run, and the reason is stable") {
      val controller = new CancellationController
      var removed    = 0
      var delivered  = 0
      val remove     = controller.signal.onAbort(() => removed += 1)
      controller.signal.onAbort(() => delivered += 1)
      remove()
      remove()
      controller.abort()
      controller.abort()
      controller.signal.onAbort(() => delivered += 1)
      val reason = controller.signal.reason
      assertTrue(removed == 0, delivered == 2, reason eq controller.signal.reason)
    },
    test("a race rejects with its own reason without stopping the original future") {
      ZIO.fromFuture { _ =>
        val controller = new CancellationController
        val pending    = Promise[Int]()
        val raced      = controller.signal.race(pending.future)
        controller.abort()
        raced.transform { result =>
          val rightFailure = result.failed.toOption.contains(controller.signal.reason)
          val stillPending = !pending.isCompleted
          pending.success(9)
          scala.util.Success(assertTrue(rightFailure, stillPending, pending.future.value.get.get == 9))
        }
      }
    },
    test("native import abort rejects before a held response and supports a foreign signal") {
      ZIO.fromFuture { _ =>
        val controller = new CancellationController
        val foreign    = new CancellationSignal {
          def aborted: Boolean                          = controller.signal.aborted
          def reason: Throwable                         = controller.signal.reason
          def onAbort(listener: () => Unit): () => Unit = controller.signal.onAbort(listener)
        }
        val response                   = Promise[Int]()
        var importedSignal: js.Dynamic = null
        val awaiting                   = FutureInterop.fromPromise(CancellationController.importWithSignal(foreign) {
          val native = js.Dynamic.global.__golemImportAbort
          importedSignal = native.current
          native
            .invoke(js.Any.fromFunction0(() => FutureInterop.toPromise(response.future)))
            .asInstanceOf[js.Promise[Int]]
        })
        controller.abort()
        awaiting.transform { result =>
          val rejected        = result.isFailure
          val pending         = !response.isCompleted
          val importedAborted = importedSignal.aborted.asInstanceOf[Boolean]
          response.success(3)
          scala.util.Success(assertTrue(rejected, pending, importedAborted))
        }
      }
    },
    test("a pre-aborted import never dispatches") {
      val controller = new CancellationController
      controller.abort()
      var dispatched = false
      val failed     = scala.util.Try(CancellationController.importWithSignal(controller.signal) {
        dispatched = true
        js.Promise.resolve(1)
      })
      assertTrue(!dispatched, failed.failed.toOption.contains(controller.signal.reason))
    },
    test("classification needs the invocation request and preserves unrelated failures") {
      val controller = new CancellationController
      val unrelated  = new IllegalStateException("unrelated")
      val abortError = js.Dynamic.literal(name = "AbortError")
      val before     = CancellationController.isCancellation(controller.signal, abortError)
      controller.abort()
      val wrappedReason = controller.signal.reason.asInstanceOf[js.JavaScriptException].exception
      assertTrue(
        !before,
        CancellationController.isCancellation(controller.signal, wrappedReason),
        CancellationController.isCancellation(controller.signal, controller.signal.reason),
        CancellationController.isCancellation(controller.signal, abortError),
        !CancellationController.isCancellation(controller.signal, unrelated)
      )
    },
    test("continuations retain their registering invocation's signal") {
      ZIO.fromFuture { _ =>
        val first    = new CancellationController
        val second   = new CancellationController
        val pending  = Promise[Unit]()
        val observed = InvocationCancellation.run(first.signal) {
          pending.future.map(_ => InvocationCancellation.current)
        }
        InvocationCancellation.run(second.signal)(pending.success(()))
        observed.map(signal => assertTrue(signal eq first.signal))
      }
    }
  ) @@ TestAspect.sequential
}
