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

package golem.host

import golem.FutureInterop
import golem.schema._
import golem.schema.wire._
import golem.schema.wire.WitSchemaTypeBody._
import golem.schema.wire.WitSchemaValueNode._
import golem.host.js.schema.{
  JsSchemaGraph,
  JsSchemaTypeBody,
  JsSchemaTypeNode,
  JsSchemaValueNode,
  JsSchemaValueTree,
  JsTypedSchemaValue
}
import zio.ZIO
import zio.test._

import scala.scalajs.js
import scala.scalajs.js.typedarray.Uint8Array
import scala.concurrent.{Future, Promise}

/**
 * Exhaustive `Wit* -> Js* -> Wit*` round-trip for the v2
 * `golem:core/types@2.0.0` flat carrier. Because the `Wit*` ADT is plain Scala
 * case classes, identity after a full JS bounce proves every facade field name
 * / tag string in [[golem.host.SchemaWireInterop]] agrees with the encoder it
 * pairs with (a wrong JS field name reads back as `undefined`, which would
 * change the value and fail equality).
 */
object SchemaWireInteropSpec extends ZIOSpecDefault {

  // --- metadata variations -------------------------------------------------

  private val mdFull =
    MetadataEnvelope(
      Some("doc text"),
      List("a1", "a2"),
      List("\"ex1\"", "\"ex2\""),
      Some("use X"),
      Some(Role.Multimodal)
    )
  private val mdOther                 = MetadataEnvelope(Some("d2"), List("b"), Nil, None, Some(Role.Other("custom-role")))
  private val mdUnstructuredText      = MetadataEnvelope(role = Some(Role.UnstructuredText))
  private val mdUnstructuredBinary    = MetadataEnvelope(role = Some(Role.UnstructuredBinary))
  private val mdOtherUnstructuredText = MetadataEnvelope(role = Some(Role.Other("unstructured-text")))
  private val md0                     = MetadataEnvelope.empty

  // --- spec variations -----------------------------------------------------

  private val textFull = TextRestrictions(Some(List("en", "hu")), Some(1), Some(99), Some("a.*z"))
  private val textNone = TextRestrictions.empty

  private val numericFull = NumericRestrictions(
    min = Some(NumericBound.Unsigned(-2L)),
    max = Some(NumericBound.Unsigned(-1L)),
    unit = Some("bytes")
  )

  private val binFull = BinaryRestrictions(Some(List("image/png")), Some(0), Some(1024))
  private val binNone = BinaryRestrictions.empty

  private val pathFull = PathSpec(PathDirection.InOut, PathKind.Directory, Some(List("text/plain")), Some(List("txt")))
  private val pathIn   = PathSpec(PathDirection.Input, PathKind.File, None, None)
  private val pathOut  = PathSpec(PathDirection.Output, PathKind.Any, None, None)

  private val urlFull = UrlRestrictions(Some(List("https")), Some(List("example.com")))
  private val urlNone = UrlRestrictions.empty

  private val qvalue    = QuantityValue(12345L, 3, "kg")
  private val quantFull = QuantitySpec("kg", List("kg", "g", "mg"), Some(QuantityValue(0L, 0, "kg")), Some(qvalue))
  private val quantNone = QuantitySpec("s", Nil, None, None)

  private val discriminators: Vector[DiscriminatorRule] = Vector(
    DiscriminatorRule.Prefix("ssh://"),
    DiscriminatorRule.Suffix(".tar.gz"),
    DiscriminatorRule.Contains("mid"),
    DiscriminatorRule.Regex("^a.*$"),
    DiscriminatorRule.FieldEquals(FieldDiscriminator("kind", Some("circle"))),
    DiscriminatorRule.FieldEquals(FieldDiscriminator("kind", None)),
    DiscriminatorRule.FieldAbsent("legacy")
  )

  private val unionSpec = WitUnionSpec(
    discriminators.zipWithIndex.map { case (d, i) =>
      WitUnionBranch(s"branch$i", i, d, if (i % 2 == 0) mdFull else md0)
    }
  )

  // --- type nodes: one (or more) per WitSchemaTypeBody case ----------------

  private val typeBodies: Vector[WitSchemaTypeBody] = Vector(
    RefType(0),
    BoolType,
    S8Type(),
    S16Type(),
    S32Type(),
    S64Type(),
    U8Type(),
    U16Type(),
    U32Type(Some(NumericRestrictions(min = Some(NumericBound.Unsigned(1L)), unit = Some("items")))),
    U64Type(Some(numericFull)),
    F32Type(Some(NumericRestrictions(max = Some(NumericBound.FloatBits(java.lang.Double.doubleToRawLongBits(1.5d)))))),
    F64Type(Some(NumericRestrictions(min = Some(NumericBound.FloatBits(0L)), unit = Some("seconds")))),
    CharType,
    StringType,
    RecordType(Vector(WitNamedFieldType("x", 1, mdFull), WitNamedFieldType("y", 2, md0))),
    VariantType(Vector(WitVariantCaseType("Some", Some(3), mdOther), WitVariantCaseType("None", None, md0))),
    EnumType(Vector("Red", "Green", "Blue")),
    FlagsType(Vector("read", "write")),
    TupleType(Vector(1, 2, 3)),
    ListType(4),
    FixedListType(WitFixedListSpec(5, 7)),
    MapType(WitMapSpec(6, 7)),
    OptionType(8),
    ResultType(WitResultSpec(Some(9), Some(10))),
    ResultType(WitResultSpec(Some(9), None)),
    ResultType(WitResultSpec(None, Some(10))),
    ResultType(WitResultSpec(None, None)),
    TextType(textFull),
    TextType(textNone),
    BinaryType(binFull),
    BinaryType(binNone),
    PathType(pathFull),
    PathType(pathIn),
    PathType(pathOut),
    UrlType(urlFull),
    UrlType(urlNone),
    UuidType,
    DatetimeType,
    DurationType,
    QuantityType(quantFull),
    QuantityType(quantNone),
    UnionType(unionSpec),
    SecretType(WitSecretSpec(0, Some("api-key"))),
    SecretType(WitSecretSpec(0, None)),
    QuotaTokenType(QuotaTokenSpec(Some("res"))),
    QuotaTokenType(QuotaTokenSpec(None)),
    PermissionCardType(PermissionCardSpec(polymorphic = true)),
    PermissionCardType(PermissionCardSpec(polymorphic = false)),
    FutureType(Some(11)),
    FutureType(None),
    StreamType(Some(12)),
    StreamType(None)
  )

  private val typeNodes: Vector[WitSchemaTypeNode] =
    typeBodies.zipWithIndex.map { case (b, i) =>
      WitSchemaTypeNode(b, if (i % 3 == 0) mdFull else if (i % 3 == 1) mdOther else md0)
    }

  private val defs: Vector[WitSchemaTypeDef] = Vector(
    WitSchemaTypeDef("myapp.Point", Some("Point"), 14),
    WitSchemaTypeDef("myapp.Anon", None, 15)
  )

  private val graph = WitSchemaGraph(typeNodes, defs, root = 14)

  // --- value nodes: one (or more) per WitSchemaValueNode case ---------------

  private val datetime = Datetime(1_700_000_000L, 123_456_789)
  private val uuid     = new java.util.UUID(1311768465173141112L, 1311768465173141112L)

  // Quota-token handle nodes are intentionally excluded from this structural
  // round-trip vector: an owned `quota-token` handle is affine, so encoding
  // consumes it and decoding wraps a fresh handle, which cannot compare equal by
  // identity. Their interop is covered by dedicated tests below.
  private val valueNodes: Vector[WitSchemaValueNode] = Vector(
    BoolValue(true),
    S8Value(-8),
    S16Value(-16),
    S32Value(-32),
    S64Value(-64L),
    U8Value(200),
    U16Value(60000),
    U32Value(4000000000L),
    U64Value(-1L), // raw bits
    F32Value(1.5f),
    F64Value(2.5d),
    CharValue('q'.toInt),
    StringValue("hello"),
    RecordValue(Vector(0, 1, 2)),
    VariantValue(WitVariantValuePayload(1, Some(3))),
    VariantValue(WitVariantValuePayload(0, None)),
    EnumValue(2),
    FlagsValue(Vector(true, false, true)),
    TupleValue(Vector(1, 2)),
    ListValue(Vector(3, 4, 5)),
    FixedListValue(Vector(6, 7)),
    MapValue(Vector(WitMapEntry(0, 1), WitMapEntry(2, 3))),
    OptionValue(Some(8)),
    OptionValue(None),
    ResultValue(WitResultValuePayload.OkValue(Some(9))),
    ResultValue(WitResultValuePayload.OkValue(None)),
    ResultValue(WitResultValuePayload.ErrValue(Some(10))),
    ResultValue(WitResultValuePayload.ErrValue(None)),
    TextValue(WitTextValuePayload("note", Some("en"))),
    TextValue(WitTextValuePayload("note2", None)),
    BinaryValue(WitBinaryValuePayload(Vector[Byte](1, 2, 3, -1), Some("image/png"))),
    BinaryValue(WitBinaryValuePayload(Vector.empty, None)),
    PathValue("/tmp/x"),
    UrlValue("https://example.com"),
    UuidValue(uuid),
    UuidValue(new java.util.UUID(0L, 0L)),
    UuidValue(java.util.UUID.fromString("ffffffff-ffff-ffff-ffff-ffffffffffff")),
    DatetimeValue(datetime),
    DurationValue(WitDurationValuePayload(987654321L)),
    QuantityValueNode(qvalue),
    UnionValue(WitUnionValuePayload("branch0", 1)),
    // --- numeric / boundary samples -----------------------------------------
    CharValue(0x1f600),    // astral-plane code point (emoji), needs surrogate pair
    U32Value(4294967295L), // u32 max
    S64Value(Long.MinValue),
    S64Value(Long.MaxValue),
    U64Value(Long.MinValue), // raw bits => unsigned 2^63
    DurationValue(WitDurationValuePayload(Long.MinValue)),
    QuantityValueNode(QuantityValue(Long.MinValue, -2147483648, "u"))
  )

  private val valueTree = WitSchemaValueTree(valueNodes, root = 0)

  private val typed = WitTypedSchemaValue(graph, valueTree)

  override def spec: Spec[TestEnvironment, Any] =
    suite("SchemaWireInteropSpec")(
      test("schema graph round-trips Wit -> Js -> Wit") {
        assertTrue(SchemaWireInterop.graphFromJs(SchemaWireInterop.graphToJs(graph)) == graph)
      },
      test("schema value tree round-trips Wit -> Js -> Wit") {
        assertTrue(SchemaWireInterop.valueTreeFromJs(SchemaWireInterop.valueTreeToJs(valueTree)) == valueTree)
      },
      test("resource-free async lowering preserves a large nested list and its nonzero root") {
        val bytes = Vector.tabulate(10000)(i => U8Value(i % 251))
        val tree  = WitSchemaValueTree(
          bytes ++ Vector(ListValue(bytes.indices.toVector), RecordValue(Vector(10000))),
          10001
        )
        ZIO.fromFuture(_ => SchemaWireInterop.valueTreeToJsAsync(tree)).map { lowered =>
          assertTrue(SchemaWireInterop.valueTreeFromJs(lowered) == tree)
        }
      },
      test("resource-free async lowering still checks invalid unreachable nodes") {
        val invalid = Vector(
          U8Value(256),
          U16Value(-1),
          U32Value(4294967296L),
          CharValue(0xd800),
          DatetimeValue(Datetime(1L, 1000000000))
        )
        val rejected = invalid.map { node =>
          scala.util
            .Try(SchemaWireInterop.valueTreeToJsAsync(WitSchemaValueTree(Vector(BoolValue(true), node), 0)))
            .isFailure
        }
        assertTrue(rejected.forall(identity))
      },
      test("lowering rejects a string with a lone surrogate with the encode error") {
        def tree(value: String)  = WitSchemaValueTree(Vector(StringValue(value)), 0)
        def lower(value: String) = scala.util.Try(SchemaWireInterop.valueTreeToJs(tree(value)))
        val paired               = "a\ud83d\ude00b"
        assertTrue(
          List("a\ud800", "\udfff", "\ude00\ud83d").forall(value =>
            lower(value).failed.toOption.exists(_.isInstanceOf[SchemaEncodeError])
          ),
          lower(paired).map(SchemaWireInterop.valueTreeFromJs).toOption.contains(tree(paired))
        )
      },
      test("lowering rejects every textual leaf with a lone surrogate with the encode error") {
        val bad    = "a\ud800"
        val leaves = Vector(
          TextValue(WitTextValuePayload(bad, None)),
          TextValue(WitTextValuePayload("ok", Some(bad))),
          BinaryValue(WitBinaryValuePayload(Vector.empty, Some(bad))),
          PathValue(bad),
          UrlValue(bad),
          QuantityValueNode(QuantityValue(1L, 0, bad)),
          UnionValue(WitUnionValuePayload(bad, 1))
        )
        val paired = "a\ud83d\ude00"
        val good   = WitSchemaValueTree(
          Vector(
            TupleValue(Vector(1, 2, 3, 4)),
            TextValue(WitTextValuePayload(paired, Some(paired))),
            PathValue(paired),
            UrlValue(paired),
            UnionValue(WitUnionValuePayload(paired, 1))
          ),
          0
        )
        assertTrue(
          leaves.forall(node =>
            scala.util
              .Try(SchemaWireInterop.valueTreeToJs(WitSchemaValueTree(Vector(node, BoolValue(true)), 0)))
              .failed
              .toOption
              .exists(_.isInstanceOf[SchemaEncodeError])
          ),
          SchemaWireInterop.valueTreeFromJs(SchemaWireInterop.valueTreeToJs(good)) == good
        )
      },
      test("typed schema value round-trips Wit -> Js -> Wit (all cases)") {
        assertTrue(SchemaWireInterop.typedFromJs(SchemaWireInterop.typedToJs(typed)) == typed)
      },
      test("role tags round-trip without conflating dedicated and other roles") {
        val graph = WitSchemaGraph(
          Vector(
            WitSchemaTypeNode(BoolType, mdUnstructuredText),
            WitSchemaTypeNode(BoolType, mdUnstructuredBinary),
            WitSchemaTypeNode(BoolType, mdOtherUnstructuredText)
          ),
          Vector.empty,
          0
        )
        assertTrue(SchemaWireInterop.graphFromJs(SchemaWireInterop.graphToJs(graph)) == graph)
      },
      test("unknown JS role tags decode as open-registry Other roles") {
        val unknownRole = js.Dynamic
          .literal("tag" -> "future-role")
          .asInstanceOf[golem.host.js.schema.JsRole]
        val metadata = golem.host.js.schema.JsMetadataEnvelope(
          js.undefined,
          js.Array[String](),
          js.Array[String](),
          js.undefined,
          unknownRole
        )

        assertTrue(SchemaWireInterop.metadataFromJs(metadata).role == Some(Role.Other("future-role")))
      },
      test("per-type-body round-trips individually") {
        val results = typeBodies.map { b =>
          val g = WitSchemaGraph(Vector(WitSchemaTypeNode(b, md0)), Vector.empty, 0)
          SchemaWireInterop.graphFromJs(SchemaWireInterop.graphToJs(g)) == g
        }
        assertTrue(results.forall(identity))
      },
      test("per-value-node round-trips individually") {
        val results = valueNodes.map { n =>
          val v = WitSchemaValueTree(Vector(n), 0)
          SchemaWireInterop.valueTreeFromJs(SchemaWireInterop.valueTreeToJs(v)) == v
        }
        assertTrue(results.forall(identity))
      },
      test("secret handle: encode moves the owned resource and consumes the handle") {
        val raw    = js.Dynamic.literal(marker = 43).asInstanceOf[js.Any]
        val handle = GuestSecretHandle.fromRaw(raw)
        val jsNode =
          SchemaWireInterop.valueTreeToJs(WitSchemaValueTree(Vector(SecretValue(handle)), 0)).valueNodes(0)
        assertTrue(
          jsNode.tag == "secret-value",
          rawVal(jsNode).asInstanceOf[AnyRef] eq raw.asInstanceOf[AnyRef],
          !handle.isPresent
        )
      },
      test("secret handle: decode wraps the owned resource in a fresh present handle") {
        val raw    = js.Dynamic.literal(marker = 8).asInstanceOf[js.Any]
        val jsTree = SchemaWireInterop.valueTreeToJs(
          WitSchemaValueTree(Vector(SecretValue(GuestSecretHandle.fromRaw(raw))), 0)
        )
        val decoded = SchemaWireInterop.valueTreeFromJs(jsTree)
        decoded.valueNodes(0) match {
          case SecretValue(h) =>
            assertTrue(h.isPresent, h.take().exists(_.asInstanceOf[AnyRef] eq raw.asInstanceOf[AnyRef]))
          case other => assertTrue(false).label(s"expected SecretValue, got $other")
        }
      },
      test("secret handle: inbound decode rejects two nodes carrying the same raw resource") {
        val raw    = js.Dynamic.literal(marker = 44).asInstanceOf[js.Any]
        val jsTree = JsSchemaValueTree(
          js.Array(
            JsSchemaValueNode.recordValue(js.Array(1, 2)),
            JsSchemaValueNode.secretValue(raw),
            JsSchemaValueNode.secretValue(raw)
          ),
          0
        )
        val wit    = SchemaWireInterop.valueTreeFromJs(jsTree)
        val result = scala.util.Try(SchemaWire.schemaValueFromWit(wit))
        result match {
          case scala.util.Failure(_: SchemaDecodeError) => assertTrue(true)
          case other                                    => assertTrue(false).label(s"expected SchemaDecodeError, got $other")
        }
      },
      test("secret handle: encode is atomic — a sibling that fails leaves the handle untouched") {
        val raw    = js.Dynamic.literal(marker = 100).asInstanceOf[js.Any]
        val handle = GuestSecretHandle.fromRaw(raw)
        val tree   = WitSchemaValueTree(
          Vector(
            TupleValue(Vector(1, 2)),
            SecretValue(handle),
            DatetimeValue(Datetime(0L, -1))
          ),
          0
        )
        val result = scala.util.Try(SchemaWireInterop.valueTreeToJs(tree))
        assertTrue(result.isFailure, handle.isPresent)
      },
      test("quota-token handle: encode moves the owned resource and consumes the handle") {
        val raw    = js.Dynamic.literal(marker = 42).asInstanceOf[js.Any]
        val handle = GuestQuotaTokenHandle.fromRaw(raw)
        val jsNode =
          SchemaWireInterop.valueTreeToJs(WitSchemaValueTree(Vector(QuotaTokenHandle(handle)), 0)).valueNodes(0)
        assertTrue(
          jsNode.tag == "quota-token-handle",
          rawVal(jsNode).asInstanceOf[AnyRef] eq raw.asInstanceOf[AnyRef],
          !handle.isPresent
        )
      },
      test("quota-token handle: decode wraps the owned resource in a fresh present handle") {
        val raw    = js.Dynamic.literal(marker = 7).asInstanceOf[js.Any]
        val jsTree = SchemaWireInterop.valueTreeToJs(
          WitSchemaValueTree(Vector(QuotaTokenHandle(GuestQuotaTokenHandle.fromRaw(raw))), 0)
        )
        val decoded = SchemaWireInterop.valueTreeFromJs(jsTree)
        decoded.valueNodes(0) match {
          case QuotaTokenHandle(h) =>
            assertTrue(h.isPresent, h.take().exists(_.asInstanceOf[AnyRef] eq raw.asInstanceOf[AnyRef]))
          case other => assertTrue(false).label(s"expected QuotaTokenHandle, got $other")
        }
      },
      test("quota-token handle: encode is atomic — a sibling that fails leaves the handle untouched") {
        val raw    = js.Dynamic.literal(marker = 99).asInstanceOf[js.Any]
        val handle = GuestQuotaTokenHandle.fromRaw(raw)
        // Tuple([quota-token-handle, datetime-with-invalid-nanoseconds]): the
        // datetime would be rejected by the boundary, so the preflight must fail
        // before the affine handle is moved out of its cell.
        val tree = WitSchemaValueTree(
          Vector(
            TupleValue(Vector(1, 2)),
            QuotaTokenHandle(handle),
            DatetimeValue(Datetime(0L, -1))
          ),
          0
        )
        val result = scala.util.Try(SchemaWireInterop.valueTreeToJs(tree))
        assertTrue(result.isFailure, handle.isPresent)
      },
      test("schema value stream: async host wrap and unwrap preserve demand-driven items") {
        ZIO.fromFuture { implicit ec =>
          var item   = Option(SchemaValue.StringValue("first"))
          val source = AgentStream.fromPull { () =>
            val result = item
            item = None
            Future.successful(result)
          }
          val tree = WitSchemaValueTree(
            Vector(StreamValue(GuestSchemaValueStreamHandle.native(source))),
            0
          )

          for {
            encoded <- SchemaWireInterop.valueTreeToJsAsync(tree)
            decoded  = SchemaWireInterop.valueTreeFromJs(encoded)
            result  <- decoded.valueNodes(0) match {
                        case StreamValue(handle) =>
                          handle.take() match {
                            case Some(GuestSchemaValueStream.Wrapped(_, unwrap)) =>
                              unwrap().flatMap { stream =>
                                for {
                                  first <- stream.pull()
                                  end   <- stream.pull()
                                } yield assertTrue(
                                  first.contains(WitSchemaValueTree(Vector(StringValue("first")), 0)),
                                  end.isEmpty
                                )
                              }
                            case other =>
                              Future.successful(assertTrue(false).label(s"expected wrapped stream, got $other"))
                          }
                        case other => Future.successful(assertTrue(false).label(s"expected StreamValue, got $other"))
                      }
          } yield result
        }
      },
      test("schema value stream: async lowering rolls back a prepared stream when final lowering fails") {
        ZIO.fromFuture { implicit ec =>
          streamMock.reset()
          var finalizations = 0
          val source        = AgentStream.fromPull[SchemaValue](
            () => Future.successful(None),
            () => {
              finalizations += 1
              Future.successful(())
            }
          )
          val secret = GuestSecretHandle.fromRaw(js.Dynamic.literal(marker = 104))
          val tree   = WitSchemaValueTree(
            Vector(
              TupleValue(Vector(1, 2)),
              StreamValue(GuestSchemaValueStreamHandle.native(source)),
              SecretValue(secret)
            ),
            0
          )

          val encoding = SchemaWireInterop.valueTreeToJsAsync(tree)
          secret.take()
          encoding.failed.map(_ => assertTrue(finalizations == 1, streamMock.state.unwraps.asInstanceOf[Int] == 1))
        }
      },
      test("schema value stream: deferred lowering does not partially move non-stream handles") {
        ZIO.fromFuture { implicit ec =>
          streamMock.reset()
          streamMock.state.deferWrapAt = 1
          var finalizations = 0
          val source        = AgentStream.fromPull[SchemaValue](
            () => Future.successful(None),
            () => {
              finalizations += 1
              Future.successful(())
            }
          )
          val first  = GuestSecretHandle.fromRaw(js.Dynamic.literal(marker = 105))
          val second = GuestSecretHandle.fromRaw(js.Dynamic.literal(marker = 106))
          val tree   = WitSchemaValueTree(
            Vector(
              TupleValue(Vector(1, 2, 3)),
              SecretValue(first),
              StreamValue(GuestSchemaValueStreamHandle.native(source)),
              SecretValue(second)
            ),
            0
          )
          val encoding = SchemaWireInterop.valueTreeToJsAsync(tree)

          for {
            _ <- FutureInterop.fromPromise(
                   streamMock.waitForPendingWrap().asInstanceOf[js.Promise[js.Any]]
                 )
            _  = second.take()
            _  = streamMock.releaseWraps()
            _ <- encoding.failed
          } yield assertTrue(
            first.isPresent,
            !second.isPresent,
            finalizations == 1,
            streamMock.state.unwraps.asInstanceOf[Int] == 1
          )
        }
      },
      test("schema value stream: rollback releases earlier wraps when a later wrap fails") {
        ZIO.fromFuture { implicit ec =>
          streamMock.reset()
          streamMock.state.failWrapAt = 2
          var finalizations = 0

          def source = AgentStream.fromPull[SchemaValue](
            () => Future.successful(None),
            () => {
              finalizations += 1
              Future.successful(())
            }
          )

          val tree = WitSchemaValueTree(
            Vector(
              TupleValue(Vector(1, 2)),
              StreamValue(GuestSchemaValueStreamHandle.native(source)),
              StreamValue(GuestSchemaValueStreamHandle.native(source))
            ),
            0
          )

          SchemaWireInterop.valueTreeToJsAsync(tree).failed.map { _ =>
            assertTrue(
              streamMock.state.wraps.asInstanceOf[Int] == 2,
              streamMock.state.unwraps.asInstanceOf[Int] == 1,
              finalizations == 2
            )
          }
        }
      },
      test("generated output lowering disposes streams not reached after a failed wrap") {
        ZIO.fromFuture { implicit ec =>
          streamMock.reset()
          streamMock.state.failWrapAt = 1
          var closed             = Vector.empty[Int]
          def source(index: Int) = AgentStream.fromPull[Int](
            () => Future.successful(None),
            () => { closed :+= index; Future.successful(()) }
          )
          val tree = golem.schema.wire.ConcreteCodec
            .derived[(AgentStream[Int], AgentStream[Int])]
            .encodeValue((source(1), source(2)))
          SchemaWireInterop.ownedValueTreeToJsAsync(tree).failed.map(_ => assertTrue(closed.sorted == Vector(1, 2)))
        }
      },
      test("schema value stream: a failed first wrap finalizes its source") {
        ZIO.fromFuture { implicit ec =>
          streamMock.reset()
          streamMock.state.failWrapAt = 1
          var finalizations = 0
          val source        = AgentStream.fromPull[SchemaValue](
            () => Future.successful(None),
            () => {
              finalizations += 1
              Future.successful(())
            }
          )
          val tree = WitSchemaValueTree(
            Vector(StreamValue(GuestSchemaValueStreamHandle.native(source))),
            0
          )

          SchemaWireInterop.valueTreeToJsAsync(tree).failed.map { _ =>
            assertTrue(
              streamMock.state.wraps.asInstanceOf[Int] == 1,
              streamMock.state.unwraps.asInstanceOf[Int] == 0,
              finalizations == 1
            )
          }
        }
      },
      test("schema value stream: failed native item encoding disposes nested streams once") {
        ZIO.fromFuture { implicit ec =>
          streamMock.reset()
          val invocationOwnership = new AgentStreamOwnership
          var nestedFinalizations = 0
          var emitted             = false
          val source              = AgentStream.fromPull[SchemaValue](() =>
            if (emitted) Future.successful(None)
            else {
              emitted = true
              val nested = AgentStream.fromPull[SchemaValue](
                () => Future.successful(None),
                () => {
                  nestedFinalizations += 1
                  Future.successful(())
                }
              )
              Future.successful(
                Some(
                  SchemaValue.TupleValue(
                    List(
                      SchemaValue.StreamValue(GuestSchemaValueStreamHandle.native(nested)),
                      SchemaValue.DatetimeValue(Datetime(0L, -1))
                    )
                  )
                )
              )
            }
          )
          val handle = AgentStreamOwnership.capture(invocationOwnership) {
            GuestSchemaValueStreamHandle.native(source)
          }
          val endpoint = handle.withHandle(identity).get
          val tree     = WitSchemaValueTree(Vector(StreamValue(handle)), 0)

          for {
            encoded <- SchemaWireInterop.valueTreeToJsAsync(tree)
            _       <- invocationOwnership.close()
            decoded  = SchemaWireInterop.valueTreeFromJs(encoded)
            stream  <- decoded.valueNodes(0) match {
                        case StreamValue(received) =>
                          received.take() match {
                            case Some(wrapped: GuestSchemaValueStream.Wrapped) => wrapped.unwrap()
                            case other                                         => Future.failed(new AssertionError(s"expected wrapped stream, got $other"))
                          }
                        case other => Future.failed(new AssertionError(s"expected StreamValue, got $other"))
                      }
            _     <- stream.pull().failed
            before = nestedFinalizations
            _     <- endpoint.dispose()
          } yield assertTrue(before == 1, nestedFinalizations == 1)
        }
      },
      test("schema value stream: outbound iterator return closes its source exactly once") {
        ZIO.fromFuture { implicit ec =>
          streamMock.reset()
          var finalizations = 0
          var item          = Option(SchemaValue.StringValue("first"))
          val source        = AgentStream.fromPull[SchemaValue](
            () => {
              val result = item
              item = None
              Future.successful(result)
            },
            () => {
              finalizations += 1
              Future.successful(())
            }
          )

          for {
            encoded <- SchemaWireInterop.valueTreeToJsAsync(
                         WitSchemaValueTree(Vector(StreamValue(GuestSchemaValueStreamHandle.native(source))), 0)
                       )
            iterator = outboundIterator(encoded.valueNodes(0))
            first   <- callIterator(iterator, "next")
            _       <- callIterator(iterator, "return")
            _       <- callIterator(iterator, "return")
          } yield assertTrue(
            !first.asInstanceOf[js.Dynamic].selectDynamic("done").asInstanceOf[Boolean],
            js.typeOf(iterator.selectDynamic("return")) == "function",
            finalizations == 1
          )
        }
      },
      test("schema value stream: outbound return cancels pending item lowering") {
        ZIO.fromFuture { implicit ec =>
          streamMock.reset()
          var outerFinalizations  = 0
          var nestedFinalizations = 0
          var emitted             = false
          val source              = AgentStream.fromPull[SchemaValue](
            () => {
              if (emitted) Future.successful(None)
              else {
                emitted = true
                val nested = AgentStream.fromPull[SchemaValue](
                  () => Future.successful(None),
                  () => {
                    nestedFinalizations += 1
                    Future.successful(())
                  }
                )
                Future.successful(Some(SchemaValue.StreamValue(GuestSchemaValueStreamHandle.native(nested))))
              }
            },
            () => {
              outerFinalizations += 1
              Future.successful(())
            }
          )

          for {
            encoded <- SchemaWireInterop.valueTreeToJsAsync(
                         WitSchemaValueTree(Vector(StreamValue(GuestSchemaValueStreamHandle.native(source))), 0)
                       )
            _        = streamMock.state.deferWrapAt = 2
            iterator = outboundIterator(encoded.valueNodes(0))
            next     = callIterator(iterator, "next")
            _       <- callIterator(iterator, "return")
            _       <- FutureInterop.fromPromise(
                   streamMock.waitForPendingWrap().asInstanceOf[js.Promise[js.Any]]
                 )
            _    = streamMock.releaseWraps()
            end <- next
          } yield assertTrue(
            end.asInstanceOf[js.Dynamic].selectDynamic("done").asInstanceOf[Boolean],
            outerFinalizations == 1,
            nestedFinalizations == 1,
            streamMock.state.unwraps.asInstanceOf[Int] == 1
          )
        }
      },
      test("schema value stream: outbound return disposes a nested stream from a late pull result") {
        ZIO.fromFuture { implicit ec =>
          streamMock.reset()
          val pending            = Promise[Option[AgentStream[String]]]()
          var childFinalizations = 0
          val child              = AgentStream.fromPull[String](
            () => Future.successful(None),
            () => {
              childFinalizations += 1
              Future.successful(())
            }
          )
          val source = AgentStream.fromPull[AgentStream[String]](() => pending.future)
          val wire   = SchemaWire.schemaValueToWit(IntoSchema[AgentStream[AgentStream[String]]].toValue(source))

          for {
            encoded <- SchemaWireInterop.valueTreeToJsAsync(wire)
            iterator = outboundIterator(encoded.valueNodes(0))
            next     = callIterator(iterator, "next")
            _       <- callIterator(iterator, "return")
            end     <- next
            _        = pending.success(Some(child))
            _       <- pending.future
          } yield assertTrue(
            end.asInstanceOf[js.Dynamic].selectDynamic("done").asInstanceOf[Boolean],
            childFinalizations == 1
          )
        }
      },
      test("schema value stream: late pulls retain their owner through nested stream lowering") {
        ZIO.fromFuture { _ =>
          implicit val ec = golem.concurrent.GolemExecutionContext.global
          val first       = new golem.concurrent.CancellationController
          val second      = new golem.concurrent.CancellationController
          def cancelled   = AgentStream.fromPull[SchemaValue](() =>
            Future.failed(golem.concurrent.InvocationCancellation.current.reason)
          )
          def encode(signal: golem.CancellationSignal, source: AgentStream[SchemaValue]) =
            golem.concurrent.InvocationCancellation.run(signal) {
              SchemaWireInterop.valueTreeToJsAsync(
                WitSchemaValueTree(Vector(StreamValue(GuestSchemaValueStreamHandle.native(source))), 0)
              )
            }
          def outcome(tree: JsSchemaValueTree) = FutureInterop.fromPromise(
            rawVal(tree.valueNodes(tree.root))
              .asInstanceOf[js.Dynamic]
              .outcome
              .asInstanceOf[js.Promise[js.Dynamic]]
          )
          def failureValue(value: js.Dynamic) = SchemaWire
            .typedSchemaValueFromWit(
              SchemaWireInterop.typedFromJs(
                value.selectDynamic("val").selectDynamic("val").asInstanceOf[JsTypedSchemaValue]
              )
            )
            .value
          val sibling = AgentStream.fromPull[SchemaValue](() =>
            if (golem.concurrent.InvocationCancellation.current eq second.signal)
              Future.successful(Some(SchemaValue.StringValue("sibling")))
            else Future.failed(new IllegalStateException("wrong owner"))
          )
          val nested = AgentStream.fromPull[SchemaValue](() =>
            Future.successful(
              Some(SchemaValue.StreamValue(GuestSchemaValueStreamHandle.native(cancelled)))
            )
          )
          for {
            a      <- encode(first.signal, cancelled)
            b      <- encode(second.signal, sibling)
            failed <-
              encode(
                first.signal,
                AgentStream.fromPull[SchemaValue](() => Future.failed(new IllegalStateException("unrelated failure")))
              )
            outer <- encode(first.signal, nested)
            _      = first.abort()
            _     <- golem.concurrent.InvocationCancellation.run(second.signal)(
                   callIterator(outboundIterator(a.valueNodes(0)), "next")
                 )
            aOutcome <- outcome(a)
            bItem    <- golem.concurrent.InvocationCancellation.run(first.signal)(
                       callIterator(outboundIterator(b.valueNodes(0)), "next")
                     )
            _             <- callIterator(outboundIterator(failed.valueNodes(0)), "next")
            failedOutcome <- outcome(failed)
            nestedItem    <- golem.concurrent.InvocationCancellation.run(second.signal)(
                            callIterator(outboundIterator(outer.valueNodes(0)), "next")
                          )
            nestedTree     = nestedItem.asInstanceOf[js.Dynamic].value.asInstanceOf[JsSchemaValueTree]
            _             <- callIterator(outboundIterator(nestedTree.valueNodes(nestedTree.root)), "next")
            nestedOutcome <- outcome(nestedTree)
          } yield assertTrue(
            aOutcome.selectDynamic("val").tag.asInstanceOf[String] == "failed",
            failureValue(aOutcome) == SchemaValue.StringValue(first.signal.reason.getMessage),
            !bItem.asInstanceOf[js.Dynamic].done.asInstanceOf[Boolean],
            failedOutcome.selectDynamic("val").tag.asInstanceOf[String] == "failed",
            nestedOutcome.selectDynamic("val").tag.asInstanceOf[String] == "failed",
            failureValue(nestedOutcome) == SchemaValue.StringValue(first.signal.reason.getMessage)
          )
        }
      },
      test("schema value stream: outbound EOF and failure finalize exactly once") {
        ZIO.fromFuture { implicit ec =>
          streamMock.reset()
          var eofFinalizations     = 0
          var failureFinalizations = 0
          val eofSource            = AgentStream.fromPull[SchemaValue](
            () => Future.successful(None),
            () => {
              eofFinalizations += 1
              Future.successful(())
            }
          )
          val failedSource = AgentStream.fromPull[SchemaValue](
            () => Future.failed(new RuntimeException("producer failed")),
            () => {
              failureFinalizations += 1
              Future.successful(())
            }
          )

          for {
            eofEncoded <- SchemaWireInterop.valueTreeToJsAsync(
                            WitSchemaValueTree(Vector(StreamValue(GuestSchemaValueStreamHandle.native(eofSource))), 0)
                          )
            failedEncoded <-
              SchemaWireInterop.valueTreeToJsAsync(
                WitSchemaValueTree(Vector(StreamValue(GuestSchemaValueStreamHandle.native(failedSource))), 0)
              )
            eofIterator    = outboundIterator(eofEncoded.valueNodes(0))
            failedIterator = outboundIterator(failedEncoded.valueNodes(0))
            end           <- callIterator(eofIterator, "next")
            _             <- callIterator(eofIterator, "return")
            failedEnd     <- callIterator(failedIterator, "next")
            failedOutcome <- FutureInterop.fromPromise(
                               rawVal(failedEncoded.valueNodes(0))
                                 .asInstanceOf[js.Dynamic]
                                 .selectDynamic("outcome")
                                 .asInstanceOf[js.Promise[js.Dynamic]]
                             )
            _ <- callIterator(failedIterator, "return")
          } yield assertTrue(
            end.asInstanceOf[js.Dynamic].selectDynamic("done").asInstanceOf[Boolean],
            failedEnd.asInstanceOf[js.Dynamic].selectDynamic("done").asInstanceOf[Boolean],
            failedOutcome.selectDynamic("tag").asInstanceOf[String] == "err",
            failedOutcome.selectDynamic("val").selectDynamic("tag").asInstanceOf[String] == "failed",
            eofFinalizations == 1,
            failureFinalizations == 1
          )
        }
      },
      test("schema value stream: inbound failures retain the accepted prefix and end after one error") {
        ZIO.fromFuture { implicit ec =>
          val declared = TypedSchemaValue(
            SchemaGraph(scala.collection.immutable.ListMap.empty, t.string),
            SchemaValue.StringValue("denied")
          )
          val failures = List(
            "failed"             -> StreamError.Failed(declared),
            "trapped"            -> StreamError.Trapped("trap"),
            "cancelled"          -> StreamError.Cancelled,
            "abandoned"          -> StreamError.Abandoned,
            "interrupted"        -> StreamError.Interrupted("lost hop"),
            "resource-exhausted" -> StreamError.ResourceExhausted("limit")
          )
          Future
            .traverse(failures) { case (tag, expected) =>
              var first   = true
              val fixture = iteratorFixture(
                () => {
                  if (first) {
                    first = false;
                    js.Promise.resolve(js.Dynamic.literal("done" -> false, "value" -> stringTree("accepted")))
                  } else js.Promise.resolve(js.Dynamic.literal("done" -> true))
                },
                withReturn = true
              )
              val payload: js.Any = expected match {
                case StreamError.Failed(value)             => SchemaWireInterop.typedToJs(SchemaWire.typedSchemaValueToWit(value))
                case StreamError.Trapped(detail)           => detail
                case StreamError.Interrupted(detail)       => detail
                case StreamError.ResourceExhausted(detail) => detail
                case _                                     => js.undefined
              }
              fixture.raw
                .asInstanceOf[js.Dynamic]
                .updateDynamic("outcome")(
                  js.Promise.resolve(
                    js.Dynamic.literal("tag" -> "err", "val" -> js.Dynamic.literal("tag" -> tag, "val" -> payload))
                  )
                )
              val stream = decodeStream(fixture.raw)
              for {
                item  <- stream.pull()
                error <- stream.pull().failed
                end   <- stream.pull()
              } yield assertTrue(
                item.contains("accepted"),
                error == expected,
                end.isEmpty,
                tag != "cancelled" || error.asInstanceOf[StreamError].name == "AbortError"
              )
            }
            .map(_.reduce(_ && _))
        }
      },
      test("schema value stream: inbound close calls optional iterator return at most once") {
        ZIO.fromFuture { implicit ec =>
          streamMock.reset()
          val nextResult = js.Dynamic.literal("done" -> false, "value" -> stringTree("unused"))
          val fixture    = iteratorFixture(() => js.Promise.resolve(nextResult), withReturn = true)
          val stream     = decodeStream(fixture.raw)

          for {
            _ <- stream.close()
            _ <- stream.close()
          } yield assertTrue(
            fixture.iteratorCount() == 1,
            fixture.nextCount() == 0,
            fixture.returnCount() == 1
          )
        }
      },
      test("schema value stream: inbound EOF completes without iterator return") {
        ZIO.fromFuture { implicit ec =>
          streamMock.reset()
          val fixture = iteratorFixture(
            () => js.Promise.resolve(js.Dynamic.literal("done" -> true)),
            withReturn = true
          )
          val stream = decodeStream(fixture.raw)

          for {
            end <- stream.pull()
            _   <- stream.close()
          } yield assertTrue(
            end.isEmpty,
            fixture.iteratorCount() == 1,
            fixture.nextCount() == 1,
            fixture.returnCount() == 0
          )
        }
      },
      test("schema value stream: inbound failure closes the JS iterator exactly once") {
        ZIO.fromFuture { implicit ec =>
          streamMock.reset()
          val fixture = iteratorFixture(
            () => js.Promise.reject(new js.Error("next failed")),
            withReturn = true
          )
          val stream = decodeStream(fixture.raw)

          for {
            _ <- stream.pull().failed
            _ <- stream.close()
          } yield assertTrue(
            fixture.iteratorCount() == 1,
            fixture.nextCount() == 1,
            fixture.returnCount() == 1
          )
        }
      },
      test("schema value stream: inbound close drains a late item without lifting it") {
        ZIO.fromFuture { implicit ec =>
          streamMock.reset()
          val nextStarted = Promise[Unit]()
          val lateNext    = Promise[js.Dynamic]()
          val childClosed = Promise[Unit]()
          val child       = iteratorFixture(
            () => js.Promise.resolve(js.Dynamic.literal("done" -> true)),
            withReturn = true,
            onReturn = () => childClosed.trySuccess(())
          )
          val parent = iteratorFixture(
            () => FutureInterop.toPromise(lateNext.future),
            withReturn = true,
            onNext = () => nextStarted.trySuccess(())
          )
          val stream    = decodeStream(parent.raw)
          val pulling   = stream.pull()
          val childTree = JsSchemaValueTree(js.Array(JsSchemaValueNode.streamValue(child.raw)), 0)

          for {
            _ <- nextStarted.future
            _ <- stream.close()
            _ <- pulling.failed
            _  = lateNext.success(js.Dynamic.literal("done" -> false, "value" -> childTree))
            _ <- childClosed.future
            _ <- stream.close()
          } yield assertTrue(
            parent.nextCount() == 1,
            parent.returnCount() == 1,
            child.iteratorCount() == 1,
            child.returnCount() == 1,
            js.isUndefined(rawVal(childTree.valueNodes(0)))
          )
        }
      },
      test("schema value stream: close during inbound lifting disposes nested streams") {
        ZIO.fromFuture { implicit ec =>
          streamMock.reset()
          val childClosed = Promise[Unit]()
          val child       = iteratorFixture(
            () => js.Promise.resolve(js.Dynamic.literal("done" -> true)),
            withReturn = true,
            onReturn = () => childClosed.trySuccess(())
          )
          var stream = Option.empty[AgentStream[AgentStream[String]]]
          val item   = js.Dynamic.literal("root" -> 0)
          js.Dynamic.global.Object.defineProperty(
            item,
            "valueNodes",
            js.Dynamic.literal(
              "get" -> (((() => {
                stream.foreach(_.close())
                js.Array(JsSchemaValueNode.streamValue(child.raw))
              }): js.Function0[js.Array[JsSchemaValueNode]]))
            )
          )
          val parent = iteratorFixture(
            () => js.Promise.resolve(js.Dynamic.literal("done" -> false, "value" -> item)),
            withReturn = true
          )
          val tree    = JsSchemaValueTree(js.Array(JsSchemaValueNode.streamValue(parent.raw)), 0)
          val value   = SchemaWire.schemaValueFromWit(SchemaWireInterop.valueTreeFromJs(tree))
          val decoded = FromSchema[AgentStream[AgentStream[String]]]
            .fromValue(value)
            .fold(throw _, identity)
          stream = Some(decoded)

          for {
            _ <- decoded.pull().failed
            _ <- childClosed.future
          } yield assertTrue(
            parent.returnCount() == 1,
            child.iteratorCount() == 1,
            child.returnCount() == 1
          )
        }
      },
      test("schema value stream: inbound close without iterator return is a no-op") {
        ZIO.fromFuture { implicit ec =>
          streamMock.reset()
          val fixture = iteratorFixture(
            () => js.Promise.resolve(js.Dynamic.literal("done" -> true)),
            withReturn = false
          )
          val stream = decodeStream(fixture.raw)

          stream.close().map(_ => assertTrue(fixture.iteratorCount() == 1, fixture.returnCount() == 0))
        }
      },
      test("schema value stream: malformed inbound trees release converted stream resources") {
        ZIO.fromFuture { implicit ec =>
          val source  = AgentStream.fromPull[SchemaValue](() => Future.successful(None))
          val encoded = SchemaWireInterop.valueTreeToJsAsync(
            WitSchemaValueTree(Vector(StreamValue(GuestSchemaValueStreamHandle.native(source))), 0)
          )

          encoded.map { streamTree =>
            streamMock.reset()
            val invalidNode = js.Dynamic
              .literal("tag" -> "unknown-value")
              .asInstanceOf[JsSchemaValueNode]
            val malformed = JsSchemaValueTree(js.Array(streamTree.valueNodes(0), invalidNode), 0)

            val result = scala.util.Try(SchemaWireInterop.valueTreeFromJs(malformed))
            assertTrue(result.isFailure, streamMock.state.unwraps.asInstanceOf[Int] == 1)
          }
        }
      },
      test("schema value stream: malformed nodes do not prevent later inbound cleanup") {
        ZIO.fromFuture { implicit ec =>
          val source = AgentStream.fromPull[SchemaValue](() => Future.successful(None))
          SchemaWireInterop
            .valueTreeToJsAsync(
              WitSchemaValueTree(Vector(StreamValue(GuestSchemaValueStreamHandle.native(source))), 0)
            )
            .map { streamTree =>
              streamMock.reset()
              val streamNode = streamTree.valueNodes(0)
              val malformed  = JsSchemaValueTree(
                js.Array(null.asInstanceOf[JsSchemaValueNode], streamNode),
                0
              )

              val result = scala.util.Try(SchemaWireInterop.valueTreeFromJs(malformed))
              assertTrue(
                result.isFailure,
                js.isUndefined(rawVal(streamNode)),
                streamMock.state.unwraps.asInstanceOf[Int] == 1
              )
            }
        }
      },
      test("schema value stream: malformed typed graphs still clean later value resources") {
        ZIO.fromFuture { implicit ec =>
          val source = AgentStream.fromPull[SchemaValue](() => Future.successful(None))
          SchemaWireInterop
            .valueTreeToJsAsync(
              WitSchemaValueTree(Vector(StreamValue(GuestSchemaValueStreamHandle.native(source))), 0)
            )
            .map { streamTree =>
              streamMock.reset()
              val streamNode     = streamTree.valueNodes(0)
              val malformedGraph = JsSchemaGraph(
                js.Array(null.asInstanceOf[JsSchemaTypeNode]),
                js.Array(),
                0
              )
              val typed  = JsTypedSchemaValue(malformedGraph, streamTree)
              val result = scala.util.Try(SchemaWireInterop.typedFromJs(typed))

              assertTrue(
                result.isFailure,
                js.isUndefined(rawVal(streamNode)),
                streamMock.state.unwraps.asInstanceOf[Int] == 1
              )
            }
        }
      },
      test("permission-card handle moves to JS and lifts back into a fresh present handle") {
        val raw    = js.Dynamic.literal(marker = 101).asInstanceOf[js.Any]
        val handle = GuestPermissionCardHandle.fromRaw(raw)
        val jsTree = SchemaWireInterop.valueTreeToJs(
          WitSchemaValueTree(Vector(PermissionCardHandle(handle)), 0)
        )
        val jsNode  = jsTree.valueNodes(0)
        val decoded = SchemaWireInterop.valueTreeFromJs(jsTree)

        val lifted = decoded.valueNodes(0) match {
          case PermissionCardHandle(card) =>
            card.isPresent && card.take().exists(_.asInstanceOf[AnyRef] eq raw.asInstanceOf[AnyRef])
          case _ => false
        }
        assertTrue(jsNode.tag == "permission-card-handle", !handle.isPresent, lifted)
      },
      test("permission-card encode is atomic when a sibling is invalid") {
        val handle = GuestPermissionCardHandle.fromRaw(js.Dynamic.literal(marker = 102))
        val tree   = WitSchemaValueTree(
          Vector(
            TupleValue(Vector(1, 2)),
            PermissionCardHandle(handle),
            DatetimeValue(Datetime(0L, -1))
          ),
          0
        )

        val result = scala.util.Try(SchemaWireInterop.valueTreeToJs(tree))
        assertTrue(result.isFailure, handle.isPresent)
      },
      test("a malformed inbound tree clears an already-lifted permission card") {
        val cardNode    = JsSchemaValueNode.permissionCardHandle(js.Dynamic.literal(marker = 103))
        val invalidNode = js.Dynamic
          .literal("tag" -> "unknown-value")
          .asInstanceOf[JsSchemaValueNode]
        val tree = JsSchemaValueTree(js.Array(cardNode, invalidNode), 0)

        val result = scala.util.Try(SchemaWireInterop.valueTreeFromJs(tree))
        assertTrue(result.isFailure, js.isUndefined(rawVal(cardNode)))
      },
      // The round-trip tests above only prove encode/decode self-consistency. These
      // smoke tests assert the *raw* emitted JS shape against the wasm-rquickjs d.ts
      // quirks directly, so a consistently-wrong tag/field on both sides cannot hide.
      test("raw JS shape: variant-value uses `case_`, not `case`") {
        val node = singleValueNodeJs(VariantValue(WitVariantValuePayload(1, Some(3))))
        val pay  = valDict(node)
        assertTrue(
          node.tag == "variant-value",
          pay.contains("case_"),
          !pay.contains("case"),
          pay("case_").asInstanceOf[Int] == 1
        )
      },
      test("raw JS shape: quantity value node tag is `quantity-value-node`") {
        assertTrue(singleValueNodeJs(QuantityValueNode(qvalue)).tag == "quantity-value-node")
      },
      test("raw JS shape: UUID uses first-class type and value tags") {
        val node = singleValueNodeJs(UuidValue(uuid))
        val raw  = rawVal(node).asInstanceOf[golem.host.js.schema.JsUuid]
        assertTrue(
          singleTypeBodyJs(UuidType).tag == "uuid-type",
          node.tag == "uuid-value",
          BigInt(raw.highBits.toString) == BigInt(uuid.getMostSignificantBits),
          BigInt(raw.lowBits.toString) == BigInt(uuid.getLeastSignificantBits)
        )
      },
      test("raw JS shape: UUID halves are unsigned u64 values") {
        val max  = java.util.UUID.fromString("ffffffff-ffff-ffff-8000-000000000000")
        val node = singleValueNodeJs(UuidValue(max))
        val raw  = rawVal(node).asInstanceOf[golem.host.js.schema.JsUuid]
        assertTrue(
          raw.highBits.toString == "18446744073709551615",
          raw.lowBits.toString == "9223372036854775808",
          SchemaWireInterop.valueTreeFromJs(
            SchemaWireInterop.valueTreeToJs(WitSchemaValueTree(Vector(UuidValue(max)), 0))
          ) == WitSchemaValueTree(Vector(UuidValue(max)), 0)
        )
      },
      test("raw JS shape: result value tags are `ok-value` / `err-value`") {
        val ok  = valDict(singleValueNodeJs(ResultValue(WitResultValuePayload.OkValue(Some(9)))))
        val err = valDict(singleValueNodeJs(ResultValue(WitResultValuePayload.ErrValue(None))))
        assertTrue(ok("tag").asInstanceOf[String] == "ok-value", err("tag").asInstanceOf[String] == "err-value")
      },
      test("raw JS shape: path direction/kind are plain strings") {
        val spec = valDict(singleTypeBodyJs(PathType(pathFull)))
        assertTrue(
          spec("direction").asInstanceOf[String] == "in-out",
          spec("kind").asInstanceOf[String] == "directory"
        )
      },
      test("raw JS shape: binary payload bytes is a Uint8Array") {
        val pay =
          valDict(singleValueNodeJs(BinaryValue(WitBinaryValuePayload(Vector[Byte](1, 2, 3), Some("image/png")))))
        val ctorName = pay("bytes").asInstanceOf[js.Dynamic].constructor.name.asInstanceOf[String]
        val bytes    = pay("bytes").asInstanceOf[Uint8Array]
        assertTrue(ctorName == "Uint8Array", bytes.length == 3, bytes(0).toInt == 1, bytes(2).toInt == 3)
      },
      test("raw JS shape: numeric restrictions carry bigint bounds") {
        val body = singleTypeBodyJs(U64Type(Some(numericFull)))
        val r    = valDict(body)
        val min  = r("min").asInstanceOf[js.Dynamic]
        val max  = r("max").asInstanceOf[js.Dynamic]
        assertTrue(
          body.tag == "u64-type",
          min.selectDynamic("tag").asInstanceOf[String] == "unsigned",
          max.selectDynamic("tag").asInstanceOf[String] == "unsigned",
          js.typeOf(min.selectDynamic("val")) == "bigint",
          js.typeOf(max.selectDynamic("val")) == "bigint",
          r("unit").asInstanceOf[String] == "bytes"
        )
      },
      test("raw JS shape: s64/u64 carry JS bigint, u32 carries JS number") {
        val s64 = rawVal(singleValueNodeJs(S64Value(-64L)))
        val u64 = rawVal(singleValueNodeJs(U64Value(-1L)))
        val u32 = rawVal(singleValueNodeJs(U32Value(4294967295L)))
        assertTrue(
          js.typeOf(s64) == "bigint",
          js.typeOf(u64) == "bigint",
          js.typeOf(u32) == "number"
        )
      }
    ) @@ TestAspect.sequential

  // --- raw-shape helpers -----------------------------------------------------

  /** Encode a single value node and return its `{ tag, val }` JS facade. */
  private def singleValueNodeJs(n: WitSchemaValueNode): JsSchemaValueNode =
    SchemaWireInterop.valueTreeToJs(WitSchemaValueTree(Vector(n), 0)).valueNodes(0)

  /** Encode a single type body and return its `{ tag, val }` JS facade. */
  private def singleTypeBodyJs(b: WitSchemaTypeBody): JsSchemaTypeBody =
    SchemaWireInterop.graphToJs(WitSchemaGraph(Vector(WitSchemaTypeNode(b, md0)), Vector.empty, 0)).typeNodes(0).body

  /** Read the raw `val` payload of a `{ tag, val }` object. */
  private def rawVal(o: js.Object): js.Any =
    o.asInstanceOf[js.Dynamic].selectDynamic("val")

  /**
   * Read the `val` payload of a `{ tag, val }` object as a string-keyed
   * dictionary.
   */
  private def valDict(o: js.Object): js.Dictionary[js.Any] =
    rawVal(o).asInstanceOf[js.Dictionary[js.Any]]

  private def streamMock: js.Dynamic =
    js.Dynamic.global.selectDynamic("__golemSchemaValueStreamMock")

  private final case class IteratorFixture(
    raw: js.Any,
    iteratorCount: () => Int,
    nextCount: () => Int,
    returnCount: () => Int
  )

  private def iteratorFixture(
    nextResult: () => js.Promise[js.Dynamic],
    withReturn: Boolean,
    onNext: () => Unit = () => (),
    onReturn: () => Unit = () => ()
  ): IteratorFixture = {
    var iterators = 0
    var nexts     = 0
    var returns   = 0
    val iterator  = js.Dynamic.literal(
      "next" -> (((() => {
        nexts += 1
        onNext()
        nextResult()
      }): js.Function0[js.Promise[js.Dynamic]]))
    )
    if (withReturn)
      iterator.updateDynamic("return")(
        ((() => {
          returns += 1
          onReturn()
          js.Promise.resolve(js.Dynamic.literal("done" -> true))
        }): js.Function0[js.Promise[js.Dynamic]])
      )
    val iterable = js.Dynamic.literal()
    js.Dynamic.global.Reflect.set(
      iterable,
      js.Symbol.asyncIterator,
      ((() => {
        iterators += 1
        iterator
      }): js.Function0[js.Dynamic])
    )
    IteratorFixture(
      js.Dynamic.literal("iterable" -> iterable),
      () => iterators,
      () => nexts,
      () => returns
    )
  }

  private def decodeStream(raw: js.Any)(implicit ec: scala.concurrent.ExecutionContext): AgentStream[String] = {
    val tree  = JsSchemaValueTree(js.Array(JsSchemaValueNode.streamValue(raw)), 0)
    val value = SchemaWire.schemaValueFromWit(SchemaWireInterop.valueTreeFromJs(tree))
    FromSchema[AgentStream[String]].fromValue(value).fold(throw _, identity)
  }

  private def stringTree(value: String): JsSchemaValueTree =
    SchemaWireInterop.valueTreeToJs(SchemaWire.schemaValueToWit(SchemaValue.StringValue(value)))

  private def outboundIterator(node: JsSchemaValueNode): js.Dynamic = {
    val raw      = rawVal(node).asInstanceOf[js.Dynamic]
    val iterable = raw.selectDynamic("iterable")
    val factory  = js.Dynamic.global.Reflect.get(iterable, js.Symbol.asyncIterator).asInstanceOf[js.Dynamic]
    factory.applyDynamic("call")(iterable).asInstanceOf[js.Dynamic]
  }

  private def callIterator(iterator: js.Dynamic, method: String): Future[js.Any] =
    FutureInterop.fromPromise(iterator.applyDynamic(method)().asInstanceOf[js.Promise[js.Any]])
}
