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

import golem.FutureInterop
import golem.host.SchemaWireInterop
import golem.host.js.schema.JsTypedSchemaValue
import golem.runtime.rpc.host.WasmRpcApi
import golem.schema.SchemaGraph
import golem.schema.wire.{SchemaWire, WitSchemaGraph}
import golem.tool.ToolInvokerRuntime

import scala.concurrent.Future
import scala.scalajs.js.JSConverters._

/**
 * The result that a client expects of one tool command. All handles of the
 * command share it, so its schema crosses the component boundary once, when a
 * handle first awaits a result.
 */
final class ToolResultDecoder private (expected: => Option[WitSchemaGraph]) {
  private lazy val graph = expected.map(SchemaWireInterop.graphToJs)
  private lazy val host  = new WasmRpcApi.RawToolResultDecoder(graph.orUndefined)

  /**
   * Awaits the invocation. The host refuses a result of another declared type,
   * so the value gets the expected schema back.
   */
  private[client] def awaitResult(raw: WasmRpcApi.RawInvocation): Future[Option[JsTypedSchemaValue]] =
    FutureInterop
      .fromBorrowingPromise(raw.awaitTool(host), host)
      .map(_.toOption.map(value => JsTypedSchemaValue(graph.get, value)))(ToolInvokerRuntime.executionContext)
}

object ToolResultDecoder {

  /** `expected` is the declared result, `None` for a command without one. */
  def apply(expected: => Option[SchemaGraph]): ToolResultDecoder =
    wire(expected.map(SchemaWire.schemaGraphToWit))

  /** [[apply]] for a schema in its wire form. */
  def wire(expected: => Option[WitSchemaGraph]): ToolResultDecoder = new ToolResultDecoder(expected)
}
