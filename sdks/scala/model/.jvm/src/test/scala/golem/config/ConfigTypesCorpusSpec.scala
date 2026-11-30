/*
 * Copyright 2024-2026 Golem Cloud
 *
 * Licensed under the Golem Source License v1.1 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://license.golem.cloud/LICENSE
 */

package golem.config

import golem.{UByte, UInt, ULong, UShort}
import golem.reflection.SchemaRef
import golem.schema.*
import golem.schema.wire.SchemaWire
import zio.blocks.schema.Schema
import zio.blocks.schema.json.Json
import zio.test.*

import scala.collection.immutable.ListMap

object ConfigTypesCorpusSpec extends ZIOSpecDefault {
  enum Delivery derives Schema {
    case disabled
    case mail(address: String)
    case retry(value: UInt)
  }
  enum Mode derives Schema {
    case disabled, enabled
  }
  final case class Node(displayName: String, next: Option[Node]) derives Schema
  given Schema[(Option[UInt], String)] = Schema.derived
  given Schema[List[Option[Delivery]]] = Schema.derived
  given Schema[Option[List[String]]]   = Schema.derived
  given Schema[Map[String, UInt]]      = Schema.derived
  given Schema[Either[UInt, String]]   = Schema.derived

  private val corpus = {
    val input = getClass.getResourceAsStream("/types.json")
    require(input != null, "config-conformance/types.json resource is missing")
    try ujson.read(input)
    finally input.close()
  }

  // These are authoring gaps, not passes through manually supplied schema graphs.
  private val unsupported = Map(
    "flags"          -> "Derivation does not emit FlagsType",
    "fixed-list"     -> "Scala sequences derive ListType, not FixedListType",
    "record-union"   -> "Scala sum derivation emits VariantType, not UnionType",
    "prefix-union"   -> "No native union discriminator annotation",
    "suffix-union"   -> "No native union discriminator annotation",
    "contains-union" -> "No native union discriminator annotation",
    "regex-union"    -> "No native union discriminator annotation",
    "overlap-union"  -> "No native union discriminator annotation",
    "presence-union" -> "No native union discriminator annotation",
    "record"         -> "Nested fallback requires native UnionType authoring"
  )

  private def shape(value: ujson.Value): SchemaType = {
    val body = value("value")
    value("kind").str match {
      case "bool"    => t.bool
      case "s8"      => t.s8
      case "s16"     => t.s16
      case "s32"     => t.s32
      case "s64"     => t.s64
      case "u8"      => t.u8
      case "u16"     => t.u16
      case "u32"     => t.u32
      case "u64"     => t.u64
      case "f32"     => t.f32
      case "f64"     => t.f64
      case "char"    => t.char
      case "string"  => t.string
      case "ref"     => t.ref(body("id").str)
      case "enum"    => t.`enum`(body("cases").arr.toList.map(_.str))
      case "option"  => t.option(shape(body("inner")))
      case "list"    => t.list(shape(body("element")))
      case "tuple"   => t.tuple(body("elements").arr.toList.map(shape))
      case "map"     => t.map(shape(body("key")), shape(body("value")))
      case "result"  => t.result(body("spec").obj.get("ok").map(shape), body("spec").obj.get("err").map(shape))
      case "record"  => t.record(body("fields").arr.toList.map(f => NamedFieldType(f("name").str, shape(f("body")))))
      case "variant" =>
        t.variant(body("cases").arr.toList.map(c => VariantCaseType(c("name").str, c.obj.get("payload").map(shape))))
      case other => throw new IllegalArgumentException(s"Unsupported native fixture kind $other")
    }
  }

  private def graph(name: String): SchemaGraph = SchemaGraph(
    ListMap.from(corpus("defs").arr.filterNot(_("id").str == "DeliveryUnion").map { d =>
      d("id").str -> SchemaTypeDef(shape(d("body")), d.obj.get("name").map(_.str))
    }),
    shape(corpus("types")(name))
  )

  // Definition IDs and documentation metadata are not structural wire differences.
  private def equivalent(left: SchemaGraph, right: SchemaGraph): Boolean = {
    import SchemaTypeBody.*
    def loop(a: SchemaType, b: SchemaType, seen: Set[(SchemaType, SchemaType)]): Boolean = {
      def next(x: SchemaType, y: SchemaType): Boolean                     = loop(x, y, seen + ((a, b)))
      def optional(x: Option[SchemaType], y: Option[SchemaType]): Boolean = (x, y) match {
        case (Some(p), Some(q)) => next(p, q)
        case (None, None)       => true
        case _                  => false
      }
      if (seen((a, b))) true
      else
        (a.body, b.body) match {
          case (RefType(id), _)                             => next(left.defs(id).body, b)
          case (_, RefType(id))                             => next(a, right.defs(id).body)
          case (OptionType(x), OptionType(y))               => next(x, y)
          case (ListType(x), ListType(y))                   => next(x, y)
          case (TupleType(x), TupleType(y))                 => x.length == y.length && x.zip(y).forall(next)
          case (MapType(k, v), MapType(l, w))               => next(k, l) && next(v, w)
          case (ResultType(ok, err), ResultType(ok2, err2)) => optional(ok, ok2) && optional(err, err2)
          case (RecordType(x), RecordType(y))               =>
            x.map(_.name) == y.map(_.name) && x.zip(y).forall((p, q) => next(p.body, q.body))
          case (VariantType(x), VariantType(y)) =>
            x.map(_.name) == y.map(_.name) && x.zip(y).forall((p, q) => optional(p.payload, q.payload))
          case _ => a.body == b.body
        }
    }
    loop(left.root, right.root, Set.empty)
  }

  private def wire(value: ujson.Value): SchemaValue = {
    import SchemaValue.*
    val body     = value("value")
    def elements = body("elements").arr.toList.map(wire)
    value("kind").str match {
      case "bool"    => BoolValue(body.bool)
      case "s8"      => S8Value(body.num.toByte)
      case "s16"     => S16Value(body.num.toShort)
      case "s32"     => S32Value(body.num.toInt)
      case "s64"     => S64Value(body.str.toLong)
      case "u8"      => U8Value(body.num.toInt)
      case "u16"     => U16Value(body.num.toInt)
      case "u32"     => U32Value(body.num.toLong)
      case "u64"     => U64Value(BigInt(body.str).toLong)
      case "f32"     => F32Value(body.num.toFloat)
      case "f64"     => F64Value(body.num)
      case "char"    => CharValue(body.str.codePointAt(0))
      case "string"  => StringValue(body.str)
      case "enum"    => EnumValue(body("case").num.toInt)
      case "variant" => VariantValue(body("case").num.toInt, body.obj.get("payload").map(wire))
      case "record"  => RecordValue(body("fields").arr.toList.map(wire))
      case "option"  => OptionValue(Option.when(body("inner") != ujson.Null)(wire(body("inner"))))
      case "tuple"   => TupleValue(elements)
      case "list"    => ListValue(elements)
      case "map"     => MapValue(body("entries").arr.toList.map(e => SchemaMapEntry(wire(e(0)), wire(e(1)))))
      case "result"  =>
        ResultValue(
          if (body("tag").str == "ok") SchemaResult.Ok(body.obj.get("value").map(wire))
          else SchemaResult.Err(body.obj.get("value").map(wire))
        )
      case other => throw new IllegalArgumentException(s"Unsupported native fixture value $other")
    }
  }

  private def native[A: IntoSchema: FromSchema](name: String, values: (String, A)*) = {
    val into = IntoSchema[A]
    val ref  = SchemaRef(into.graph)
    suite(name)(
      test("native schema and WIT graph match the shared type") {
        assertTrue(
          equivalent(into.graph, graph(name)),
          equivalent(SchemaWire.schemaGraphFromWit(SchemaWire.schemaGraphToWit(into.graph)), graph(name))
        )
      },
      test("every supported value has a native input") {
        assertTrue(values.map(_._1).toSet == corpus("values").arr.filter(_("type").str == name).map(_("id").str).toSet)
      },
      suite("values")(
        values.map { (id, value) =>
          test(id) {
            val row      = corpus("values").arr.find(_("id").str == id).get
            val expected = wire(row("wire"))
            val encoded  = into.toValue(value)
            assertTrue(
              row("type").str == name,
              encoded == expected,
              FromSchema[A].fromValue(expected) == Right(value),
              SchemaWire.schemaValueFromWit(SchemaWire.schemaValueToWit(encoded)) == expected,
              ref.validateJson(Json.parseUnsafe(row("json").render())) == Right(expected),
              ref.unpackJson(encoded).map(j => ujson.read(j.print)) == Right(row("json"))
            )
          }
        }*
      ),
      test("negative canonical values are rejected") {
        assertTrue(
          corpus("errors").arr
            .filter(_("type").str == name)
            .forall(row => ref.validateJson(Json.parseUnsafe(row("json").render())).isLeft)
        )
      }
    )
  }

  private val supported = Set(
    "bool",
    "s8",
    "s16",
    "s32",
    "s64",
    "u8",
    "u16",
    "u32",
    "u64",
    "f32",
    "f64",
    "char",
    "string",
    "variant",
    "enum",
    "tuple",
    "list",
    "optional-list",
    "map",
    "result",
    "recursive"
  )
  override def spec = suite("ConfigTypesCorpusSpec")(
    test("every shared type and native value has an explicit disposition") {
      assertTrue(
        supported.intersect(unsupported.keySet).isEmpty,
        supported ++ unsupported.keySet == corpus("types").obj.keySet.toSet,
        unsupported.values.forall(_.nonEmpty)
      )
    },
    native[Boolean]("bool", "bool/false"                   -> false),
    native[Byte]("s8", "s8/min"                            -> (-128).toByte),
    native[Short]("s16", "s16/max"                         -> 32767.toShort),
    native[Int]("s32", "s32/min"                           -> Int.MinValue),
    native[Long]("s64", "s64/beyond-js-integer"            -> -9007199254740993L),
    native[UByte]("u8", "u8/max"                           -> UByte(255)),
    native[UShort]("u16", "u16/max"                        -> UShort(65535)),
    native[UInt]("u32", "u32/max"                          -> UInt(4294967295L)),
    native[ULong]("u64", "u64/max"                         -> ULong(BigInt("18446744073709551615"))),
    native[Float]("f32", "f32/fraction"                    -> 1.25f),
    native[Double]("f64", "f64/fraction"                   -> -19.625),
    native[Char]("char", "char/unicode"                    -> '中'),
    native[String]("string", "string/yaml-boolean-looking" -> "true", "string/empty" -> ""),
    native[Delivery](
      "variant",
      "variant/unit"   -> Delivery.disabled,
      "variant/record" -> Delivery.mail("ops@example.test"),
      "variant/zero"   -> Delivery.retry(UInt(0))
    ),
    native[Mode]("enum", "enum/second"                                -> Mode.enabled),
    native[(Option[UInt], String)]("tuple", "tuple/absent-first-slot" -> (None, "retained")),
    native[List[Option[Delivery]]](
      "list",
      "list/optional-slots" -> List(Some(Delivery.disabled), None, Some(Delivery.retry(UInt(7)))),
      "list/empty"          -> Nil
    ),
    native[Option[List[String]]](
      "optional-list",
      "optional-list/absent"        -> None,
      "optional-list/present-empty" -> Some(Nil)
    ),
    native[Map[String, UInt]]("map", "map/entry"       -> Map("jobs" -> UInt(7))),
    native[Either[UInt, String]]("result", "result/ok" -> Right("ready"), "result/err" -> Left(UInt(7))),
    native[Node]("recursive", "recursive/finite"       -> Node("outer", Some(Node("inner", None))))
  )
}
