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

package golem.runtime.tool.host

import golem.host.{ToolWireInterop, SchemaWireInterop}
import golem.host.js.JsComponentId
import golem.host.js.schema.JsTypedSchemaValue
import golem.host.js.tool.{JsInvocationResult, JsTool}
import golem.runtime.tool.ToolImplementationRuntime
import golem.runtime.rpc.host.{JsRpcErrorString, JsRpcErrorRemoteTool}
import golem.tool.{
  ByteStreamCloseCause,
  ByteStreamFailure,
  StreamWriteError,
  ToolRpcFailure,
  WireCustomToolError,
  WireToolRpcFailure
}
import golem.tool.wire.WitTool

import golem.FutureInterop
import golem.tool.ToolInvokerRuntime

import scala.annotation.unused
import scala.concurrent.{ExecutionContext, Future}
import scala.scalajs.js
import scala.scalajs.js.JSConverters._
import scala.scalajs.js.annotation.{JSImport, JSName}

/** JS shape of the host `registered-tool` record. */
@js.native
sealed trait JsRegisteredTool extends js.Object {
  def lookupName: String           = js.native
  def definition: JsTool           = js.native
  def implementedBy: JsComponentId = js.native
}

/**
 * Scala.js facade of the `golem:tool/host@0.1.0` interface: ambient tool
 * discovery (`get-all-tools` / `get-tool`), the `tool-rpc` resource and its
 * native async invocations, plus the decoding of thrown `rpc-error` values into
 * the platform-neutral [[ToolRpcFailure]] model.
 */
private[golem] object ToolHostApi {
  private implicit val ec: ExecutionContext = ToolInvokerRuntime.executionContext

  /**
   * A tool registered in the environment: its decoded wire descriptor and the
   * component that implements it.
   */
  final case class RegisteredTool(lookupName: String, definition: WitTool, implementedBy: JsComponentId)

  /**
   * Every tool the calling agent has access to in the current environment
   * (per-caller access filtering is applied by the host). Order is unspecified.
   */
  def getAllTools(): Future[List[RegisteredTool]] =
    FutureInterop.fromPromise(ToolHostModule.getAllTools()).map(_.toList.map(decodeRegisteredTool))

  /**
   * The registered tool with the given name, iff the calling agent has access
   * to it; `None` when the tool is not registered or not accessible (the two
   * cases are not distinguished).
   */
  def getTool(name: String): Future[Option[RegisteredTool]] =
    FutureInterop.fromPromise(ToolHostModule.getTool(name)).map(_.toOption.map(decodeRegisteredTool))

  private def decodeRegisteredTool(raw: JsRegisteredTool): RegisteredTool =
    RegisteredTool(raw.lookupName, ToolWireInterop.toolFromJs(raw.definition), raw.implementedBy)

  @js.native
  @JSImport("golem:tool/host@0.1.0", JSImport.Namespace)
  private object ToolHostModule extends js.Object {
    def getAllTools(): js.Promise[js.Array[JsRegisteredTool]]           = js.native
    def getTool(name: String): js.Promise[js.UndefOr[JsRegisteredTool]] = js.native
    def createStdin(): js.Promise[js.Array[js.Any]]                     = js.native
    def createOutput(): js.Promise[js.Array[js.Any]]                    = js.native
  }

  def createStdin(): Future[(RawToolStdinWriter, RawToolStdin, RawToolStdinClosed)] =
    FutureInterop.fromPromise(ToolHostModule.createStdin()).map { endpoints =>
      (
        endpoints(0).asInstanceOf[RawToolStdinWriter],
        endpoints(1).asInstanceOf[RawToolStdin],
        endpoints(2).asInstanceOf[RawToolStdinClosed]
      )
    }

  def createOutput(): Future[(RawToolOutput, RawByteStream)] =
    FutureInterop.fromPromise(ToolHostModule.createOutput()).map { endpoints =>
      (endpoints(0).asInstanceOf[RawToolOutput], endpoints(1).asInstanceOf[RawByteStream])
    }

  /**
   * A byte stream whose iterator reads from `stream` once the host creates it.
   * A failed creation fails the first read.
   */
  def deferredByteStream(stream: Future[RawByteStream]): RawByteStream = {
    lazy val iterator = stream.map(_.asyncIterator())
    val deferred      = js.Dynamic.literal(
      next = () => iterator.flatMap(it => FutureInterop.fromPromise(it.next())).toJSPromise,
      `return` = () => iterator.flatMap(it => FutureInterop.fromPromise(it.returnIterator())).toJSPromise
    )
    val iterable = js.Dynamic.literal()
    js.Dynamic.global.Object.defineProperty(
      iterable,
      js.Symbol.asyncIterator,
      js.Dynamic.literal(value = (() => deferred): js.Function0[js.Dynamic])
    )
    iterable.asInstanceOf[RawByteStream]
  }

  /** Releases a locally owned endpoint that was not moved into an import. */
  def drop(raw: js.Any): Unit = {
    val dispose = js.Dynamic.global.Reflect.applyDynamic("get")(raw, js.Dynamic.global.Symbol.selectDynamic("dispose"))
    dispose.applyDynamic("call")(raw)
    ()
  }

  @js.native
  sealed trait RawByteIteratorResult extends js.Object {
    def done: Boolean = js.native
    def value: js.Any = js.native
  }
  @js.native
  sealed trait RawByteIterator extends js.Object {
    def next(): js.Promise[RawByteIteratorResult]                             = js.native
    @JSName("return") def returnIterator(): js.Promise[RawByteIteratorResult] = js.native
  }
  @js.native
  sealed trait RawByteStream extends js.Object {
    @JSName(js.Symbol.asyncIterator) def asyncIterator(): RawByteIterator = js.native
  }

  @js.native
  sealed trait RawToolStdin extends js.Object
  @js.native
  sealed trait RawToolOutput extends js.Object
  @js.native
  sealed trait RawToolStdinWriter extends js.Object {
    def write(bytes: js.typedarray.Uint8Array): js.Promise[Unit] = js.native
    def finish(): js.Promise[Unit]                               = js.native
    def fail(reason: js.Any): js.Promise[Unit]                   = js.native
  }
  @js.native
  sealed trait RawToolStdinClosed extends js.Object {
    @JSName("wait") def waitClosed(): js.Promise[js.Any] = js.native
  }
  @js.native
  sealed trait RawToolOutputWriter extends js.Object {
    def write(bytes: js.typedarray.Uint8Array): js.Promise[Unit] = js.native
    def finish(): js.Promise[Unit]                               = js.native
    def fail(reason: js.Any): js.Promise[Unit]                   = js.native
  }

  @js.native
  @JSImport("golem:tool/host@0.1.0", "ToolRpc")
  final class RawToolRpc(toolName: String) extends js.Object {
    def invokeAndAwait(
      commandPath: js.Array[String],
      input: JsTypedSchemaValue,
      stdin: js.UndefOr[RawToolStdin],
      stdout: js.UndefOr[RawToolOutput],
      stderr: js.UndefOr[RawToolOutput]
    ): js.Promise[JsInvocationResult] = js.native

    def invoke(
      commandPath: js.Array[String],
      input: JsTypedSchemaValue,
      stdin: js.UndefOr[RawToolStdin]
    ): js.Promise[Unit] = js.native

    def trigger(
      commandPath: js.Array[String],
      input: JsTypedSchemaValue,
      stdin: js.UndefOr[RawToolStdin]
    ): js.Promise[golem.runtime.rpc.host.WasmRpcApi.RawInvocation] = js.native

    def schedule(
      scheduledTime: golem.host.js.JsDatetime,
      commandPath: js.Array[String],
      input: JsTypedSchemaValue
    ): js.Promise[golem.runtime.rpc.host.WasmRpcApi.RawInvocation] = js.native
  }

  @js.native
  @JSImport("golem:tool/host@0.1.0", "ToolRpc")
  object RawToolRpc extends js.Object {
    def create(toolName: String): RawToolRpc = js.native
  }

  /** Decodes a rejected `stream-write-error` Promise value when recognized. */
  def decodeStreamWriteError(thrown: Any): Option[StreamWriteError] =
    variantTag(thrown).flatMap {
      case "concurrent-operation" => Some(StreamWriteError.ConcurrentOperation)
      case "closed"               =>
        variantValue(thrown).flatMap(decodeByteStreamCloseCause).map(StreamWriteError.Closed(_))
      case _ => None
    }

  private def decodeByteStreamCloseCause(value: Any): Option[ByteStreamCloseCause] =
    variantTag(value).flatMap {
      case "finished"           => Some(ByteStreamCloseCause.Finished)
      case "consumer-cancelled" => Some(ByteStreamCloseCause.ConsumerCancelled)
      case "failed"             =>
        variantValue(value).flatMap(decodeByteStreamFailure).map(ByteStreamCloseCause.Failed(_))
      case _ => None
    }

  private def decodeByteStreamFailure(value: Any): Option[ByteStreamFailure] =
    variantTag(value).flatMap {
      case "cancelled"          => Some(ByteStreamFailure.Cancelled)
      case "abandoned"          => Some(ByteStreamFailure.Abandoned)
      case "resource-exhausted" => Some(ByteStreamFailure.ResourceExhausted)
      case "failed"             => variantValue(value).collect { case message: String => ByteStreamFailure.Failed(message) }
      case _                    => None
    }

  private def variantTag(value: Any): Option[String] =
    try {
      val tag = value.asInstanceOf[js.Dynamic].selectDynamic("tag")
      if (js.typeOf(tag) == "string") Some(tag.asInstanceOf[String]) else None
    } catch { case _: Throwable => None }

  private def variantValue(value: Any): Option[Any] =
    try {
      val nested = value.asInstanceOf[js.Dynamic].selectDynamic("val")
      if (js.isUndefined(nested)) None else Some(nested)
    } catch { case _: Throwable => None }

  private def sharedFailure(thrown: Any): golem.tool.RpcError = {
    val detail = String.valueOf(variantValue(thrown).orNull)
    try
      variantTag(thrown) match {
        case Some("conflict")              => golem.tool.RpcError.Conflict(detail)
        case Some("cannot-cancel-running") => golem.tool.RpcError.CannotCancelRunning(detail)
        case Some("reentrant-call")        => golem.tool.RpcError.ReentrantCall(detail)
        case Some("remote-agent-error")    =>
          val agent = variantValue(thrown).get
          val kind  = variantTag(agent).getOrElse("unknown")
          if (kind == "custom-error")
            golem.tool.RpcError.RemoteAgent(
              kind,
              None,
              Some(
                golem.schema.wire.SchemaWire.typedSchemaValueFromWit(
                  SchemaWireInterop.typedFromJs(variantValue(agent).get.asInstanceOf[JsTypedSchemaValue])
                )
              )
            )
          else golem.tool.RpcError.RemoteAgent(kind, variantValue(agent).map(String.valueOf), None)
        case _ => golem.tool.RpcError.Protocol("malformed shared rpc error")
      }
    catch { case _: Throwable => golem.tool.RpcError.Protocol("malformed shared rpc error") }
  }

  /**
   * Decodes a thrown or returned `rpc-error` value. A value that is not the
   * expected `{ tag, val }` JS object (e.g. a bare string or a foreign error)
   * degrades to a protocol error rather than triggering a hard cast failure.
   */
  def decodeRpcFailure(thrown: Any): ToolRpcFailure = {
    val rawTag =
      try thrown.asInstanceOf[js.Dynamic].selectDynamic("tag")
      catch { case _: Throwable => (js.undefined: js.Any) }

    if (js.typeOf(rawTag) == "string") {
      rawTag.asInstanceOf[String] match {
        case "conflict" | "cannot-cancel-running" | "reentrant-call" | "remote-agent-error" =>
          ToolRpcFailure.Shared(sharedFailure(thrown))
        case "protocol-error" =>
          ToolRpcFailure.ProtocolError(thrown.asInstanceOf[JsRpcErrorString].value)
        case "denied" =>
          ToolRpcFailure.Denied(thrown.asInstanceOf[JsRpcErrorString].value)
        case "not-found" =>
          ToolRpcFailure.NotFound(thrown.asInstanceOf[JsRpcErrorString].value)
        case "remote-internal-error" =>
          ToolRpcFailure.RemoteInternalError(thrown.asInstanceOf[JsRpcErrorString].value)
        case "remote-tool-error" =>
          try {
            val wire = ToolWireInterop.toolErrorFromJs(thrown.asInstanceOf[JsRpcErrorRemoteTool].value)
            ToolRpcFailure.RemoteToolError(ToolImplementationRuntime.errorFromWire(wire))
          } catch {
            case t: Throwable =>
              ToolRpcFailure.ProtocolError(
                s"failed to decode remote tool error: ${String.valueOf(t.getMessage)}"
              )
          }
        case "cancelled"          => ToolRpcFailure.Cancelled(thrown.asInstanceOf[JsRpcErrorString].value)
        case "resource-exhausted" =>
          ToolRpcFailure.ResourceExhausted(thrown.asInstanceOf[JsRpcErrorString].value)
        case other =>
          ToolRpcFailure.ProtocolError(s"unknown rpc error `$other`")
      }
    } else {
      ToolRpcFailure.ProtocolError(String.valueOf(thrown))
    }
  }

  /**
   * Decodes an RPC rejection without constructing recursive schema-model
   * values.
   */
  def decodeWireRpcFailure(thrown: Any): WireToolRpcFailure = {
    val rawTag = variantTag(thrown)
    rawTag match {
      case Some("conflict" | "cannot-cancel-running" | "reentrant-call" | "remote-agent-error") =>
        WireToolRpcFailure.Shared(sharedFailure(thrown))
      case Some("protocol-error")        => WireToolRpcFailure.ProtocolError(String.valueOf(variantValue(thrown).orNull))
      case Some("denied")                => WireToolRpcFailure.Denied(String.valueOf(variantValue(thrown).orNull))
      case Some("not-found")             => WireToolRpcFailure.NotFound(String.valueOf(variantValue(thrown).orNull))
      case Some("remote-internal-error") =>
        WireToolRpcFailure.RemoteInternalError(String.valueOf(variantValue(thrown).orNull))
      case Some("cancelled")          => WireToolRpcFailure.Cancelled(String.valueOf(variantValue(thrown).orNull))
      case Some("resource-exhausted") =>
        WireToolRpcFailure.ResourceExhausted(String.valueOf(variantValue(thrown).orNull))
      case Some("remote-tool-error") =>
        try
          ToolWireInterop.toolErrorFromJs(thrown.asInstanceOf[JsRpcErrorRemoteTool].value) match {
            case golem.tool.wire.WitToolError.CustomError(error) =>
              WireToolRpcFailure.RemoteToolError(WireCustomToolError(error.name, error.payload))
            case golem.tool.wire.WitToolError.InvalidInput(message) =>
              WireToolRpcFailure.InvalidInput(message)
            case other => WireToolRpcFailure.InvalidRemoteToolError(other.productPrefix)
          }
        catch { case error: Throwable => WireToolRpcFailure.InvalidRemoteToolError(String.valueOf(error.getMessage)) }
      case Some(other) => WireToolRpcFailure.ProtocolError(s"unknown rpc error `$other`")
      case None        => WireToolRpcFailure.ProtocolError("malformed rpc error")
    }
  }
}
