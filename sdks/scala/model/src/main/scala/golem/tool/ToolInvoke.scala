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

import golem.InvocationContext
import golem.schema.{FromSchema, IntoSchema, SchemaEncodeError, SchemaValue, TypedSchemaValue}
import golem.schema.wire.SchemaWire
import golem.tool.wire.WitToolError

import scala.concurrent.{ExecutionContext, Future}

/**
 * Platform-neutral tool and underlying-invocation errors, used by
 * macro-generated tool invokers. The platform layer converts them to the wire
 * representation at the guest-export boundary.
 */
sealed trait ToolInvokeError[+E] extends Product with Serializable {
  def mapFunction[E2](f: E => E2): ToolInvokeError[E2] = mapTool(f)

  def mapTool[E2](f: E => E2): ToolInvokeError[E2] =
    this match {
      case ToolInvokeError.Tool(error)                => ToolInvokeError.Tool(f(error))
      case error: ToolInvokeError.UnknownToolError    => error
      case error: ToolInvokeError.InvalidToolName     => error
      case error: ToolInvokeError.InvalidCommandPath  => error
      case error: ToolInvokeError.InvalidInput        => error
      case error: ToolInvokeError.ConstraintViolation => error
      case error: ToolInvokeError.InvalidResult       => error
      case error: ToolInvokeError.ProtocolError       => error
      case error: ToolInvokeError.Denied              => error
      case error: ToolInvokeError.InternalError       => error
      case ToolInvokeError.Cancelled                  => ToolInvokeError.Cancelled
      case error: ToolInvokeError.ResourceExhausted   => error
    }
}

object ToolInvokeError {
  type InvalidFunctionName = InvalidToolName
  val InvalidFunctionName: InvalidToolName.type = InvalidToolName
  type Function[E] = Tool[E]
  val Function: Tool.type = Tool
  type UnknownFunctionError = UnknownToolError
  val UnknownFunctionError: UnknownToolError.type = UnknownToolError

  final case class InvalidToolName(name: String)                             extends ToolInvokeError[Nothing]
  final case class InvalidCommandPath(path: List[String])                    extends ToolInvokeError[Nothing]
  final case class InvalidInput(message: String)                             extends ToolInvokeError[Nothing]
  final case class ConstraintViolation(message: String)                      extends ToolInvokeError[Nothing]
  final case class InvalidResult(message: String)                            extends ToolInvokeError[Nothing]
  final case class ProtocolError(message: String)                            extends ToolInvokeError[Nothing]
  final case class Denied(message: String)                                   extends ToolInvokeError[Nothing]
  final case class InternalError(message: String)                            extends ToolInvokeError[Nothing]
  case object Cancelled                                                      extends ToolInvokeError[Nothing]
  final case class ResourceExhausted(message: String)                        extends ToolInvokeError[Nothing]
  final case class Tool[E](error: E)                                         extends ToolInvokeError[E]
  final case class UnknownToolError(name: String, payload: TypedSchemaValue) extends ToolInvokeError[Nothing]

  def toWire(error: ToolInvokeError[TypedSchemaValue]): WitToolError =
    error match {
      case InvalidToolName(name)        => WitToolError.InvalidToolName(name)
      case InvalidCommandPath(path)     => WitToolError.InvalidCommandPath(path)
      case InvalidInput(message)        => WitToolError.InvalidInput(message)
      case ConstraintViolation(message) => WitToolError.ConstraintViolation(message)
      case InvalidResult(message)       => WitToolError.InvalidResult(message)
      case ProtocolError(message)       => WitToolError.InvalidResult(s"protocol error: $message")
      case Denied(message)              => WitToolError.ConstraintViolation(message)
      case InternalError(message)       => WitToolError.InvalidResult(s"internal error: $message")
      case Cancelled                    => WitToolError.Cancelled
      case ResourceExhausted(message)   =>
        WitToolError.ConstraintViolation(s"underlying invocation exhausted resources: $message")
      case Tool(_) =>
        throw new IllegalArgumentException("named tool errors must be encoded through ToolErrorSchema")
      case UnknownToolError(name, payload) =>
        WitToolError.CustomError(
          golem.tool.wire.WitCustomToolError(name, SchemaWire.typedSchemaValueToWit(payload))
        )
    }

  def fromWire(error: WitToolError): ToolInvokeError[TypedSchemaValue] =
    error match {
      case WitToolError.InvalidToolName(name)    => InvalidToolName(name)
      case WitToolError.InvalidCommandPath(path) => InvalidCommandPath(path)
      case WitToolError.InvalidInput(message)    => InvalidInput(message)
      case WitToolError.ConstraintViolation(m)   => ConstraintViolation(m)
      case WitToolError.InvalidResult(message)   => InvalidResult(message)
      case WitToolError.Cancelled                => Cancelled
      case WitToolError.CustomError(error)       =>
        UnknownToolError(error.name, SchemaWire.typedSchemaValueFromWit(error.payload))
    }
}

/**
 * A successful tool invocation outcome: the optional structured result and the
 * optional output stream handles.
 */
final case class ToolInvokeResult(
  result: Option[TypedSchemaValue],
  stdout: Option[ToolOutputStream] = None,
  stderr: Option[ToolOutputStream] = None
)

/** A registered tool's platform-neutral invocation entry point. */
trait ToolInvokeHandler {
  def invoke(
    commandPath: List[String],
    input: TypedSchemaValue,
    stdin: Option[ToolInputStream],
    context: InvocationContext
  ): Future[Either[ToolInvokeError[TypedSchemaValue], ToolInvokeResult]]
}

/**
 * The environment a tool invoker runs in: stdout acquisition and lookup of
 * sibling tools for subtree forwarding. The platform layer supplies the real
 * implementation (backed by the tool registry); tests may use fakes.
 */
trait ToolInvokeEnv {
  def stdout: Option[ToolOutputStream]
  def stderr: Option[ToolOutputStream]
  def invokerFor(toolName: String): Option[ToolInvokeHandler]
  def extendedToolFor(toolName: String): Option[ExtendedToolType]
  def extendedFunctionFor(functionName: String): Option[ExtendedToolType] = extendedToolFor(functionName)
}

/** The per-invocation context handed to a method binding's run function. */
final class ToolInvocationContext(
  val fields: List[CanonicalInputValue],
  val stdin: Option[ToolInputStream],
  val context: InvocationContext,
  val env: ToolInvokeEnv
) {

  /** Who caused the running invocation. */
  def caller: golem.Caller = context.caller
}

/**
 * One tool method's dispatch entry: the command path it serves and the
 * macro-generated run function that decodes its parameters, calls the
 * implementation, and encodes the outcome.
 */
final case class ToolMethodBinding(
  methodName: String,
  commandPath: List[String],
  run: ToolInvocationContext => Future[Either[ToolInvokeError[TypedSchemaValue], ToolInvokeResult]],
  acceptedCommandPaths: List[List[String]] = Nil
)

/**
 * A subtree link: invocations whose command path starts with `pathPrefix` are
 * forwarded to the separately registered child tool `childToolName`.
 */
final case class ToolSubtreeForward(
  pathPrefix: List[String],
  childToolName: String
) {
  def childFunctionName: String = childToolName
}

/**
 * Everything the tool-implementation macro produces for one implemented tool:
 * the descriptor and the invocation surface. The platform layer registers it
 * into the tool registry.
 */
final case class ToolImplementationHandle(
  descriptor: ToolBuildCtx => Either[ToolBuildError, ExtendedToolType],
  bindings: List[ToolMethodBinding],
  subtreeForwards: List[ToolSubtreeForward]
)

/** How one tool method parameter is supplied at invocation time. */
sealed trait ToolParamDecoder extends Product with Serializable
object ToolParamDecoder {

  /** Decoded from the canonical input field with the given surface name. */
  final case class Field(name: String, decode: SchemaValue => Either[String, Any]) extends ToolParamDecoder

  /** Auto-injected from the invocation context. */
  case object InvocationContextParam extends ToolParamDecoder

  /** Auto-injected from the invocation stdin stream. */
  case object StdinParam extends ToolParamDecoder

  /** Auto-injected invocation-scoped stdout writer. */
  case object StdoutParam extends ToolParamDecoder

  /** Auto-injected invocation-scoped stderr writer. */
  case object StderrParam extends ToolParamDecoder
}

/**
 * The runtime interpreter of macro-generated tool invocation surfaces: command
 * path resolution, canonical input decoding, method binding dispatch, and
 * subtree forwarding — the Scala port of the invoke code the Rust
 * `#[tool_definition]` macro generates inline.
 */
object ToolInvokerRuntime {

  /**
   * The execution context used for the invoker's own result transformations.
   * All actual work happens in the caller's continuations, so the parasitic
   * (calling-thread) context is the right choice on both JVM and JS.
   */
  val executionContext: ExecutionContext = ExecutionContext.parasitic

  /** Builds the invocation handler for one registered tool. */
  def handler(
    tool: ExtendedToolType,
    handle: ToolImplementationHandle,
    env: ToolInvokeEnv
  ): ToolInvokeHandler = {
    val dispatch = handle.bindings.flatMap { binding =>
      tool.commandIndexByPath(binding.commandPath).toList.flatMap { commandIndex =>
        val paths =
          if (binding.acceptedCommandPaths.nonEmpty) binding.acceptedCommandPaths else List(binding.commandPath)
        paths.map(_ -> ((commandIndex, binding)))
      }
    }.toMap

    new ToolInvokeHandler {
      def invoke(
        commandPath: List[String],
        input: TypedSchemaValue,
        stdin: Option[ToolInputStream],
        context: InvocationContext
      ): Future[Either[ToolInvokeError[TypedSchemaValue], ToolInvokeResult]] =
        dispatch.get(commandPath) match {
          case Some((commandIndex, binding)) =>
            invokeBinding(tool, env, commandIndex, binding, input, stdin, context)
          case None =>
            ToolInvokerRuntime.invoke(tool, handle, env, commandPath, input, stdin, context)
        }
    }
  }

  private def invokeBinding(
    tool: ExtendedToolType,
    env: ToolInvokeEnv,
    commandIndex: Int,
    binding: ToolMethodBinding,
    input: TypedSchemaValue,
    stdin: Option[ToolInputStream],
    context: InvocationContext
  ): Future[Either[ToolInvokeError[TypedSchemaValue], ToolInvokeResult]] =
    tool.decodeCanonicalInputRecord(commandIndex, input.value) match {
      case Left(err)     => failed(ToolInvokeError.InvalidInput(err.message))
      case Right(fields) => binding.run(new ToolInvocationContext(fields, stdin, context, env))
    }

  def invoke(
    tool: ExtendedToolType,
    handle: ToolImplementationHandle,
    env: ToolInvokeEnv,
    commandPath: List[String],
    input: TypedSchemaValue,
    stdin: Option[ToolInputStream],
    context: InvocationContext
  ): Future[Either[ToolInvokeError[TypedSchemaValue], ToolInvokeResult]] =
    tool.commandIndexByPath(commandPath) match {
      case None               => failed(ToolInvokeError.InvalidCommandPath(commandPath))
      case Some(commandIndex) =>
        tool.decodeCanonicalInputRecord(commandIndex, input.value) match {
          case Left(err)     => failed(ToolInvokeError.InvalidInput(err.message))
          case Right(fields) =>
            val binding = handle.bindings.find { b =>
              tool.commandIndexByPath(b.commandPath).contains(commandIndex)
            }
            binding match {
              case Some(b) =>
                b.run(new ToolInvocationContext(fields, stdin, context, env))
              case None =>
                handle.subtreeForwards.find(f => commandPath.startsWith(f.pathPrefix)) match {
                  case Some(forward) =>
                    forwardToSubtree(env, forward, commandPath, fields, input, stdin, context)
                  case None =>
                    failed(ToolInvokeError.InvalidCommandPath(commandPath))
                }
            }
        }
    }

  /**
   * Forwards an invocation into a subtree child tool: the child's canonical
   * input record for the remaining path is reconstructed from the parent's
   * decoded fields (matching by surface name or alias, and requiring the exact
   * field schema), then the child's registered invoker is called.
   */
  private def forwardToSubtree(
    env: ToolInvokeEnv,
    forward: ToolSubtreeForward,
    commandPath: List[String],
    fields: List[CanonicalInputValue],
    input: TypedSchemaValue,
    stdin: Option[ToolInputStream],
    context: InvocationContext
  ): Future[Either[ToolInvokeError[TypedSchemaValue], ToolInvokeResult]] = {
    val subPath = commandPath.drop(forward.pathPrefix.length)
    env.invokerFor(forward.childToolName) match {
      case None          => failed(ToolInvokeError.InvalidToolName(forward.childToolName))
      case Some(invoker) =>
        env.extendedToolFor(forward.childToolName) match {
          case None          => invoker.invoke(subPath, input, stdin, context)
          case Some(subtool) =>
            subtool.commandIndexByPath(subPath) match {
              case None           => failed(ToolInvokeError.InvalidCommandPath(commandPath))
              case Some(subIndex) =>
                val subFields = subtool.canonicalInputFields(subIndex)
                CanonicalInputModel.fromFields(subFields) match {
                  case Left(err)    => failed(ToolInvokeError.InvalidInput(err.message))
                  case Right(model) =>
                    val values = List.newBuilder[SchemaValue]
                    val it     = subFields.iterator
                    while (it.hasNext) {
                      val field = it.next()
                      val hit   = fields.find { candidate =>
                        candidate.name == field.name ||
                        candidate.aliases.contains(field.name) ||
                        field.aliases.exists(a => a == candidate.name || candidate.aliases.contains(a))
                      }
                      hit match {
                        case None =>
                          return failed(
                            ToolInvokeError.InvalidInput(
                              s"missing canonical tool input field `${field.name}`"
                            )
                          )
                        case Some(value) =>
                          if (value.schema != field.schema)
                            return failed(
                              ToolInvokeError.InvalidInput(
                                s"canonical tool input field `${value.name}` has incompatible " +
                                  s"schema for forwarded field `${field.name}`"
                              )
                            )
                          values += value.value
                      }
                    }
                    val subInput = TypedSchemaValue(
                      model.recordSchema,
                      SchemaValue.RecordValue(values.result())
                    )
                    invoker.invoke(subPath, subInput, stdin, context)
                }
            }
        }
    }
  }

  /**
   * Resolves every method parameter for one invocation: canonical fields are
   * found by surface name and decoded, and InvocationContext / stdin / stdout
   * parameters are injected. Returns the positional argument vector plus the
   * stdout handle when the method declared one.
   */
  def decodeArgs(
    ctx: ToolInvocationContext,
    decoders: List[ToolParamDecoder]
  ): Either[
    ToolInvokeError[Nothing],
    (Vector[Any], Option[ToolOutputStream], Option[ToolOutputStream])
  ] = {
    val args   = Vector.newBuilder[Any]
    var stdout = Option.empty[ToolOutputStream]
    var stderr = Option.empty[ToolOutputStream]
    val it     = decoders.iterator
    while (it.hasNext) {
      it.next() match {
        case ToolParamDecoder.Field(name, decode) =>
          ctx.fields.find(_.name == name) match {
            case None =>
              return Left(
                ToolInvokeError.InvalidInput(s"missing canonical tool input field `$name`")
              )
            case Some(field) =>
              decode(field.value) match {
                case Left(message) => return Left(ToolInvokeError.InvalidInput(message))
                case Right(value)  => args += value
              }
          }
        case ToolParamDecoder.InvocationContextParam =>
          args += ctx.context
        case ToolParamDecoder.StdinParam =>
          ctx.stdin match {
            case None =>
              return Left(
                ToolInvokeError.InvalidInput("tool invocation did not contain declared stdin stream")
              )
            case Some(stream) => args += stream
          }
        case ToolParamDecoder.StdoutParam =>
          ctx.env.stdout match {
            case Some(handle) =>
              stdout = Some(handle)
              args += handle
            case None =>
              return Left(ToolInvokeError.InvalidInput("tool invocation did not contain declared stdout stream"))
          }
        case ToolParamDecoder.StderrParam =>
          ctx.env.stderr match {
            case Some(handle) =>
              stderr = Some(handle)
              args += handle
            case None =>
              return Left(ToolInvokeError.InvalidInput("tool invocation did not contain declared stderr stream"))
          }
      }
    }
    Right((args.result(), stdout, stderr))
  }

  /** Field decoder used by [[ToolParamDecoder.Field]] entries. */
  def fieldDecoder[A](fromSchema: FromSchema[A]): SchemaValue => Either[String, Any] =
    value => fromSchema.fromValue(value).left.map(_.message)

  /**
   * Field decoder for count-flag parameters: the canonical field is a `u32`
   * (the flag's occurrence count), decoded into the implementation's `Int`
   * parameter.
   */
  def countFlagDecoder: SchemaValue => Either[String, Any] = {
    case SchemaValue.U32Value(v) => Right(v.toInt)
    case SchemaValue.S32Value(v) => Right(v)
    case other                   => Left(s"count flag value must be a u32, found: $other")
  }

  def encodeSuccess[A](
    value: A,
    intoSchema: IntoSchema[A],
    stdout: Option[ToolOutputStream],
    stderr: Option[ToolOutputStream]
  ): Either[ToolInvokeError[Nothing], ToolInvokeResult] =
    try Right(ToolInvokeResult(Some(intoSchema.toTyped(value)), stdout, stderr))
    catch {
      case e: SchemaEncodeError => Left(ToolInvokeError.InvalidResult(e.message))
    }

  def encodeUnit(
    stdout: Option[ToolOutputStream],
    stderr: Option[ToolOutputStream]
  ): Either[ToolInvokeError[Nothing], ToolInvokeResult] =
    Right(ToolInvokeResult(None, stdout, stderr))

  /**
   * Encodes a declared tool error value (the `Left` of an `Either[E, T]`
   * result) into the custom-error payload carrier.
   */
  def customError[E](error: E, schema: ToolErrorSchema[E]): ToolInvokeError[TypedSchemaValue] =
    schema.toErrorValue(error) match {
      case Right(value)  => ToolInvokeError.UnknownToolError(value.name, value.payload)
      case Left(message) => ToolInvokeError.InvalidResult(message)
    }

  private def failed[T](
    error: ToolInvokeError[TypedSchemaValue]
  ): Future[Either[ToolInvokeError[TypedSchemaValue], T]] =
    Future.successful(Left(error))
}
