package benchmark

import golem.{BaseAgent, HostApi, UByte, UInt, ULong}
import golem.schema.{AgentStream, FromSchema, NamedFieldType, SchemaBuilder, TypedSchemaValue, t, v}
import golem.runtime.annotations.*
import golem.concurrent.Implicits.global
import scala.concurrent.Future
import zio.blocks.schema.Schema
import golem.host.js.{JsAgentId, JsPromiseId, JsUuid}
import java.util.UUID
import scala.scalajs.js
import zio.blocks.async.toFuture

final case class GateAgentId(uuid: UUID) derives Schema
final case class Gate(agentId: GateAgentId, fingerprint: UUID, oplogIdx: ULong) derives Schema {
  def toHost: HostApi.PromiseId = JsPromiseId(JsAgentId(JsUuid.fromUuid(agentId.uuid)), JsUuid.fromUuid(fingerprint), js.BigInt(oplogIdx.value.toString))
}
object Gate {
  def fromHost(id: HostApi.PromiseId): Gate = Gate(GateAgentId(JsUuid.toUuid(id.agentId.uuid)), JsUuid.toUuid(id.fingerprint), ULong(BigInt(id.oplogIdx.toString)))
}
final case class NestedStreamItem(label: String, values: AgentStream[UInt])
final case class StreamReport(first_chunk_nanos: ULong, total_nanos: ULong, chunks_read: UInt) derives Schema

@agentDefinition()
trait StreamingRpcTarget extends BaseAgent {
  class Id(val name: String)
  def benchmark_output(length: UInt, domain: UInt): AgentStream[UInt]
  def benchmark_gated_output(length: UInt, domain: UInt, gate: Gate): AgentStream[UInt]
  def benchmark_gated_siblings(length: UInt, left_gate: Gate, right_gate: Gate): (AgentStream[UInt], AgentStream[UInt])
  def benchmark_gated_nested_siblings(length: UInt, left_gate: Gate, right_gate: Gate): (AgentStream[NestedStreamItem], AgentStream[NestedStreamItem])
  def produce_binary_chunks(chunk_count: UInt, chunk_size: UInt): AgentStream[Array[UByte]]
  def create_output_gate(): Future[Gate]
  def ping(): ULong
  def increment(): ULong
}

@agentImplementation()
final class StreamingRpcTargetImpl(name: String) extends StreamingRpcTarget {
  private var scalar = BigInt(0)
  private def output(length: UInt, domain: UInt, gate: Option[Gate]): AgentStream[UInt] = {
    var index = 0L
    val prefix = math.min(length.value, math.min(8L, math.max(1L, length.value / 4)))
    AgentStream.fromPull(() => {
      if (index >= length.value) Future.successful(None)
      else {
        val current = index
        index += 1
        val ready = if (current == prefix) gate.map(g => HostApi.awaitPromise(g.toHost)).getOrElse(Future.successful(Array.emptyByteArray))
                    else Future.successful(Array.emptyByteArray)
        ready.map(_ => Some(UInt(domain.value + current * 3)))
      }
    })
  }
  def benchmark_output(length: UInt, domain: UInt): AgentStream[UInt] = output(length, domain, None)
  def benchmark_gated_output(length: UInt, domain: UInt, gate: Gate): AgentStream[UInt] = output(length, domain, Some(gate))
  def benchmark_gated_siblings(length: UInt, left_gate: Gate, right_gate: Gate): (AgentStream[UInt], AgentStream[UInt]) =
    (output(length, UInt(1000), Some(left_gate)), output(UInt(length.value + 3), UInt(100000), Some(right_gate)))
  private def singleton[A](value: A): AgentStream[A] = {
    var emitted = false
    AgentStream.fromPull(() => Future.successful(if (emitted) None else { emitted = true; Some(value) }))
  }
  def benchmark_gated_nested_siblings(length: UInt, left_gate: Gate, right_gate: Gate): (AgentStream[NestedStreamItem], AgentStream[NestedStreamItem]) = {
    val (left, right) = benchmark_gated_siblings(length, left_gate, right_gate)
    (singleton(NestedStreamItem("left", left)), singleton(NestedStreamItem("right", right)))
  }
  def produce_binary_chunks(chunk_count: UInt, chunk_size: UInt): AgentStream[Array[UByte]] = {
    var index = 0L
    AgentStream.fromPull(() => Future.successful {
      if (index >= chunk_count.value) None
      else { val bytes = Array.fill(chunk_size.value.toInt)(UByte((index % 251).toShort)); index += 1; Some(bytes) }
    })
  }
  def create_output_gate(): Future[Gate] = HostApi.createPromise().map(Gate.fromHost)
  def ping(): ULong = ULong(42)
  def increment(): ULong = { scalar += 1; ULong(scalar) }
}

@agentDefinition()
trait StreamingRpcCaller extends BaseAgent {
  class Id(val name: String)
  def benchmark_producer(chunk_count: UInt, chunk_size: UInt): Future[StreamReport]
  def call_stream_free(): Future[ULong]
}

@agentImplementation()
final class StreamingRpcCallerImpl(name: String) extends StreamingRpcCaller {
  def call_stream_free(): Future[ULong] = StreamingRpcTargetClient.upsert(name).flatMap(_.increment())
  def benchmark_producer(chunk_count: UInt, chunk_size: UInt): Future[StreamReport] = {
    require(chunk_count.value > 0, "chunk count must be positive")
    val started = System.nanoTime()
    StreamingRpcTargetClient.upsert(name).flatMap(_.produce_binary_chunks(chunk_count, chunk_size)).flatMap { stream =>
      var count = 0L
      var first = 0L
      def read(): Future[StreamReport] = stream.pull().flatMap {
        case Some(bytes) =>
          if (count == 0) first = System.nanoTime() - started
          require(bytes.length == chunk_size.value && bytes.forall(_.value == count % 251), s"incorrect chunk $count")
          count += 1
          read()
        case None =>
          require(count == chunk_count.value, "incorrect chunk count")
          Future.successful(StreamReport(ULong(BigInt(first)), ULong(BigInt(System.nanoTime() - started)), UInt(count)))
      }
      read().transformWith(result => stream.close().flatMap(_ => Future.fromTry(result)))
    }
  }
}

final case class ToolSummary(chunks_read: UInt, bytes_read: ULong, output_closed: Boolean) derives Schema

@agentDefinition()
trait ToolStreamingCaller extends BaseAgent {
  class Id(val name: String)
  def benchmark_producer(chunk_count: UInt, chunk_size: UInt): Future[StreamReport]
}

@agentImplementation()
final class ToolStreamingCallerImpl(name: String) extends ToolStreamingCaller {
  private val produceInput = SchemaBuilder.graphOf(_ => t.record(List(
    NamedFieldType("chunk-count", t.u32),
    NamedFieldType("chunk-size", t.u32)
  )))

  def benchmark_producer(chunk_count: UInt, chunk_size: UInt): Future[StreamReport] = {
    import golem.runtime.tool.client.ToolRpcClient
    require(chunk_count.value > 0 && chunk_size.value > 0, "chunk dimensions must be positive")
    val started = System.nanoTime()
    val invocation = ToolRpcClient.transport("streaming").start(
      List("produce"), TypedSchemaValue(produceInput, v.record(List(
        v.u32(chunk_count.value), v.u32(chunk_size.value)
      ))),
      None, stdout = true, stderr = false
    ).fold(error => throw new IllegalStateException(s"tool start: $error"), identity)
    val stdout = invocation.stdout.getOrElse(throw new IllegalStateException("tool stdout missing"))
    var bytes = 0L
    var first = 0L
    val read = stdout.stream.runFoldAsync(0L) { (_, byte) =>
      if (bytes == 0) first = System.nanoTime() - started
      require((byte & 0xff) == (bytes / chunk_size.value) % 251, "incorrect tool byte")
      bytes += 1
      zio.blocks.async.Async.succeed(bytes)
    }.toFuture
    val report = read.zip(invocation.result).map { case (stdoutResult, toolResult) =>
      val value = toolResult.fold(error => throw new IllegalStateException(s"tool result: $error"), identity).result.get
      stdoutResult.fold(error => throw new IllegalStateException(s"tool stdout: $error"), identity)
      val summary = FromSchema[ToolSummary].fromValue(value.value).fold(error => throw new IllegalStateException(s"tool summary: $error"), identity)
      require(bytes == chunk_count.value * chunk_size.value && summary.chunks_read == chunk_count &&
        summary.bytes_read.value == BigInt(bytes) && !summary.output_closed, "incorrect tool summary")
      StreamReport(ULong(BigInt(first)), ULong(BigInt(System.nanoTime() - started)), chunk_count)
    }
    report.transformWith(result => stdout.cancel().flatMap { _ => invocation.cancel(); Future.fromTry(result) })
  }
}
