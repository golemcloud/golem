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

package golem.config

import golem.BaseAgent
import golem.runtime.annotations.agentDefinition
import golem.runtime.macros.AgentMacros
import golem.runtime.AgentMetadata
import golem.schema.{IntoSchema, SchemaGraph, SchemaType, SchemaTypeBody, SecretSpec}
import zio.test._

import zio.blocks.schema.Schema

import scala.concurrent.Future

object ConfigMetadataSpec extends ZIOSpecDefault {

  private def secretGraph[A](implicit into: IntoSchema[A]): SchemaGraph =
    SchemaGraph(into.graph.defs, SchemaType(SchemaTypeBody.SecretType(SecretSpec(into.graph.root))))

  // ---------------------------------------------------------------------------
  // Config types — Schema instances provide ConfigSchema automatically
  // ---------------------------------------------------------------------------

  final case class TestDbConfig(host: String, secret: Secret[String])
  object TestDbConfig {
    implicit val schema: Schema[TestDbConfig] = Schema.derived
  }

  final case class NestedAppConfig(appName: String, db: TestDbConfig)
  object NestedAppConfig {
    implicit val schema: Schema[NestedAppConfig] = Schema.derived
  }

  // ---------------------------------------------------------------------------
  // Agent traits (metadata-only, no registration to avoid WASM host deps)
  // ---------------------------------------------------------------------------

  @agentDefinition()
  trait ConfigTestAgent extends BaseAgent with AgentConfig[TestDbConfig] {
    class Id()
    def ping(): Future[String]
  }

  @agentDefinition()
  trait NestedConfigAgent extends BaseAgent with AgentConfig[NestedAppConfig] {
    class Id()
    def info(): Future[String]
  }

  @agentDefinition()
  trait NoConfigAgent extends BaseAgent {
    class Id()
    def ping(): Future[String]
  }

  // Generate metadata via macro without full agent registration
  private lazy val configMeta: AgentMetadata   = AgentMacros.agentMetadata[ConfigTestAgent]
  private lazy val nestedMeta: AgentMetadata   = AgentMacros.agentMetadata[NestedConfigAgent]
  private lazy val noConfigMeta: AgentMetadata = AgentMacros.agentMetadata[NoConfigAgent]

  // ---------------------------------------------------------------------------
  // Tests
  // ---------------------------------------------------------------------------

  override def spec = suite("ConfigMetadataSpec")(
    test("config reveal keeps its fresh capability until the promise resolves or rejects") {
      zio.ZIO.fromFuture { _ =>
        import golem.concurrent.Implicits.global
        import golem.host.SchemaWireInterop
        import golem.schema.{GuestSecretHandle, SchemaValue}
        import golem.schema.wire.SchemaWire
        import scala.scalajs.js
        var drops                              = 0
        var finish: js.Function1[js.Any, Unit] = null
        var refuse: js.Function1[Any, Unit]    = null
        val raw                                = js.Dynamic.literal()
        js.Dynamic.global.Reflect
          .set(raw, js.Dynamic.global.Symbol.selectDynamic("dispose"), (() => { drops += 1 }): js.Function0[Unit])
        def handleTree = SchemaWireInterop.valueTreeToJs(
          SchemaWire.schemaValueToWit(SchemaValue.SecretValue(GuestSecretHandle.fromRaw(raw)))
        )
        val valueTree =
          SchemaWireInterop.valueTreeToJs(SchemaWire.schemaValueToWit(SchemaValue.StringValue("selected-revision")))
        js.Dynamic.global.globalThis.updateDynamic("__golemScalaTestHost")(
          js.Dynamic.literal(
            getConfigValue = ((path: js.Any, graph: js.Any) => handleTree): js.Function2[js.Any, js.Any, js.Any],
            reveal = (
              (resource: js.Any, graph: js.Any) =>
                new js.Promise[js.Any]((yes, no) => {
                  finish = value => { yes(value); () }
                  refuse = error => { no(error); () }
                })
            ): js.Function2[js.Any, js.Any, js.Promise[js.Any]]
          )
        )
        val secret             = ConfigLoader.loadSecret[String](List("secret"))
        val pending            = secret.get
        val aliveBeforeSuccess = drops == 0
        finish(valueTree)
        pending.flatMap { result =>
          val releasedSuccess    = drops == 1
          val failed             = secret.get
          val aliveBeforeFailure = drops == 1
          refuse(new js.Error("unavailable"))
          failed.failed.map { _ =>
            assertTrue(
              result == "selected-revision",
              aliveBeforeSuccess,
              releasedSuccess,
              aliveBeforeFailure,
              drops == 2
            )
          }
        }
      }
    },
    test("a configured secret verifies each signature form without a reveal") {
      zio.ZIO.fromFuture { _ =>
        import golem.concurrent.Implicits.global
        import golem.host.SchemaWireInterop
        import golem.schema.{GuestSecretHandle, SchemaValue}
        import golem.schema.wire.SchemaWire
        import scala.scalajs.js
        import scala.scalajs.js.typedarray.Uint8Array
        val events  = scala.collection.mutable.ListBuffer.empty[String]
        val pending = scala.collection.mutable.ListBuffer.empty[js.Function1[Boolean, Unit]]
        val refuse  = scala.collection.mutable.ListBuffer.empty[js.Function1[Any, Unit]]
        val raw     = js.Dynamic.literal()
        js.Dynamic.global.Reflect
          .set(raw, js.Dynamic.global.Symbol.selectDynamic("dispose"), (() => { events += "drop" }): js.Function0[Any])
        def hex(bytes: Uint8Array) = bytes.map(byte => f"$byte%02x").mkString
        js.Dynamic.global.globalThis.updateDynamic("__golemScalaTestHost")(
          js.Dynamic.literal(
            getConfigValue = (
              (path: js.Any, graph: js.Any) =>
                SchemaWireInterop.valueTreeToJs(
                  SchemaWire.schemaValueToWit(SchemaValue.SecretValue(GuestSecretHandle.fromRaw(raw)))
                )
            ): js.Function2[js.Any, js.Any, js.Any],
            verifyMac = (
              (
                key: js.Any,
                algorithm: String,
                message: Uint8Array,
                signature: Uint8Array,
                encoding: js.UndefOr[String]
              ) => {
                events += s"${key eq raw} $algorithm ${hex(message)} ${hex(signature)} $encoding"
                new js.Promise[Boolean]((yes, no) => {
                  pending += (value => { yes(value); () })
                  refuse += (error => { no(error); () })
                  ()
                })
              }
            ): js.Function5[js.Any, String, Uint8Array, Uint8Array, js.UndefOr[String], js.Promise[Boolean]]
          )
        )
        val secret  = ConfigLoader.loadSecret[String](List("secret"))
        val message = Array[Byte](0, -1)

        def check(algorithm: MacAlgorithm, signature: MacSignature, verdict: Boolean): Future[Boolean] = {
          val result = secret.verifyMac(algorithm, message, signature)
          events += "pending"
          pending.remove(0)(verdict)
          result
        }

        for {
          hexResult    <- check(MacAlgorithm.HmacSha256, MacSignature.Hex("0a"), verdict = true)
          base64Result <- check(MacAlgorithm.HmacSha1, MacSignature.Base64("Cg=="), verdict = false)
          rawResult    <- check(MacAlgorithm.HmacSha1, MacSignature.Raw(Array[Byte](-128)), verdict = true)
          refused       = secret.verifyMac(MacAlgorithm.HmacSha256, message, MacSignature.Hex("0b"))
          _             = refuse.last(new js.Error("hold-denied"))
          refusal      <- refused.failed
        } yield assertTrue(
          List(hexResult, base64Result, rawResult) == List(true, false, true),
          refusal.getMessage.contains("hold-denied"),
          events.toList == List(
            "true hmac-sha256 00ff 3061 hex",
            "pending",
            "drop",
            "true hmac-sha1 00ff 43673d3d base64",
            "pending",
            "drop",
            "true hmac-sha1 00ff 80 undefined",
            "pending",
            "drop",
            "true hmac-sha256 00ff 3062 hex",
            "drop"
          )
        )
      }
    },
    suite("agent with config")(
      test("metadata has non-empty config declarations") {
        assertTrue(configMeta.config.nonEmpty)
      },
      test("metadata has correct number of config declarations") {
        assertTrue(configMeta.config.size == 2)
      },
      test("local field appears with Local source") {
        assertTrue(
          configMeta.config.exists(d => d.path == List("host") && d.source == AgentConfigSource.Local)
        )
      },
      test("secret field appears with Secret source") {
        assertTrue(
          configMeta.config.exists(d => d.path == List("secret") && d.source == AgentConfigSource.Secret)
        )
      },
      test("local field has schema-native value type") {
        assertTrue(
          configMeta.config.exists(d => d.path == List("host") && d.valueType == IntoSchema[String].graph)
        )
      },
      test("secret field has schema-native secret handle value type") {
        assertTrue(
          configMeta.config.exists(d => d.path == List("secret") && d.valueType == secretGraph[String])
        )
      }
    ),
    suite("agent with nested config")(
      test("metadata has declarations for all leaf fields") {
        assertTrue(nestedMeta.config.size == 3)
      },
      test("top-level field has single-segment path") {
        assertTrue(
          nestedMeta.config.exists(d => d.path == List("appName") && d.source == AgentConfigSource.Local)
        )
      },
      test("nested local field has multi-segment path") {
        assertTrue(
          nestedMeta.config.exists(d => d.path == List("db", "host") && d.source == AgentConfigSource.Local)
        )
      },
      test("nested secret field has multi-segment path") {
        assertTrue(
          nestedMeta.config.exists(d => d.path == List("db", "secret") && d.source == AgentConfigSource.Secret)
        )
      }
    ),
    suite("agent without config")(
      test("metadata has empty config declarations") {
        assertTrue(noConfigMeta.config.isEmpty)
      }
    )
  )
}
