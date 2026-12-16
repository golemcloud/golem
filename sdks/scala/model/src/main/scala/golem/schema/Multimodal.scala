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

import golem.schema.wire.*
import zio.blocks.chunk.Chunk
import zio.blocks.schema.json.Json
import zio.blocks.schema.{DynamicValue => DV, PrimitiveValue, Schema}

import scala.collection.immutable.ListMap

/**
 * The standard multimodal value: text, binary and JSON data parts. It is the
 * value that A2A, MCP and the other Golem protocols share, and the only input
 * an A2A handler accepts.
 *
 * {{{
 * val reply = Multimodal.of(Multimodal.text("done"), Multimodal.data(Json.Object("pages" -> Json.Number(3))))
 * }}}
 *
 * The schema is a list of `text`, `binary` and `data` parts with the
 * `standard-multimodal` role.
 */
final case class Multimodal(parts: List[Multimodal.Part])

object Multimodal {

  /** Optional fields every standard part carries. */
  final case class PartAnnotations(
    mediaType: Option[String] = None,
    filename: Option[String] = None,
    metadata: Option[ListMap[String, Json]] = None
  )

  object PartAnnotations {
    val empty: PartAnnotations = PartAnnotations()
  }

  /** One part of the standard multimodal value. */
  sealed trait Part extends Product with Serializable {
    def annotations: PartAnnotations
  }

  final case class TextPart(text: String, annotations: PartAnnotations = PartAnnotations.empty) extends Part

  final case class BinaryPart(content: BinaryContent, annotations: PartAnnotations = PartAnnotations.empty) extends Part

  final case class DataPart(data: Json, annotations: PartAnnotations = PartAnnotations.empty) extends Part

  /** The content of a binary part: inline bytes or a URL reference. */
  sealed trait BinaryContent extends Product with Serializable

  object BinaryContent {
    final case class Inline(bytes: Array[Byte]) extends BinaryContent {
      override def equals(other: Any): Boolean = other match {
        case that: Inline => java.util.Arrays.equals(bytes, that.bytes)
        case _            => false
      }
      override def hashCode: Int    = java.util.Arrays.hashCode(bytes)
      override def toString: String = s"Inline(<${bytes.length} bytes>)"
    }
    final case class Url(url: String) extends BinaryContent
  }

  def of(parts: Part*): Multimodal = Multimodal(parts.toList)

  def text(text: String, annotations: PartAnnotations = PartAnnotations.empty): Part = TextPart(text, annotations)

  def binary(bytes: Array[Byte], mediaType: String, annotations: PartAnnotations = PartAnnotations.empty): Part =
    BinaryPart(BinaryContent.Inline(bytes), annotations.copy(mediaType = Some(mediaType)))

  def url(url: String, annotations: PartAnnotations = PartAnnotations.empty): Part =
    BinaryPart(BinaryContent.Url(url), annotations)

  def data(data: Json, annotations: PartAnnotations = PartAnnotations.empty): Part = DataPart(data, annotations)

  implicit val schema: Schema[Multimodal] =
    Schema[DV].transform[Multimodal](
      dv => StandardShapes.multimodalFromValue(StandardShapes.fromDynamic(StandardShapes.multimodalType, dv)),
      value => StandardShapes.toDynamic(StandardShapes.multimodalType, StandardShapes.multimodalToValue(value))
    )

  implicit val intoSchema: IntoSchema[Multimodal] = new IntoSchema[Multimodal] {
    override lazy val graph: SchemaGraph                 = SchemaGraph(ListMap.empty, StandardShapes.multimodalType)
    override def toValue(value: Multimodal): SchemaValue = StandardShapes.multimodalToValue(value)
  }

  implicit val fromSchema: FromSchema[Multimodal] = new FromSchema[Multimodal] {
    override def fromValue(value: SchemaValue): Either[FromSchemaError, Multimodal] =
      StandardShapes.attempt(StandardShapes.multimodalFromValue(value))
  }

  val concreteCodec: ConcreteCodec[Multimodal] =
    StandardShapes.concreteCodec(
      StandardShapes.multimodalType,
      StandardShapes.multimodalToValue,
      StandardShapes.multimodalFromValue
    )
}

/**
 * A progress or artifact update that an A2A handler streams, for example as
 * `AgentStream[TaskUpdate]`.
 *
 * The schema is
 * `variant { progress(parts), artifact({ id, parts, append, last }) }` with the
 * `task-update` role, where `parts` is the standard multimodal value.
 */
sealed trait TaskUpdate extends Product with Serializable

object TaskUpdate {
  final case class Progress(parts: Multimodal) extends TaskUpdate
  final case class Artifact(id: String, parts: Multimodal, append: Boolean = false, last: Boolean = false)
      extends TaskUpdate

  def progress(parts: Multimodal.Part*): TaskUpdate = Progress(Multimodal(parts.toList))

  /** An artifact update; `append` and `last` default to `false`. */
  def artifact(id: String, parts: List[Multimodal.Part], append: Boolean = false, last: Boolean = false): TaskUpdate =
    Artifact(id, Multimodal(parts), append, last)

  implicit val schema: Schema[TaskUpdate] =
    Schema[DV].transform[TaskUpdate](
      dv => StandardShapes.taskUpdateFromValue(StandardShapes.fromDynamic(StandardShapes.taskUpdateType, dv)),
      value => StandardShapes.toDynamic(StandardShapes.taskUpdateType, StandardShapes.taskUpdateToValue(value))
    )

  implicit val intoSchema: IntoSchema[TaskUpdate] = new IntoSchema[TaskUpdate] {
    override lazy val graph: SchemaGraph                 = SchemaGraph(ListMap.empty, StandardShapes.taskUpdateType)
    override def toValue(value: TaskUpdate): SchemaValue = StandardShapes.taskUpdateToValue(value)
  }

  implicit val fromSchema: FromSchema[TaskUpdate] = new FromSchema[TaskUpdate] {
    override def fromValue(value: SchemaValue): Either[FromSchemaError, TaskUpdate] =
      StandardShapes.attempt(StandardShapes.taskUpdateFromValue(value))
  }

  val concreteCodec: ConcreteCodec[TaskUpdate] =
    StandardShapes.concreteCodec(
      StandardShapes.taskUpdateType,
      StandardShapes.taskUpdateToValue,
      StandardShapes.taskUpdateFromValue
    )
}

/**
 * The single Scala definition of the standard multimodal value and the task
 * update. The schema types match `golem_schema::schema::multimodal` on the
 * host; every mapping below is driven by them.
 */
private[golem] object StandardShapes {
  import Multimodal.*
  import SchemaTypeBody.*

  final val MultimodalFqn = "golem.schema.Multimodal"
  final val TaskUpdateFqn = "golem.schema.TaskUpdate"

  private final val TextCase     = 0
  private final val BinaryCase   = 1
  private final val DataCase     = 2
  private final val InlineCase   = 0
  private final val UrlCase      = 1
  private final val ProgressCase = 0
  private final val ArtifactCase = 1

  private def partRecord(first: NamedFieldType): SchemaType =
    t.record(
      List(
        first,
        t.field("media-type", t.option(t.string)),
        t.field("filename", t.option(t.string)),
        t.field("metadata", t.option(t.map(t.string, t.json)))
      )
    )

  val partType: SchemaType = t.variant(
    List(
      t.variantCase("text", Some(partRecord(t.field("text", t.string)))),
      t.variantCase(
        "binary",
        Some(
          partRecord(
            t.field(
              "content",
              t.variant(
                List(
                  t.variantCase("inline", Some(SchemaType(BinaryType(BinaryRestrictions())))),
                  t.variantCase("url", Some(SchemaType(UrlType(UrlRestrictions.empty))))
                )
              )
            )
          )
        )
      ),
      t.variantCase("data", Some(partRecord(t.field("data", t.json))))
    )
  )

  val multimodalType: SchemaType =
    SchemaType(ListType(partType), MetadataEnvelope(role = Some(Role.StandardMultimodal)))

  val taskUpdateType: SchemaType = SchemaType(
    VariantType(
      List(
        t.variantCase("progress", Some(multimodalType)),
        t.variantCase(
          "artifact",
          Some(
            t.record(
              List(
                t.field("id", t.string),
                t.field("parts", multimodalType),
                t.field("append", t.bool),
                t.field("last", t.bool)
              )
            )
          )
        )
      )
    ),
    MetadataEnvelope(role = Some(Role.TaskUpdate))
  )

  // ---------------------------------------------------------------------------
  // Scala value <-> SchemaValue
  // ---------------------------------------------------------------------------

  private def optionalString(value: Option[String]): SchemaValue =
    SchemaValue.OptionValue(value.map(v => SchemaValue.StringValue(UnicodeText.encodeString(v))))

  private def jsonValue(value: Json): SchemaValue =
    SchemaValue.JsonValue(NativeJson.encode(value).fold(e => throw SchemaEncodeError(e), identity))

  private def partValue(caseIndex: Int, first: SchemaValue, annotations: PartAnnotations): SchemaValue =
    SchemaValue.VariantValue(
      caseIndex,
      Some(
        SchemaValue.RecordValue(
          List(
            first,
            optionalString(annotations.mediaType),
            optionalString(annotations.filename),
            SchemaValue.OptionValue(annotations.metadata.map { entries =>
              SchemaValue.MapValue(entries.toList.map { case (key, value) =>
                SchemaMapEntry(SchemaValue.StringValue(UnicodeText.encodeString(key)), jsonValue(value))
              })
            })
          )
        )
      )
    )

  def multimodalToValue(value: Multimodal): SchemaValue =
    SchemaValue.ListValue(value.parts.map {
      case TextPart(text, annotations) =>
        partValue(TextCase, SchemaValue.StringValue(UnicodeText.encodeString(text)), annotations)
      case BinaryPart(content, annotations) =>
        val contentValue = content match {
          case BinaryContent.Inline(bytes) =>
            SchemaValue.VariantValue(InlineCase, Some(SchemaValue.BinaryValue(bytes.toVector, None)))
          case BinaryContent.Url(url) =>
            SchemaValue.VariantValue(UrlCase, Some(SchemaValue.UrlValue(UnicodeText.encodeText("url", url))))
        }
        partValue(BinaryCase, contentValue, annotations)
      case DataPart(data, annotations) => partValue(DataCase, jsonValue(data), annotations)
    })

  def taskUpdateToValue(value: TaskUpdate): SchemaValue = value match {
    case TaskUpdate.Progress(parts)                   => SchemaValue.VariantValue(ProgressCase, Some(multimodalToValue(parts)))
    case TaskUpdate.Artifact(id, parts, append, last) =>
      SchemaValue.VariantValue(
        ArtifactCase,
        Some(
          SchemaValue.RecordValue(
            List(
              SchemaValue.StringValue(UnicodeText.encodeString(id)),
              multimodalToValue(parts),
              SchemaValue.BoolValue(append),
              SchemaValue.BoolValue(last)
            )
          )
        )
      )
  }

  private def fail(what: String, value: SchemaValue): Nothing =
    throw FromSchemaError(s"expected $what, got $value")

  private def optionalStringFrom(value: SchemaValue, what: String): Option[String] = value match {
    case SchemaValue.OptionValue(None)                             => None
    case SchemaValue.OptionValue(Some(SchemaValue.StringValue(v))) => Some(v)
    case other                                                     => fail(s"optional $what", other)
  }

  private def jsonFrom(value: SchemaValue): Json = value match {
    case SchemaValue.JsonValue(text) => NativeJson.parse(text).fold(e => throw FromSchemaError(e), identity)
    case other                       => fail("JSON", other)
  }

  private def annotationsFrom(mediaType: SchemaValue, filename: SchemaValue, metadata: SchemaValue): PartAnnotations =
    PartAnnotations(
      optionalStringFrom(mediaType, "media type"),
      optionalStringFrom(filename, "filename"),
      metadata match {
        case SchemaValue.OptionValue(None)                                => None
        case SchemaValue.OptionValue(Some(SchemaValue.MapValue(entries))) =>
          Some(ListMap.from(entries.map {
            case SchemaMapEntry(SchemaValue.StringValue(key), value) => key -> jsonFrom(value)
            case other                                               => throw FromSchemaError(s"unexpected metadata entry $other")
          }))
        case other => fail("optional metadata map", other)
      }
    )

  private def partFrom(value: SchemaValue): Part = value match {
    case SchemaValue.VariantValue(
          caseIndex,
          Some(SchemaValue.RecordValue(List(first, mediaType, filename, metadata)))
        ) =>
      val annotations = annotationsFrom(mediaType, filename, metadata)
      (caseIndex, first) match {
        case (TextCase, SchemaValue.StringValue(text))                                                   => TextPart(text, annotations)
        case (BinaryCase, SchemaValue.VariantValue(InlineCase, Some(SchemaValue.BinaryValue(bytes, _)))) =>
          BinaryPart(BinaryContent.Inline(bytes.toArray), annotations)
        case (BinaryCase, SchemaValue.VariantValue(UrlCase, Some(SchemaValue.UrlValue(url)))) =>
          BinaryPart(BinaryContent.Url(url), annotations)
        case (DataCase, data) => DataPart(jsonFrom(data), annotations)
        case _                => fail("a standard multimodal part", value)
      }
    case other => fail("a standard multimodal part", other)
  }

  def multimodalFromValue(value: SchemaValue): Multimodal = value match {
    case SchemaValue.ListValue(parts) => Multimodal(parts.map(partFrom))
    case other                        => fail("a standard multimodal list", other)
  }

  def taskUpdateFromValue(value: SchemaValue): TaskUpdate = value match {
    case SchemaValue.VariantValue(ProgressCase, Some(parts)) => TaskUpdate.Progress(multimodalFromValue(parts))
    case SchemaValue.VariantValue(
          ArtifactCase,
          Some(
            SchemaValue.RecordValue(
              List(SchemaValue.StringValue(id), parts, SchemaValue.BoolValue(append), SchemaValue.BoolValue(last))
            )
          )
        ) =>
      TaskUpdate.Artifact(id, multimodalFromValue(parts), append, last)
    case other => fail("a task update", other)
  }

  def attempt[A](decode: => A): Either[FromSchemaError, A] =
    try Right(decode)
    catch { case error: FromSchemaError => Left(error) }

  // ---------------------------------------------------------------------------
  // SchemaValue <-> zio-blocks DynamicValue, driven by the shape type. Used by
  // structural derivation when the types are nested in other types.
  // ---------------------------------------------------------------------------

  private def str(value: String): DV = DV.Primitive(PrimitiveValue.String(value))

  def toDynamic(tpe: SchemaType, value: SchemaValue): DV = (tpe.body, value) match {
    case (RecordType(fields), SchemaValue.RecordValue(values)) =>
      DV.Record(Chunk.fromIterable(fields.zip(values).map { case (f, v) => f.name -> toDynamic(f.body, v) }))
    case (VariantType(cases), SchemaValue.VariantValue(index, Some(payload))) =>
      DV.Variant(cases(index).name, toDynamic(cases(index).payload.get, payload))
    case (ListType(element), SchemaValue.ListValue(values)) =>
      DV.Sequence(Chunk.fromIterable(values.map(toDynamic(element, _))))
    case (OptionType(_), SchemaValue.OptionValue(None))          => DV.Variant("None", DV.Record(Chunk.empty))
    case (OptionType(element), SchemaValue.OptionValue(Some(v))) => DV.Variant("Some", toDynamic(element, v))
    case (MapType(k, v), SchemaValue.MapValue(entries))          =>
      DV.Map(Chunk.fromIterable(entries.map(e => toDynamic(k, e.key) -> toDynamic(v, e.value))))
    case (StringType, SchemaValue.StringValue(v))       => str(v)
    case (JsonType, SchemaValue.JsonValue(v))           => str(v)
    case (UrlType(_), SchemaValue.UrlValue(v))          => str(v)
    case (BoolType, SchemaValue.BoolValue(v))           => DV.Primitive(PrimitiveValue.Boolean(v))
    case (BinaryType(_), SchemaValue.BinaryValue(v, _)) =>
      DV.Sequence(Chunk.fromIterable(v.map(b => DV.Primitive(PrimitiveValue.Byte(b)))))
    case _ => throw SchemaEncodeError(s"value $value does not match the standard multimodal shape")
  }

  def fromDynamic(tpe: SchemaType, value: DV): SchemaValue = (tpe.body, value) match {
    case (RecordType(fields), DV.Record(values)) =>
      SchemaValue.RecordValue(fields.map { f =>
        val name = f.name
        values.collectFirst { case (`name`, v) => fromDynamic(f.body, v) }
          .getOrElse(throw FromSchemaError(s"missing field `${f.name}`"))
      })
    case (VariantType(cases), DV.Variant(name, payload)) =>
      val index = cases.indexWhere(_.name == name)
      if (index < 0) throw FromSchemaError(s"unknown case `$name`")
      SchemaValue.VariantValue(index, Some(fromDynamic(cases(index).payload.get, payload)))
    case (ListType(element), DV.Sequence(values))     => SchemaValue.ListValue(values.toList.map(fromDynamic(element, _)))
    case (OptionType(_), DV.Variant("None", _))       => SchemaValue.OptionValue(None)
    case (OptionType(element), DV.Variant("Some", v)) => SchemaValue.OptionValue(Some(fromDynamic(element, v)))
    case (MapType(k, v), DV.Map(entries))             =>
      SchemaValue.MapValue(entries.toList.map { case (key, value) =>
        SchemaMapEntry(fromDynamic(k, key), fromDynamic(v, value))
      })
    case (StringType, DV.Primitive(PrimitiveValue.String(v))) => SchemaValue.StringValue(v)
    case (JsonType, DV.Primitive(PrimitiveValue.String(v)))   => SchemaValue.JsonValue(v)
    case (UrlType(_), DV.Primitive(PrimitiveValue.String(v))) => SchemaValue.UrlValue(v)
    case (BoolType, DV.Primitive(PrimitiveValue.Boolean(v)))  => SchemaValue.BoolValue(v)
    case (BinaryType(_), DV.Sequence(bytes))                  =>
      SchemaValue.BinaryValue(
        bytes.toVector.map {
          case DV.Primitive(PrimitiveValue.Byte(b)) => b
          case other                                => throw FromSchemaError(s"unexpected byte $other")
        },
        None
      )
    case _ => throw FromSchemaError(s"dynamic value $value does not match the standard multimodal shape")
  }

  // ---------------------------------------------------------------------------
  // SchemaValue <-> wire nodes
  // ---------------------------------------------------------------------------

  def describe(tpe: SchemaType, out: WireTypes): Int = {
    val body = tpe.body match {
      case RecordType(fields) =>
        WitSchemaTypeBody.RecordType(
          fields.toVector.map(f => WitNamedFieldType(f.name, describe(f.body, out), f.metadata))
        )
      case VariantType(cases) =>
        WitSchemaTypeBody.VariantType(
          cases.toVector.map(c => WitVariantCaseType(c.name, c.payload.map(describe(_, out)), c.metadata))
        )
      case ListType(element)   => WitSchemaTypeBody.ListType(describe(element, out))
      case OptionType(element) => WitSchemaTypeBody.OptionType(describe(element, out))
      case MapType(k, v)       => WitSchemaTypeBody.MapType(WitMapSpec(describe(k, out), describe(v, out)))
      case StringType          => WitSchemaTypeBody.StringType
      case JsonType            => WitSchemaTypeBody.JsonType
      case BoolType            => WitSchemaTypeBody.BoolType
      case BinaryType(r)       => WitSchemaTypeBody.BinaryType(r)
      case UrlType(r)          => WitSchemaTypeBody.UrlType(r)
      case other               => throw SchemaEncodeError(s"unexpected type $other in a standard multimodal shape")
    }
    out.add(body, tpe.metadata)
  }

  def write(value: SchemaValue, out: WireValues): Int = {
    val node = value match {
      case SchemaValue.RecordValue(fields)          => WitSchemaValueNode.RecordValue(fields.toVector.map(write(_, out)))
      case SchemaValue.VariantValue(index, payload) =>
        WitSchemaValueNode.VariantValue(WitVariantValuePayload(index, payload.map(write(_, out))))
      case SchemaValue.ListValue(values) => WitSchemaValueNode.ListValue(values.toVector.map(write(_, out)))
      case SchemaValue.OptionValue(v)    => WitSchemaValueNode.OptionValue(v.map(write(_, out)))
      case SchemaValue.MapValue(entries) =>
        WitSchemaValueNode.MapValue(entries.toVector.map(e => WitMapEntry(write(e.key, out), write(e.value, out))))
      case SchemaValue.StringValue(v)    => WitSchemaValueNode.StringValue(v)
      case SchemaValue.JsonValue(v)      => WitSchemaValueNode.JsonValue(v)
      case SchemaValue.BoolValue(v)      => WitSchemaValueNode.BoolValue(v)
      case SchemaValue.UrlValue(v)       => WitSchemaValueNode.UrlValue(v)
      case SchemaValue.BinaryValue(v, m) => WitSchemaValueNode.BinaryValue(WitBinaryValuePayload(v, m))
      case other                         => throw SchemaEncodeError(s"unexpected value $other in a standard multimodal shape")
    }
    out.add(node)
  }

  def read(in: WireValuesReader, index: Int): SchemaValue = in.at(index) {
    case WitSchemaValueNode.RecordValue(fields)                                      => SchemaValue.RecordValue(fields.toList.map(read(in, _)))
    case WitSchemaValueNode.VariantValue(WitVariantValuePayload(caseIndex, payload)) =>
      SchemaValue.VariantValue(caseIndex, payload.map(read(in, _)))
    case WitSchemaValueNode.ListValue(values) => SchemaValue.ListValue(values.toList.map(read(in, _)))
    case WitSchemaValueNode.OptionValue(v)    => SchemaValue.OptionValue(v.map(read(in, _)))
    case WitSchemaValueNode.MapValue(entries) =>
      SchemaValue.MapValue(entries.toList.map(e => SchemaMapEntry(read(in, e.key), read(in, e.value))))
    case WitSchemaValueNode.StringValue(v)                              => SchemaValue.StringValue(v)
    case WitSchemaValueNode.JsonValue(v)                                => SchemaValue.JsonValue(v)
    case WitSchemaValueNode.BoolValue(v)                                => SchemaValue.BoolValue(v)
    case WitSchemaValueNode.UrlValue(v)                                 => SchemaValue.UrlValue(v)
    case WitSchemaValueNode.BinaryValue(WitBinaryValuePayload(v, mime)) => SchemaValue.BinaryValue(v, mime)
  }

  def concreteCodec[A](tpe: SchemaType, toValue: A => SchemaValue, fromValue: SchemaValue => A): ConcreteCodec[A] =
    new ConcreteCodec[A] {
      def write(value: A, out: WireValues): Int     = StandardShapes.write(toValue(value), out)
      def read(in: WireValuesReader, index: Int): A =
        try fromValue(StandardShapes.read(in, index))
        catch { case error: FromSchemaError => throw SchemaDecodeError(error.getMessage) }
      def describe(out: WireTypes): Int = StandardShapes.describe(tpe, out)
    }
}
