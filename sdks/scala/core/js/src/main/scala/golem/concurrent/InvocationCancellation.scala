package golem.concurrent

import golem.CancellationSignal
import scala.util.DynamicVariable

/** The signal of the invocation that registered a Scala continuation. */
private[golem] object InvocationCancellation {
  private val signal                                   = new DynamicVariable[CancellationSignal](CancellationSignal.never)
  def current: CancellationSignal                      = signal.value
  def run[A](value: CancellationSignal)(body: => A): A = signal.withValue(value)(body)
}
