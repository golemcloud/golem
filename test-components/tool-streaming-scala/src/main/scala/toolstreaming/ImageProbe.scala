package toolstreaming

import golem.BaseAgent
import golem.runtime.SnapshotKind
import golem.runtime.SnapshotRestoreContext
import golem.runtime.annotations.*

import scala.concurrent.Future

/**
 * A counter that leaves the snapshot policy to the server. Its custom hooks would select application snapshots, so it
 * declares the runtime image kind.
 */
@agentDefinition(snapshotting = "enabled", snapshotKind = SnapshotKind.runtimeImage)
trait ScalaImageProbe extends BaseAgent {
  class Id(val name: String)

  /** Adds one to the counter and returns the new value. */
  def increment(): Future[Long]

  /** The counter, and the instance creations and `loadSnapshot` calls in this instance, as JSON. */
  def status(): Future[String]
}

/** The calls in this instance. A runtime image holds them with the rest of the memory. */
object ScalaImageProbeCalls {
  var instances: Int = 0
  var loads: Int = 0
}

@agentImplementation()
final class ScalaImageProbeImpl(name: String) extends ScalaImageProbe {
  ScalaImageProbeCalls.instances += 1

  private var value: Long = 0L

  override def increment(): Future[Long] =
    Future.successful {
      value += 1
      value
    }

  override def status(): Future[String] =
    Future.successful(
      s"""{"value":$value,"constructorCallsNow":${ScalaImageProbeCalls.instances},"loadCallsNow":${ScalaImageProbeCalls.loads}}"""
    )

  def saveSnapshot(): Future[Array[Byte]] =
    Future.successful(Array.tabulate[Byte](8)(i => (value >>> (8 * i)).toByte))

  private def restore(saved: Long): Unit = value = saved
}

object ScalaImageProbeImpl {
  def loadSnapshot(bytes: Array[Byte], context: SnapshotRestoreContext): Future[ScalaImageProbeImpl] =
    Future.successful {
      ScalaImageProbeCalls.loads += 1
      val instance = new ScalaImageProbeImpl(context.identity[String](0))
      instance.restore((0 until 8).foldLeft(0L)((acc, i) => acc | ((bytes(i) & 0xffL) << (8 * i))))
      instance
    }
}
