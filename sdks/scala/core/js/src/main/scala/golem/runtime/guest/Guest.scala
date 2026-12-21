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

package golem.runtime.guest

import golem.host.{SchemaWireInterop, ToolWireInterop}
import golem.host.js.{JsSnapshot, LegacySnapshotPrincipal}
import golem.host.js.schema.{
  JsAgentError,
  JsMetadataEnvelope,
  JsSchemaGraph,
  JsSchemaTypeBody,
  JsSchemaTypeNode,
  JsSchemaValueNode,
  JsSchemaValueTree,
  JsTypedSchemaValue
}
import golem.host.js.tool.{JsInvocationResult, JsTool}
import golem.config.ConfigHolder
import golem.runtime.autowire.AgentRegistry
import golem.runtime.tool.{JsToolInputStream, JsToolOutputStream, ToolRegistry}
import golem.schema.AgentStreamOwnership
import golem.tool.{ToolInputStream, ToolOutputStream}
import golem.tool.wire.WitToolError
import golem.FutureInterop
import golem.concurrent.{CancellationController, InvocationCancellation}
import golem.runtime.{
  AgentMethodFailure,
  MultipartSnapshot,
  SnapshotData,
  SnapshotError,
  SnapshotKind,
  SnapshotPayload,
  Snapshotting
}
import zio.blocks.schema.json.Json

import scala.concurrent.Future
import golem.concurrent.Implicits.global
import scala.scalajs.js
import scala.scalajs.js.JSConverters._
import scala.scalajs.js.typedarray.Uint8Array
import scala.util.{Failure, Success}
import scala.util.control.NonFatal

/**
 * Full agent and tool implementations selected by generated guest exports.
 *
 * The Scala application code is responsible for registering agent definitions
 * into AgentRegistry at module initialization time (typically via
 * `AgentImplementation.registerClass[...]` calls in a small exported value
 * whose initializer runs on module load).
 */
object Guest {
  private var resolved: js.UndefOr[Resolved] = js.undefined
  private final case class Resolved(defn: golem.runtime.autowire.AgentDefinition[Any], instance: Any)

  private[runtime] def resetForTesting(): Unit = {
    resolved = js.undefined
    ConfigHolder.clear()
  }

  private[runtime] def stateForTesting: Boolean = !js.isUndefined(resolved)

  private def invalidType(message: String): JsAgentError =
    JsAgentError.invalidType(message)

  private def invalidAgentId(message: String): JsAgentError =
    JsAgentError.invalidAgentId(message)

  private def customError(message: String): JsAgentError =
    JsAgentError.customError(
      JsTypedSchemaValue(
        JsSchemaGraph(
          js.Array(
            JsSchemaTypeNode(
              JsSchemaTypeBody.stringType,
              JsMetadataEnvelope(js.undefined, js.Array(), js.Array(), js.undefined, js.undefined)
            )
          ),
          js.Array(),
          0
        ),
        JsSchemaValueTree(js.Array(JsSchemaValueNode.stringValue(message)), 0)
      )
    )

  private def asAgentError(err: Any, fallbackTag: String): JsAgentError =
    if (err == null) customError("null")
    else {
      val dyn = err.asInstanceOf[js.Dynamic]
      if (isJsAgentError(err)) dyn.asInstanceOf[JsAgentError]
      else
        err match {
          case s: String =>
            fallbackTag match {
              case "invalid-input"    => JsAgentError.invalidInput(s)
              case "invalid-method"   => JsAgentError.invalidMethod(s)
              case "invalid-type"     => JsAgentError.invalidType(s)
              case "invalid-agent-id" => JsAgentError.invalidAgentId(s)
              case _                  => customError(s)
            }
          case other => customError(String.valueOf(other))
        }
    }

  private def isJsAgentError(err: Any): Boolean =
    try {
      val dyn = err.asInstanceOf[js.Dynamic]
      val tag = dyn.selectDynamic("tag")
      !js.isUndefined(tag) && (tag.asInstanceOf[Any] == "cancelled" || !js.isUndefined(dyn.selectDynamic("val")))
    } catch { case _: Throwable => false }

  private def normalizeMethodName(methodName: String): String =
    if (methodName.contains(".{") && methodName.endsWith("}")) {
      val start = methodName.indexOf(".{") + 2
      methodName.substring(start, methodName.length - 1)
    } else methodName

  /**
   * Ends the context of a call when its future completes, however it completes.
   * A result that holds a stream keeps the caller for its producer.
   */
  private def endWhenDone[A](context: golem.InvocationContext, call: Future[A])(
    returnedStream: A => Boolean = (_: A) => false
  ): Future[A] =
    call.transform { result =>
      context.end(result.toOption.exists(returnedStream))
      result
    }

  private[runtime] def invocationResultHoldsStream(result: JsInvocationResult): Boolean = {
    val typed = result.asInstanceOf[js.Dynamic].selectDynamic("result")
    !js.isUndefined(typed) && typed != null && holdsStream(typed.selectDynamic("value"))
  }

  /**
   * Whether an encoded value tree holds a stream, whose producer runs after the
   * call returns.
   */
  private[runtime] def holdsStream(tree: js.Any): Boolean =
    !js.isUndefined(tree) && tree != null && {
      val nodes = tree.asInstanceOf[js.Dynamic].selectDynamic("valueNodes")
      !js.isUndefined(nodes) && nodes.asInstanceOf[js.Array[js.Dynamic]].exists { node =>
        node.selectDynamic("tag").asInstanceOf[Any] == "stream-value"
      }
    }

  private def initialize(agentTypeName: String, input: js.Dynamic): js.Promise[Unit] =
    if (!js.isUndefined(resolved)) {
      js.Promise.reject(customError("Agent is already initialized in this container")).asInstanceOf[js.Promise[Unit]]
    } else {
      AgentRegistry.get(agentTypeName) match {
        case None =>
          js.Promise.reject(invalidType("Invalid agent '" + agentTypeName + "'")).asInstanceOf[js.Promise[Unit]]
        case Some(defnAny) =>
          // The host is asked for the caller only if the constructor reads it.
          val context = InvocationContextHost.current()
          // Avoid calling `.then` directly (Scala 3 scaladoc / TASTy reader can error on it during `doc`).
          val initPromise = InvocationCancellation.run(context.signal) {
            defnAny.initializeAny(input.asInstanceOf[JsSchemaValueTree], context)
          }
          val initFuture: Future[Unit] =
            FutureInterop
              .fromPromise(initPromise)
              .map { inst =>
                resolved = Resolved(defnAny, inst)
                ()
              }
              .recoverWith {
                case error if CancellationController.isCancellation(context.signal, error) =>
                  Future.failed(js.JavaScriptException(JsAgentError.cancelled))
                // Only recover SDK-level errors (JsAgentError with {tag, val} shape).
                // User code errors must propagate as WASM traps.
                case js.JavaScriptException(err) if isJsAgentError(err) =>
                  Future.failed(scala.scalajs.js.JavaScriptException(err))
              }
          FutureInterop.toPromise(endWhenDone(context, initFuture)()).asInstanceOf[js.Promise[Unit]]
      }
    }

  private def invokeAgent(methodName: String, input: js.Dynamic): js.Promise[js.Any] =
    if (js.isUndefined(resolved)) {
      js.Promise.reject(invalidAgentId("Agent is not initialized")).asInstanceOf[js.Promise[js.Any]]
    } else {
      val r                                                  = resolved.asInstanceOf[Resolved]
      val mn                                                 = normalizeMethodName(methodName)
      val context                                            = InvocationContextHost.current()
      val onRejected: js.Function1[Any, js.Thenable[js.Any]] =
        js.Any.fromFunction1 { (err: Any) =>
          err match {
            case failure: AgentMethodFailure
                if CancellationController.isCancellation(context.signal, failure.getCause) =>
              js.Promise.reject(JsAgentError.cancelled).asInstanceOf[js.Thenable[js.Any]]
            case error if CancellationController.isCancellation(context.signal, error) =>
              js.Promise.reject(JsAgentError.cancelled).asInstanceOf[js.Thenable[js.Any]]
            case failure: AgentMethodFailure =>
              val cause = failure.getCause match {
                case js.JavaScriptException(value) => value
                case other                         => other
              }
              js.Promise.reject(asAgentError(cause, "custom-error")).asInstanceOf[js.Thenable[js.Any]]
            case _ if isJsAgentError(err) =>
              js.Promise.reject(err).asInstanceOf[js.Thenable[js.Any]]
            case t: Throwable => throw t
            case other        => throw js.JavaScriptException(other)
          }
        }
      val resultPromise: js.Promise[js.Any] =
        FutureInterop.toPromise(
          endWhenDone[js.Any](
            context,
            FutureInterop
              .fromPromise(InvocationCancellation.run(context.signal) {
                r.defn.invokeAny(r.instance, mn, input.asInstanceOf[JsSchemaValueTree], context)
              })
              .map {
                case Some(tree) => tree.asInstanceOf[js.Any]
                case None       => js.undefined
              }
          )(holdsStream)
        )
      resultPromise.`catch`[js.Any](onRejected)
    }

  private def discoverTools(): js.Array[JsTool] =
    ToolRegistry.allTools.map(ToolWireInterop.toolToJs).toJSArray

  private def getTool(name: String): JsTool =
    ToolRegistry.getTool(name) match {
      case Some(tool) => ToolWireInterop.toolToJs(tool)
      case None       => throw js.JavaScriptException(ToolWireInterop.toolErrorToJs(WitToolError.InvalidToolName(name)))
    }

  private def invokeTool(
    toolName: String,
    commandPath: js.Array[String],
    input: JsTypedSchemaValue,
    stdin: js.UndefOr[golem.runtime.tool.host.ToolHostApi.RawByteStream],
    stdout: js.UndefOr[golem.runtime.tool.host.ToolHostApi.RawToolOutputWriter],
    stderr: js.UndefOr[golem.runtime.tool.host.ToolHostApi.RawToolOutputWriter]
  ): js.Promise[JsInvocationResult] = {
    val inputOwnership = new AgentStreamOwnership
    val scalaStdin     = stdin.toOption.map(new JsToolInputStream(_))
    var scalaStdout    = Option.empty[JsToolOutputStream]
    var scalaStderr    = Option.empty[JsToolOutputStream]
    var toolContext    = Option.empty[golem.InvocationContext]
    val invoked        =
      try {
        val decodedInput =
          try Right(AgentStreamOwnership.capture(inputOwnership)(SchemaWireInterop.typedFromJs(input)))
          catch {
            case NonFatal(error) =>
              Left(WitToolError.InvalidInput(s"malformed invocation input: ${String.valueOf(error.getMessage)}"))
          }
        decodedInput match {
          case Left(error) => Future.successful(Left(error))
          case Right(in)   =>
            ToolRegistry.getInvoker(toolName) match {
              case None          => Future.successful(Left(WitToolError.InvalidToolName(toolName)))
              case Some(invoker) =>
                val path = commandPath.toList
                ToolRegistry.getCommandOutputs(toolName, path) match {
                  case None                                                        => Future.successful(Left(WitToolError.InvalidCommandPath(path)))
                  case Some((selected, _)) if selected.isEmpty && stdout.isDefined =>
                    Future.successful(Left(WitToolError.InvalidInput("unexpected stdout stream")))
                  case Some((selected, _)) if selected.exists(_.required) && stdout.isEmpty =>
                    Future.successful(
                      Left(WitToolError.InvalidInput("tool invocation did not contain declared stdout stream"))
                    )
                  case Some((_, selected)) if selected.isEmpty && stderr.isDefined =>
                    Future.successful(Left(WitToolError.InvalidInput("unexpected stderr stream")))
                  case Some((_, selected)) if selected.exists(_.required) && stderr.isEmpty =>
                    Future.successful(
                      Left(WitToolError.InvalidInput("tool invocation did not contain declared stderr stream"))
                    )
                  case Some(_) =>
                    val context = InvocationContextHost.current()
                    toolContext = Some(context)
                    scalaStdout = stdout.toOption.map(new JsToolOutputStream(_))
                    scalaStderr = stderr.toOption.map(new JsToolOutputStream(_))
                    InvocationCancellation.run(context.signal) {
                      invoker(path, in, scalaStdin, scalaStdout, scalaStderr, context)
                    }
                }
            }
        }
      } catch {
        case NonFatal(error) => Future.failed(error)
      }

    // A `Left` (declared tool error) is surfaced as a rejection carrying the
    // wire-encoded `tool-error`; a failed Future (user code error) propagates as
    // an unhandled rejection so it becomes a WASM trap.
    val completed = invoked.recover {
      case error if toolContext.exists(context => CancellationController.isCancellation(context.signal, error)) =>
        Left(WitToolError.Cancelled)
    }.transformWith { invocationResult =>
      val encoded = Future
        .fromTry(invocationResult)
        .flatMap {
          case Right(res) =>
            res.result match {
              case Some(value) => SchemaWireInterop.typedToJsAsync(value).map(value => JsInvocationResult(value))
              case None        => Future.successful(JsInvocationResult(js.undefined))
            }
          case Left(error) =>
            ToolWireInterop.toolErrorToJsAsync(error).flatMap(error => Future.failed(js.JavaScriptException(error)))
        }
        .transform { result =>
          // A tool result that holds a stream keeps the caller for its producer.
          toolContext.foreach(_.end(result.toOption.exists(invocationResultHoldsStream)))
          result
        }
      val cleanup = List(
        () => inputOwnership.close(),
        () => scalaStdin.map(_.close()).getOrElse(Future.successful(())),
        () =>
          scalaStdout match {
            case Some(stream) =>
              invocationResult match {
                case Success(_)     => stream.close()
                case Failure(error) => stream.failInvocation(error)
              }
            case None =>
              stdout.toOption.foreach(JsToolOutputStream.dispose)
              Future.successful(())
          },
        () =>
          scalaStderr match {
            case Some(stream) =>
              invocationResult match {
                case Success(_)     => stream.close()
                case Failure(error) => stream.failInvocation(error)
              }
            case None =>
              stderr.toOption.foreach(JsToolOutputStream.dispose)
              Future.successful(())
          }
      )
      encoded.transformWith { result =>
        Future
          .sequence(cleanup.map(action => AgentStreamOwnership.cleanup(action())))
          .flatMap(_ => Future.fromTry(result))
      }
    }

    FutureInterop.toPromise(completed)
  }

  // `get-definition` and `discover-agent-types` are synchronous WIT exports, so they
  // must return their values directly (and signal errors by throwing) instead of
  // returning a Promise; the WASI 0.3 guest wrapper rejects Promises from sync exports.
  private def getDefinition(): js.Any =
    if (js.isUndefined(resolved)) {
      throw js.JavaScriptException(invalidAgentId("Agent is not initialized"))
    } else {
      resolved.asInstanceOf[Resolved].defn.agentType.asInstanceOf[js.Any]
    }

  private def discoverAgentTypes(): js.Array[js.Any] =
    try {
      val arr = new js.Array[js.Any]()
      AgentRegistry.all.foreach(d => arr.push(d.agentType.asInstanceOf[js.Any]))
      arr
    } catch {
      case js.JavaScriptException(err) if isJsAgentError(err) =>
        throw js.JavaScriptException(err)
      case t: Throwable =>
        throw js.JavaScriptException(asAgentError(t.toString, "custom-error"))
    }

  private def toUint8Array(bytes: Array[Byte]): Uint8Array = {
    val array = new Uint8Array(bytes.length)
    var i     = 0
    while (i < bytes.length) {
      array(i) = (bytes(i) & 0xff).toShort
      i += 1
    }
    array
  }

  private def fromUint8Array(bytes: Uint8Array): Array[Byte] = {
    val out = new Array[Byte](bytes.length)
    var i   = 0
    while (i < bytes.length) {
      out(i) = bytes(i).toByte
      i += 1
    }
    out
  }

  def golemAgent200Guest: js.Dynamic =
    js.Dynamic.literal(
      "initialize"         -> ((agentTypeName: String, input: js.Dynamic) => initialize(agentTypeName, input)),
      "invoke"             -> ((methodName: String, input: js.Dynamic) => invokeAgent(methodName, input)),
      "getDefinition"      -> (() => getDefinition()),
      "discoverAgentTypes" -> (() => discoverAgentTypes())
    )

  def golemTool010Guest: js.Dynamic =
    js.Dynamic.literal(
      "discoverTools" -> (() => discoverTools()),
      "getTool"       -> ((name: String) => getTool(name)),
      "invoke"        -> (
        (
          toolName: String,
          commandPath: js.Array[String],
          input: js.Dynamic,
          stdin: js.UndefOr[js.Any],
          stdout: js.UndefOr[js.Any],
          stderr: js.UndefOr[js.Any]
        ) =>
          invokeTool(
            toolName,
            commandPath,
            input.asInstanceOf[JsTypedSchemaValue],
            stdin.asInstanceOf[js.UndefOr[golem.runtime.tool.host.ToolHostApi.RawByteStream]],
            stdout.asInstanceOf[js.UndefOr[golem.runtime.tool.host.ToolHostApi.RawToolOutputWriter]],
            stderr.asInstanceOf[js.UndefOr[golem.runtime.tool.host.ToolHostApi.RawToolOutputWriter]]
          )
      )
    )

  object SaveSnapshot {
    def save(): js.Promise[JsSnapshot] =
      if (js.isUndefined(resolved)) {
        FutureInterop.toPromise(Future.successful(JsSnapshot(new Uint8Array(0), "application/octet-stream")))
      } else {
        val r = resolved.asInstanceOf[Resolved]
        r.defn.snapshotHandlers match {
          case Some(handlers) =>
            FutureInterop.toPromise(
              handlers.save(r.instance).map { data =>
                data match {
                  case parts: MultipartSnapshot =>
                    val encoded = MultipartSnapshotCodec
                      .encode(parts)
                      .fold(error => throw SnapshotError(error), identity)
                    JsSnapshot(toUint8Array(encoded.bytes), encoded.mimeType)
                  case payload: SnapshotPayload =>
                    if (payload.mimeType == "application/json") {
                      val stateJson = new String(payload.bytes, "UTF-8")
                      val envelope  = s"""{"version":2,"state":$stateJson}"""
                      JsSnapshot(toUint8Array(envelope.getBytes("UTF-8")), "application/json")
                    } else {
                      // Binary v3: the version byte, then the agent's own state.
                      val fullSnapshot = new Array[Byte](1 + payload.bytes.length)
                      fullSnapshot(0) = BinarySnapshotVersion.toByte
                      System.arraycopy(payload.bytes, 0, fullSnapshot, 1, payload.bytes.length)
                      JsSnapshot(toUint8Array(fullSnapshot), "application/octet-stream")
                    }
                }
              }
            )
          case None =>
            r.defn.metadata.snapshotting match {
              case Snapshotting.Enabled(_, Some(SnapshotKind.RuntimeImage)) =>
                js.Promise.reject(
                  SnapshotError(
                    s"Agent type '${r.defn.typeName}' has no snapshot hooks, so it can only have runtime image snapshots"
                  )
                )
              case _ =>
                FutureInterop.toPromise(Future.successful(JsSnapshot(new Uint8Array(0), "application/octet-stream")))
            }
        }
      }
  }

  /**
   * The binary snapshot version that 2.0 writes. Versions 1 and 2 are the 1.6
   * forms.
   */
  private val BinarySnapshotVersion = 3

  /**
   * Reads a snapshot envelope. The 2.0 forms and the 1.6 forms (JSON v1,
   * multipart v1, binary v1 and v2) are accepted; the principal of a 1.6
   * envelope is checked and then dropped.
   */
  private[runtime] def decodeSnapshotPayload(
    bytes: Array[Byte],
    mimeType: String
  ): Either[String, SnapshotData] =
    if (mimeType.takeWhile(_ != ';').trim.equalsIgnoreCase("multipart/mixed"))
      MultipartSnapshotCodec.decode(bytes, mimeType)
    else if (mimeType == "application/json") {
      Json.parse(bytes) match {
        case Left(error)     => Left(s"Failed to parse JSON snapshot envelope: $error")
        case Right(envelope) =>
          envelope.get("version").one.toOption match {
            case None                                                          => Left("JSON snapshot envelope is missing 'version'")
            case Some(version) if version.print != "1" && version.print != "2" =>
              Left(s"Unsupported JSON snapshot version: ${version.print}")
            case Some(version) =>
              val legacyPrincipal: Either[String, Unit] =
                if (version.print == "1")
                  envelope.get("principal").one.toOption match {
                    case None                => Left("JSON snapshot envelope is missing 'principal'")
                    case Some(principalJson) =>
                      LegacySnapshotPrincipal
                        .check(principalJson.printBytes)
                        .left
                        .map(error => s"Failed to deserialize snapshot principal: $error")
                  }
                else Right(())
              legacyPrincipal.flatMap { _ =>
                envelope.get("state").one.toOption match {
                  case None        => Left("JSON snapshot envelope is missing 'state'")
                  case Some(state) => Right(SnapshotPayload(state.printBytes, "application/json"))
                }
              }
          }
      }
    } else if (bytes.isEmpty) {
      Left("Binary snapshot envelope is empty")
    } else {
      val version = bytes(0) & 0xff
      version match {
        case 1                     => Right(SnapshotPayload(bytes.drop(1), "application/octet-stream"))
        case BinarySnapshotVersion => Right(SnapshotPayload(bytes.drop(1), "application/octet-stream"))
        case 2                     =>
          if (bytes.length < 5) Left("Version 2 snapshot too short for principal length")
          else {
            val principalLen =
              ((bytes(1) & 0xff) << 24) | ((bytes(2) & 0xff) << 16) |
                ((bytes(3) & 0xff) << 8) | (bytes(4) & 0xff)
            if (principalLen < 0 || principalLen > bytes.length - 5)
              Left("Version 2 snapshot too short for principal data")
            else {
              val principalEnd   = 5 + principalLen
              val principalBytes = java.util.Arrays.copyOfRange(bytes, 5, principalEnd)
              LegacySnapshotPrincipal.check(principalBytes) match {
                case Left(error) => Left(s"Failed to deserialize snapshot principal: $error")
                case Right(_)    => Right(SnapshotPayload(bytes.drop(principalEnd), "application/octet-stream"))
              }
            }
          }
        case other => Left(s"Unsupported snapshot version: $other")
      }
    }

  object LoadSnapshot {
    def load(snapshot: JsSnapshot, constructorInput: JsSchemaValueTree): js.Promise[Unit] =
      if (!js.isUndefined(resolved)) {
        js.Promise.reject(customError("Agent is already initialized in this container"))
      } else {
        val env = golem.wasi.Environment.getEnvironment()
        (env.get("GOLEM_AGENT_ID"), env.get("GOLEM_AGENT_TYPE")) match {
          case (None, _) =>
            js.Promise.reject(
              customError(
                "GOLEM_AGENT_ID is not readable: the agent's permission card must allow env(?agent) @ ?agent : read : GOLEM_AGENT_ID"
              )
            )
          case (_, None) =>
            js.Promise.reject(
              customError(
                "GOLEM_AGENT_TYPE is not readable: the agent's permission card must allow env(?agent) @ ?agent : read : GOLEM_AGENT_TYPE"
              )
            )
          case (Some(agentIdText), Some(agentTypeName)) =>
            golem.AgentId.parse(agentIdText) match {
              case Left(error)    => js.Promise.reject(customError(s"Invalid GOLEM_AGENT_ID: $error"))
              case Right(agentId) =>
                AgentRegistry.get(agentTypeName) match {
                  case None                                        => js.Promise.reject(invalidType(s"Invalid agent '$agentTypeName'"))
                  case Some(defn) if defn.snapshotHandlers.isEmpty =>
                    js.Promise.reject(customError(s"Agent '$agentTypeName' has no snapshot handlers"))
                  case Some(defn) =>
                    decodeSnapshotPayload(fromUint8Array(snapshot.payload), snapshot.mimeType) match {
                      case Left(error)       => js.Promise.reject(error)
                      case Right(agentState) =>
                        FutureInterop.toPromise(
                          FutureInterop
                            .fromPromise(
                              defn.restoreAny(agentState, agentId, constructorInput)
                            )
                            .map { restored =>
                              val newResolved = Resolved(defn, restored.instance)
                              restored.config.foreach(ConfigHolder.set)
                              resolved = newResolved
                              ()
                            }
                        )
                    }
                }
            }
        }
      }
  }
}
