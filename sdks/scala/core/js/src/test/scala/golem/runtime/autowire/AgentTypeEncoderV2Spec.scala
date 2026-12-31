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

package golem.runtime.autowire

import golem.config.{AgentConfigDeclaration, AgentConfigSource}
import golem.host.SchemaWireInterop
import golem.host.js.JsSnapshotting
import golem.host.js.schema._
import golem.reflection.Reflection
import golem.runtime.{
  AgentMetadata,
  AgentTypeKind,
  ConstructorMetadata,
  InputMetadata,
  MethodMetadata,
  OutputMetadata,
  WireAgentMetadata
}
import golem.runtime.http.{FileMapping, FileResponseHeader, HttpEndpointDetails, HttpMethod, HttpMountDetails}
import golem.schema.{IntoSchema, SchemaConflictError, SchemaGraph, SchemaType, SchemaTypeBody, SchemaTypeDef}
import golem.schema.wire.SchemaWire
import zio.ZIO
import zio.blocks.schema.Schema
import zio.test._

import scala.collection.immutable.ListMap
import scala.concurrent.Future
import scala.scalajs.js

/**
 * Slice 4a — [[AgentTypeEncoderV2]] builds ONE merged `schema-graph` per agent
 * and emits every constructor / method / config schema root as a
 * `type-node-index` into that single graph (§4.22). These tests pin the
 * load-bearing invariants: deterministic graph merge by stable type-id,
 * conflict rejection, `output-schema = unit|single`, `field-source`
 * user-supplied, `agent-config-declaration` indices, and the exact v2 JS shapes
 * from `golem_agent_2_0_0_common.d.ts`.
 */
object AgentTypeEncoderV2Spec extends ZIOSpecDefault {

  final case class Point(x: Int, y: Int)
  object Point {
    implicit val schema: Schema[Point] = Schema.derived
  }

  final case class Greeting(text: String)
  object Greeting {
    implicit val schema: Schema[Greeting] = Schema.derived
  }

  private def graphOf[A](implicit ev: IntoSchema[A]): SchemaGraph = ev.graph

  private val snapshotting: JsSnapshotting = JsSnapshotting.disabled

  // --- JS reflection helpers (mirror SchemaWireInteropSpec conventions) ------

  private def dyn(o: js.Any): js.Dynamic = o.asInstanceOf[js.Dynamic]
  private def rawVal(o: js.Any): js.Any  = dyn(o).selectDynamic("val")
  private def tag(o: js.Any): String     = dyn(o).selectDynamic("tag").asInstanceOf[String]

  /**
   * Resolve the `SchemaType` reachable from a `type-node-index` in a JS graph.
   */
  private def typeAt(jsGraph: JsSchemaGraph, index: Int): SchemaType = {
    val wit = SchemaWireInterop.graphFromJs(jsGraph)
    SchemaWire.schemaGraphFromWit(wit.copy(root = index)).root
  }

  /** A minimal request: no-arg constructor, a single unit method. */
  private def baseRequest(
    methods: List[AgentTypeEncoderV2.Method] = Nil,
    constructorParams: List[AgentTypeEncoderV2.Param] = Nil,
    config: List[AgentTypeEncoderV2.ConfigDecl] = Nil
  ): AgentTypeEncoderV2.AgentRequest =
    AgentTypeEncoderV2.AgentRequest(
      typeName = "MyAgent",
      kind = "regular",
      description = "an agent",
      mode = "durable",
      constructor = AgentTypeEncoderV2.Constructor(description = "ctor", params = constructorParams),
      methods = methods,
      snapshotting = snapshotting,
      config = config
    )

  override def spec: Spec[TestEnvironment, Any] =
    suite("AgentTypeEncoderV2Spec")(
      test("top-level scalar JS shape: typeName/description/mode/serial/sourceLanguage") {
        val at = AgentTypeEncoderV2.encode(baseRequest())
        assertTrue(
          at.typeName == "MyAgent",
          at.kind == "regular",
          at.description == "an agent",
          at.mode == "durable",
          !at.serial,
          AgentTypeEncoderV2.encode(baseRequest().copy(serial = true)).serial,
          at.sourceLanguage == "scala",
          at.methods.length == 0,
          at.dependencies.length == 0,
          at.config.length == 0
        )
      },
      test("low-level metadata preserves router kind, ordered mappings, provider, and any method") {
        val method = MethodMetadata(
          "route",
          None,
          None,
          None,
          InputMetadata(
            List(
              golem.runtime.ParameterMetadata(
                "request",
                golem.runtime.FieldSource.UserSupplied,
                golem.runtime.http.HttpRequest.intoSchema.graph
              )
            )
          ),
          OutputMetadata.Single(golem.runtime.http.HttpResponse.intoSchema.graph)
        )
        val provider =
          MethodMetadata("provider-text", None, None, None, InputMetadata.empty, OutputMetadata.Single(graphOf[String]))
        val metadata = AgentMetadata(
          "low-level-router",
          AgentTypeKind.HttpRouter,
          None,
          None,
          List(method),
          ConstructorMetadata(None, "low-level-router", None)
        )
        val mount = HttpMountDetails(
          pathPrefix = Nil,
          authRequired = false,
          phantomAgent = false,
          corsAllowedPatterns = Nil,
          webhookSuffix = Nil,
          staticBindings = List(
            FileMapping.Subtree(List("assets"), "/srv/assets"),
            FileMapping.Exact(List("favicon.ico"), "/srv/favicon.ico")
          ),
          filesystemBindings = Nil,
          openapiProviderMethod = Some("provider-text"),
          fileResponseHeaders = List(
            FileResponseHeader("Content-Security-Policy", "default-src 'self'"),
            FileResponseHeader("Referrer-Policy", "same-origin")
          )
        )
        val endpoint = HttpEndpointDetails(
          HttpMethod.Any,
          Nil,
          Nil,
          Nil,
          None,
          None
        )
        val lowLevel = metadata.copy(
          methods = List(method.copy(httpEndpoints = List(endpoint)), provider),
          httpMount = Some(mount)
        )
        val encoded       = AgentTypeEncoderV2.encode(AgentRequestBuilder.fromMetadata(lowLevel, "ephemeral"))
        val raw           = encoded.asInstanceOf[js.Dynamic]
        val encodedMount  = raw.selectDynamic("httpMount").asInstanceOf[js.Dynamic]
        val static        = encodedMount.selectDynamic("staticBindings").asInstanceOf[js.Array[js.Dynamic]]
        val filesystem    = encodedMount.selectDynamic("filesystemBindings").asInstanceOf[js.Array[js.Dynamic]]
        val staticHeaders = encodedMount.selectDynamic("fileResponseHeaders").asInstanceOf[js.Array[js.Dynamic]]
        val methods       = raw.selectDynamic("methods").asInstanceOf[js.Array[js.Dynamic]]
        val endpoints     = methods(0).selectDynamic("httpEndpoint").asInstanceOf[js.Array[js.Dynamic]]
        val regularMount  = mount.copy(
          staticBindings = Nil,
          filesystemBindings = List(FileMapping.Subtree(Nil, "/live")),
          openapiProviderMethod = None,
          fileResponseHeaders = List(
            FileResponseHeader("Content-Security-Policy", "default-src 'none'"),
            FileResponseHeader("Referrer-Policy", "no-referrer")
          )
        )
        val regular = lowLevel.copy(
          kind = AgentTypeKind.Regular,
          methods = List(method.copy(httpEndpoints = List(endpoint.copy(httpMethod = HttpMethod.Custom("ANY"))))),
          httpMount = Some(regularMount)
        )
        val encodedRegular = AgentTypeEncoderV2
          .encode(AgentRequestBuilder.fromMetadata(regular, "durable"))
          .asInstanceOf[js.Dynamic]
        val liveHeaders = encodedRegular
          .selectDynamic("httpMount")
          .selectDynamic("fileResponseHeaders")
          .asInstanceOf[js.Array[js.Dynamic]]
        val custom = encodedRegular
          .selectDynamic("methods")
          .asInstanceOf[js.Array[js.Dynamic]](0)
          .selectDynamic("httpEndpoint")
          .asInstanceOf[js.Array[js.Dynamic]](0)
          .selectDynamic("httpMethod")
        assertTrue(
          encoded.kind == "http-router",
          static(0).selectDynamic("tag").asInstanceOf[String] == "subtree",
          static(1).selectDynamic("tag").asInstanceOf[String] == "exact",
          filesystem.isEmpty,
          staticHeaders.map(_.selectDynamic("name").asInstanceOf[String]).toList == List(
            "Content-Security-Policy",
            "Referrer-Policy"
          ),
          staticHeaders.map(_.selectDynamic("value").asInstanceOf[String]).toList == List(
            "default-src 'self'",
            "same-origin"
          ),
          liveHeaders.map(_.selectDynamic("name").asInstanceOf[String]).toList == List(
            "Content-Security-Policy",
            "Referrer-Policy"
          ),
          liveHeaders.map(_.selectDynamic("value").asInstanceOf[String]).toList == List(
            "default-src 'none'",
            "no-referrer"
          ),
          encodedMount.selectDynamic("openapiProviderMethod").asInstanceOf[String] == "provider-text",
          endpoints(0).selectDynamic("httpMethod").selectDynamic("tag").asInstanceOf[String] == "any",
          custom.selectDynamic("tag").asInstanceOf[String] == "method",
          custom.selectDynamic("val").selectDynamic("tag").asInstanceOf[String] == "custom",
          custom.selectDynamic("val").selectDynamic("val").asInstanceOf[String] == "ANY"
        )
      },
      test("the A2A handler declaration is encoded on both builders and omitted when absent") {
        val handler = MethodMetadata(
          "onMessage",
          None,
          None,
          None,
          InputMetadata(
            List(
              golem.runtime.ParameterMetadata(
                "message",
                golem.runtime.FieldSource.UserSupplied,
                graphOf[golem.schema.Multimodal]
              )
            )
          ),
          OutputMetadata.Single(graphOf[golem.schema.Multimodal])
        )
        val a2a = golem.runtime.A2aDetails(
          "onMessage",
          List("text/plain"),
          Nil,
          List(
            golem.runtime.A2aSkillDetails("help", "Help", None, List("orders"), Nil),
            golem.runtime.A2aSkillDetails("refunds", "Refunds", Some("Handles refunds"), Nil, List("refund 7"))
          )
        )
        val metadata = AgentMetadata(
          "desk",
          AgentTypeKind.Regular,
          None,
          None,
          List(handler),
          ConstructorMetadata(None, "desk", None),
          a2a = Some(a2a)
        )
        def encodedA2a(agentType: JsAgentType) = agentType.asInstanceOf[js.Dynamic].selectDynamic("a2a")
        val viaMetadata                        = encodedA2a(AgentTypeEncoderV2.encode(AgentRequestBuilder.fromMetadata(metadata, "durable")))
        val viaWire                            = encodedA2a(
          AgentRequestBuilder.fromWire(golem.runtime.WireAgentMetadata.fromModel(metadata), "durable")
        )
        val withoutA2a = AgentTypeEncoderV2
          .encode(AgentRequestBuilder.fromMetadata(metadata.copy(a2a = None), "durable"))
          .asInstanceOf[js.Object]
        def skills(encoded: js.Dynamic) = encoded.selectDynamic("skills").asInstanceOf[js.Array[js.Dynamic]]
        assertTrue(
          List(viaMetadata, viaWire).forall { encoded =>
            encoded.selectDynamic("handler").asInstanceOf[String] == "onMessage" &&
            encoded.selectDynamic("accepts").asInstanceOf[js.Array[String]].toList == List("text/plain") &&
            encoded.selectDynamic("produces").asInstanceOf[js.Array[String]].isEmpty &&
            skills(encoded).map(_.selectDynamic("id").asInstanceOf[String]).toList == List("help", "refunds") &&
            !skills(encoded)(0).asInstanceOf[js.Object].hasOwnProperty("description") &&
            skills(encoded)(1).selectDynamic("description").asInstanceOf[String] == "Handles refunds" &&
            skills(encoded)(1).selectDynamic("examples").asInstanceOf[js.Array[String]].toList == List("refund 7")
          },
          !withoutA2a.hasOwnProperty("a2a")
        )
      },
      test("constructor input-schema uses parameters + per-field source/index") {
        val req = baseRequest(constructorParams =
          List(
            AgentTypeEncoderV2.Param("p", AgentTypeEncoderV2.FieldSource.UserSupplied, graphOf[Point]),
            AgentTypeEncoderV2.Param("g", AgentTypeEncoderV2.FieldSource.UserSupplied, graphOf[Greeting])
          )
        )
        val at     = AgentTypeEncoderV2.encode(req)
        val input  = at.constructor.inputSchema
        val fields = rawVal(input).asInstanceOf[js.Array[JsNamedField]]
        assertTrue(
          tag(input) == "parameters",
          fields.length == 2,
          fields(0).name == "p",
          tag(fields(0).source) == "user-supplied",
          fields(1).name == "g",
          tag(fields(1).source) == "user-supplied"
        ) &&
        assertTrue(
          // each field's `schema` index resolves to its own type in the merged graph
          typeAt(at.schema, fields(0).schema) == graphOf[Point].root,
          typeAt(at.schema, fields(1).schema) == graphOf[Greeting].root
        )
      },
      test("method output-schema: unit -> { tag: unit }") {
        val req = baseRequest(methods =
          List(
            AgentTypeEncoderV2.Method(
              name = "fireAndForget",
              description = "no result",
              params = Nil,
              output = None
            )
          )
        )
        val at = AgentTypeEncoderV2.encode(req)
        assertTrue(tag(at.methods(0).outputSchema) == "unit")
      },
      test("method output-schema: single(index) resolves to the output type") {
        val req = baseRequest(methods =
          List(
            AgentTypeEncoderV2.Method(
              name = "compute",
              description = "returns a point",
              params = Nil,
              output = Some(graphOf[Point])
            )
          )
        )
        val at  = AgentTypeEncoderV2.encode(req)
        val out = at.methods(0).outputSchema
        assertTrue(tag(out) == "single") &&
        assertTrue(typeAt(at.schema, rawVal(out).asInstanceOf[Int]) == graphOf[Point].root)
      },
      test("method input params carry name + source + resolvable index") {
        val req = baseRequest(methods =
          List(
            AgentTypeEncoderV2.Method(
              name = "m",
              description = "d",
              params = List(
                AgentTypeEncoderV2.Param("a", AgentTypeEncoderV2.FieldSource.UserSupplied, graphOf[Point]),
                AgentTypeEncoderV2.Param("b", AgentTypeEncoderV2.FieldSource.UserSupplied, graphOf[Greeting])
              ),
              output = None
            )
          )
        )
        val at     = AgentTypeEncoderV2.encode(req)
        val fields = rawVal(at.methods(0).inputSchema).asInstanceOf[js.Array[JsNamedField]]
        assertTrue(
          fields.length == 2,
          fields(0).name == "a",
          fields(1).name == "b",
          typeAt(at.schema, fields(0).schema) == graphOf[Point].root,
          typeAt(at.schema, fields(1).schema) == graphOf[Greeting].root
        )
      },
      test("config defaults survive metadata emission and host reflection without JSON normalization") {
        val declarations = List(
          AgentConfigDeclaration(
            AgentConfigSource.Local,
            List("db", "host"),
            graphOf[Greeting],
            Some(golem.schema.SchemaValue.RecordValue(List(golem.schema.SchemaValue.StringValue("db.example"))))
          ),
          AgentConfigDeclaration(
            AgentConfigSource.Local,
            List("optional"),
            graphOf[Option[String]],
            Some(golem.schema.SchemaValue.OptionValue(None))
          ),
          AgentConfigDeclaration(
            AgentConfigSource.Secret,
            List("password"),
            graphOf[String].copy(root =
              SchemaType(SchemaTypeBody.SecretType(golem.schema.SecretSpec(graphOf[String].root)))
            )
          )
        )
        val metadata = AgentMetadata(
          "ConfiguredAgent",
          AgentTypeKind.Regular,
          None,
          None,
          Nil,
          ConstructorMetadata(None, "", None),
          config = declarations
        )
        val dynamic  = AgentTypeEncoderV2.encode(AgentRequestBuilder.fromMetadata(metadata, "durable"))
        val compiled = AgentRequestBuilder.fromWire(WireAgentMetadata.fromModel(metadata), "durable")
        val global   = js.Dynamic.global.globalThis
        val previous = global.selectDynamic("__golemScalaTestHost")
        global.updateDynamic("__golemScalaTestHost")(
          js.Dynamic.literal(
            "getAgentType" -> js.Any.fromFunction1((name: String) =>
              js.Promise.resolve[js.Any](
                JsRegisteredAgentType(
                  if (name == "compiled") compiled else dynamic
                )
              )
            )
          )
        )
        ZIO.fromFuture { implicit ec =>
          Future.sequence(
            List("dynamic", "compiled").map(name => Reflection.getAgentType(name).map(_.toOption.flatten.get))
          )
        }.map { reflected =>
          assertTrue(
            List(dynamic, compiled).forall(at =>
              at.config.toList
                .map(
                  _.defaultValue.toOption.map(value =>
                    SchemaWire.schemaValueFromWit(SchemaWireInterop.valueTreeFromJs(value))
                  )
                ) == declarations.map(_.defaultValue) &&
                at.config.toList.map(_.path.toList) == declarations.map(_.path) &&
                at.config.toList.map(_.source) == List("local", "local", "secret") &&
                at.config.toList.zip(declarations).forall { case (config, declaration) =>
                  typeAt(at.schema, config.valueType) == declaration.valueType.root
                }
            ),
            reflected.forall(
              _.config.map(_.defaultValue) == declarations.map(_.defaultValue)
            ),
            reflected.forall(_.config.map(_.path) == declarations.map(_.path)),
            reflected.forall(_.config.map(_.source) == List("local", "local", "secret")),
            reflected.forall(_.config.map(_.schema.graph.root) == declarations.map(_.valueType.root))
          )
        }
          .ensuring(ZIO.succeed(global.updateDynamic("__golemScalaTestHost")(previous)))
      },
      test("shared defs are merged once: same type used twice has one def entry") {
        // Two constructor params of the same record type must merge to a single
        // def (no duplicate, no conflict), and both roots must resolve equally.
        val req = baseRequest(constructorParams =
          List(
            AgentTypeEncoderV2.Param("p1", AgentTypeEncoderV2.FieldSource.UserSupplied, graphOf[Point]),
            AgentTypeEncoderV2.Param("p2", AgentTypeEncoderV2.FieldSource.UserSupplied, graphOf[Point])
          )
        )
        val at        = AgentTypeEncoderV2.encode(req)
        val wit       = SchemaWireInterop.graphFromJs(at.schema)
        val pointDefs = wit.defs.count(d => d.name.contains("Point"))
        val fields    = rawVal(at.constructor.inputSchema).asInstanceOf[js.Array[JsNamedField]]
        assertTrue(
          pointDefs == 1,
          typeAt(at.schema, fields(0).schema) == graphOf[Point].root,
          typeAt(at.schema, fields(1).schema) == graphOf[Point].root
        )
      },
      test("conflicting same-id defs are rejected with SchemaConflictError") {
        val id = "golem.test.Conflicting"
        val g1 = SchemaGraph(
          ListMap(id -> SchemaTypeDef(SchemaType(SchemaTypeBody.RecordType(Nil)), Some("Conflicting"))),
          SchemaType(SchemaTypeBody.RefType(id))
        )
        val g2 = SchemaGraph(
          ListMap(id -> SchemaTypeDef(SchemaType(SchemaTypeBody.StringType), Some("Conflicting"))),
          SchemaType(SchemaTypeBody.RefType(id))
        )
        val req = baseRequest(constructorParams =
          List(
            AgentTypeEncoderV2.Param("a", AgentTypeEncoderV2.FieldSource.UserSupplied, g1),
            AgentTypeEncoderV2.Param("b", AgentTypeEncoderV2.FieldSource.UserSupplied, g2)
          )
        )
        val result = scala.util.Try(AgentTypeEncoderV2.encode(req))
        assertTrue(result.failed.toOption.exists(_.isInstanceOf[SchemaConflictError]))
      },
      test("schema.root is a structural placeholder (empty record)") {
        // §4.22: schema.root is not the semantic root; the encoder finishes with
        // a placeholder empty-record root.
        val at  = AgentTypeEncoderV2.encode(baseRequest())
        val wit = SchemaWireInterop.graphFromJs(at.schema)
        assertTrue(wit.typeNodes(wit.root).body == golem.schema.wire.WitSchemaTypeBody.RecordType(Vector.empty))
      }
    )
}
