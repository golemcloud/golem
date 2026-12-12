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

import golem.config.{ConfigSchema, Secret}
import golem.host.SchemaWireInterop
import golem.host.js.{JsAccountId, JsAgentId, JsAgentMetadata, JsEnvironmentId, JsUuid}
import golem.host.js.schema.{JsSchemaGraph, JsSchemaValueTree}
import golem.schema.SchemaValue
import golem.schema.wire.{ConcreteCodec, SchemaWire}
import zio.ZIO
import zio.blocks.schema.{Modifier, Schema}
import zio.test.*

import scala.concurrent.Future
import scala.scalajs.js
import scala.scalajs.js.JSConverters.*
import scala.util.Try

object OplogProcessorSpec extends ZIOSpecDefault {
  final case class Settings(batchLimit: Int, labels: List[String]) derives Schema
  final case class Installation(
    callbackUrl: Option[String],
    @Modifier.config("golem.config.default", """{"batchLimit":16,"labels":["audit"]}""")
    settings: Settings
  ) derives Schema

  final case class Managed(token: Secret[String]) derives Schema
  final case class ReadConfig(label: String) derives Schema

  def spec = suite("OplogProcessor")(
    test("describes static fields and defaults in a shared graph") {
      val config = OplogProcessor.describeInstallationConfig(ConfigSchema[Installation]).asInstanceOf[js.Dynamic]
      val graph  = SchemaWire.schemaGraphRootsFromWit(
        SchemaWireInterop.graphFromJs(config.schema.asInstanceOf[JsSchemaGraph])
      )
      val fields   = config.fields.asInstanceOf[js.Array[js.Dynamic]].toList
      val defaults = fields.map { field =>
        if (js.isUndefined(field.defaultValue)) None
        else
          Some(
            SchemaWire.schemaValueFromWit(
              SchemaWireInterop.valueTreeFromJs(field.defaultValue.asInstanceOf[JsSchemaValueTree])
            )
          )
      }
      assertTrue(
        fields.map(_.path.asInstanceOf[js.Array[String]].toList) == List(List("callbackUrl"), List("settings")),
        fields.map(field => graph.at(field.valueType.asInstanceOf[Int])) ==
          ConfigSchema[Installation].describe(Nil).map(_.valueType.root),
        defaults == List(
          None,
          Some(
            SchemaValue.RecordValue(
              List(SchemaValue.S32Value(16), SchemaValue.ListValue(List(SchemaValue.StringValue("audit"))))
            )
          )
        )
      )
    },
    test("rejects managed installation fields") {
      val error = Try(OplogProcessor.describeInstallationConfig(ConfigSchema[Managed])).failed.get
      assertTrue(error.getMessage.contains("must be static"))
    },
    test("reads typed config for each delivery and returns the handler error") {
      val global   = js.Dynamic.global.globalThis
      val previous = global.selectDynamic("__golemScalaTestHost")
      var current  = "first"
      var paths    = List.empty[List[String]]
      var batches  = List.empty[(BigInt, String)]
      val guest    = OplogProcessor
        .guest[ReadConfig] { (batch, config) =>
          val label = config.value.label
          batches = batches :+ (batch.firstEntryIndex -> label)
          Future.successful(if (label == "second") Left("delivery failed") else Right(()))
        }
        .asInstanceOf[js.Dynamic]
      val uuid     = JsUuid(js.BigInt(0), js.BigInt(1))
      val agentId  = JsAgentId(uuid)
      val metadata = JsAgentMetadata(
        agentId,
        js.undefined,
        uuid,
        js.Array(),
        js.Array(),
        js.Array(),
        "idle",
        js.BigInt(1),
        js.BigInt(0),
        JsEnvironmentId(uuid)
      )
      def process(index: String) = guest
        .process(js.Dynamic.literal(accountId = JsAccountId(uuid)), agentId, metadata, js.BigInt(index), js.Array())
        .asInstanceOf[js.Promise[Unit]]
        .toFuture
      global.updateDynamic("__golemScalaTestHost")(
        js.Dynamic.literal(
          getConfigValue = (
            (path: js.Array[String], _: JsSchemaGraph) => {
              paths = paths :+ path.toList
              SchemaWireInterop.valueTreeToJs(ConcreteCodec.string.encodeValue(current))
            }
          )
        )
      )
      val (loadedDuringDiscovery, first, second) = try {
        guest.describeInstallationConfig()
        val loaded = paths.nonEmpty
        val first  = process("9007199254740993")
        current = "second"
        (loaded, first, process("9007199254740994"))
      } finally global.updateDynamic("__golemScalaTestHost")(previous)
      for {
        _      <- ZIO.fromFuture(_ => first).orDie
        result <- ZIO.fromFuture(_ => second).either
      } yield assertTrue(
        !loadedDuringDiscovery,
        paths == List(List("label"), List("label")),
        batches == List(BigInt("9007199254740993") -> "first", BigInt("9007199254740994") -> "second"),
        result == Left(js.JavaScriptException("delivery failed"))
      )
    }
  )
}
