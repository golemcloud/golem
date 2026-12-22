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

package golem.tool

import golem.schema.{FromSchema, IntoSchema, SchemaEncodeError, SchemaTypeBody, SchemaValue, TypedSchemaValue}
import golem.schema.validation.RefResolution

import scala.collection.mutable
import scala.concurrent.Future

/** RPC-level failures reported while invoking a remote tool. */
sealed trait RpcError extends Product with Serializable {
  def message: String = this match {
    case RpcError.Protocol(m)                  => s"protocol error: $m"
    case RpcError.Denied(m)                    => s"denied: $m"
    case RpcError.NotFound(m)                  => s"not found: $m"
    case RpcError.RemoteInternal(m)            => s"remote internal error: $m"
    case RpcError.Cancelled(m)                 => s"cancelled: $m"
    case RpcError.ResourceExhausted(m)         => s"resource exhausted: $m"
    case RpcError.Conflict(m)                  => s"conflict: $m"
    case RpcError.CannotCancelRunning(m)       => s"cannot cancel running: $m"
    case RpcError.ReentrantCall(m)             => s"reentrant call: $m"
    case RpcError.RemoteAgent(kind, detail, _) => detail.fold(kind)(value => s"$kind: $value")
  }
}

object RpcError {
  final case class Protocol(detail: String)                                                             extends RpcError
  final case class Denied(detail: String)                                                               extends RpcError
  final case class NotFound(detail: String)                                                             extends RpcError
  final case class RemoteInternal(detail: String)                                                       extends RpcError
  final case class Cancelled(detail: String)                                                            extends RpcError
  final case class ResourceExhausted(detail: String)                                                    extends RpcError
  final case class Conflict(detail: String)                                                             extends RpcError
  final case class CannotCancelRunning(detail: String)                                                  extends RpcError
  final case class ReentrantCall(detail: String)                                                        extends RpcError
  final case class RemoteAgent(kind: String, detail: Option[String], payload: Option[TypedSchemaValue]) extends RpcError
}

/** Failure returned by a typed tool client. */
sealed trait ToolError[+E] extends Product with Serializable
object ToolError {
  type RemoteFunction = RemoteTool
  val RemoteFunction: RemoteTool.type = RemoteTool
  type Function[E] = Tool[E]
  val Function: Tool.type = Tool
  type UnknownFunctionError = UnknownToolError
  val UnknownFunctionError: UnknownToolError.type = UnknownToolError

  final case class Rpc(error: RpcError)                                      extends ToolError[Nothing]
  final case class RemoteTool(error: ToolInvokeError[TypedSchemaValue])      extends ToolError[Nothing]
  final case class Tool[E](error: E)                                         extends ToolError[E]
  final case class UnknownToolError(name: String, payload: TypedSchemaValue) extends ToolError[Nothing]
  final case class InvalidInput(message: String)                             extends ToolError[Nothing]
  final case class MalformedRemoteOutput(message: String)                    extends ToolError[Nothing]
}

/**
 * Platform-neutral mirror of the wire `rpc-error` returned by
 * `golem:tool/host`'s `tool-rpc` resource. The platform layer converts the
 * thrown wire error into this form at the host-import boundary.
 */
sealed trait ToolRpcFailure extends Product with Serializable
object ToolRpcFailure {
  type RemoteFunctionError = RemoteToolError
  val RemoteFunctionError: RemoteToolError.type = RemoteToolError

  final case class ProtocolError(message: String)                            extends ToolRpcFailure
  final case class Denied(message: String)                                   extends ToolRpcFailure
  final case class NotFound(message: String)                                 extends ToolRpcFailure
  final case class RemoteInternalError(message: String)                      extends ToolRpcFailure
  final case class RemoteToolError(error: ToolInvokeError[TypedSchemaValue]) extends ToolRpcFailure
  final case class Cancelled(message: String)                                extends ToolRpcFailure
  final case class ResourceExhausted(message: String)                        extends ToolRpcFailure
  final case class Shared(error: RpcError)                                   extends ToolRpcFailure
}

/**
 * The transport a typed tool client invokes through: one remote tool's
 * `invoke-and-await` entry point, expressed over the platform-neutral model
 * types. The platform layer supplies the real implementation (backed by the
 * `golem:tool/host` `tool-rpc` resource); tests may use fakes.
 */
trait ToolRpcTransport {
  def start(
    commandPath: List[String],
    input: TypedSchemaValue,
    stdin: Option[ToolInputStream],
    stdout: Boolean,
    stderr: Boolean
  ): Either[ToolRpcFailure, ToolRpcStarted]
}

final case class ToolRpcStarted(
  stdout: Option[ToolInputStream],
  stderr: Option[ToolInputStream],
  result: Future[Either[ToolRpcFailure, ToolInvokeResult]],
  cancel: () => Unit,
  detach: () => Unit = () => ()
)

/**
 * The runtime layer of generated typed tool clients: invocation with
 * RPC/custom-error mapping, canonical input assembly (static and
 * inherited-prefix dynamic), and result decoding — the Scala port of the Rust
 * SDK's `tool_client.rs` plus the invoke code the Rust client macro generates
 * inline.
 */
object ToolClientRuntime {

  private implicit val ec: scala.concurrent.ExecutionContext =
    ToolInvokerRuntime.executionContext

  // -------------------------------------------------------------------------
  // Invocation with error mapping
  // -------------------------------------------------------------------------

  /** Invokes a tool and decodes remote custom errors with the given decoder. */
  def invokeAndAwait[E](
    rpc: ToolRpcTransport,
    commandPath: List[String],
    input: TypedSchemaValue,
    stdin: Option[ToolInputStream],
    decodeError: NamedToolError => Either[String, E]
  ): Future[Either[ToolError[E], ToolInvokeResult]] =
    rpc
      .start(commandPath, input, stdin, stdout = false, stderr = false)
      .fold(
        failure => Future.successful(Left(failure): Either[ToolRpcFailure, ToolInvokeResult]),
        _.result
      )
      .map {
        case Right(result) => Right(result)
        case Left(failure) => Left(mapRpcFailure(failure, decodeError))
      }

  /**
   * Invokes a tool whose remote custom-error payload is directly encoded as
   * `E`.
   */
  def invokeAndAwaitPayloadError[E](
    rpc: ToolRpcTransport,
    commandPath: List[String],
    input: TypedSchemaValue,
    stdin: Option[ToolInputStream]
  )(implicit from: FromSchema[E]): Future[Either[ToolError[E], ToolInvokeResult]] =
    invokeAndAwait[E](rpc, commandPath, input, stdin, error => decodeCustomToolError[E](error.payload))

  /**
   * Invokes a zero-error tool, treating remote custom errors as protocol
   * failures.
   */
  def invokeAndAwaitInfallible(
    rpc: ToolRpcTransport,
    commandPath: List[String],
    input: TypedSchemaValue,
    stdin: Option[ToolInputStream]
  ): Future[Either[ToolError[Nothing], ToolInvokeResult]] =
    rpc
      .start(commandPath, input, stdin, stdout = false, stderr = false)
      .fold(
        failure => Future.successful(Left(failure): Either[ToolRpcFailure, ToolInvokeResult]),
        _.result
      )
      .map {
        case Right(result) => Right(result)
        case Left(failure) => Left(mapInfallibleFailure(failure))
      }

  private[golem] def mapRpcFailure[E](
    failure: ToolRpcFailure,
    decodeError: NamedToolError => Either[String, E]
  ): ToolError[E] =
    failure match {
      case ToolRpcFailure.Shared(error)          => ToolError.Rpc(error)
      case ToolRpcFailure.ProtocolError(m)       => ToolError.Rpc(RpcError.Protocol(m))
      case ToolRpcFailure.Denied(m)              => ToolError.Rpc(RpcError.Denied(m))
      case ToolRpcFailure.NotFound(m)            => ToolError.Rpc(RpcError.NotFound(m))
      case ToolRpcFailure.RemoteInternalError(m) => ToolError.Rpc(RpcError.RemoteInternal(m))
      case ToolRpcFailure.Cancelled(m)           => ToolError.Rpc(RpcError.Cancelled(m))
      case ToolRpcFailure.ResourceExhausted(m)   => ToolError.Rpc(RpcError.ResourceExhausted(m))
      case ToolRpcFailure.RemoteToolError(error) => mapRemoteToolError(error, decodeError)
    }

  private def mapInfallibleFailure(failure: ToolRpcFailure): ToolError[Nothing] =
    failure match {
      case ToolRpcFailure.Shared(error)          => ToolError.Rpc(error)
      case ToolRpcFailure.ProtocolError(m)       => ToolError.Rpc(RpcError.Protocol(m))
      case ToolRpcFailure.Denied(m)              => ToolError.Rpc(RpcError.Denied(m))
      case ToolRpcFailure.NotFound(m)            => ToolError.Rpc(RpcError.NotFound(m))
      case ToolRpcFailure.RemoteInternalError(m) => ToolError.Rpc(RpcError.RemoteInternal(m))
      case ToolRpcFailure.Cancelled(m)           => ToolError.Rpc(RpcError.Cancelled(m))
      case ToolRpcFailure.ResourceExhausted(m)   => ToolError.Rpc(RpcError.ResourceExhausted(m))
      case ToolRpcFailure.RemoteToolError(error) => ToolError.RemoteTool(error)
    }

  private[tool] def mapRemoteToolError[E](
    error: ToolInvokeError[TypedSchemaValue],
    decodeError: NamedToolError => Either[String, E]
  ): ToolError[E] =
    error match {
      case ToolInvokeError.UnknownToolError(name, payload) =>
        decodeError(NamedToolError(name, payload)) match {
          case Right(decoded) => ToolError.Tool(decoded)
          case Left(_)        => ToolError.UnknownToolError(name, payload)
        }
      case ToolInvokeError.Tool(_) =>
        ToolError.Rpc(RpcError.Protocol("remote custom error was missing its declared case name"))
      case other => ToolError.RemoteTool(other)
    }

  private[tool] def decodeCustomToolError[E](
    value: TypedSchemaValue
  )(implicit from: FromSchema[E]): Either[String, E] =
    from.fromValue(value.value).left.map(e => s"failed to decode remote tool error: ${e.message}")

  private def remoteToolErrorLabel(error: ToolInvokeError[TypedSchemaValue]): String =
    error match {
      case ToolInvokeError.InvalidToolName(name)        => s"invalid tool name `$name`"
      case ToolInvokeError.InvalidCommandPath(path)     => s"invalid command path `${path.mkString(" ")}`"
      case ToolInvokeError.InvalidInput(message)        => s"invalid input: $message"
      case ToolInvokeError.ConstraintViolation(message) => s"constraint violation: $message"
      case ToolInvokeError.InvalidResult(message)       => s"invalid result: $message"
      case ToolInvokeError.ProtocolError(message)       => s"protocol error: $message"
      case ToolInvokeError.Denied(message)              => s"denied: $message"
      case ToolInvokeError.InternalError(message)       => s"internal error: $message"
      case ToolInvokeError.Cancelled                    => "cancelled"
      case ToolInvokeError.ResourceExhausted(message)   => s"resource exhausted: $message"
      case ToolInvokeError.Tool(_)                      => "custom error"
      case ToolInvokeError.UnknownToolError(name, _)    => s"custom error `$name`"
    }

  // -------------------------------------------------------------------------
  // Generated-client helpers: parameter encoding
  // -------------------------------------------------------------------------

  def protocolError(message: String): ToolError[Nothing] =
    ToolError.Rpc(RpcError.Protocol(message))

  /**
   * Evaluates the generated parameter-value list, converting a schema encode
   * failure into a protocol error.
   */
  def encodeParams(
    build: => List[(String, SchemaValue)]
  ): Either[ToolError[Nothing], List[(String, SchemaValue)]] =
    try Right(build)
    catch {
      case e: SchemaEncodeError =>
        Left(protocolError(s"failed to encode tool parameter: ${e.message}"))
    }

  /**
   * The canonical value of a count-flag parameter: the wire field is a `u32`
   * occurrence count, while the implementation parameter is an `Int`.
   */
  def countFlagValue(count: Int): SchemaValue =
    SchemaValue.U32Value(count.toLong)

  /** The canonical value graph of a count-flag field (a `u32`). */
  val countFlagGraph: golem.schema.SchemaGraph =
    golem.schema.SchemaGraph(
      scala.collection.immutable.ListMap.empty,
      golem.schema.SchemaType(golem.schema.SchemaTypeBody.U32Type(None))
    )

  /** One inherited canonical-prefix entry a subtree navigation packs. */
  def prefixValue[A](
    name: String,
    aliases: List[String],
    value: A,
    into: IntoSchema[A],
    model: Either[String, CanonicalInputModel]
  ): CanonicalInputValue = {
    val authored = into.toValue(value)
    model.toOption.flatMap(_.fields.find(_.name == name)) match {
      case Some(field) => CanonicalInputValue(name, aliases, field.schema, canonicalValue(field, authored))
      case None        => CanonicalInputValue(name, aliases, into.graph, authored)
    }
  }

  /** An inherited canonical-prefix entry for a count-flag parameter. */
  def countFlagPrefixValue(name: String, aliases: List[String], count: Int): CanonicalInputValue =
    CanonicalInputValue(name, aliases, countFlagGraph, countFlagValue(count))

  // -------------------------------------------------------------------------
  // Generated-client helpers: canonical input assembly
  // -------------------------------------------------------------------------

  /**
   * Resolves the canonical input model of one generated command against the
   * tool's descriptor; used to back the per-method static model caches of
   * generated client companions.
   */
  def staticInputModel(
    descriptor: Either[ToolBuildError, ExtendedToolType],
    schemaPath: List[String]
  ): Either[String, CanonicalInputModel] =
    descriptor.left.map(e => s"tool descriptor build failed: ${e.message}").flatMap { tool =>
      tool.commandIndexByPath(schemaPath) match {
        case None =>
          Left(s"invalid generated tool command path `${schemaPath.mkString(" ")}`")
        case Some(index) =>
          tool.canonicalInputModel(index).left.map(_.message)
      }
    }

  def prefixInputModel(
    descriptor: Either[ToolBuildError, ExtendedToolType],
    schemaPath: List[String]
  ): Either[String, CanonicalInputModel] =
    descriptor.left.map(e => s"tool descriptor build failed: ${e.message}").flatMap { tool =>
      tool.commandNodeIndexByPath(schemaPath) match {
        case None        => Left(s"invalid generated tool command path `${schemaPath.mkString(" ")}`")
        case Some(index) => tool.canonicalInputModel(index).left.map(_.message)
      }
    }

  /**
   * Builds the invocation input record from a static canonical model: the fast
   * path applies when the generated parameter values already align with the
   * canonical field order, otherwise values are matched by field name.
   */
  def buildInputFromModel(
    model: Either[String, CanonicalInputModel],
    paramValues: List[(String, SchemaValue)]
  ): Either[ToolError[Nothing], TypedSchemaValue] =
    model match {
      case Left(message) => Left(protocolError(message))
      case Right(m)      =>
        val aligned =
          m.fields.length == paramValues.length &&
            m.fields.iterator.zip(paramValues.iterator).forall { case (field, (name, _)) =>
              field.name == name
            }
        if (aligned)
          Right(
            TypedSchemaValue(
              m.recordSchema,
              SchemaValue.RecordValue(m.fields.zip(paramValues).map { case (field, (_, value)) =>
                canonicalValue(field, value)
              })
            )
          )
        else
          reorderValues(m.fields, paramValues).map { values =>
            TypedSchemaValue(m.recordSchema, SchemaValue.RecordValue(values))
          }
    }

  /**
   * Builds the invocation input record when an inherited canonical prefix is in
   * play (a subtree-navigated call): the model is synthesized from the prefix
   * fields plus the command's own canonical fields (minus those the prefix
   * already covers), and the record starts with the prefix values.
   */
  def buildDynamicInput(
    descriptor: Either[ToolBuildError, ExtendedToolType],
    schemaPath: List[String],
    inheritedPrefix: List[CanonicalInputValue],
    paramValues: List[(String, SchemaValue)]
  ): Either[ToolError[Nothing], TypedSchemaValue] =
    descriptor match {
      case Left(error) =>
        Left(protocolError(s"tool descriptor build failed: ${error.message}"))
      case Right(tool) =>
        tool.commandIndexByPath(schemaPath) match {
          case None =>
            Left(protocolError(s"invalid generated tool command path `${schemaPath.mkString(" ")}`"))
          case Some(index) =>
            val inheritedFields             = inheritedPrefix.map(v => CanonicalInputField(v.name, v.aliases, v.schema))
            val inheritedNames: Set[String] =
              inheritedPrefix.flatMap(v => v.name :: v.aliases).toSet
            val ownFields = tool.canonicalInputFields(index).filterNot { field =>
              inheritedNames.contains(field.name) || field.aliases.exists(inheritedNames.contains)
            }
            CanonicalInputModel.fromFields(inheritedFields ++ ownFields) match {
              case Left(error)  => Left(protocolError(error.message))
              case Right(model) =>
                reorderValues(model.fields.drop(inheritedPrefix.length), paramValues).map { rest =>
                  TypedSchemaValue(
                    model.recordSchema,
                    SchemaValue.RecordValue(inheritedPrefix.map(_.value) ++ rest)
                  )
                }
            }
        }
    }

  /**
   * Matches parameter values to canonical fields by name, consuming duplicate
   * surface names from the last occurrence backwards (mirroring the Rust
   * client's `rposition` matching).
   */
  private def reorderValues(
    fields: List[CanonicalInputField],
    paramValues: List[(String, SchemaValue)]
  ): Either[ToolError[Nothing], List[SchemaValue]] = {
    val remaining = mutable.ArrayBuffer.from(paramValues)
    val out       = List.newBuilder[SchemaValue]
    val it        = fields.iterator
    while (it.hasNext) {
      val field = it.next()
      val index = remaining.lastIndexWhere(_._1 == field.name)
      if (index < 0)
        return Left(protocolError(s"missing canonical tool input field `${field.name}`"))
      out += canonicalValue(field, remaining.remove(index)._2)
    }
    Right(out.result())
  }

  private def canonicalValue(field: CanonicalInputField, value: SchemaValue): SchemaValue =
    RefResolution.resolveRef(field.schema, field.schema.root).toOption match {
      case Some(golem.schema.SchemaType(SchemaTypeBody.OptionType(_), _))
          if !value.isInstanceOf[SchemaValue.OptionValue] =>
        SchemaValue.OptionValue(Some(value))
      case _ => value
    }

  // -------------------------------------------------------------------------
  // Generated-client helpers: invocation entry points
  // -------------------------------------------------------------------------

  /**
   * Runs one generated typed client call once its input record is assembled.
   */
  def run[E](
    rpc: ToolRpcTransport,
    commandPath: List[String],
    input: Either[ToolError[Nothing], TypedSchemaValue],
    stdin: Option[ToolInputStream],
    decodeError: NamedToolError => Either[String, E]
  ): Future[Either[ToolError[E], ToolInvokeResult]] =
    input match {
      case Left(error)   => Future.successful(Left(error))
      case Right(record) => invokeAndAwait(rpc, commandPath, record, stdin, decodeError)
    }

  def start[E, T](
    rpc: ToolRpcTransport,
    commandPath: List[String],
    input: Either[ToolError[Nothing], TypedSchemaValue],
    stdin: Option[ToolInputStream],
    stdout: Boolean,
    stderr: Boolean,
    decodeError: NamedToolError => Either[String, E]
  )(decode: ToolInvokeResult => Either[ToolError[E], T]): Either[ToolError[E], ToolInvocation[E, T]] =
    input.left.map(identity[ToolError[E]]).flatMap { record =>
      rpc
        .start(commandPath, record, stdin, stdout, stderr)
        .left
        .map(mapRpcFailure(_, decodeError))
        .flatMap { started =>
          if (stdout && started.stdout.isEmpty) {
            started.cancel()
            Left(protocolError("tool invocation did not create declared stdout stream"))
          } else if (stderr && started.stderr.isEmpty) {
            started.cancel()
            Left(protocolError("tool invocation did not create declared stderr stream"))
          } else
            Right(
              ToolInvocation(
                started.stdout,
                started.stderr,
                started.result.map(_.left.map(mapRpcFailure(_, decodeError)).flatMap(decode)),
                started.cancel,
                started.detach
              )
            )
        }
    }

  /**
   * Applies a generated result decoder to a completed typed client call
   * (keeping the generated code free of explicit execution-context plumbing).
   */
  def complete[E, T](
    call: Future[Either[ToolError[E], ToolInvokeResult]]
  )(decode: ToolInvokeResult => Either[ToolError[E], T]): Future[Either[ToolError[E], T]] =
    call.map(_.flatMap(decode))

  /** Runs one generated zero-error typed client call. */
  def runInfallible(
    rpc: ToolRpcTransport,
    commandPath: List[String],
    input: Either[ToolError[Nothing], TypedSchemaValue],
    stdin: Option[ToolInputStream]
  ): Future[Either[ToolError[Nothing], ToolInvokeResult]] =
    input match {
      case Left(error)   => Future.successful(Left(error))
      case Right(record) => invokeAndAwaitInfallible(rpc, commandPath, record, stdin)
    }

  // -------------------------------------------------------------------------
  // Generated-client helpers: result decoding
  // -------------------------------------------------------------------------

  def decodeUnitResult(result: ToolInvokeResult): Either[ToolError[Nothing], Unit] =
    for {
      _ <- requireNoValue(result)
    } yield ()

  def decodeValueResult[T](
    result: ToolInvokeResult,
    from: FromSchema[T],
    expected: golem.schema.SchemaGraph
  ): Either[ToolError[Nothing], T] =
    for {
      decoded <- requireValue(result, from, expected)
    } yield decoded

  def decodeStdoutResult(result: ToolInvokeResult): Either[ToolError[Nothing], ToolOutputStream] =
    for {
      stdout <- requireStdout(result)
      _      <- requireNoValue(result)
    } yield stdout

  def decodeValueStdoutResult[T](
    result: ToolInvokeResult,
    from: FromSchema[T],
    expected: golem.schema.SchemaGraph
  ): Either[ToolError[Nothing], (T, ToolOutputStream)] =
    for {
      stdout  <- requireStdout(result)
      decoded <- requireValue(result, from, expected)
    } yield (decoded, stdout)

  private def requireStdout(result: ToolInvokeResult): Either[ToolError[Nothing], ToolOutputStream] =
    result.stdout.toRight(protocolError("tool result did not contain declared stdout stream"))

  private def requireValue[T](
    result: ToolInvokeResult,
    from: FromSchema[T],
    expected: golem.schema.SchemaGraph
  ): Either[ToolError[Nothing], T] =
    result.result match {
      case None        => Left(protocolError("tool result did not contain a value"))
      case Some(value) =>
        if (!ToolGraphs.schemaShapesMatch(value.graph, expected))
          Left(protocolError("tool result schema does not match the generated client's expected result schema"))
        else from.fromValue(value.value).left.map(e => protocolError(e.message))
    }

  private def requireNoValue(result: ToolInvokeResult): Either[ToolError[Nothing], Unit] =
    if (result.result.isDefined)
      Left(protocolError("tool result unexpectedly contained a value"))
    else Right(())
}
