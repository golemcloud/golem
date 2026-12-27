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

package golem.runtime.tool.client

import golem.{Datetime, FutureInterop, InvocationId}
import golem.host.SchemaWireInterop
import golem.host.js.tool.JsInvocationResult
import golem.host.js.schema.JsTypedSchemaValue
import golem.runtime.tool.JsToolInputStream
import golem.runtime.rpc.{Invocation, AgentRpcError, AgentRpcException}
import golem.runtime.rpc.host.WasmRpcApi
import golem.runtime.tool.host.{ImportCancellation, ToolHostApi}
import golem.schema.{AgentStreamOwnership, TypedSchemaValue}
import golem.schema.wire.{SchemaWire, WitTypedSchemaValue}
import golem.tool._

import scala.concurrent.{Future, Promise}
import scala.scalajs.js
import scala.scalajs.js.JSConverters._
import scala.util.{Failure, Success, Try}
import zio.blocks.async.*
import zio.blocks.streams.internal.StreamError

/**
 * Entry point generated typed tool clients use to obtain the RPC transport of
 * one remote tool.
 */
object ToolRpcClient {
  private implicit val ec: scala.concurrent.ExecutionContext = ToolInvokerRuntime.executionContext

  /** A transport bound to one remote tool name. */
  def transport(toolName: String): ToolRpcTransport =
    tryTransport(toolName) match {
      case Right(transport) => transport
      case Left(failure)    => throw new ToolRpcConstructionException(failure)
    }

  def tryTransport(toolName: String): Either[ToolRpcFailure, ToolRpcTransport] =
    try Right(new JsToolRpcTransport(ToolHostApi.RawToolRpc.create(toolName)))
    catch {
      case js.JavaScriptException(error)      => Left(ToolHostApi.decodeRpcFailure(error))
      case scala.util.control.NonFatal(error) =>
        Left(ToolRpcFailure.ProtocolError(String.valueOf(error.getMessage)))
    }

  /**
   * Accepts independent work. A client that knows the declared result of the
   * command passes `result`; without it, each awaited result brings its schema.
   */
  def trigger[E](
    toolName: String,
    commandPath: List[String],
    input: TypedSchemaValue,
    stdin: Option[ToolInputStream],
    result: Option[ToolResultDecoder],
    decodeError: NamedToolError => Either[String, E]
  ): Future[Either[ToolError[E], Invocation[Either[ToolError[E], ToolInvokeResult]]]] =
    accept(
      toolName,
      commandPath,
      SchemaWire.typedSchemaValueToWit(input),
      stdin,
      None,
      ToolHostApi.decodeRpcFailure,
      ToolRpcFailure.ProtocolError(_)
    )
      .map(_.left.map(mapModelFailure(_, decodeError)).map(modelHandle(_, result, decodeError)))

  /** [[trigger]] that starts no earlier than `at`. */
  def schedule[E](
    toolName: String,
    at: Datetime,
    commandPath: List[String],
    input: TypedSchemaValue,
    result: Option[ToolResultDecoder],
    decodeError: NamedToolError => Either[String, E]
  ): Future[Either[ToolError[E], Invocation[Either[ToolError[E], ToolInvokeResult]]]] =
    accept(
      toolName,
      commandPath,
      SchemaWire.typedSchemaValueToWit(input),
      None,
      Some(at),
      ToolHostApi.decodeRpcFailure,
      ToolRpcFailure.ProtocolError(_)
    )
      .map(_.left.map(mapModelFailure(_, decodeError)).map(modelHandle(_, result, decodeError)))

  /** Rebuilds a tool handle without submitting work or making a remote call. */
  def get[E](
    id: InvocationId,
    result: Option[ToolResultDecoder],
    decodeError: NamedToolError => Either[String, E]
  ): Invocation[Either[ToolError[E], ToolInvokeResult]] =
    modelHandle(WasmRpcApi.getInvocation(id), result, decodeError)

  /**
   * Applies the external generated client's codec without changing handle
   * identity.
   */
  def decodeInvocation[E, A](handle: Invocation[Either[ToolError[E], ToolInvokeResult]])(
    decode: ToolInvokeResult => Either[ToolError[E], A]
  ): Invocation[Either[ToolError[E], A]] =
    mapAccepted(handle)(result => result.result.foreach(value => SchemaWire.releaseOwned(value.value)))(
      _.flatMap(decode)
    )

  private[golem] def mapAccepted[E, A, B](handle: Invocation[Either[ToolError[E], A]])(discard: A => Unit)(
    decode: Either[ToolError[E], A] => Either[ToolError[E], B]
  ): Invocation[Either[ToolError[E], B]] = handle.mapResult { terminal =>
    ownedTerminal(terminal match {
      case Right(value)                                                   => discard(value)
      case Left(ToolError.Tool(error: NamedToolError))                    => SchemaWire.releaseOwned(error.payload.value)
      case Left(ToolError.UnknownToolError(_, payload))                   => SchemaWire.releaseOwned(payload.value)
      case Left(ToolError.Rpc(RpcError.RemoteAgent(_, _, Some(payload)))) => SchemaWire.releaseOwned(payload.value)
      case _                                                              => ()
    })(decode(terminal))
  }

  private def ownedTerminal[E, A](discard: => Unit)(decode: => Either[ToolError[E], A]): Either[ToolError[E], A] = {
    val ownership       = new AgentStreamOwnership
    def release(): Unit = {
      AgentStreamOwnership.cleanup { discard; Future.successful(()) }
      AgentStreamOwnership.cleanup(ownership.close())
    }
    try {
      val result = AgentStreamOwnership.capture(ownership)(decode)
      result match {
        case Right(_) | Left(ToolError.Tool(_)) | Left(ToolError.UnknownToolError(_, _)) |
            Left(ToolError.RemoteTool(_)) | Left(ToolError.Rpc(RpcError.RemoteAgent(_, _, Some(_)))) =>
          ownership.handoff()
        case _ => release()
      }
      result
    } catch {
      case scala.util.control.NonFatal(error) => release(); throw error
    }
  }

  private def mapModelFailure[E](failure: ToolRpcFailure, decode: NamedToolError => Either[String, E]): ToolError[E] =
    ownedTerminal[E, Nothing](failure match {
      case ToolRpcFailure.Shared(RpcError.RemoteAgent(_, _, Some(payload)))             => SchemaWire.releaseOwned(payload.value)
      case ToolRpcFailure.RemoteToolError(ToolInvokeError.UnknownToolError(_, payload)) =>
        SchemaWire.releaseOwned(payload.value)
      case ToolRpcFailure.RemoteToolError(ToolInvokeError.Tool(payload)) => SchemaWire.releaseOwned(payload.value)
      case _                                                             => ()
    })(Left(ToolClientRuntime.mapRpcFailure(failure, decode))).swap.toOption.get

  private def mapWireFailure[E](
    failure: WireToolRpcFailure,
    decode: WireCustomToolError => Either[String, E]
  ): ToolError[E] =
    ownedTerminal[E, Nothing](failure match {
      case WireToolRpcFailure.Shared(RpcError.RemoteAgent(_, _, Some(payload))) =>
        SchemaWire.releaseOwned(payload.value)
      case WireToolRpcFailure.RemoteToolError(error) =>
        SchemaWire.releaseOwned(SchemaWire.typedSchemaValueFromWit(error.payload).value)
      case _ => ()
    })(Left(WireToolClientRuntime.mapFailure(failure, decode))).swap.toOption.get

  def completeAcceptance[E, A](call: Future[Either[ToolError[E], Invocation[Either[ToolError[E], ToolInvokeResult]]]])(
    decode: ToolInvokeResult => Either[ToolError[E], A]
  ): Future[Either[ToolError[E], Invocation[Either[ToolError[E], A]]]] = call.map(_.map(decodeInvocation(_)(decode)))

  def triggerWire[E, A](
    toolName: String,
    commandPath: List[String],
    input: Either[ToolError[Nothing], WitTypedSchemaValue],
    stdin: Option[ToolInputStream],
    result: ToolResultDecoder,
    decodeError: WireCustomToolError => Either[String, E]
  )(
    decode: WireToolInvokeResult => Either[ToolError[E], A]
  ): Future[Either[ToolError[E], Invocation[Either[ToolError[E], A]]]] =
    acceptWire(toolName, commandPath, input, stdin, None, result, decodeError)(decode)

  def scheduleWire[E, A](
    toolName: String,
    at: Datetime,
    commandPath: List[String],
    input: Either[ToolError[Nothing], WitTypedSchemaValue],
    result: ToolResultDecoder,
    decodeError: WireCustomToolError => Either[String, E]
  )(
    decode: WireToolInvokeResult => Either[ToolError[E], A]
  ): Future[Either[ToolError[E], Invocation[Either[ToolError[E], A]]]] =
    acceptWire(toolName, commandPath, input, None, Some(at), result, decodeError)(decode)

  def getWire[E, A](id: InvocationId, result: ToolResultDecoder, decodeError: WireCustomToolError => Either[String, E])(
    decode: WireToolInvokeResult => Either[ToolError[E], A]
  ): Invocation[Either[ToolError[E], A]] = wireHandle(WasmRpcApi.getInvocation(id), result, decodeError)(decode)

  private def acceptWire[E, A](
    toolName: String,
    path: List[String],
    input: Either[ToolError[Nothing], WitTypedSchemaValue],
    stdin: Option[ToolInputStream],
    at: Option[Datetime],
    result: ToolResultDecoder,
    decodeError: WireCustomToolError => Either[String, E]
  )(
    decode: WireToolInvokeResult => Either[ToolError[E], A]
  ): Future[Either[ToolError[E], Invocation[Either[ToolError[E], A]]]] =
    input match {
      case Left(error)  => Future.successful(Left(error))
      case Right(value) =>
        accept(
          toolName,
          path,
          value,
          stdin,
          at,
          ToolHostApi.decodeWireRpcFailure,
          WireToolRpcFailure.ProtocolError(_)
        ).map {
          case Left(error) => Left(mapWireFailure(error, decodeError))
          case Right(raw)  => Right(wireHandle(raw, result, decodeError)(decode))
        }
    }

  private def accept[Failure](
    toolName: String,
    path: List[String],
    input: => WitTypedSchemaValue,
    stdin: Option[ToolInputStream],
    at: Option[Datetime],
    decodeFailure: Any => Failure,
    protocol: String => Failure
  ): Future[Either[Failure, WasmRpcApi.RawInvocation]] = {
    val constructed = Try(ToolHostApi.RawToolRpc.create(toolName)).fold(Future.failed, Future.successful)
    constructed.flatMap { rpc =>
      val original = input
      SchemaWireInterop.typedToJsAsync(original).flatMap { value =>
        val endpoints      = new ToolEndpointOwnership
        val stdinEndpoints =
          if (at.isDefined) Future.successful(None)
          else
            ToolRpcEndpoints.stdin(stdin).recoverWith { case error =>
              AgentStreamOwnership.cleanup {
                SchemaWireInterop.returnCapabilityHandles(original.value, value.value); Future.successful(())
              }
              Future.failed(error)
            }
        stdinEndpoints.flatMap { prepared =>
          var transferred  = false
          var startingPump = false
          try {
            val imported = at match {
              case Some(time) => rpc.schedule(WasmRpcApi.datetimeToJs(time), path.toJSArray, value)
              case None       =>
                prepared.foreach(e => endpoints.own(e._2))
                prepared.foreach { case (writer, _, closed) =>
                  startingPump = true
                  new JsToolRpcTransport(rpc).pump(stdin.get, writer, closed)
                  startingPump = false
                }
                rpc.trigger(path.toJSArray, value, prepared.map(_._2).orUndefined)
            }
            transferred = true
            endpoints.moved()
            FutureInterop.fromPromise(imported)
          } finally {
            if (!transferred) {
              AgentStreamOwnership.cleanup {
                SchemaWireInterop.returnCapabilityHandles(original.value, value.value); Future.successful(())
              }
              endpoints.close()
              if (startingPump) stdin.foreach(source => AgentStreamOwnership.cleanup(source.cancel()))
            }
          }
        }
      }
    }.map[Either[Failure, WasmRpcApi.RawInvocation]](Right(_)).recover {
      case js.JavaScriptException(error)      => Left(decodeFailure(error))
      case scala.util.control.NonFatal(error) => Left(protocol(String.valueOf(error.getMessage)))
    }
  }

  private def awaitTool(
    raw: WasmRpcApi.RawInvocation,
    result: Option[ToolResultDecoder]
  ): Future[Option[JsTypedSchemaValue]] =
    result.fold(FutureInterop.fromPromise(raw.await_()).map(toolOutput))(_.awaitResult(raw))

  private def toolOutput(output: WasmRpcApi.RawInvocationOutput): Option[JsTypedSchemaValue] =
    if (output.tag == "tool") output.value.asInstanceOf[js.UndefOr[JsTypedSchemaValue]].toOption
    else throw AgentRpcException(AgentRpcError.Protocol(s"expected a tool invocation output, got ${output.tag}"))

  private def modelHandle[E](
    raw: WasmRpcApi.RawInvocation,
    result: Option[ToolResultDecoder],
    decodeError: NamedToolError => Either[String, E]
  ) =
    Invocation.fromHostDecoded(raw, awaitTool(raw, result))(
      output => {
        var payload = Option.empty[TypedSchemaValue]
        Future.successful(ownedTerminal(payload.foreach(value => SchemaWire.releaseOwned(value.value))) {
          Right(
            ToolInvokeResult(
              output.map { value =>
                val lifted = SchemaWire.typedSchemaValueFromWit(SchemaWireInterop.typedFromJs(value))
                payload = Some(lifted)
                lifted
              }
            )
          )
        })
      },
      error => terminalFailure(error)(mapModelFailure(ToolHostApi.decodeRpcFailure(error), decodeError))
    )

  private def wireHandle[E, A](
    raw: WasmRpcApi.RawInvocation,
    result: ToolResultDecoder,
    decodeError: WireCustomToolError => Either[String, E]
  )(
    decode: WireToolInvokeResult => Either[ToolError[E], A]
  ): Invocation[Either[ToolError[E], A]] = Invocation.fromHostDecoded(raw, awaitTool(raw, Some(result)))(
    output => {
      var payload = Option.empty[WitTypedSchemaValue]
      Future.successful(
        ownedTerminal(
          payload.foreach(value => SchemaWire.releaseOwned(SchemaWire.typedSchemaValueFromWit(value).value))
        ) {
          decode(
            WireToolInvokeResult(
              output.map { value =>
                val lifted = SchemaWireInterop.typedFromJs(value)
                payload = Some(lifted)
                lifted
              }
            )
          )
        }
      )
    },
    error => terminalFailure(error)(mapWireFailure(ToolHostApi.decodeWireRpcFailure(error), decodeError))
  )

  private def terminalFailure[E, A](error: Any)(decode: => ToolError[E]): Future[Either[ToolError[E], A]] = {
    val rpc = WasmRpcApi.decodeRpcError(error)
    if (rpc.kind == "remote-tool-error") Future.successful(Left(decode))
    else Future.failed(AgentRpcException(AgentRpcError.fromRpcError(rpc)))
  }

  def wireTransport(toolName: String): WireToolRpcTransport =
    try new JsWireToolRpcTransport(ToolHostApi.RawToolRpc.create(toolName))
    catch {
      case js.JavaScriptException(error) =>
        throw new ToolRpcConstructionException(ToolHostApi.decodeRpcFailure(error))
      case scala.util.control.NonFatal(error) =>
        throw new ToolRpcConstructionException(
          ToolRpcFailure.ProtocolError(String.valueOf(error.getMessage))
        )
    }
}

private[golem] final class JsWireToolRpcTransport(
  rpc: ToolHostApi.RawToolRpc,
  encode: WitTypedSchemaValue => Future[JsTypedSchemaValue] = SchemaWireInterop.typedToJsAsync,
  createOutput: () => Future[(ToolHostApi.RawToolOutput, ToolHostApi.RawByteStream)] = () => ToolHostApi.createOutput()
) extends WireToolRpcTransport {
  private implicit val ec: scala.concurrent.ExecutionContext = ToolInvokerRuntime.executionContext

  def start(
    commandPath: List[String],
    input: WitTypedSchemaValue,
    stdin: Option[ToolInputStream],
    stdout: Boolean,
    stderr: Boolean
  ): Either[WireToolRpcFailure, WireToolRpcStarted] = {
    val lease     = new ToolResultObserver[Either[WireToolRpcFailure, WireToolInvokeResult]]
    val endpoints = new ToolEndpointOwnership
    try {
      def output() = createOutput().map { pair => endpoints.own(pair._1); pair }
      // The host creates each endpoint in turn; the returned streams read once it exists.
      val stdoutEndpoints = ToolRpcEndpoints.output(stdout, Future.successful(()), () => output())
      val stderrEndpoints = ToolRpcEndpoints.output(stderr, stdoutEndpoints, () => output())
      val stdoutStream    = ToolRpcEndpoints.stream(stdout, stdoutEndpoints)
      val stderrStream    = ToolRpcEndpoints.stream(stderr, stderrEndpoints)
      val pumpTransport   = new JsToolRpcTransport(rpc)
      val encoded         = stderrEndpoints.flatMap(_ => encode(input)).recoverWith { case error =>
        Future.sequence((stdoutStream.toList ++ stderrStream.toList).map(_.close())).flatMap(_ => Future.failed(error))
      }
      val result = for {
        jsInput         <- encoded
        stdoutEndpoints <- stdoutEndpoints
        stderrEndpoints <- stderrEndpoints
        stdinEndpoints  <- Future
                            .fromTry(Try(lease.checkCancellation()))
                            .flatMap(_ => ToolRpcEndpoints.stdin(stdin))
                            .map { prepared =>
                              prepared.foreach(e => endpoints.own(e._2))
                              prepared.foreach { case (writer, _, closed) =>
                                pumpTransport.pump(stdin.get, writer, closed)
                              }
                              prepared
                            }
                            .recoverWith { case scala.util.control.NonFatal(error) =>
                              SchemaWireInterop.returnCapabilityHandles(input.value, jsInput.value)
                              Future.failed(error)
                            }
        observed <- {
          val started = lease.invoke(
            rpc.invokeAndAwait(
              commandPath.toJSArray,
              jsInput,
              stdinEndpoints.map(_._2).orUndefined,
              stdoutEndpoints.map(_._1).orUndefined,
              stderrEndpoints.map(_._1).orUndefined
            )
          )
          endpoints.moved()
          lease.observe(started)(
            value => Right(WireToolInvokeResult(value.result.toOption.map(SchemaWireInterop.typedFromJs))),
            {
              case js.JavaScriptException(error) => Left(ToolHostApi.decodeWireRpcFailure(error))
              case scala.util.control.NonFatal(error)
                  if !error.isInstanceOf[java.util.concurrent.CancellationException] =>
                Left(
                  WireToolRpcFailure.ProtocolError(s"failed to decode tool result: ${String.valueOf(error.getMessage)}")
                )
              case error => throw error
            },
            {
              case Left(WireToolRpcFailure.Shared(RpcError.RemoteAgent(_, _, Some(_)))) => true
              case Right(_) | Left(WireToolRpcFailure.RemoteToolError(_))               => true
              case _                                                                    => false
            },
            {
              case Left(WireToolRpcFailure.Shared(RpcError.RemoteAgent(_, _, Some(payload)))) =>
                SchemaWire.releaseOwned(payload.value)
              case Right(result) =>
                result.result.foreach(value => SchemaWire.releaseOwned(SchemaWire.typedSchemaValueFromWit(value).value))
              case Left(WireToolRpcFailure.RemoteToolError(error)) =>
                SchemaWire.releaseOwned(SchemaWire.typedSchemaValueFromWit(error.payload).value)
              case _ => ()
            }
          )
        }
      } yield observed
      val settled = result.andThen { case _ => endpoints.close() }.recover {
        case js.JavaScriptException(error) => Left(ToolHostApi.decodeWireRpcFailure(error))
        case scala.util.control.NonFatal(error)
            if !error.isInstanceOf[java.util.concurrent.CancellationException] && !error
              .isInstanceOf[ToolResultDetached] =>
          Left(WireToolRpcFailure.ProtocolError(s"failed to encode tool input: ${String.valueOf(error.getMessage)}"))
      }
      settled.onComplete(lease.complete)
      Right(
        WireToolRpcStarted(
          stdoutStream,
          stderrStream,
          lease.result,
          () => lease.cancel(),
          () => lease.detach()
        )
      )
    } catch {
      case js.JavaScriptException(error) => endpoints.close(); Left(ToolHostApi.decodeWireRpcFailure(error))
      case error: Throwable              =>
        endpoints.close(); Left(WireToolRpcFailure.ProtocolError(String.valueOf(error.getMessage)))
    }
  }
}

final class ToolRpcConstructionException(val failure: ToolRpcFailure) extends RuntimeException(failure.toString)

/**
 * The Scala.js implementation of [[ToolRpcTransport]] over the
 * `golem:tool/host@0.1.0` `tool-rpc` resource: model values are converted to
 * their wire JS shape, the call is driven through `invoke-and-await`'s native
 * async result (yielding the event loop while waiting), and failures are
 * decoded into the platform-neutral [[ToolRpcFailure]] model.
 */
private[golem] final class JsToolRpcTransport(rpc: ToolHostApi.RawToolRpc) extends ToolRpcTransport {

  private implicit val ec: scala.concurrent.ExecutionContext =
    ToolInvokerRuntime.executionContext

  def start(
    commandPath: List[String],
    input: TypedSchemaValue,
    stdin: Option[ToolInputStream],
    stdout: Boolean,
    stderr: Boolean
  ): Either[ToolRpcFailure, ToolRpcStarted] = {
    val prepared = encodeInput(input)

    prepared match {
      case Left(failure) =>
        Left(failure)
      case Right(jsInput) =>
        val endpoints = new ToolEndpointOwnership
        val lease     = new ToolResultObserver[Either[ToolRpcFailure, ToolInvokeResult]]
        def output()  = ToolHostApi.createOutput().map { pair => endpoints.own(pair._1); pair }
        // The host creates each endpoint in turn; the returned streams read once it exists.
        val stdinEndpoints = ToolRpcEndpoints.stdin(stdin).map { prepared =>
          prepared.foreach(e => endpoints.own(e._2))
          prepared
        }
        val stdoutEndpoints = ToolRpcEndpoints.output(stdout, stdinEndpoints, () => output())
        val stderrEndpoints = ToolRpcEndpoints.output(stderr, stdoutEndpoints, () => output())
        val result          = for {
          stdinTarget  <- stdinEndpoints
          stdoutTarget <- stdoutEndpoints
          stderrTarget <- stderrEndpoints
          observed     <- {
            stdinTarget.foreach { case (writer, _, closed) => pump(stdin.get, writer, closed) }
            val observer = lease.invoke(
              rpc.invokeAndAwait(
                commandPath.toJSArray,
                jsInput,
                stdinTarget.map(_._2).orUndefined,
                stdoutTarget.map(_._1).orUndefined,
                stderrTarget.map(_._1).orUndefined
              )
            )
            endpoints.moved()
            lease.observe(observer)(
              decodeResult,
              {
                case js.JavaScriptException(error) => Left(ToolHostApi.decodeRpcFailure(error))
                case error                         => throw error
              },
              {
                case Left(ToolRpcFailure.Shared(RpcError.RemoteAgent(_, _, Some(_)))) => true
                case Right(_) | Left(ToolRpcFailure.RemoteToolError(_))               => true
                case _                                                                => false
              },
              {
                case Left(ToolRpcFailure.Shared(RpcError.RemoteAgent(_, _, Some(payload)))) =>
                  SchemaWire.releaseOwned(payload.value)
                case Right(result)                                                                               => result.result.foreach(value => SchemaWire.releaseOwned(value.value))
                case Left(ToolRpcFailure.RemoteToolError(golem.tool.ToolInvokeError.UnknownToolError(_, value))) =>
                  SchemaWire.releaseOwned(value.value)
                case Left(ToolRpcFailure.RemoteToolError(golem.tool.ToolInvokeError.Tool(value))) =>
                  SchemaWire.releaseOwned(value.value)
                case _ => ()
              }
            )
          }
        } yield observed
        result.recover {
          case js.JavaScriptException(error) =>
            endpoints.close()
            Left(ToolHostApi.decodeRpcFailure(error))
          case scala.util.control.NonFatal(error)
              if !error.isInstanceOf[java.util.concurrent.CancellationException] && !error
                .isInstanceOf[ToolResultDetached] =>
            endpoints.close()
            Left(ToolRpcFailure.ProtocolError(String.valueOf(error.getMessage)))
        }.onComplete(lease.complete)
        Right(
          ToolRpcStarted(
            ToolRpcEndpoints.stream(stdout, stdoutEndpoints),
            ToolRpcEndpoints.stream(stderr, stderrEndpoints),
            lease.result,
            () => lease.cancel(),
            () => lease.detach()
          )
        )
    }
  }

  private def encodeInput(input: TypedSchemaValue): Either[ToolRpcFailure, JsTypedSchemaValue] =
    try Right(SchemaWireInterop.typedToJs(SchemaWire.typedSchemaValueToWit(input)))
    catch {
      case t: Throwable =>
        Left(ToolRpcFailure.ProtocolError(s"failed to encode tool input: ${String.valueOf(t.getMessage)}"))
    }

  private[golem] def pump(
    source: ToolInputStream,
    writer: ToolHostApi.RawToolStdinWriter,
    closed: ToolHostApi.RawToolStdinClosed
  ): Unit = {
    object End
    val acquisition                                                = source.stream.startAsync.start
    val reader                                                     = acquisition.toFuture
    val hostClosed: Future[Option[Either[ByteStreamFailure, Any]]] =
      try FutureInterop.fromPromise(closed.waitClosed()).map(_ => None)
      catch {
        case scala.util.control.NonFatal(error) =>
          acquisition.cancel()
          reader.foreach(active => AgentStreamOwnership.cleanup(active.close().toFuture))
          throw error
      }

    def cleanup(): Future[Unit] =
      reader.value match {
        case Some(Success(active)) => active.close().toFuture
        case Some(Failure(_))      => Future.successful(())
        case None                  =>
          acquisition.cancel()
          source.cancel().recover { case _ => () }
      }

    def loop(): Future[Unit] =
      Future
        .firstCompletedOf(
          List(
            reader
              .flatMap(_.read[Any](End).toFuture)
              .map(value => Option(Right(value): Either[ByteStreamFailure, Any]))
              .recover { case error: StreamError => Option(Left(error.value.asInstanceOf[ByteStreamFailure])) },
            hostClosed
          )
        )
        .flatMap {
          case None                                                    => source.cancel().recover { case _ => () }
          case Some(Right(value)) if value.asInstanceOf[AnyRef] eq End => FutureInterop.fromPromise(writer.finish())
          case Some(Right(byte: Byte))                                 =>
            FutureInterop
              .fromPromise(writer.write(js.typedarray.Uint8Array.from(js.Array((byte & 0xff).toShort))))
              .flatMap(_ => loop())
          case Some(Left(failure)) => FutureInterop.fromPromise(writer.fail(encodeFailure(failure)))
          case Some(Right(other))  => Future.failed(new IllegalStateException(s"unexpected stdin stream value: $other"))
        }
    loop().transformWith {
      case Success(_)     => cleanup()
      case Failure(error) => cleanup().transformWith(_ => Future.failed(error))
    }.recover { case _ => () }
    ()
  }

  private def encodeFailure(failure: ByteStreamFailure): js.Any = failure match {
    case ByteStreamFailure.Cancelled         => js.Dynamic.literal(tag = "cancelled")
    case ByteStreamFailure.Abandoned         => js.Dynamic.literal(tag = "abandoned")
    case ByteStreamFailure.ResourceExhausted => js.Dynamic.literal(tag = "resource-exhausted")
    case ByteStreamFailure.Failed(message)   => js.Dynamic.literal(tag = "failed", `val` = message)
  }

  private def decodeResult(result: JsInvocationResult): Either[ToolRpcFailure, ToolInvokeResult] =
    try {
      if (result.stdout.isDefined || result.stderr.isDefined)
        Left(ToolRpcFailure.ProtocolError("tool result unexpectedly contained output streams"))
      else
        Right(
          ToolInvokeResult(
            result.result.toOption.map(js => SchemaWire.typedSchemaValueFromWit(SchemaWireInterop.typedFromJs(js)))
          )
        )
    } catch {
      case t: Throwable =>
        Left(ToolRpcFailure.ProtocolError(s"failed to decode tool result: ${String.valueOf(t.getMessage)}"))
    }
}

/** Owns attachment targets until the native import takes them. */
private final class ToolEndpointOwnership {
  private var pending        = List.empty[js.Any]
  def own(raw: js.Any): Unit = pending = raw :: pending
  def moved(): Unit          = pending = Nil
  def close(): Unit          = {
    val abandoned = pending
    pending = Nil
    abandoned.foreach(raw => AgentStreamOwnership.cleanup { ToolHostApi.drop(raw); Future.successful(()) })
  }
}

/**
 * Host endpoint creation for one invocation, in the order the host records it.
 */
private object ToolRpcEndpoints {
  type Output = (ToolHostApi.RawToolOutput, ToolHostApi.RawByteStream)

  private implicit val ec: scala.concurrent.ExecutionContext = ToolInvokerRuntime.executionContext

  def stdin(
    source: Option[ToolInputStream]
  ): Future[Option[(ToolHostApi.RawToolStdinWriter, ToolHostApi.RawToolStdin, ToolHostApi.RawToolStdinClosed)]] =
    source.fold(
      Future.successful(
        Option.empty[(ToolHostApi.RawToolStdinWriter, ToolHostApi.RawToolStdin, ToolHostApi.RawToolStdinClosed)]
      )
    )(_ => ToolHostApi.createStdin().map(Some(_)))

  /**
   * Creates an output after `previous` settles; a failed `previous` fails it
   * too.
   */
  def output(requested: Boolean, previous: Future[Any], create: () => Future[Output]): Future[Option[Output]] =
    previous.flatMap(_ => if (requested) create().map(Some(_)) else Future.successful(None))

  def stream(requested: Boolean, endpoints: Future[Option[Output]]): Option[ToolInputStream] =
    Option.when(requested)(
      new JsToolInputStream(
        ToolHostApi.deferredByteStream(
          endpoints.flatMap {
            case Some((_, stream)) => Future.successful(stream)
            case None              => Future.failed(new IllegalStateException("requested output was not created"))
          }
        )
      )
    )
}

/**
 * Result delivery and explicit import cancellation do not own output readers.
 */
private[golem] final class ToolResultObserver[A] {
  private implicit val ec: scala.concurrent.ExecutionContext = ToolInvokerRuntime.executionContext
  private val cancellation                                   = new ImportCancellation
  private var detached                                       = false
  private var settled                                        = false
  private val delivered                                      = Promise[A]()

  val result: Future[A] = delivered.future

  def complete(outcome: Try[A]): Unit = outcome match {
    case Failure(_: ToolResultDetached) => ()
    case _                              => settled = true; delivered.tryComplete(outcome); ()
  }

  def invoke(call: => js.Promise[JsInvocationResult]): js.Promise[JsInvocationResult] =
    cancellation.run(call)

  def checkCancellation(): Unit = cancellation.check()

  def cancel(): Unit =
    if (!settled) cancellation.cancel()

  def detach(): Unit = {
    if (!settled) {
      detached = true
      delivered.tryFailure(new ToolResultDetached)
    }
    ()
  }

  def observe(raw: js.Promise[JsInvocationResult])(
    decode: JsInvocationResult => A,
    failure: Throwable => A,
    ownsCapabilities: A => Boolean,
    discard: A => Unit
  ): Future[A] = {
    val getting = FutureInterop.fromPromise(raw)
    getting.onComplete { result =>
      settled = true
      val ownership = new AgentStreamOwnership
      val decoded   = Try(AgentStreamOwnership.capture(ownership)(result.fold(failure, decode))).recover {
        case scala.util.control.NonFatal(error) => AgentStreamOwnership.capture(ownership)(failure(error))
      }
      if (!detached && delivered.tryComplete(decoded) && decoded.toOption.exists(ownsCapabilities))
        ownership.handoff()
      else {
        AgentStreamOwnership.cleanup { decoded.foreach(discard); Future.successful(()) }
        AgentStreamOwnership.cleanup(ownership.close())
      }
    }
    delivered.future
  }
}
