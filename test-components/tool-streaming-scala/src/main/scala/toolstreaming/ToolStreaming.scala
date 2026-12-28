package toolstreaming

import golem.{BaseAgent, Datetime, InvocationContext, InvocationId, UInt}
import golem.runtime.annotations.*
import golem.runtime.rpc.{AgentRpcError, AgentRpcException}
import golem.runtime.tool.client.ToolRpcClient
import golem.schema.IntoSchema
import golem.tool.{ByteStreamFailure, RpcError, ToolError, ToolInputStream, ToolInvokeError, ToolOutputStream, ToolRpcFailure}
import zio.blocks.async.*
import zio.blocks.schema.Schema
import zio.blocks.streams.{JvmType, Stream}
import zio.blocks.streams.io.Reader
import zio.blocks.streams.internal.StreamError

import scala.concurrent.{ExecutionContext, Future, Promise}

enum ScalaStreamingError {
  @error(kind = "runtime", exitCode = 1)
  case Expected(message: String)
}

@toolDefinition(name = "scala-streaming", version = "1.0.0")
trait ScalaStreamingTool {
  def stream(
      mode: String,
      stdin: ToolInputStream,
      stdout: ToolOutputStream,
      context: InvocationContext
  ): Future[Long]

  def output(mode: String, stdout: ToolOutputStream): Future[String]
  def outputUnit(stdout: ToolOutputStream): Future[Unit]
  def declaredOutput(stdout: ToolOutputStream): Future[Either[ScalaStreamingError, String]]
  @arg("stderr", channel = "stderr")
  def dualOutput(
      stdout: ToolOutputStream,
      stderr: ToolOutputStream
  ): Future[Either[ScalaStreamingError, String]]
  def plain(): String
}

@toolImplementation()
final class ScalaStreamingToolImpl extends ScalaStreamingTool {
  private implicit val ec: ExecutionContext = ExecutionContext.global

  private def requireWrite(result: Either[?, Unit]): Future[Unit] = result match {
    case Right(_)    => Future.successful(())
    case Left(error) => Future.failed(new IllegalStateException(s"stream write failed: $error"))
  }

  override def outputUnit(stdout: ToolOutputStream): Future[Unit] =
    stdout.write(Array[Byte](0, 127, -128, -1)).flatMap(requireWrite)

  override def declaredOutput(stdout: ToolOutputStream): Future[Either[ScalaStreamingError, String]] =
    stdout
      .write("scala-declared:".getBytes("UTF-8"))
      .flatMap(requireWrite)
      .map(_ => Left(ScalaStreamingError.Expected("expected")))

  override def dualOutput(
      stdout: ToolOutputStream,
      stderr: ToolOutputStream
  ): Future[Either[ScalaStreamingError, String]] =
    stdout
      .write(Array[Byte](0, 127, -1))
      .flatMap(requireWrite)
      .zip(stderr.write(Array[Byte](-128, 1, 2)).flatMap(requireWrite))
      .map(_ => Left(ScalaStreamingError.Expected("dual-expected")))

  override def output(mode: String, stdout: ToolOutputStream): Future[String] =
    outputUnit(stdout).flatMap { _ =>
      val terminal = mode match {
        case "finish" => stdout.finish()
        case "fail"   => stdout.fail(ByteStreamFailure.Failed("partial-output"))
        case other    => throw new IllegalArgumentException(s"unknown output mode: $other")
      }
      terminal.flatMap(requireWrite).map(_ => "done")
    }

  override def plain(): String = "plain"

  override def stream(
      mode: String,
      stdin: ToolInputStream,
      stdout: ToolOutputStream,
      context: InvocationContext
  ): Future[Long] = {
    def copied =
      stdin.stream
        .runFoldAsync(0L) { (bytesRead, byte) =>
          Async.fromFuture(stdout.write(Array(byte)).flatMap(requireWrite)).map(_ => bytesRead + 1L)
        }
        .toFuture
        .flatMap {
          case Right(bytesRead) => Future.successful(bytesRead)
          case Left(error)      => Future.failed(new IllegalStateException(s"stream input failed: $error"))
        }

    val marker =
      if (mode == "marker-echo") stdout.write("scala-marker:".getBytes("UTF-8")).flatMap(requireWrite)
      else Future.successful(())
    context.signal.race(marker.flatMap(_ => copied))
  }
}

final case class ScalaStreamEvidence(output: String, bytesRead: Long)
object ScalaStreamEvidence {
  implicit val schema: Schema[ScalaStreamEvidence] = Schema.derived
}

final case class ScalaCleanupEvidence(error: String, stdinCancelled: Boolean, stdoutTerminal: String)
object ScalaCleanupEvidence {
  implicit val schema: Schema[ScalaCleanupEvidence] = Schema.derived
}

final case class ScalaOutputEvidence(bytes: List[Int], terminal: String, result: String)
object ScalaOutputEvidence {
  implicit val schema: Schema[ScalaOutputEvidence] = Schema.derived
}

final case class ScalaDualOutputEvidence(stdout: List[Int], stderr: List[Int], result: String)
object ScalaDualOutputEvidence {
  implicit val schema: Schema[ScalaDualOutputEvidence] = Schema.derived
}

@agentDefinition()
trait ScalaToolStreamingCaller extends BaseAgent {
  class Id(val name: String)
  def markerBeforeEof(payload: String): Future[ScalaStreamEvidence]
  def matrix_core_observation(): Future[MatrixCoreObservation]
  def accepted_matrix_start(): Future[Seq[String]]
  def accepted_matrix_observe(ids: Seq[String]): Future[MatrixCoreObservation]
  def invalidCommandPathCleanup(): Future[ScalaCleanupEvidence]
  def outputEvidence(mode: String): Future[ScalaOutputEvidence]
  def declaredErrorCompletion(): Future[ScalaOutputEvidence]
  def dualOutputDeclaredError(): Future[ScalaDualOutputEvidence]
  def child_process_tool_observation(): Future[String]
}

@agentImplementation()
final class ScalaToolStreamingCallerImpl(name: String) extends ScalaToolStreamingCaller {
  private implicit val ec: ExecutionContext = ExecutionContext.global

  override def child_process_tool_observation(): Future[String] =
    ChildProcessTool.observation()

  override def matrix_core_observation(): Future[MatrixCoreObservation] = {
    val successRequest = MatrixRequest(
      source = "matrix.sample",
      dimensions = MatrixDimensions(width = UInt(3), height = UInt(5)),
      labels = Seq("north", "east", "south")
    )
    val rejectedRequest = successRequest.copy(source = "reject.me")
    val artifact = MatrixCoreToolClient().artifact()

    for {
      success <- artifact.inspect(successRequest, multiplier = 7L)
      rejected <- artifact.inspect(rejectedRequest, multiplier = 7L)
    } yield matrixObservation(success, rejected)
  }

  override def accepted_matrix_start(): Future[Seq[String]] = {
    val successRequest = MatrixRequest(
      source = "matrix.sample",
      dimensions = MatrixDimensions(width = UInt(3), height = UInt(5)),
      labels = Seq("north", "east", "south")
    )
    val artifact = MatrixCoreToolClient().artifact()

    def checkedId(id: InvocationId): String = {
      val text = id.toString
      val parsed = InvocationId.parse(text).fold(error => throw new IllegalStateException(error), identity)
      require(parsed == id, s"tool invocation ID failed to round-trip: $text")
      text
    }

    for {
      accepted <- artifact.inspectTrigger(successRequest, multiplier = 7L)
      handle = accepted.fold(error => throw new IllegalStateException(s"matrix trigger failed: $error"), identity)
      successId = checkedId(handle.id)
      scheduled <- artifact.inspectScheduleAt(successRequest.copy(source = "reject.me"), 7L, Datetime.fromEpochMillis(0))
      rejectedHandle = scheduled.fold(error => throw new IllegalStateException(s"matrix schedule failed: $error"), identity)
      rejectedId = checkedId(rejectedHandle.id)
      pending <- artifact.inspectScheduleAt(successRequest, 7L, Datetime.fromEpochMillis(4102444800000.0))
      pendingHandle = pending.fold(error => throw new IllegalStateException(s"matrix schedule failed: $error"), identity)
      pendingId = checkedId(pendingHandle.id)
      withdrawn <- pendingHandle.cancel()
      _ = require(withdrawn, "future scheduled tool invocation was not withdrawn")
    } yield Seq(successId, rejectedId, pendingId)
  }

  override def accepted_matrix_observe(ids: Seq[String]): Future[MatrixCoreObservation] = {
    require(ids.size == 3, "expected success, declared-error and cancelled invocation IDs")
    val parsed = ids.map(text => InvocationId.parse(text).fold(error => throw new IllegalStateException(error), identity))
    require(parsed.distinct.size == 3, "accepted tool invocations must have distinct IDs")
    val artifact = MatrixCoreToolClient().artifact()
    val handles = parsed.map(artifact.inspectInvocation)
    require(handles.map(_.id) == parsed, "reconstructed tool invocation IDs changed")

    for {
      success <- handles(0).awaitResult()
      rejected <- handles(1).awaitResult()
      repeatedSuccess <- handles(0).awaitResult()
      repeatedRejected <- handles(1).awaitResult()
      cancelledSuccess <- handles(0).cancel()
      cancelledRejected <- handles(1).cancel()
      cancellation <- handles(2).awaitResult().failed
      repeatedCancellation <- handles(2).awaitResult().failed
      cancelledAgain <- handles(2).cancel()
      _ = require(success == repeatedSuccess && rejected == repeatedRejected, "completed tool results changed")
      _ = require(!cancelledSuccess && !cancelledRejected && !cancelledAgain, "terminal tool invocation was cancelled again")
      _ = require(cancellation.isInstanceOf[AgentRpcException] &&
        cancellation.asInstanceOf[AgentRpcException].error.isInstanceOf[AgentRpcError.Cancelled] &&
        cancellation == repeatedCancellation, s"cancelled tool terminal changed: $cancellation $repeatedCancellation")
    } yield matrixObservation(success, rejected)
  }

  private def matrixObservation(
      success: Either[ToolError[MatrixError], MatrixResult],
      rejected: Either[ToolError[MatrixError], MatrixResult]
  ): MatrixCoreObservation =
    (success, rejected) match {
      case (
            Right(result),
            Left(ToolError.Tool(MatrixError.Rejected(error)))
          ) =>
        MatrixCoreObservation(
          provider = result.provider,
          command = result.command,
          normalizedSource = result.normalizedSource,
          weightedSize = result.weightedSize,
          labelSummary = result.labelSummary,
          principal = result.principal,
          ownerAgentId = result.ownerAgentId,
          errorField = error.field,
          errorReason = error.reason,
          errorRetryable = error.retryable
        )
      case other =>
        throw new IllegalStateException(s"unexpected matrix-core results: $other")
    }

  override def dualOutputDeclaredError(): Future[ScalaDualOutputEvidence] =
    ScalaStreamingToolClient().dualOutput() match {
      case Left(error) => Future.failed(new IllegalStateException(s"failed to start dual-output tool: $error"))
      case Right(invocation) =>
        (invocation.stdout, invocation.stderr) match {
          case (Some(stdout), Some(stderr)) =>
            invocation.result.zip(drain(stdout).zip(drain(stderr))).map {
              case (Left(ToolError.Tool(ScalaStreamingError.Expected(message))), ((out, _), (err, _))) =>
                ScalaDualOutputEvidence(out, err, s"declared:$message")
              case (other, ((out, _), (err, _))) =>
                ScalaDualOutputEvidence(out, err, s"unexpected:$other")
            }
          case _ => Future.failed(new IllegalStateException("dual-output invocation omitted a declared channel"))
        }
    }

  override def declaredErrorCompletion(): Future[ScalaOutputEvidence] =
    ScalaStreamingToolClient().declaredOutput() match {
      case Left(error) => Future.failed(new IllegalStateException(s"failed to start declared-output tool: $error"))
      case Right(invocation) =>
        invocation.stdout match {
          case Some(stdout) =>
            invocation.result.zip(drain(stdout)).map {
              case (Left(ToolError.Tool(ScalaStreamingError.Expected(message))), (bytes, terminal)) =>
                ScalaOutputEvidence(bytes, terminal, s"declared:$message")
              case (other, (bytes, terminal)) =>
                ScalaOutputEvidence(bytes, terminal, s"unexpected:$other")
            }
          case None => Future.failed(new IllegalStateException("declared-output invocation omitted stdout"))
        }
    }

  override def outputEvidence(mode: String): Future[ScalaOutputEvidence] = {
    val client = ScalaStreamingToolClient()
    if (mode == "plain") {
      client.plain().map {
        case Right(result) => ScalaOutputEvidence(Nil, "none", result)
        case Left(error) => throw new IllegalStateException(s"plain tool failed: $error")
      }
    } else {
      val started =
        if (mode == "unit") client.outputUnit().map(invocation =>
          (invocation.stdout, invocation.result.map(_.map(_ => "unit"))))
        else client.output(mode).map(invocation => (invocation.stdout, invocation.result))

      started match {
        case Left(error) => Future.failed(new IllegalStateException(s"failed to start output tool: $error"))
        case Right((Some(stdout), result)) =>
          result.zip(drain(stdout)).map {
            case (Right(value), (bytes, terminal)) => ScalaOutputEvidence(bytes, terminal, value)
            case (Left(error), _) => throw new IllegalStateException(s"output tool failed: $error")
          }
        case Right((None, _)) => Future.failed(new IllegalStateException("output invocation omitted stdout"))
      }
    }
  }

  override def markerBeforeEof(payload: String): Future[ScalaStreamEvidence] = {
    val release = Promise[Unit]()
    val payloadBytes = payload.getBytes("UTF-8")
    val stdin = new ToolInputStream {
      override val stream: Stream[ByteStreamFailure, Byte] = Stream
        .unfoldAsync(false) { sent =>
          Async.fromFuture(release.future).map(_ => if (sent) None else Some(payloadBytes -> true))
        }(using JvmType.Infer.boxed[Array[Byte]])
        .flatMap(Stream.fromArray)

      override def cancel(): Future[Unit] = Future.successful(())
    }

    ScalaStreamingToolClient().stream("marker-echo", stdin) match {
      case Left(error) => Future.failed(new IllegalStateException(s"failed to start Scala streaming tool: $error"))
      case Right(invocation) =>
        invocation.stdout match {
          case Some(stdout) =>
            stdout.stream.startAsync.toFuture.flatMap { reader =>
              readN(reader, "scala-marker:".length).flatMap {
                case marker if marker.sameElements("scala-marker:".getBytes("UTF-8")) =>
                release.success(())
                val output = readAll(reader, Vector(marker))
                invocation.result.zip(output).flatMap {
                  case (Right(bytesRead), bytes) =>
                    checkNativeCancellation().map(_ => ScalaStreamEvidence(new String(bytes, "UTF-8"), bytesRead))
                  case (Left(error), _) => Future.failed(new IllegalStateException(s"Scala tool failed: $error"))
                }
                case other =>
                  Future.failed(
                    new IllegalStateException(s"expected live Scala marker before stdin EOF, got ${other.toSeq}")
                  )
              }
            }
          case None => Future.failed(new IllegalStateException("streaming invocation omitted stdout"))
        }
    }
  }

  private def checkNativeCancellation(): Future[Unit] =
    List(false, true).foldLeft(Future.successful(())) { (previous, detach) =>
      previous.flatMap { _ =>
        val released = Promise[Unit]()
        val cancelled = Promise[Unit]()
        val input = new ToolInputStream {
          override val stream: Stream[ByteStreamFailure, Byte] = Stream.unfoldAsync(()) { _ =>
            Async.fromFuture(released.future).map(_ => Option.empty[(Byte, Unit)])
          }(using JvmType.Infer.byte)
          override def cancel(): Future[Unit] = {
            cancelled.trySuccess(())
            released.trySuccess(())
            Future.successful(())
          }
        }
        ScalaStreamingToolClient().stream("marker-echo", input) match {
          case Left(error) => Future.failed(new IllegalStateException(s"cancel test failed to start: $error"))
          case Right(invocation) =>
            val output = invocation.stdout.get
            for {
              reader <- output.stream.startAsync.toFuture
              marker <- readN(reader, "scala-marker:".length)
              _ = require(new String(marker, "UTF-8") == "scala-marker:", "cancel test omitted live marker")
              _ = if (detach) invocation.detach()
              _ = invocation.cancel()
              _ <- if (detach) invocation.result.failed.map(error => require(error.isInstanceOf[IllegalStateException] && error.getMessage == "tool result observer detached"))
                else invocation.result.map(result => require(result == Left(ToolError.Rpc(RpcError.Cancelled("tool invocation cancelled"))), s"unexpected cancel result: $result"))
              _ <- cancelled.future
              _ <- output.cancel()
            } yield ()
        }
      }
    }

  override def invalidCommandPathCleanup(): Future[ScalaCleanupEvidence] = {
    val sourceCompletion = Promise[Unit]()
    val sourceCancelled = Promise[Unit]()
    val stdin = new ToolInputStream {
      override val stream: Stream[ByteStreamFailure, Byte] = Stream
        .unfoldAsync(false) { emitted =>
          if (emitted) Async.succeed(None)
          else Async.fromFuture(sourceCompletion.future).map(_ => None)
        }(using JvmType.Infer.byte)

      override def cancel(): Future[Unit] = {
        sourceCancelled.trySuccess(())
        sourceCompletion.trySuccess(())
        Future.successful(())
      }
    }

    ToolRpcClient
      .transport("scala-streaming")
      .start(
        List("missing"),
        IntoSchema[String].toTyped("ignored"),
        Some(stdin),
        stdout = true,
        stderr = false
      ) match {
      case Left(error) => Future.failed(new IllegalStateException(s"failed to start invalid-path invocation: $error"))
      case Right(invocation) =>
        invocation.stdout match {
          case None => Future.failed(new IllegalStateException("invalid-path invocation did not provide stdout"))
          case Some(stdout) =>
            for {
              result <- invocation.result
              terminal <- readTerminal(stdout)
              _ <- sourceCancelled.future
            } yield {
              val error = result match {
                case Left(ToolRpcFailure.RemoteToolError(ToolInvokeError.InvalidCommandPath(path))) =>
                  s"invalid-command-path:${path.mkString("/")}"
                case other => s"unexpected:$other"
              }
              ScalaCleanupEvidence(
                error,
                stdinCancelled = true,
                terminal
              )
            }
        }
    }
  }

  private object End

  private def drain(stream: ToolInputStream): Future[(List[Int], String)] =
    stream.stream.startAsync.toFuture.flatMap(reader => drain(reader, Nil))

  private def drain(reader: Reader.AsyncReader[Byte], bytes: List[Int]): Future[(List[Int], String)] =
    reader.read[Any](End).toFuture
      .flatMap {
        case byte: Byte => drain(reader, bytes :+ (byte & 0xff))
        case _          => Future.successful((bytes, "finished"))
      }
      .recover {
        case error: StreamError =>
          error.value.asInstanceOf[ByteStreamFailure] match {
            case ByteStreamFailure.Failed(message) => (bytes, s"failed:$message")
            case failure                           => throw new IllegalStateException(s"unexpected stdout failure: $failure")
          }
        case error => throw new IllegalStateException(s"unexpected stdout failure: $error")
      }

  private def readN(reader: Reader.AsyncReader[Byte], count: Int): Future[Array[Byte]] = {
    def loop(bytes: Vector[Byte]): Future[Array[Byte]] =
      if (bytes.length == count) Future.successful(bytes.toArray)
      else
        reader.read[Any](End).toFuture.flatMap {
          case byte: Byte => loop(bytes :+ byte)
          case _          => Future.failed(new IllegalStateException("Scala stdout ended before the marker"))
        }
    loop(Vector.empty)
  }

  private def readAll(reader: Reader.AsyncReader[Byte], chunks: Vector[Array[Byte]]): Future[Array[Byte]] =
    reader.read[Any](End).toFuture.flatMap {
      case byte: Byte => readAll(reader, chunks :+ Array(byte))
      case _          => Future.successful(chunks.flatten.toArray)
    }

  private def readTerminal(stdout: ToolInputStream): Future[String] =
    stdout.stream.startAsync.toFuture.flatMap(_.read[Any](End).toFuture).map {
      case _: Byte => "unexpected-chunk:1"
      case _       => "closed"
    }.recover {
      case error: StreamError =>
        error.value.asInstanceOf[ByteStreamFailure] match {
          case ByteStreamFailure.Cancelled         => "cancelled"
          case ByteStreamFailure.Abandoned         => "abandoned"
          case ByteStreamFailure.ResourceExhausted => "resource-exhausted"
          case ByteStreamFailure.Failed(_)         => "failed"
        }
    }
}
