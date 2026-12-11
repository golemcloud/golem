package benchmark

import golem.{BaseAgent, UInt}
import golem.runtime.SnapshotRestoreContext
import golem.runtime.annotations.*

import scala.concurrent.Future
import scala.scalajs.js
import scala.scalajs.js.annotation.JSImport
import scala.scalajs.js.typedarray.Uint8Array
import scala.util.Try

@js.native
@JSImport("node:fs",JSImport.Namespace)
private object RecoveryFs extends js.Object {
  def openSync(path: String, flags: String): Int = js.native
  def closeSync(fd: Int): Unit = js.native
  def readFileSync(path: String): Uint8Array = js.native
  def writeSync(fd: Int, data: Uint8Array, offset: Int, length: Int): Int = js.native
}

@js.native
@JSImport("wasi:cli/environment@0.2.6",JSImport.Namespace)
private object RecoveryEnvironment extends js.Object {
  def getEnvironment(): js.Array[js.Tuple2[String, String]] = js.native
}

private class RecoveryState(fileBacked: Boolean) {
  private val path = "/recovery-state.bin"
  private var turn = 0
  private var bytes = Array.emptyByteArray

  def seed(size: UInt): Either[String, Unit] = Try {
    require(size.value <= Int.MaxValue, "Recovery payload exceeds the array size limit")
    val payload = new Array[Byte](size.value.toInt)
    var word = 0x6d2b79f5
    for (i <- payload.indices) {
      word ^= word << 13
      word ^= word >>> 17
      word ^= word << 5
      payload(i) = word.toByte
    }
    if (fileBacked) {
      val data = new Uint8Array(payload.length)
      for (i <- payload.indices) data(i) = (payload(i) & 0xff).toShort
      val fd = RecoveryFs.openSync(path, "w")
      try {
        var offset = 0
        while (offset < data.length) {
          val written = RecoveryFs.writeSync(fd, data, offset, data.length - offset)
          if (written <= 0) throw new IllegalStateException("Writing recovery file made no progress")
          offset += written
        }
      } finally RecoveryFs.closeSync(fd)
    } else bytes = payload
    turn = 0
  }.toEither.left.map(_.toString)

  def advance(): UInt = {
    turn += 1
    probe()
  }

  def probe(): UInt = UInt(turn.toLong & 0xffffffffL)

  def checksum(): Either[String, UInt] = Try {
    var hash = 0x811c9dc5
    if (fileBacked) {
      val data = RecoveryFs.readFileSync(path)
      for (i <- 0 until data.length) hash = (hash ^ data(i).toInt) * 0x01000193
    } else {
      for (b <- bytes) hash = (hash ^ (b & 0xff)) * 0x01000193
    }
    for (i <- 0 until 4) hash = (hash ^ ((turn >>> (8 * i)) & 0xff)) * 0x01000193
    UInt(hash.toLong & 0xffffffffL)
  }.toEither.left.map(_.toString)

  def save(): Array[Byte] = {
    // The platform snapshots the filesystem separately.
    val snapshot = new Array[Byte](4 + bytes.length)
    for (i <- 0 until 4) snapshot(i) = (turn >>> (8 * i)).toByte
    Array.copy(bytes, 0, snapshot, 4, bytes.length)
    snapshot
  }

  def load(snapshot: Array[Byte]): Unit = {
    require(snapshot.length >= 4, "Missing recovery turn in snapshot")
    turn = 0
    for (i <- 0 until 4) turn |= (snapshot(i) & 0xff) << (8 * i)
    bytes = snapshot.drop(4)
  }
}

@agentDefinition(snapshotting = "disabled")
trait ScalaReplayAgent extends BaseAgent {
  class Id(val name: String)
  def seed(size: UInt): Either[String, Unit]
  def advance(): UInt
  def probe(): UInt
  def checksum(): Either[String, UInt]
  def deploymentMarker(): String
}

@agentImplementation()
final class ScalaReplayAgentImpl(name: String) extends ScalaReplayAgent {
  private val state = new RecoveryState(fileBacked = false)
  def seed(size: UInt): Either[String, Unit] = state.seed(size)
  def advance(): UInt = state.advance()
  def probe(): UInt = state.probe()
  def checksum(): Either[String, UInt] = state.checksum()
  def deploymentMarker(): String =
    RecoveryEnvironment.getEnvironment().find(_._1 == "BENCHMARK_DEPLOYMENT_MARKER").fold("")(_._2)
}

@agentDefinition(snapshotting = "every(10)")
trait ScalaSnapshotAgent extends BaseAgent {
  class Id(val name: String)
  def seed(size: UInt): Either[String, Unit]
  def advance(): UInt
  def probe(): UInt
  def checksum(): Either[String, UInt]
}

@agentImplementation()
final class ScalaSnapshotAgentImpl(name: String) extends ScalaSnapshotAgent {
  private val state = new RecoveryState(fileBacked = false)
  def seed(size: UInt): Either[String, Unit] = state.seed(size)
  def advance(): UInt = state.advance()
  def probe(): UInt = state.probe()
  def checksum(): Either[String, UInt] = state.checksum()
  def saveSnapshot(): Future[Array[Byte]] = Future.successful(state.save())
}

object ScalaSnapshotAgentImpl {
  def loadSnapshot(bytes: Array[Byte], context: SnapshotRestoreContext): Future[ScalaSnapshotAgentImpl] =
    Future.fromTry(Try {
      val agent = new ScalaSnapshotAgentImpl(context.identity[String](0))
      agent.state.load(bytes)
      agent
    })
}

@agentDefinition(snapshotting = "every(10)")
trait ScalaFilesystemSnapshotAgent extends BaseAgent {
  class Id(val name: String)
  def seed(size: UInt): Either[String, Unit]
  def advance(): UInt
  def probe(): UInt
  def checksum(): Either[String, UInt]
}

@agentImplementation()
final class ScalaFilesystemSnapshotAgentImpl(name: String) extends ScalaFilesystemSnapshotAgent {
  private val state = new RecoveryState(fileBacked = true)
  def seed(size: UInt): Either[String, Unit] = state.seed(size)
  def advance(): UInt = state.advance()
  def probe(): UInt = state.probe()
  def checksum(): Either[String, UInt] = state.checksum()
  def saveSnapshot(): Future[Array[Byte]] = Future.successful(state.save())
}

object ScalaFilesystemSnapshotAgentImpl {
  def loadSnapshot(bytes: Array[Byte], context: SnapshotRestoreContext): Future[ScalaFilesystemSnapshotAgentImpl] =
    Future.fromTry(Try {
      val agent = new ScalaFilesystemSnapshotAgentImpl(context.identity[String](0))
      agent.state.load(bytes)
      agent
    })
}
