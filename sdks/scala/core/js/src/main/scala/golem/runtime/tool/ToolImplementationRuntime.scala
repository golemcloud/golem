/*
 * Copyright 2024-2026 Golem Cloud
 *
 * Licensed under the Golem Source License v1.1 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://license.golem.cloud/LICENSE
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

package golem.runtime.tool

import golem.FutureInterop
import golem.host.js.tool.{JsByteStreamIterator, JsByteStreamIteratorResult, JsWasiInputStream, JsWasiOutputStream}
import golem.runtime.tool.host.ToolHostApi
import golem.schema.AgentStreamOwnership
import golem.schema.wire.SchemaWire
import golem.tool._
import golem.tool.wire.WitToolError

import scala.collection.mutable
import scala.concurrent.{Future, Promise}
import scala.scalajs.js
import scala.scalajs.js.JSConverters._
import zio.blocks.async.*
import zio.blocks.streams.{JvmType, Stream}

/** The stdin handle of a JS-guest tool invocation. */
final class JsToolInputStream(val underlying: ToolHostApi.RawByteStream) extends ToolInputStream {
  private lazy val iterator                      = underlying.asyncIterator()
  private var cancellation: Option[Future[Unit]] = None

  private[golem] lazy val chunks: Stream[ByteStreamFailure, Array[Byte]] =
    Stream
      .unfoldAsync(()) { _ =>
        Async.fromFuture(
          FutureInterop
            .fromPromise(iterator.next())
            .flatMap { next =>
              if (next.done) Future.successful(None)
              else {
                val item = next.value.asInstanceOf[js.Dynamic]
                item.tag.asInstanceOf[String] match {
                  case "ok" =>
                    Future.successful(
                      Some(Right(item.`val`.asInstanceOf[js.typedarray.Uint8Array].toArray.map(_.toByte)) -> ())
                    )
                  case "err" =>
                    // A failure item is the stream's terminal. Only end-of-stream drops the
                    // component readable end, so close the iterator before surfacing the failure.
                    val failure = JsToolOutputStream.decodeFailure(item.`val`)
                    close().map(_ => Some(Left(failure) -> ()))(ToolInvokerRuntime.executionContext)
                }
              }
            }(ToolInvokerRuntime.executionContext)
        )
      }(using JvmType.Infer.boxed[Either[ByteStreamFailure, Array[Byte]]])
      .flatMap {
        case Right(bytes) => Stream.succeed(bytes)
        case Left(error)  => Stream.fail(error)
      }
      .ensuringAsync(Async.fromFuture(cancel()))

  override lazy val stream: Stream[ByteStreamFailure, Byte] = chunks.flatMap(Stream.fromArray)

  override def cancel(): Future[Unit] =
    synchronized {
      cancellation.getOrElse {
        val result =
          try FutureInterop.fromPromise(iterator.returnIterator()).map(_ => ())(ToolInvokerRuntime.executionContext)
          catch {
            case error: Throwable => Future.failed(error)
          }
        cancellation = Some(result)
        result
      }
    }

  override private[golem] def close(): Future[Unit] =
    cancel().recover { case _ => () }(ToolInvokerRuntime.executionContext)
}

/** An output handle of a JS-guest tool invocation. */
final class JsToolOutputStream(val underlying: ToolHostApi.RawToolOutputWriter) extends ToolOutputStream {
  private implicit val ec: scala.concurrent.ExecutionContext = ToolInvokerRuntime.executionContext
  private var pending                                        = Option.empty[Future[Either[StreamWriteError, Unit]]]
  private var terminal                                       = Option.empty[ByteStreamCloseCause]
  private var completion                                     = Option.empty[Future[Unit]]

  override def write(bytes: Array[Byte]): Future[Either[StreamWriteError, Unit]] =
    perform(None) {
      if (bytes.isEmpty) js.Promise.resolve[Unit](())
      else underlying.write(js.typedarray.Uint8Array.from(bytes.map(b => (b & 0xff).toShort).toJSArray))
    }

  override def finish(): Future[Either[StreamWriteError, Unit]] =
    perform(Some(ByteStreamCloseCause.Finished))(underlying.finish())

  override def fail(reason: ByteStreamFailure): Future[Either[StreamWriteError, Unit]] =
    perform(Some(ByteStreamCloseCause.Failed(reason)))(underlying.fail(encodeFailure(reason)))

  private[golem] def finishInvocation(): Future[Unit] =
    completeInvocation(ByteStreamCloseCause.Finished)

  private[golem] def failInvocation(error: Throwable): Future[Unit] =
    completeInvocation(ByteStreamCloseCause.Failed(ByteStreamFailure.Failed(String.valueOf(error.getMessage))))

  private def completeInvocation(selection: ByteStreamCloseCause): Future[Unit] =
    completion.getOrElse {
      val completed = Promise[Unit]()
      completion = Some(completed.future)
      val finished = pending
        .getOrElse(Future.successful(Right(())))
        .flatMap { _ =>
          if (terminal.isDefined) Future.successful(Right(()))
          else
            selection match {
              case ByteStreamCloseCause.Finished =>
                start(Some(selection))(underlying.finish())
              case ByteStreamCloseCause.Failed(reason) =>
                start(Some(selection))(underlying.fail(encodeFailure(reason)))
              case ByteStreamCloseCause.ConsumerCancelled =>
                Future.successful(Right(()))
            }
        }
        .flatMap {
          case Right(_) | Left(StreamWriteError.Closed(_)) => Future.successful(())
          case Left(error)                                 => Future.failed(new IllegalStateException(s"tool stdout terminal failed: $error"))
        }
      finished.transformWith { result =>
        terminal = terminal.orElse(Some(ByteStreamCloseCause.Failed(ByteStreamFailure.Abandoned)))
        JsToolOutputStream.dispose(underlying)
        Future.fromTry(result)
      }.onComplete(completed.complete)
      completed.future
    }

  private def perform(selection: Option[ByteStreamCloseCause])(
    promise: => js.Promise[Unit]
  ): Future[Either[StreamWriteError, Unit]] =
    if (pending.isDefined || (completion.isDefined && terminal.isEmpty))
      Future.successful(Left(StreamWriteError.ConcurrentOperation))
    else if (completion.isDefined)
      Future.successful(Left(StreamWriteError.Closed(terminal.get)))
    else
      terminal match {
        case Some(cause) if selection.contains(cause) => Future.successful(Right(()))
        case Some(cause)                              => Future.successful(Left(StreamWriteError.Closed(cause)))
        case None                                     => start(selection)(promise)
      }

  private def start(selection: Option[ByteStreamCloseCause])(
    promise: => js.Promise[Unit]
  ): Future[Either[StreamWriteError, Unit]] = {
    val completed = Promise[Either[StreamWriteError, Unit]]()
    pending = Some(completed.future)
    call(promise).onComplete { result =>
      pending = None
      result.foreach {
        case Right(_)                                   => terminal = terminal.orElse(selection)
        case Left(StreamWriteError.Closed(cause))       => terminal = Some(cause)
        case Left(StreamWriteError.ConcurrentOperation) => ()
      }
      completed.complete(result)
    }
    completed.future
  }

  private def call(promise: => js.Promise[Unit]): Future[Either[StreamWriteError, Unit]] =
    try
      FutureInterop
        .fromPromise(promise)
        .map(_ => Right(()): Either[StreamWriteError, Unit])(ToolInvokerRuntime.executionContext)
        .recoverWith { case error: js.JavaScriptException =>
          ToolHostApi
            .decodeStreamWriteError(error.exception)
            .fold(Future.failed[Either[StreamWriteError, Unit]](error))(value => Future.successful(Left(value)))
        }(ToolInvokerRuntime.executionContext)
    catch {
      case error: js.JavaScriptException =>
        ToolHostApi
          .decodeStreamWriteError(error.exception)
          .fold(Future.failed[Either[StreamWriteError, Unit]](error))(value => Future.successful(Left(value)))
      case error: Throwable => Future.failed(error)
    }

  private def encodeFailure(failure: ByteStreamFailure): js.Any = failure match {
    case ByteStreamFailure.Cancelled         => js.Dynamic.literal(tag = "cancelled")
    case ByteStreamFailure.Abandoned         => js.Dynamic.literal(tag = "abandoned")
    case ByteStreamFailure.ResourceExhausted => js.Dynamic.literal(tag = "resource-exhausted")
    case ByteStreamFailure.Failed(message)   => js.Dynamic.literal(tag = "failed", `val` = message)
  }

  override private[golem] def close(): Future[Unit] = finishInvocation()
}
object JsToolOutputStream {
  private[golem] def dispose(writer: ToolHostApi.RawToolOutputWriter): Unit = {
    val symbol  = js.Dynamic.global.Symbol.selectDynamic("dispose")
    val release = js.Dynamic.global.Reflect.applyDynamic("get")(writer, symbol)
    release.applyDynamic("call")(writer)
    ()
  }

  def decodeFailure(value: js.Dynamic): ByteStreamFailure = value.tag.asInstanceOf[String] match {
    case "cancelled"          => ByteStreamFailure.Cancelled
    case "abandoned"          => ByteStreamFailure.Abandoned
    case "resource-exhausted" => ByteStreamFailure.ResourceExhausted
    case "failed"             => ByteStreamFailure.Failed(value.`val`.asInstanceOf[String])
    case other                => ByteStreamFailure.Failed(s"unknown byte-stream failure: $other")
  }
}

/** Adapts the middleware ABI's byte-item stdin stream. */
final class JsMiddlewareInputStream(val underlying: JsWasiInputStream) extends ToolMiddlewareInputHandle {
  private val lifecycle = new JsMiddlewareStreamLifecycle(() => underlying.asyncIterator())

  override private[golem] def close(): Future[Unit] = lifecycle.close()
}

/** Adapts a middleware ABI byte-item output stream. */
final class JsMiddlewareOutputStream(
  val underlying: JsWasiOutputStream,
  completion: Future[Unit] = Future.successful(())
) extends ToolMiddlewareOutputHandle {
  private val lifecycle = new JsMiddlewareStreamLifecycle(() => underlying.asyncIterator())

  override private[golem] def close(): Future[Unit] = lifecycle.close()
  override private[golem] def drained: Future[Unit] = completion
}

object JsMiddlewareOutputStream {
  private[golem] def buffered(source: JsWasiOutputStream): JsMiddlewareOutputStream = {
    val buffer = new JsMiddlewareOutputBuffer(source)
    new JsMiddlewareOutputStream(buffer.stream, buffer.completion)
  }
}

private final class JsMiddlewareOutputBuffer(source: JsWasiOutputStream) {
  private implicit val ec: scala.concurrent.ExecutionContext = ToolInvokerRuntime.executionContext

  private val sourceIterator = source.asyncIterator()
  private val queued         = mutable.Queue.empty[js.Any]
  private val waiting        = mutable.Queue.empty[Promise[JsByteStreamIteratorResult]]
  private val completed      = Promise[Unit]()
  private var terminal       = false
  private var terminalError  = Option.empty[Throwable]
  private var consumerClosed = false

  val completion: Future[Unit] = completed.future

  val stream: JsWasiOutputStream = {
    val iterator = js.Dynamic.literal(
      "next"   -> js.Any.fromFunction0(() => next()),
      "return" -> js.Any.fromFunction0(() => closeConsumer())
    )
    val value = js.Dynamic.literal()
    js.Dynamic.global.Reflect.applyDynamic("set")(
      value,
      js.Dynamic.global.Symbol.selectDynamic("asyncIterator"),
      js.Any.fromFunction0(() => iterator)
    )
    value.asInstanceOf[JsWasiOutputStream]
  }

  pull()

  private def next(): js.Promise[JsByteStreamIteratorResult] = synchronized {
    if (queued.nonEmpty)
      js.Promise.resolve(item(queued.dequeue()))
    else if (consumerClosed)
      js.Promise.resolve(done)
    else if (terminalError.nonEmpty)
      js.Promise.reject(terminalError.get)
    else if (terminal)
      js.Promise.resolve(done)
    else {
      val result = Promise[JsByteStreamIteratorResult]()
      waiting.enqueue(result)
      FutureInterop.toPromise(result.future)
    }
  }

  private def closeConsumer(): js.Promise[JsByteStreamIteratorResult] = synchronized {
    consumerClosed = true
    terminal = true
    queued.clear()
    while (waiting.nonEmpty) waiting.dequeue().trySuccess(done)
    val returnFn = sourceIterator.asInstanceOf[js.Dynamic].selectDynamic("return")
    val closed   =
      if (js.typeOf(returnFn) == "function")
        FutureInterop
          .fromPromise(
            returnFn
              .applyDynamic("call")(sourceIterator)
              .asInstanceOf[js.Promise[js.Any]]
          )
          .map(_ => ())
      else Future.successful(())
    FutureInterop.toPromise(
      closed.transform { outcome =>
        completed.tryComplete(outcome)
        outcome.map(_ => done)
      }
    )
  }

  private def pull(): Unit =
    FutureInterop.fromPromise(sourceIterator.next()).onComplete {
      case _ if consumerClosed                   => ()
      case scala.util.Success(next) if next.done => finish()
      case scala.util.Success(next)              =>
        val value = next.value
        emit(value)
        if (isFailure(value)) finish() else pull()
      case scala.util.Failure(error) => fail(error)
    }

  private def emit(value: js.Any): Unit = synchronized {
    if (!consumerClosed) {
      if (waiting.nonEmpty) waiting.dequeue().trySuccess(item(value))
      else queued.enqueue(value)
    }
  }

  private def finish(): Unit = synchronized {
    if (!terminal) {
      terminal = true
      while (waiting.nonEmpty) waiting.dequeue().trySuccess(done)
      completed.trySuccess(())
    }
  }

  private def fail(error: Throwable): Unit = synchronized {
    if (!terminal) {
      terminal = true
      terminalError = Some(error)
      while (waiting.nonEmpty) waiting.dequeue().tryFailure(error)
      completed.tryFailure(error)
    }
  }

  private def isFailure(value: js.Any): Boolean =
    try value.asInstanceOf[js.Dynamic].tag.asInstanceOf[String] == "err"
    catch { case _: Throwable => false }

  private def item(value: js.Any): JsByteStreamIteratorResult =
    js.Dynamic.literal("done" -> false, "value" -> value).asInstanceOf[JsByteStreamIteratorResult]

  private def done: JsByteStreamIteratorResult =
    js.Dynamic.literal("done" -> true).asInstanceOf[JsByteStreamIteratorResult]
}

private final class JsMiddlewareStreamLifecycle(iterator: () => JsByteStreamIterator) {
  private implicit val ec: scala.concurrent.ExecutionContext =
    golem.concurrent.GolemExecutionContext.global

  private var closed: Option[Future[Unit]] = None

  def close(): Future[Unit] =
    closed.getOrElse {
      val result =
        try {
          val rawIterator = iterator()
          val returnFn    = rawIterator.asInstanceOf[js.Dynamic].selectDynamic("return")
          if (js.typeOf(returnFn) == "function")
            FutureInterop
              .fromPromise(
                returnFn
                  .applyDynamic("call")(rawIterator)
                  .asInstanceOf[js.Promise[js.Any]]
              )
              .map(_ => ())
              .recover { case _ => () }
          else Future.successful(())
        } catch {
          case _: Throwable => Future.successful(())
        }
      closed = Some(result)
      result
    }
}

/**
 * Registers macro-generated tool implementations into the [[ToolRegistry]],
 * adapting the platform-neutral invocation surface to the registry's wire
 * types.
 */
private[golem] object ToolImplementationRuntime {

  private implicit val ec: scala.concurrent.ExecutionContext =
    ToolInvokerRuntime.executionContext

  def registerWire(handle: WireToolImplementation): Unit =
    ToolRegistry.registerWire(
      handle,
      (path, input, stdin, stdout, stderr, context) =>
        handle
          .invoke(path, WireToolInput(input.value, stdin, stdout, stderr, context))
          .map { outcome =>
            try {
              val tool = ToolReflection.fromWire(handle.descriptor)
              validateReturned(
                tool,
                path,
                outcome.left
                  .map(errorFromWire)
                  .map(value => ToolInvokeResult(value.map(SchemaWire.typedSchemaValueFromWit)))
              )
            } catch {
              case scala.util.control.NonFatal(error)
                  if !error.isInstanceOf[java.util.concurrent.CancellationException] =>
                Left(WitToolError.InvalidResult(String.valueOf(error.getMessage)))
            }
          }
    )

  def register(handle: ToolImplementationHandle): Unit = {
    val ctx      = new ToolBuildCtx
    val extended = handle.descriptor(ctx) match {
      case Right(tool) => tool
      case Left(error) =>
        throw new IllegalArgumentException(s"tool descriptor build failed: ${error.message}")
    }
    ToolRegistry.registerInvoker(extended, adaptHandler(extended, handle))
  }

  private[tool] def adaptHandler(
    tool: ExtendedToolType,
    handle: ToolImplementationHandle
  ): ToolRegistry.ToolInvoker =
    (commandPath, wireInput, stdin, stdout, stderr, context) => {
      val decoded =
        try Right(SchemaWire.typedSchemaValueFromWit(wireInput))
        catch {
          case t: Throwable =>
            Left(ToolInvokeError.InvalidInput(s"malformed invocation input: ${String.valueOf(t.getMessage)}"))
        }
      val invoked = decoded match {
        case Left(error)  => Future.successful(Left(error))
        case Right(input) =>
          val env     = new JsToolInvokeEnv(stdout, stderr)
          val handler = ToolInvokerRuntime.handler(tool, handle, env)
          handler
            .invoke(
              commandPath,
              input,
              stdin,
              context
            )
      }
      invoked.map(outcome => validateReturned(tool, commandPath, outcome))
    }

  private def validateReturned(
    tool: ExtendedToolType,
    path: List[String],
    outcome: Either[ToolInvokeError[golem.schema.TypedSchemaValue], ToolInvokeResult]
  ): Either[WitToolError, ToolInvocationResult] = {
    def releaseReturned(): Unit = outcome match {
      case Right(result)                                    => result.result.foreach(value => SchemaWire.releaseOwned(value.value))
      case Left(ToolInvokeError.UnknownToolError(_, value)) => SchemaWire.releaseOwned(value.value)
      case Left(ToolInvokeError.Tool(value))                => SchemaWire.releaseOwned(value.value)
      case _                                                => ()
    }
    try {
      val checked = tool.commandIndexByPath(path) match {
        case Some(index) =>
          ToolMiddlewareInvokerRuntime.validateOutcome(
            tool,
            index,
            outcome.map(result => ToolMiddlewareResult(result.result, None, None)),
            validateOutputs = false
          )
        case None => outcome.map(result => ToolMiddlewareResult(result.result, None, None))
      }
      checked match {
        case Left(_: ToolInvokeError.InvalidResult) => releaseReturned()
        case _                                      => ()
      }
      checked.left
        .map(errorToWire)
        .map(result => ToolInvocationResult(result.result.map(SchemaWire.typedSchemaValueToWit)))
    } catch {
      case scala.util.control.NonFatal(error) if !error.isInstanceOf[java.util.concurrent.CancellationException] =>
        AgentStreamOwnership.cleanup { releaseReturned(); Future.successful(()) }
        Left(WitToolError.InvalidResult(String.valueOf(error.getMessage)))
    }
  }

  private[tool] def errorToWire(error: ToolInvokeError[golem.schema.TypedSchemaValue]): WitToolError =
    ToolInvokeError.toWire(error)

  private[tool] def errorFromWire(error: WitToolError): ToolInvokeError[golem.schema.TypedSchemaValue] =
    ToolInvokeError.fromWire(error)

  /**
   * The JS-guest tool invocation environment: sibling tool lookup goes through
   * the [[ToolRegistry]] and forwards the invocation's directional stream
   * capabilities.
   */
  private[golem] final class JsToolInvokeEnv(
    val stdout: Option[ToolOutputStream],
    val stderr: Option[ToolOutputStream]
  ) extends ToolInvokeEnv {

    def invokerFor(toolName: String): Option[ToolInvokeHandler] =
      ToolRegistry.getInvoker(toolName).map { registryInvoker =>
        new ToolInvokeHandler {
          def invoke(
            commandPath: List[String],
            input: golem.schema.TypedSchemaValue,
            stdin: Option[ToolInputStream],
            context: golem.InvocationContext
          ): Future[Either[ToolInvokeError[golem.schema.TypedSchemaValue], ToolInvokeResult]] =
            val forwardedStdin = stdin match {
              case Some(stream: JsToolInputStream) => Right(Some(stream: ToolInputStream))
              case None                            => Right(None)
              case Some(_)                         => Left(ToolInvokeError.InvalidInput("unsupported nested stdin stream"))
            }
            forwardedStdin match {
              case Left(error)  => Future.successful(Left(error))
              case Right(value) =>
                registryInvoker(
                  commandPath,
                  SchemaWire.typedSchemaValueToWit(input),
                  value,
                  stdout.collect { case stream: JsToolOutputStream => stream: ToolOutputStream },
                  stderr.collect { case stream: JsToolOutputStream => stream: ToolOutputStream },
                  context
                ).map {
                  case Right(result) =>
                    Right(
                      ToolInvokeResult(
                        result.result.map(SchemaWire.typedSchemaValueFromWit),
                        None,
                        None
                      )
                    )
                  case Left(error) => Left(errorFromWire(error))
                }
            }
        }
      }

    def extendedToolFor(toolName: String): Option[ExtendedToolType] =
      ToolRegistry.getExtendedTool(toolName)
  }
}
