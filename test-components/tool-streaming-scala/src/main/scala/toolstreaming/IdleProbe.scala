package toolstreaming

import golem.BaseAgent
import golem.concurrent.Implicits.global
import golem.runtime.annotations.*
import scala.concurrent.Promise
import scala.scalajs.js

@agentDefinition(serial = true)
trait ScalaIdleProbe extends BaseAgent {
  class Id(val name: String)
  def park(): String
  def release(): String
  def completed(): Boolean
  def observations(): List[String]
}

@agentImplementation()
final class ScalaIdleProbeImpl(name: String) extends ScalaIdleProbe {
  private var queue = Promise[Unit]()
  private var count = 0
  private var identities = List.empty[String]

  override def park(): String = {
    val owner = ProbeInvocationId().id
    val identity = s"${owner.highBits.asInstanceOf[js.BigInt]}:${owner.lowBits.asInstanceOf[js.BigInt]}"
    identities = identities :+ identity
    queue = Promise[Unit]()
    queue.future.foreach { _ =>
      val after = ProbeInvocationId().id
      identities = identities :+ s"${after.highBits.asInstanceOf[js.BigInt]}:${after.lowBits.asInstanceOf[js.BigInt]}"
      count += 1
    }
    identity
  }
  override def release(): String = {
    val owner = ProbeInvocationId().id
    queue.success(())
    s"${owner.highBits.asInstanceOf[js.BigInt]}:${owner.lowBits.asInstanceOf[js.BigInt]}"
  }
  override def completed(): Boolean = count == 1
  override def observations(): List[String] = identities
}
