package toolstreaming

import golem.{BaseAgent, InvocationContext}
import golem.concurrent.Implicits.global
import golem.runtime.annotations.*

import scala.concurrent.{Future, Promise}

@agentDefinition()
trait ScalaCancellationProbe extends BaseAgent {
  class Id(val name: String)
  def waitForCancellation(label: String, context: InvocationContext): Future[String]
  def entered(): List[String]
  def completed(): List[String]
}

@agentImplementation()
final class ScalaCancellationProbeImpl(name: String) extends ScalaCancellationProbe {
  private var ready = List.empty[String]
  private var finished = List.empty[String]

  override def waitForCancellation(label: String, context: InvocationContext): Future[String] = {
    val delivered = Promise[Unit]()
    context.signal.onAbort(() => { delivered.trySuccess(()); () })
    ready = ready :+ label
    delivered.future.map { _ =>
      finished = finished :+ label
      label
    }
  }

  override def entered(): List[String] = ready
  override def completed(): List[String] = finished
}
