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

import golem.reflection.SchemaRef
import golem.schema.*
import scala.collection.immutable.ListMap
import zio.blocks.schema.json.Json
import zio.test._

object ConfigSchemaSpec extends ZIOSpecDefault {
  private def secretGraph[A](implicit into: IntoSchema[A]): SchemaGraph =
    SchemaGraph(into.graph.defs, SchemaType(SchemaTypeBody.SecretType(SecretSpec(into.graph.root))))

  override def spec: Spec[TestEnvironment, Any] =
    suite("ConfigSchemaSpec")(
      test("config examples follow root, field, case and named-definition projections") {
        val childExample = MetadataEnvelope(examples = List("{\"HTTPServer\":\"API_KEY\"}"))
        val child        = t.record(List(t.field("HTTPServer", t.string))).copy(metadata = childExample)
        val choice       = t.variant(
          List(
            VariantCaseType("SEND_MAIL", Some(t.ref("child")), childExample),
            VariantCaseType("NO_TOKEN")
          )
        )
        val root = t
          .record(
            List(
              NamedFieldType(
                "Delivery",
                choice,
                MetadataEnvelope(examples = List("{\"SEND_MAIL\":{\"HTTPServer\":\"API_KEY\"}}"))
              ),
              t.field("Mode", t.`enum`(List("SEND_MAIL", "NO_TOKEN"))),
              t.field("Entries", t.map(t.string, t.ref("child")))
            )
          )
          .copy(metadata =
            MetadataEnvelope(examples =
              List(
                "{\"Delivery\":{\"SEND_MAIL\":{\"HTTPServer\":\"API_KEY\"}},\"Mode\":\"NO_TOKEN\",\"Entries\":[[\"API_KEY\",{\"HTTPServer\":\"API_KEY\"}]]}"
              )
            )
          )
        val original      = SchemaGraph(ListMap("child" -> SchemaTypeDef(child)), root)
        val projected     = ConfigSchema.canonicalGraph(original)
        val example       = Json.parseUnsafe(projected.root.metadata.examples.head)
        val fields        = projected.root.body.asInstanceOf[SchemaTypeBody.RecordType].fields
        val cases         = fields.head.body.body.asInstanceOf[SchemaTypeBody.VariantType].cases
        val expectedChild = Json.parseUnsafe("{\"httpServer\":\"API_KEY\"}")
        assertTrue(
          example == Json.parseUnsafe(
            "{\"delivery\":{\"sendMail\":{\"httpServer\":\"API_KEY\"}},\"mode\":\"noToken\",\"entries\":[[\"API_KEY\",{\"httpServer\":\"API_KEY\"}]]}"
          ),
          SchemaRef(projected).validateJson(example).isRight,
          Json.parseUnsafe(fields.head.metadata.examples.head) == Json.parseUnsafe(
            "{\"sendMail\":{\"httpServer\":\"API_KEY\"}}"
          ),
          Json.parseUnsafe(cases.head.metadata.examples.head) == expectedChild,
          Json.parseUnsafe(projected.defs("child/config").body.metadata.examples.head) == expectedChild,
          original.root.metadata.examples == root.metadata.examples,
          original.defs("child").body == child
        )
      },
      suite("primitive leaf instances")(
        test("String produces local declaration") {
          val decls = ConfigSchema[String].describe(List("key"))
          assertTrue(
            decls.size == 1,
            decls.head.source == AgentConfigSource.Local,
            decls.head.path == List("key"),
            decls.head.valueType == IntoSchema[String].graph
          )
        },
        test("Int produces local declaration") {
          val decls = ConfigSchema[Int].describe(List("count"))
          assertTrue(
            decls.size == 1,
            decls.head.source == AgentConfigSource.Local,
            decls.head.path == List("count"),
            decls.head.valueType == IntoSchema[Int].graph
          )
        },
        test("Long produces local declaration") {
          val decls = ConfigSchema[Long].describe(List("id"))
          assertTrue(
            decls.size == 1,
            decls.head.source == AgentConfigSource.Local,
            decls.head.path == List("id"),
            decls.head.valueType == IntoSchema[Long].graph
          )
        },
        test("Double produces local declaration") {
          val decls = ConfigSchema[Double].describe(List("rate"))
          assertTrue(
            decls.size == 1,
            decls.head.source == AgentConfigSource.Local,
            decls.head.path == List("rate"),
            decls.head.valueType == IntoSchema[Double].graph
          )
        },
        test("Boolean produces local declaration") {
          val decls = ConfigSchema[Boolean].describe(List("enabled"))
          assertTrue(
            decls.size == 1,
            decls.head.source == AgentConfigSource.Local,
            decls.head.path == List("enabled"),
            decls.head.valueType == IntoSchema[Boolean].graph
          )
        }
      ),
      suite("Secret instance")(
        test("Secret[String] produces secret declaration") {
          val decls = ConfigSchema[Secret[String]].describe(List("apiKey"))
          assertTrue(
            decls.size == 1,
            decls.head.source == AgentConfigSource.Secret,
            decls.head.path == List("apiKey"),
            decls.head.valueType == secretGraph[String]
          )
        },
        test("Secret[Int] produces secret declaration with int type") {
          val decls = ConfigSchema[Secret[Int]].describe(List("pin"))
          assertTrue(
            decls.size == 1,
            decls.head.source == AgentConfigSource.Secret,
            decls.head.path == List("pin"),
            decls.head.valueType == secretGraph[Int]
          )
        }
      ),
      suite("path propagation")(
        test("empty path produces empty path in declaration") {
          val decls = ConfigSchema[String].describe(Nil)
          assertTrue(decls.head.path == Nil)
        },
        test("multi-segment path is preserved") {
          val decls = ConfigSchema[String].describe(List("a", "b", "c"))
          assertTrue(decls.head.path == List("a", "b", "c"))
        }
      ),
      suite("ConfigOverride (internal)")(
        test("String override has correct path and type") {
          val ov = ConfigOverride[String](List("key"), "hello")
          assertTrue(
            ov.path == List("key"),
            ov.value.value == SchemaValue.StringValue("hello"),
            ov.value.graph == IntoSchema[String].graph
          )
        },
        test("Int override has correct path and value") {
          val ov = ConfigOverride[Int](List("count"), 42)
          assertTrue(
            ov.path == List("count"),
            ov.value.value == SchemaValue.S32Value(42),
            ov.value.graph == IntoSchema[Int].graph
          )
        },
        test("Boolean override encodes correctly") {
          val ov = ConfigOverride[Boolean](List("flag"), true)
          assertTrue(
            ov.value.value == SchemaValue.BoolValue(true),
            ov.value.graph == IntoSchema[Boolean].graph
          )
        }
      )
    )
}
