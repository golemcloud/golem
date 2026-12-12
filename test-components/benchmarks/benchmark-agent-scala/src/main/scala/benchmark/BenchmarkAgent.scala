package benchmark

import golem.{BaseAgent, HostApi, UByte, UInt, ULong}
import golem.runtime.annotations.*
import golem.concurrent.Implicits.global
import scala.concurrent.{Future, Promise}
import scala.scalajs.js.timers.setTimeout

object Workload {
  def cpu(length: Double): UInt = {
    val n = length.toInt
    val a = Array.fill(n, n)(1)
    val b = Array.fill(n, n)(2)
    val c = Array.fill(n, n)(0)
    for (i <- 0 until n; j <- 0 until n) {
      var sum = 0
      for (k <- 0 until n) sum += a(i)(k) * b(k)(j)
      c(i)(j) = sum
    }
    var result = 0
    for (i <- 0 until n; j <- 0 until n) result ^= c(i)(j)
    UInt(result.toLong & 0xffffffffL)
  }
  def oplog(length: UInt, commit: Boolean): Future[UInt] = {
    val random = new java.security.SecureRandom()
    (0L until length.value)
      .foldLeft(Future.successful(0)) { (previous, _) =>
        previous.flatMap { result =>
          val next = result ^ random.nextInt()
          if (commit) HostApi.oplogCommit(1).map(_ => next) else Future.successful(next)
        }
      }
      .map(result => UInt(result.toLong & 0xffffffffL))
  }
}

@agentDefinition(mount = "/scala/{name}")
trait ScalaBenchmarkAgent extends BaseAgent {
  class Id(val name: String)
  @endpoint(method = "POST", path = "/echo/{message}")
  def echo(message: String): String
  @endpoint(method = "POST", path = "/large-input")
  def largeInput(input: Array[UByte]): UInt
  @endpoint(method = "POST", path = "/cpu-intensive")
  def cpuIntensive(length: Double): UInt
  def oplogHeavy(length: UInt, commit: Boolean): Future[UInt]
  def sleep(millis: ULong): Future[Boolean]
}

@agentImplementation()
final class ScalaBenchmarkAgentImpl(name: String) extends ScalaBenchmarkAgent {
  def echo(message: String): String = message
  def largeInput(input: Array[UByte]): UInt = UInt(input.length.toLong)
  def cpuIntensive(length: Double): UInt = Workload.cpu(length)
  def oplogHeavy(length: UInt, commit: Boolean): Future[UInt] = Workload.oplog(length, commit)
  def sleep(millis: ULong): Future[Boolean] = {
    val result = Promise[Boolean]()
    setTimeout(millis.value.toDouble) { result.success(true) }
    result.future
  }
}

@agentDefinition(mode = DurabilityMode.Ephemeral)
trait ScalaEphemeralBenchmarkAgent extends BaseAgent {
  class Id(val name: String)
  def oplogHeavy(length: UInt, commit: Boolean): Future[UInt]
}

@agentImplementation()
final class ScalaEphemeralBenchmarkAgentImpl(name: String) extends ScalaEphemeralBenchmarkAgent {
  def oplogHeavy(length: UInt, commit: Boolean): Future[UInt] = Workload.oplog(length, commit)
}

@agentDefinition()
trait ScalaRpcBenchmarkAgent extends BaseAgent {
  class Id(val name: String)
  def echo(message: String): Future[String]
  def largeInput(input: Array[UByte]): Future[UInt]
  def cpuIntensive(length: Double): Future[UInt]
  def oplogHeavy(length: UInt, commit: Boolean): Future[UInt]
}

@agentImplementation()
final class ScalaRpcBenchmarkAgentImpl(name: String) extends ScalaRpcBenchmarkAgent {
  def echo(message: String): Future[String] = ScalaBenchmarkAgentClient.upsert(name).flatMap(_.echo(message))
  def largeInput(input: Array[UByte]): Future[UInt] = ScalaBenchmarkAgentClient.upsert(name).flatMap(_.largeInput(input))
  def cpuIntensive(length: Double): Future[UInt] = ScalaBenchmarkAgentClient.upsert(name).flatMap(_.cpuIntensive(length))
  def oplogHeavy(length: UInt, commit: Boolean): Future[UInt] = ScalaBenchmarkAgentClient.upsert(name).flatMap(_.oplogHeavy(length, commit))
}
