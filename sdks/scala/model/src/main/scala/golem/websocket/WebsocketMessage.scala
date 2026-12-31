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

package golem.websocket

import golem.schema.*
import golem.schema.wire.ConcreteCodec
import zio.blocks.schema.{DynamicValue, Schema}

import scala.collection.immutable.ListMap

/**
 * A WebSocket message: text or binary.
 *
 * It is a schema type, so it can be the item type of a stream. On a `webSocket`
 * route, each item is one text or binary message of the connection when this is
 * the only item stream in its direction. With several, each message is the JSON
 * envelope `{"stream": name, "item": value}`.
 *
 * The schema is `variant { text(string), binary(binary) }` with the
 * `web-socket-message` role, as `golem_schema::schema::websocket_message`
 * defines it on the host.
 */
sealed trait WebsocketMessage extends Product with Serializable

object WebsocketMessage {
  final case class Text(value: String)         extends WebsocketMessage
  final case class Binary(value: Vector[Byte]) extends WebsocketMessage

  private[golem] final val Fqn = "golem.websocket.WebsocketMessage"

  private final val TextCase   = 0
  private final val BinaryCase = 1

  private[golem] val schemaType: SchemaType = SchemaType(
    SchemaTypeBody.VariantType(
      List(
        t.variantCase("text", Some(t.string)),
        t.variantCase("binary", Some(SchemaType(SchemaTypeBody.BinaryType(BinaryRestrictions()))))
      )
    ),
    MetadataEnvelope(role = Some(Role.Other("web-socket-message")))
  )

  private[golem] def toSchemaValue(message: WebsocketMessage): SchemaValue = message match {
    case Text(value) =>
      SchemaValue.VariantValue(TextCase, Some(SchemaValue.StringValue(UnicodeText.encodeString(value))))
    case Binary(value) => SchemaValue.VariantValue(BinaryCase, Some(SchemaValue.BinaryValue(value, None)))
  }

  private[golem] def fromSchemaValue(value: SchemaValue): WebsocketMessage = value match {
    case SchemaValue.VariantValue(TextCase, Some(SchemaValue.StringValue(text)))       => Text(text)
    case SchemaValue.VariantValue(BinaryCase, Some(SchemaValue.BinaryValue(bytes, _))) => Binary(bytes)
    case other                                                                         =>
      throw FromSchemaError(s"expected a WebSocket message, got $other")
  }

  implicit val schema: Schema[WebsocketMessage] =
    Schema[DynamicValue].transform[WebsocketMessage](
      dv => fromSchemaValue(StandardShapes.fromDynamic(schemaType, dv)),
      message => StandardShapes.toDynamic(schemaType, toSchemaValue(message))
    )

  implicit val intoSchema: IntoSchema[WebsocketMessage] = new IntoSchema[WebsocketMessage] {
    override lazy val graph: SchemaGraph                       = SchemaGraph(ListMap.empty, schemaType)
    override def toValue(value: WebsocketMessage): SchemaValue = toSchemaValue(value)
  }

  implicit val fromSchema: FromSchema[WebsocketMessage] = new FromSchema[WebsocketMessage] {
    override def fromValue(value: SchemaValue): Either[FromSchemaError, WebsocketMessage] =
      StandardShapes.attempt(fromSchemaValue(value))
  }

  val concreteCodec: ConcreteCodec[WebsocketMessage] =
    StandardShapes.concreteCodec(schemaType, toSchemaValue, fromSchemaValue)
}
