/*
 * Copyright 2024-2026 Golem Cloud
 *
 * Licensed under the Golem Source License v1.1 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://license.golem.cloud/LICENSE
 */

package golem.tool

import golem.schema.wire.{
  ConcreteCodec,
  WitSchemaGraph,
  WitSchemaTypeBody,
  WitSchemaValueNode,
  WitSchemaValueTree,
  WitTypedSchemaValue
}

import scala.concurrent.Future
import scala.util.control.NonFatal

/** An uninspected custom-error payload returned by the tool host. */
final case class WireCustomToolError(name: String, payload: WitTypedSchemaValue)

sealed trait WireToolRpcFailure extends Product with Serializable
object WireToolRpcFailure {
  type RemoteFunctionError = RemoteToolError
  val RemoteFunctionError: RemoteToolError.type = RemoteToolError
  type InvalidRemoteFunctionError = InvalidRemoteToolError
  val InvalidRemoteFunctionError: InvalidRemoteToolError.type = InvalidRemoteToolError

  final case class ProtocolError(message: String)              extends WireToolRpcFailure
  final case class Denied(message: String)                     extends WireToolRpcFailure
  final case class NotFound(message: String)                   extends WireToolRpcFailure
  final case class RemoteInternalError(message: String)        extends WireToolRpcFailure
  final case class RemoteToolError(error: WireCustomToolError) extends WireToolRpcFailure
  final case class InvalidInput(message: String)               extends WireToolRpcFailure
  final case class InvalidRemoteToolError(message: String)     extends WireToolRpcFailure
  final case class Cancelled(message: String)                  extends WireToolRpcFailure
  final case class ResourceExhausted(message: String)          extends WireToolRpcFailure
  final case class Shared(error: RpcError)                     extends WireToolRpcFailure
}

/**
 * The result of a call: a value of the result type that the command declares,
 * without the schema of that type, and `None` for a command that declares no
 * result.
 */
final case class WireToolInvokeResult(result: Option[WitSchemaValueTree])

final case class WireToolInputField(name: String, codec: ConcreteCodec[Any], value: Any)

trait WireToolRpcTransport {
  def start(
    commandPath: List[String],
    input: WitTypedSchemaValue,
    stdin: Option[ToolInputStream],
    stdout: Boolean,
    stderr: Boolean
  ): Either[WireToolRpcFailure, WireToolRpcStarted]
}

final case class WireToolRpcStarted(
  stdout: Option[ToolInputStream],
  stderr: Option[ToolInputStream],
  result: Future[Either[WireToolRpcFailure, WireToolInvokeResult]],
  cancel: () => Unit,
  detach: () => Unit = () => ()
)

/** Model-free helpers used by statically generated tool clients. */
object WireToolClientRuntime {
  private implicit val ec: scala.concurrent.ExecutionContext = ToolInvokerRuntime.executionContext

  def input[A](
    codec: ConcreteCodec[A],
    graph: WitSchemaGraph,
    value: A
  ): Either[ToolError[Nothing], WitTypedSchemaValue] =
    try Right(WitTypedSchemaValue(graph, codec.encodeValue(value)))
    catch { case NonFatal(error) => Left(protocol(s"failed to encode tool input: ${message(error)}")) }

  def inputFields(
    graph: WitSchemaGraph,
    fields: List[WireToolInputField]
  ): Either[ToolError[Nothing], WitTypedSchemaValue] = {
    val codecs = fields.iterator.map(field => field.name -> field.codec).toVector
    val values = fields.iterator.map(_.value).toVector
    input(ConcreteCodec.record(codecs), graph, values).map { typed =>
      typed.copy(value = alignCanonicalOptions(graph, typed.value))
    }
  }

  private def alignCanonicalOptions(graph: WitSchemaGraph, value: WitSchemaValueTree): WitSchemaValueTree = {
    def resolve(index: Int): WitSchemaTypeBody =
      graph.typeNodes(index).body match {
        case WitSchemaTypeBody.RefType(defIndex) => resolve(graph.defs(defIndex).body)
        case body                                => body
      }

    (resolve(graph.root), value.valueNodes(value.root)) match {
      case (WitSchemaTypeBody.RecordType(expected), WitSchemaValueNode.RecordValue(actual))
          if expected.length == actual.length =>
        val nodes = Vector.newBuilder[WitSchemaValueNode]
        nodes ++= value.valueNodes
        var nextIndex = value.valueNodes.length
        val adjusted  = expected.zip(actual).map { case (field, valueIndex) =>
          resolve(field.body) match {
            case WitSchemaTypeBody.OptionType(_)
                if !value.valueNodes(valueIndex).isInstanceOf[WitSchemaValueNode.OptionValue] =>
              val optionIndex = nextIndex
              nodes += WitSchemaValueNode.OptionValue(Some(valueIndex))
              nextIndex += 1
              optionIndex
            case _ => valueIndex
          }
        }
        val all = nodes.result()
        value.copy(valueNodes = all.updated(value.root, WitSchemaValueNode.RecordValue(adjusted)))
      case _ => value
    }
  }

  def run[E](
    rpc: WireToolRpcTransport,
    commandPath: List[String],
    input: Either[ToolError[Nothing], WitTypedSchemaValue],
    stdin: Option[ToolInputStream],
    decodeError: WireCustomToolError => Either[String, E]
  ): Future[Either[ToolError[E], WireToolInvokeResult]] =
    input match {
      case Left(error)  => Future.successful(Left(error))
      case Right(value) =>
        rpc
          .start(commandPath, value, stdin, stdout = false, stderr = false)
          .fold(
            f => Future.successful(Left(mapFailure(f, decodeError))),
            _.result.map(_.left.map(mapFailure(_, decodeError)))
          )
    }

  def start[E, T](
    rpc: WireToolRpcTransport,
    commandPath: List[String],
    input: Either[ToolError[Nothing], WitTypedSchemaValue],
    stdin: Option[ToolInputStream],
    stdout: Boolean,
    stderr: Boolean,
    decodeError: WireCustomToolError => Either[String, E]
  )(decode: WireToolInvokeResult => Either[ToolError[E], T]): Either[ToolError[E], ToolInvocation[E, T]] =
    input.left.map(identity[ToolError[E]]).flatMap { value =>
      rpc.start(commandPath, value, stdin, stdout, stderr).left.map(mapFailure(_, decodeError)).flatMap { started =>
        val checkedStdout =
          if (stdout && started.stdout.isEmpty) Left(protocol("tool invocation did not create declared stdout stream"))
          else Right(started.stdout)
        val checkedStderr =
          if (stderr && started.stderr.isEmpty) Left(protocol("tool invocation did not create declared stderr stream"))
          else Right(started.stderr)
        checkedStdout
          .flatMap(out =>
            checkedStderr.map(err =>
              ToolInvocation(
                out,
                err,
                started.result.map(_.left.map(mapFailure(_, decodeError)).flatMap(decode)),
                started.cancel,
                started.detach
              )
            )
          )
          .left
          .map { error => started.cancel(); error }
      }
    }

  def complete[E, T](call: Future[Either[ToolError[E], WireToolInvokeResult]])(
    decode: WireToolInvokeResult => Either[ToolError[E], T]
  ): Future[Either[ToolError[E], T]] = call.map(_.flatMap(decode))

  def decodeUnit(result: WireToolInvokeResult): Either[ToolError[Nothing], Unit] =
    if (result.result.isEmpty) Right(()) else Left(protocol("tool result unexpectedly contained a value"))

  def decodeValue[A](result: WireToolInvokeResult, codec: ConcreteCodec[A]): Either[ToolError[Nothing], A] =
    result.result match {
      case None        => Left(protocol("tool result did not contain a value"))
      case Some(value) =>
        try Right(codec.decode(value))
        catch { case NonFatal(error) => Left(protocol(s"failed to decode tool result: ${message(error)}")) }
    }

  def decodeError[A](error: WireCustomToolError, codec: ConcreteCodec[A]): Either[String, A] =
    try Right(codec.decode(error.payload.value))
    catch { case NonFatal(cause) => Left(s"failed to decode remote tool error: ${message(cause)}") }

  private[golem] def mapFailure[E](
    failure: WireToolRpcFailure,
    decode: WireCustomToolError => Either[String, E]
  ): ToolError[E] =
    failure match {
      case WireToolRpcFailure.Shared(error)             => ToolError.Rpc(error)
      case WireToolRpcFailure.ProtocolError(m)          => ToolError.Rpc(RpcError.Protocol(m))
      case WireToolRpcFailure.Denied(m)                 => ToolError.Rpc(RpcError.Denied(m))
      case WireToolRpcFailure.NotFound(m)               => ToolError.Rpc(RpcError.NotFound(m))
      case WireToolRpcFailure.RemoteInternalError(m)    => ToolError.Rpc(RpcError.RemoteInternal(m))
      case WireToolRpcFailure.Cancelled(m)              => ToolError.Rpc(RpcError.Cancelled(m))
      case WireToolRpcFailure.ResourceExhausted(m)      => ToolError.Rpc(RpcError.ResourceExhausted(m))
      case WireToolRpcFailure.InvalidInput(m)           => ToolError.InvalidInput(m)
      case WireToolRpcFailure.InvalidRemoteToolError(m) => ToolError.Rpc(RpcError.Protocol(m))
      case WireToolRpcFailure.RemoteToolError(error)    =>
        decode(error).fold(m => ToolError.Rpc(RpcError.Protocol(m)), ToolError.Tool(_))
    }

  private def protocol(message: String): ToolError[Nothing] = ToolError.Rpc(RpcError.Protocol(message))
  private def message(error: Throwable): String             = Option(error.getMessage).getOrElse(error.getClass.getName)
}
