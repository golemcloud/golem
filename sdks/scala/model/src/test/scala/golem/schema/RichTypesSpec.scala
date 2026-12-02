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

import golem.runtime.annotations.quantityUnit
import golem.schema.Implicits._
import zio.blocks.schema.Schema
import zio.blocks.schema.json.Json
import zio.test._

import java.net.URI
import java.time.{Duration => JDuration, Instant}

object RichTypesSpec extends ZIOSpecDefault {
  @quantityUnit("bytes", "kb", "mb") sealed trait Bytes
  @quantityUnit("seconds", "ms") sealed trait Seconds
  @quantityUnit("s") sealed trait BaseOnly
  @quantityUnit("bytes", suffixes = Seq("kb", "mb")) sealed trait StrictBytes
  sealed trait Unmarked

  private val bytesUnit   = QuantityUnit[Bytes]
  private val secondsUnit = QuantityUnit[Seconds]

  final case class JsonRecord(payload: Json, items: List[Json], optional: Option[Json])
  object JsonRecord {
    implicit val schema: Schema[JsonRecord] = Schema.derived
  }

  final case class RichRecord(path: GolemPath, url: URI, at: Instant, duration: JDuration, size: Quantity[Bytes])

  object RichRecord {
    implicit val schema: Schema[RichRecord] = Schema.derived
  }

  final case class Captioned(caption: Text, note: Option[Text], lines: List[Text])

  object Captioned {
    implicit val schema: Schema[Captioned] = Schema.derived
  }

  final case class TwoQuantities(size: Quantity[Bytes], timeout: Quantity[Seconds])

  object TwoQuantities {
    implicit val schema: Schema[TwoQuantities] = Schema.derived
  }

  final case class SizeOnly(size: Quantity[Bytes])

  object SizeOnly {
    implicit val schema: Schema[SizeOnly] = Schema.derived
  }

  private def recordFieldBodies[A](implicit into: IntoSchema[A]): List[SchemaTypeBody] =
    into.graph.defs.values.head.body.body match {
      case SchemaTypeBody.RecordType(fields) => fields.map(_.body.body)
      case other                             => throw new AssertionError(s"expected record, got $other")
    }

  override def spec: Spec[TestEnvironment, Any] = suite("rich semantic types")(
    test("native JSON uses the host depth boundary in schema and concrete wire codecs") {
      val results = for {
        depth <- List(126, 127, 128, 200)
        empty <- List(false, true)
      } yield {
        val seed: Json = if (empty) Json.Array() else Json.String("quoted \\\" [{}] \\ brackets" * 200)
        val value      = ((if (empty) 1 else 0) until depth).foldLeft(seed) { (value, index) =>
          if (index % 2 == 0) Json.Array(value) else Json.Object("child" -> value)
        }
        val raw  = SchemaValue.JsonValue(Json.jsonCodec.encodeToString(value))
        val wire = golem.schema.wire.WitSchemaValueTree(
          Vector(golem.schema.wire.WitSchemaValueNode.JsonValue(raw.value)),
          0
        )
        val codec   = golem.schema.wire.ConcreteCodec.json
        val encoded = scala.util.Try(IntoSchema[Json].toValue(value))
        val direct  = scala.util.Try(codec.encodeValue(value))
        val decoded = scala.util.Try(codec.decode(wire))
        val from    = FromSchema[Json].fromValue(raw)
        if (depth <= 127)
          encoded.toOption.contains(raw) && direct.isSuccess && decoded.toOption.contains(value) && from == Right(value)
        else
          List(encoded, direct, decoded)
            .forall(_.failed.toOption.exists(_.getMessage.contains("maximum depth of 127"))) &&
          from.left.toOption.exists(_.toString.contains("maximum depth of 127"))
      }
      assertTrue(results.forall(identity))
    },
    test("native JSON uses a leaf schema and roundtrips top levels and nested fields") {
      val values = List("{\"b\":[1,null,{\"x\":\"y\"}],\"a\":1.5}", "[false,2]", "null", "false", "3.5", "\"text\"")
        .map(text => Json.parse(text).toOption.get)
      val record = JsonRecord(values.head, values, Some(values(1)))
      assertTrue(
        IntoSchema[Json].graph.root.body == SchemaTypeBody.JsonType,
        values.forall(value => FromSchema[Json].fromValue(IntoSchema[Json].toValue(value)) == Right(value)),
        FromSchema[JsonRecord].fromValue(IntoSchema[JsonRecord].toValue(record)) == Right(record),
        recordFieldBodies[JsonRecord].head == SchemaTypeBody.JsonType,
        FromSchema[Json].fromValue(SchemaValue.JsonValue("{")).isLeft,
        FromSchema[Json].fromValue(SchemaValue.StringValue("{}")).isLeft
      )
    },
    test("top-level schemas use rich nodes") {
      assertTrue(
        IntoSchema[GolemPath].graph.root.body == SchemaTypeBody.PathType(GolemPath.defaultSpec),
        IntoSchema[URI].graph.root.body == SchemaTypeBody.UrlType(UrlRestrictions.empty),
        IntoSchema[Instant].graph.root.body == SchemaTypeBody.DatetimeType,
        IntoSchema[JDuration].graph.root.body == SchemaTypeBody.DurationType,
        IntoSchema[Quantity[Bytes]].graph.root.body == SchemaTypeBody.QuantityType(bytesUnit.spec)
      )
    },
    test("top-level values roundtrip") {
      val path     = GolemPath("/tmp/in.txt")
      val url      = new URI("https://example.com/a")
      val instant  = Instant.ofEpochSecond(1234L, 567)
      val duration = JDuration.ofSeconds(2L).plusNanos(3L)
      val quantity = Quantity[Bytes](42L, 1, "kb")
      assertTrue(
        FromSchema[GolemPath].fromValue(IntoSchema[GolemPath].toValue(path)) == Right(path),
        FromSchema[URI].fromValue(IntoSchema[URI].toValue(url)) == Right(url),
        FromSchema[Instant].fromValue(IntoSchema[Instant].toValue(instant)) == Right(instant),
        FromSchema[JDuration].fromValue(IntoSchema[JDuration].toValue(duration)) == Right(duration),
        FromSchema[Quantity[Bytes]].fromValue(IntoSchema[Quantity[Bytes]].toValue(quantity)) == Right(quantity)
      )
    },
    test("bare text uses the text node and roundtrips with and without a language") {
      val plain     = Text("hello")
      val localized = Text("árvíz", Some("hu"))
      assertTrue(
        IntoSchema[Text].graph.root.body == SchemaTypeBody.TextType(TextRestrictions.empty),
        IntoSchema[Text].toValue(plain) == SchemaValue.TextValue("hello", None),
        IntoSchema[Text].toValue(localized) == SchemaValue.TextValue("árvíz", Some("hu")),
        FromSchema[Text].fromValue(SchemaValue.TextValue("hello", None)) == Right(plain),
        FromSchema[Text].fromValue(IntoSchema[Text].toValue(localized)) == Right(localized),
        FromSchema[Text].fromValue(SchemaValue.StringValue("hello")).isLeft,
        scala.util.Try(IntoSchema[Text].toValue(Text("a\ud800"))).isFailure,
        scala.util.Try(IntoSchema[Text].toValue(Text("ok", Some("\udc00")))).isFailure
      )
    },
    test("derived record text fields use the text node and roundtrip") {
      val record = Captioned(Text("caption", Some("en")), Some(Text("note")), List(Text("a"), Text("b", Some("de"))))
      val empty  = Captioned(Text(""), None, Nil)
      val text   = SchemaTypeBody.TextType(TextRestrictions.empty)
      val fields = recordFieldBodies[Captioned]
      assertTrue(
        fields.head == text,
        fields(1).asInstanceOf[SchemaTypeBody.OptionType].element.body == text,
        fields(2).asInstanceOf[SchemaTypeBody.ListType].element.body == text,
        IntoSchema[Captioned].toValue(record) == SchemaValue.RecordValue(
          List(
            SchemaValue.TextValue("caption", Some("en")),
            SchemaValue.OptionValue(Some(SchemaValue.TextValue("note", None))),
            SchemaValue.ListValue(List(SchemaValue.TextValue("a", None), SchemaValue.TextValue("b", Some("de"))))
          )
        ),
        FromSchema[Captioned].fromValue(IntoSchema[Captioned].toValue(record)) == Right(record),
        FromSchema[Captioned].fromValue(IntoSchema[Captioned].toValue(empty)) == Right(empty)
      )
    },
    test("native Java time schemas use rich structural values") {
      val duration     = JDuration.ofNanos(Long.MaxValue)
      val instant      = Instant.ofEpochSecond(1234L, 567)
      val durationInto = IntoSchema.derived[JDuration](using Schema.duration)
      val durationFrom = FromSchema.derived[JDuration](using Schema.duration)
      val instantInto  = IntoSchema.derived[Instant](using Schema.instant)
      val instantFrom  = FromSchema.derived[Instant](using Schema.instant)
      assertTrue(
        durationInto.toValue(duration) == SchemaValue.DurationValue(Long.MaxValue),
        durationFrom.fromValue(SchemaValue.DurationValue(Long.MaxValue)) == Right(duration),
        instantInto.toValue(instant) == SchemaValue.DatetimeValue(Datetime(1234L, 567)),
        instantFrom.fromValue(SchemaValue.DatetimeValue(Datetime(1234L, 567))) == Right(instant)
      )
    },
    test("durations cover the whole s64 nanosecond range and reject values beyond it") {
      val min = JDuration.ofNanos(Long.MinValue)
      val max = JDuration.ofNanos(Long.MaxValue)
      assertTrue(
        IntoSchema[JDuration].toValue(min) == SchemaValue.DurationValue(Long.MinValue),
        IntoSchema[JDuration].toValue(max) == SchemaValue.DurationValue(Long.MaxValue),
        wire.ConcreteCodec.duration.decode(wire.ConcreteCodec.duration.encodeValue(min)) == min,
        scala.util
          .Try(IntoSchema[JDuration].toValue(min.minusNanos(1)))
          .failed
          .toOption
          .exists(_.isInstanceOf[SchemaEncodeError]),
        scala.util
          .Try(wire.ConcreteCodec.duration.encodeValue(max.plusNanos(1)))
          .failed
          .toOption
          .exists(_.isInstanceOf[SchemaEncodeError])
      )
    },
    test("url values that are not a URI fail to decode") {
      assertTrue(
        FromSchema[URI].fromValue(SchemaValue.UrlValue("https://example.com/a b")).isLeft,
        FromSchema[RichRecord]
          .fromValue(
            IntoSchema[RichRecord].toValue(
              RichRecord(
                GolemPath("/p"),
                new URI("https://golem.cloud"),
                Instant.EPOCH,
                JDuration.ZERO,
                Quantity[Bytes](1L, 0, "kb")
              )
            ) match {
              case SchemaValue.RecordValue(fields) =>
                SchemaValue.RecordValue(fields.updated(1, SchemaValue.UrlValue("a b")))
              case other => other
            }
          )
          .isLeft
      )
    },
    test("derived record fields use rich nodes and roundtrip") {
      val record = RichRecord(
        GolemPath("/workspace/data"),
        new URI("https://golem.cloud"),
        Instant.ofEpochSecond(999L, 123456789),
        JDuration.ofNanos(-17L),
        Quantity[Bytes](1L, 0, "kb")
      )
      val fieldBodies = recordFieldBodies[RichRecord]
      assertTrue(
        fieldBodies == List(
          SchemaTypeBody.PathType(GolemPath.defaultSpec),
          SchemaTypeBody.UrlType(UrlRestrictions.empty),
          SchemaTypeBody.DatetimeType,
          SchemaTypeBody.DurationType,
          SchemaTypeBody.QuantityType(bytesUnit.spec)
        ),
        FromSchema[RichRecord].fromValue(IntoSchema[RichRecord].toValue(record)) == Right(record)
      )
    },
    test("derived record supports two distinct quantity units") {
      val record = TwoQuantities(Quantity[Bytes](128L, 0, "kb"), Quantity[Seconds](30L, 0, "ms"))
      assertTrue(
        recordFieldBodies[TwoQuantities] == List(
          SchemaTypeBody.QuantityType(bytesUnit.spec),
          SchemaTypeBody.QuantityType(secondsUnit.spec)
        ),
        FromSchema[TwoQuantities].fromValue(IntoSchema[TwoQuantities].toValue(record)) == Right(record)
      )
    },
    test("quantity schemas do not depend on global unit lifecycle") {
      val beforeSchema = IntoSchema[SizeOnly].graph
      val beforeValue  = IntoSchema[SizeOnly].toValue(SizeOnly(Quantity[Bytes](1L, 0, "kb")))

      val twoUnitSchema = IntoSchema[TwoQuantities].graph
      val afterSchema   = IntoSchema[SizeOnly].graph
      val afterValue    = IntoSchema[SizeOnly].toValue(SizeOnly(Quantity[Bytes](1L, 0, "kb")))

      assertTrue(
        beforeSchema == afterSchema,
        beforeValue == afterValue,
        twoUnitSchema.defs.values.head.body.body match {
          case SchemaTypeBody.RecordType(fields) =>
            fields.map(_.body.body) == List(
              SchemaTypeBody.QuantityType(bytesUnit.spec),
              SchemaTypeBody.QuantityType(secondsUnit.spec)
            )
          case _ => false
        }
      )
    },
    test("quantity rejects disallowed units") {
      val accepted = FromSchema[Quantity[Bytes]].fromValue(SchemaValue.QuantityValueNode(QuantityValue(1L, 0, "mb")))
      val rejected =
        FromSchema[Quantity[Bytes]].fromValue(SchemaValue.QuantityValueNode(QuantityValue(1L, 0, "seconds")))
      assertTrue(accepted == Right(Quantity[Bytes](1L, 0, "mb")), rejected.isLeft)
    },
    test("a marker without @quantityUnit does not compile") {
      val errors: List[scala.compiletime.testing.Error] =
        scala.compiletime.testing.typeCheckErrors("QuantityUnit[RichTypesSpec.Unmarked]")
      assertTrue(errors.exists(_.message.contains("is not a quantity unit marker")))
    },
    test("the annotation on the marker is the unit spec") {
      assertTrue(
        bytesUnit.spec == QuantitySpec("bytes", List("bytes", "kb", "mb")),
        secondsUnit.spec == QuantitySpec("seconds", List("seconds", "ms")),
        QuantityUnit[BaseOnly].spec == QuantitySpec("s"),
        QuantityUnit[StrictBytes].spec == QuantitySpec("bytes", List("kb", "mb"))
      )
    },
    test("every listed unit is allowed, the base unit included") {
      assertTrue(
        FromSchema[Quantity[Bytes]].fromValue(SchemaValue.QuantityValueNode(QuantityValue(1L, 0, "bytes"))) ==
          Right(Quantity[Bytes](1L, 0, "bytes")),
        IntoSchema[Quantity[Bytes]].toValue(Quantity[Bytes](1L, 0, "bytes")) ==
          SchemaValue.QuantityValueNode(QuantityValue(1L, 0, "bytes"))
      )
    },
    test("an explicit suffix list without the base accepts only the suffixes") {
      assertTrue(
        FromSchema[Quantity[StrictBytes]]
          .fromValue(SchemaValue.QuantityValueNode(QuantityValue(1L, 0, "bytes")))
          .isLeft,
        FromSchema[Quantity[StrictBytes]].fromValue(SchemaValue.QuantityValueNode(QuantityValue(1L, 0, "kb"))) ==
          Right(Quantity[StrictBytes](1L, 0, "kb")),
        scala.util.Try(IntoSchema[Quantity[StrictBytes]].toValue(Quantity[StrictBytes](1L, 0, "bytes"))).isFailure
      )
    }
  )
}
