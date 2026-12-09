package golem.concurrent

import golem.CancellationSignal

import scala.scalajs.js
import scala.scalajs.js.annotation.JSImport

/**
 * Requests cancellation without forcing code that ignores its signal to stop.
 */
final class CancellationController {
  private[golem] val native = js.Dynamic.newInstance(js.Dynamic.global.AbortController)()

  val signal: CancellationSignal = new CancellationSignal {
    private lazy val cancellationReason: Throwable = js.JavaScriptException(native.signal.reason)
    def aborted: Boolean                           = native.signal.aborted.asInstanceOf[Boolean]
    def reason: Throwable                          = if (aborted) cancellationReason else null
    def onAbort(listener: () => Unit): () => Unit  = {
      val callback: js.Function0[Unit] = () => listener()
      if (aborted) listener()
      else native.signal.addEventListener("abort", callback, js.Dynamic.literal(once = true))
      () => { native.signal.removeEventListener("abort", callback); () }
    }
  }

  def abort(): Unit = { native.abort(); () }
}

private[golem] object CancellationController {
  @js.native
  @JSImport("wasm-rquickjs:import-abort", JSImport.Namespace)
  private object ImportAbort extends js.Object {
    def withSignal[A](signal: js.Any, operation: js.Function0[js.Promise[A]]): js.Promise[A] = js.native
  }

  /**
   * Native abort drops the component subtask and rejects without waiting for
   * the target.
   */
  def importWithSignal[A](signal: CancellationSignal)(operation: => js.Promise[A]): js.Promise[A] = {
    signal.throwIfAborted()
    if (signal eq CancellationSignal.never) return operation
    val controller = js.Dynamic.newInstance(js.Dynamic.global.AbortController)()
    val remove     = signal.onAbort { () => controller.abort(signal.reason.asInstanceOf[js.Any]); () }
    val promise    =
      try ImportAbort.withSignal(controller.signal, () => operation)
      catch {
        case error: Throwable => remove(); throw error
      }
    val cleanup: js.Function1[Any, Unit] = _ => remove()
    promise.`then`[Unit](cleanup, cleanup)
    promise
  }

  def isCancellation(signal: CancellationSignal, failure: Any): Boolean = {
    val cause = failure match {
      case js.JavaScriptException(value) => value
      case other                         => other
    }
    val reason = signal.reason match {
      case js.JavaScriptException(value) => value
      case other                         => other
    }
    signal.aborted && (failure == signal.reason || cause == signal.reason || cause == reason ||
      (js.typeOf(cause.asInstanceOf[js.Any]) == "object" && cause != null &&
        cause.asInstanceOf[js.Dynamic].selectDynamic("name").asInstanceOf[Any] == "AbortError"))
  }
}
