package toolstreaming

import golem.BaseAgent
import golem.concurrent.Implicits.global
import golem.runtime.annotations.*
import scala.concurrent.{Future, Promise}
import scala.scalajs.js

@agentDefinition(serial = true)
trait ScalaIdleProbe extends BaseAgent {
  class Id(val name: String)
  def park(): String
  def release(): Future[String]
  def completed(): Boolean
  def observations(): List[String]
}

@agentImplementation()
final class ScalaIdleProbeImpl(name: String) extends ScalaIdleProbe {
  private val mutex = new golem.concurrent.Mutex
  private var queue = Promise[Unit]()
  private var count = 0
  private var identities = List.empty[String]

  override def park(): String = {
    val owner = ProbeInvocationId().id
    val identity = s"${owner.highBits.asInstanceOf[js.BigInt]}:${owner.lowBits.asInstanceOf[js.BigInt]}"
    identities = identities :+ identity
    queue = Promise[Unit]()
    mutex.withLock {
      queue.future.map { _ =>
        val after = ProbeInvocationId().id
        identities = identities :+ s"${after.highBits.asInstanceOf[js.BigInt]}:${after.lowBits.asInstanceOf[js.BigInt]}"
        count += 1
      }
    }
    identity
  }
  override def release(): Future[String] = {
    val waiter = ProbeInvocationId().id
    // Queue on the raw Scala.js context before waking the previous holder.
    val admitted = mutex.withLock {
      val owner = ProbeInvocationId().id
      require(count == 1, "mutex admitted the waiter before the holder finished")
      require(owner.highBits == waiter.highBits && owner.lowBits == waiter.lowBits, "mutex lost the waiting invocation")
      Future.successful(s"${owner.highBits.asInstanceOf[js.BigInt]}:${owner.lowBits.asInstanceOf[js.BigInt]}")
    }(scala.scalajs.concurrent.JSExecutionContext.queue)
    queue.success(())
    admitted
  }
  override def completed(): Boolean = count == 1
  override def observations(): List[String] = identities
}
