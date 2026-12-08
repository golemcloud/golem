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

package golem

import golem.concurrent.Implicits.global
import golem.config.{AgentConfigSource, Config, ConfigBuilder, ConfigLoader, ConfigSchema}
import golem.host.SchemaWireInterop
import golem.host.js.{JsAccountId, JsAgentId, JsAgentMetadata, JsUuid}
import golem.schema.SchemaBuilder
import golem.schema.wire.{GraphEncoder, SchemaWire}

import java.util.UUID
import scala.concurrent.Future
import scala.scalajs.js
import scala.scalajs.js.JSConverters.*
import scala.scalajs.js.annotation.JSName
import scala.util.control.NonFatal

object OplogProcessor {

  /**
   * Raw delivery entry, not an enriched `OplogApi.OplogEntry`. The tag selects
   * the WIT payload.
   */
  @js.native
  sealed trait Entry extends js.Object {
    def tag: String                  = js.native
    @JSName("val") def value: js.Any = js.native
  }

  final case class Batch(
    accountId: UUID,
    agentId: AgentId,
    metadata: HostApi.AgentMetadata,
    firstEntryIndex: HostApi.OplogIndex,
    entries: Vector[Entry]
  )

  @js.native
  private trait AccountInfo extends js.Object {
    def accountId: JsAccountId = js.native
  }

  /**
   * Supply this value as the Scala.js top-level `oplogProcessor` export. The
   * typed config reads the current installation when accessed inside `process`,
   * not while describing its schema.
   */
  def guest[C](process: (Batch, Config[C]) => Future[Either[String, Unit]])(using
    schema: ConfigSchema[C],
    builder: ConfigBuilder[C]
  ): js.Object = {
    def run(
      account: AccountInfo,
      agentId: JsAgentId,
      metadata: JsAgentMetadata,
      firstEntryIndex: js.BigInt,
      entries: js.Array[Entry]
    ): js.Promise[Unit] = {
      val result = try {
        val batch = Batch(
          JsUuid.toUuid(account.accountId.uuid),
          JsAgentId.toAgentId(agentId),
          HostApi.fromHostMetadata(metadata),
          BigInt(firstEntryIndex.toString),
          entries.toVector
        )
        process(batch, ConfigLoader.createLazyConfig(builder))
      } catch {
        case NonFatal(error) => Future.failed(error)
      }
      FutureInterop.toPromise(
        result.recover { case NonFatal(error) => Left(Option(error.getMessage).getOrElse(error.toString)) }
          .flatMap(FutureInterop.fromEither)
      )
    }

    val processExport
      : js.Function5[AccountInfo, JsAgentId, JsAgentMetadata, js.BigInt, js.Array[Entry], js.Promise[Unit]] =
      (account, agentId, metadata, firstEntryIndex, entries) =>
        run(account, agentId, metadata, firstEntryIndex, entries)
    js.Dynamic.literal(describeInstallationConfig = (() => describeInstallationConfig(schema)), process = processExport)
  }

  private[golem] def describeInstallationConfig[C](schema: ConfigSchema[C]): js.Object = {
    val declarations = schema.describe(Nil)
    require(
      declarations.forall(_.source == AgentConfigSource.Local),
      "Processor installation config fields must be static"
    )
    val encoder = new GraphEncoder(SchemaBuilder.mergeGraphDefs(declarations.map(_.valueType)))
    val fields  = declarations.map { field =>
      js.Dynamic.literal(
        path = field.path.toJSArray,
        valueType = encoder.encodeType(field.valueType.root),
        defaultValue =
          field.defaultValue.map(v => SchemaWireInterop.valueTreeToJs(SchemaWire.schemaValueToWit(v))).orUndefined
      )
    }
    js.Dynamic.literal(schema = SchemaWireInterop.graphToJs(encoder.finish()), fields = fields.toJSArray)
  }
}
