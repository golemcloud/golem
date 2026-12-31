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

package golem.schema

import golem.schema.validation.WellFormedness
import golem.schema.wire.*
import golem.websocket.WebsocketMessage
import zio.blocks.schema.Schema
import zio.blocks.schema.json.Json
import zio.test.*

import scala.collection.immutable.ListMap

object MultimodalSpec extends ZIOSpecDefault {
  import Multimodal.{BinaryContent, BinaryPart, PartAnnotations, TextPart}

  final case class Reply(id: String, body: Multimodal, updates: List[TaskUpdate], last: Option[TaskUpdate])
  object Reply { implicit val schema: Schema[Reply] = Schema.derived }

  private val annotated = PartAnnotations(
    mediaType = Some("text/markdown"),
    filename = Some("notes.md"),
    metadata = Some(ListMap("lang" -> Json.String("en"), "score" -> Json.Number(BigDecimal(3))))
  )

  private val everyPart = Multimodal.of(
    Multimodal.text("plain"),
    TextPart("# notes", annotated),
    Multimodal.binary(Array[Byte](0, -1, 7), "image/png"),
    Multimodal.url("https://example.com/a.pdf", PartAnnotations(filename = Some("a.pdf"))),
    Multimodal.data(Json.Object("pages" -> Json.Number(BigDecimal(3)))),
    Multimodal.data(Json.Null, PartAnnotations(metadata = Some(ListMap.empty)))
  )

  private val updates = List(
    TaskUpdate.progress(Multimodal.text("working")),
    TaskUpdate.artifact("a", List(Multimodal.text("1"))),
    TaskUpdate.artifact("b", List(Multimodal.text("2")), append = true),
    TaskUpdate.artifact("c", List(Multimodal.text("3")), last = true),
    TaskUpdate.artifact("d", Nil, append = true, last = true)
  )

  private def agrees[A](value: A)(using codec: ConcreteCodec[A], into: IntoSchema[A], from: FromSchema[A]) = {
    val encoded = codec.encode(value)
    assertTrue(
      SchemaWire.schemaGraphFromWit(encoded.graph) == into.graph,
      SchemaWire.schemaValueFromWit(encoded.value) == into.toValue(value),
      codec.decode(encoded.value) == value,
      from.fromValue(into.toValue(value)) == Right(value)
    )
  }

  private given ConcreteCodec[Multimodal]        = Multimodal.concreteCodec
  private given ConcreteCodec[TaskUpdate]        = TaskUpdate.concreteCodec
  private given ConcreteCodec[WebsocketMessage]  = WebsocketMessage.concreteCodec
  private given replyCodec: ConcreteCodec[Reply] = ConcreteCodec.derived

  override def spec = suite("MultimodalSpec")(
    test("the schema types are well formed and carry their roles") {
      assertTrue(
        WellFormedness.validateGraph(IntoSchema[Multimodal].graph).isRight,
        WellFormedness.validateGraph(IntoSchema[TaskUpdate].graph).isRight,
        WellFormedness.validateGraph(IntoSchema[Reply].graph).isRight,
        IntoSchema[Multimodal].graph.root.metadata.role.contains(Role.StandardMultimodal),
        IntoSchema[TaskUpdate].graph.root.metadata.role.contains(Role.TaskUpdate)
      )
    },
    test("every part kind round-trips on both paths, keeping absent and empty metadata apart") {
      val decoded = Multimodal.fromSchema.fromValue(Multimodal.intoSchema.toValue(everyPart))
      assertTrue(
        decoded.toOption.exists(_.parts(4).annotations.metadata.isEmpty),
        decoded.toOption.exists(_.parts(5).annotations.metadata.contains(ListMap.empty)),
        decoded.toOption.exists(
          _.parts(2) == BinaryPart(
            BinaryContent.Inline(Array[Byte](0, -1, 7)),
            PartAnnotations(mediaType = Some("image/png"))
          )
        )
      ) && agrees(everyPart)
    },
    test("every task update case and flag combination round-trips") {
      assertTrue(
        updates.collect { case TaskUpdate.Artifact(_, _, append, last) => (append, last) }.toSet ==
          Set((false, false), (true, false), (false, true), (true, true))
      ) && updates.map(agrees(_)).reduce(_ && _)
    },
    test("nested in a derived record, both types use their shapes and round-trip") {
      val reply  = Reply("r1", everyPart, updates, Some(updates.last))
      val graph  = IntoSchema[Reply].graph
      val root   = golem.schema.validation.RefResolution.resolveRef(graph, graph.root).toOption.get
      val fields = root.body match {
        case SchemaTypeBody.RecordType(fields) => fields.map(f => f.name -> f.body).toMap
        case _                                 => Map.empty[String, SchemaType]
      }
      assertTrue(
        fields.get("body").contains(StandardShapes.multimodalType),
        FromSchema[Reply].fromValue(IntoSchema[Reply].toValue(reply)) == Right(reply)
      ) && agrees(reply)
    },
    test("WebSocket messages round-trip with their kind") {
      val messages = List(
        WebsocketMessage.Text("hello"),
        WebsocketMessage.Text(""),
        WebsocketMessage.Binary(Vector[Byte](0, -97, -1)),
        WebsocketMessage.Binary(Vector.empty),
        WebsocketMessage.Binary("valid utf-8".getBytes("UTF-8").toVector)
      )
      assertTrue(
        WellFormedness.validateGraph(IntoSchema[WebsocketMessage].graph).isRight,
        IntoSchema[WebsocketMessage].graph.root.metadata.role.contains(Role.Other("web-socket-message"))
      ) && messages.map(agrees[WebsocketMessage](_)).reduce(_ && _)
    },
    test("a value of another shape is rejected") {
      assertTrue(
        WebsocketMessage.fromSchema
          .fromValue(SchemaValue.VariantValue(0, Some(SchemaValue.BinaryValue(Vector.empty, None))))
          .isLeft,
        Multimodal.fromSchema.fromValue(SchemaValue.StringValue("x")).isLeft,
        TaskUpdate.fromSchema.fromValue(SchemaValue.VariantValue(2, None)).isLeft
      )
    }
  )
}
