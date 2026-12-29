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

import golem.schema._
import golem.schema.wire._
import golem.host.js.schema._

import scala.collection.mutable
import scala.scalajs.js
import scala.scalajs.js.JSConverters._
import scala.scalajs.js.typedarray.Uint8Array
import scala.concurrent.{Future, Promise}
import golem.concurrent.Implicits.global
import golem.concurrent.InvocationCancellation
import scala.util.{Failure, Success, Try}
import golem.FutureInterop
import zio.blocks.async.*
import zio.blocks.streams.{JvmType, Stream}

/**
 * Mechanical mapping between the host-agnostic flat carrier
 * [[golem.schema.wire]] (`Wit*`) and the `golem:core/types@2.0.0` JS facades
 * [[golem.host.js.schema]] (`Js*`).
 *
 * The recursive <-> flat conversion is owned by the shared `WireCodec` (Slice
 * 1); this layer is the pure, lossless `Wit* <-> Js*` rename. Width handling
 * mirrors the WIT: `u64` carries raw two's-complement bits in the `Wit*` model
 * and the unsigned value as a JS `bigint` (`golem.schema.U64`), `s64`/`s32`/
 * float/`u32` follow their natural JS shape, binary uses `Uint8Array`, and
 * `char` uses a JS code-point string.
 */
object SchemaWireInterop {

  // ===========================================================================
  // Public entry points
  // ===========================================================================

  def graphToJs(g: WitSchemaGraph): JsSchemaGraph =
    JsSchemaGraph(g.typeNodes.map(typeNodeToJs).toJSArray, g.defs.map(defToJs).toJSArray, g.root)

  def graphFromJs(j: JsSchemaGraph): WitSchemaGraph =
    WitSchemaGraph(j.typeNodes.toList.toVector.map(typeNodeFromJs), j.defs.toList.toVector.map(defFromJs), j.root)

  def valueTreeToJs(v: WitSchemaValueTree): JsSchemaValueTree = {
    preflightValueTree(v)
    lowerValueTree(v)
  }

  private def lowerValueTree(v: WitSchemaValueTree): JsSchemaValueTree = {
    val nodes = new js.Array[JsSchemaValueNode](v.valueNodes.length)
    var index = 0
    while (index < v.valueNodes.length) {
      nodes(index) = valueNodeToJs(v.valueNodes(index))
      index += 1
    }
    JsSchemaValueTree(nodes, v.root)
  }

  def valueTreeFromJs(j: JsSchemaValueTree): WitSchemaValueTree = {
    val converted = mutable.ArrayBuffer.empty[WitSchemaValueNode]
    var i         = 0
    try {
      while (i < j.valueNodes.length) {
        converted += valueNodeFromJs(j.valueNodes(i))
        i += 1
      }
      WitSchemaValueTree(converted.toVector, j.root)
    } catch {
      case error: Throwable =>
        drainWitCapabilityHandles(converted)
        drainJsCapabilityHandles(j.valueNodes)
        throw error
    }
  }

  /**
   * Async stream-aware lowering. No reader is advanced while constructing the
   * tree.
   */
  def valueTreeToJsAsync(v: WitSchemaValueTree): Future[JsSchemaValueTree] =
    prepareValueTreeToJsAsync(v).map(_.commit())

  /**
   * Owns generated output streams, including those not reached if lowering
   * fails.
   */
  def ownedValueTreeToJsAsync(v: WitSchemaValueTree): Future[JsSchemaValueTree] = {
    val transaction = new AgentStreamOutputTransaction
    v.valueNodes.foreach {
      case WitSchemaValueNode.StreamValue(handle) => handle.withHandle(transaction.register)
      case _                                      => ()
    }
    val result = Try(valueTreeToJsAsync(v)).fold(Future.failed, identity)
    result.transformWith {
      case Success(value) => transaction.closeUncommitted().map(_ => value)
      case Failure(error) => transaction.rollback().flatMap(_ => Future.failed(error))
    }
  }

  private def prepareValueTreeToJsAsync(v: WitSchemaValueTree): Future[PreparedValueTree] = {
    val hasResources = preflightValueTree(v)
    if (!hasResources)
      return Future.successful(new PreparedValueTree(lowerValueTree(v), Nil))

    val transferred = mutable.ListBuffer.empty[PreparedStream]
    val prepared    = Array.fill[Option[JsSchemaValueNode]](v.valueNodes.length)(None)

    val preparation = v.valueNodes.indices.foldLeft(Future.successful(())) { (ready, index) =>
      v.valueNodes(index) match {
        case WitSchemaValueNode.StreamValue(handle) =>
          ready.flatMap { _ =>
            valueStreamNodeToJsAsync(handle, transferred).map { node =>
              prepared(index) = Some(node)
            }
          }
        case _ => ready
      }
    }

    preparation.transformWith {
      case Success(_) =>
        Try {
          preflightValueTree(v, includeStreams = false)
          val nodes = v.valueNodes.zipWithIndex.map {
            case (WitSchemaValueNode.StreamValue(_), index) => prepared(index).get
            case (node, _)                                  => valueNodeToJs(node)
          }
          JsSchemaValueTree(nodes.toJSArray, v.root)
        } match {
          case Success(tree)  => Future.successful(new PreparedValueTree(tree, transferred.toList))
          case Failure(error) => rollbackStreams(transferred, error)
        }
      case Failure(error) => rollbackStreams(transferred, error)
    }
  }

  def typedToJs(t: WitTypedSchemaValue): JsTypedSchemaValue =
    JsTypedSchemaValue(graphToJs(t.graph), valueTreeToJs(t.value))

  def typedToJsAsync(t: WitTypedSchemaValue): Future[JsTypedSchemaValue] = {
    val graph = graphToJs(t.graph)
    ownedValueTreeToJsAsync(t.value).map(value => JsTypedSchemaValue(graph, value))
  }

  def typedFromJs(j: JsTypedSchemaValue): WitTypedSchemaValue = {
    val graph =
      try graphFromJs(j.graph)
      catch {
        case error: Throwable =>
          drainJsCapabilityHandles(j.value.valueNodes)
          throw error
      }
    WitTypedSchemaValue(graph, valueTreeFromJs(j.value))
  }

  /**
   * Convert a model metadata envelope to its JS facade (used by the agent-type
   * encoder).
   */
  def metadataToJs(m: MetadataEnvelope): JsMetadataEnvelope = mdToJs(m)

  /** Convert a JS metadata envelope facade back to the model. */
  def metadataFromJs(j: JsMetadataEnvelope): MetadataEnvelope = mdFromJs(j)

  // ===========================================================================
  // Low-level helpers
  // ===========================================================================

  /** Read the positional `val` payload of a `{ tag, val }` JS object. */
  private def valOf(o: js.Object): js.Dynamic =
    o.asInstanceOf[js.Dynamic].selectDynamic("val")

  /** Move an owned resource out of a JS `{ tag, val }` node exactly once. */
  private def takeOwnedVal(o: js.Object, resourceName: String): js.Any = {
    val dynamic = o.asInstanceOf[js.Dynamic]
    val raw     = dynamic.selectDynamic("val")
    if (js.isUndefined(raw))
      throw new IllegalArgumentException(s"$resourceName handle was already transferred")
    dynamic.updateDynamic("val")(js.undefined)
    raw.asInstanceOf[js.Any]
  }

  /**
   * Give the owned handles that lowering took from `wit` back to their holders.
   * Use it only when the lowered tree never reached the host. A card released
   * meanwhile is dropped instead. Stream arguments cannot be returned: they are
   * closed, as a failed lowering closes them.
   */
  private[golem] def returnCapabilityHandles(wit: WitSchemaValueTree, lowered: JsSchemaValueTree): Unit = {
    wit.valueNodes.zipWithIndex.foreach { case (node, index) =>
      val loweredNode                          = lowered.valueNodes(index).asInstanceOf[js.Dynamic]
      val raw                                  = loweredNode.selectDynamic("val")
      def giveBack(restore: Any => Unit): Unit =
        if (!js.isUndefined(raw)) {
          loweredNode.updateDynamic("val")(js.undefined)
          restore(raw)
        }
      node match {
        case WitSchemaValueNode.SecretValue(handle)          => giveBack(handle.giveBack)
        case WitSchemaValueNode.QuotaTokenHandle(handle)     => giveBack(handle.giveBack)
        case WitSchemaValueNode.PermissionCardHandle(handle) => giveBack(PermissionsApi.returnCardHandle(handle, _))
        case _                                               => ()
      }
    }
    drainJsCapabilityHandles(lowered.valueNodes)
  }

  private def drainJsCapabilityHandles(nodes: js.Array[JsSchemaValueNode]): Unit =
    for (index <- nodes.indices) {
      try {
        val node = nodes(index)
        if (node.tag == "quota-token-handle" || node.tag == "permission-card-handle") {
          node.asInstanceOf[js.Dynamic].updateDynamic("val")(js.undefined)
        } else if (node.tag == "stream-value") {
          val dynamic = node.asInstanceOf[js.Dynamic]
          val raw     = dynamic.selectDynamic("val")
          if (!js.isUndefined(raw)) {
            dynamic.updateDynamic("val")(js.undefined)
            val handle = wrappedStreamHandle(raw.asInstanceOf[JsSchemaValueStream])
            handle.take().foreach(stream => AgentStreamOwnership.cleanup(stream.dispose()))
          }
        }
      } catch {
        case _: Throwable => ()
      }
    }

  private def drainWitCapabilityHandles(nodes: Iterable[WitSchemaValueNode]): Unit =
    nodes.foreach {
      case WitSchemaValueNode.QuotaTokenHandle(handle) => handle.take()
      case WitSchemaValueNode.StreamValue(handle)      =>
        handle.take().foreach(stream => AgentStreamOwnership.cleanup(stream.dispose()))
      case WitSchemaValueNode.PermissionCardHandle(handle) => handle.take()
      case _                                               => ()
    }

  /** Read an optional index `val` (absent => `None`). */
  private def optIntVal(o: js.Object): Option[Int] =
    o.asInstanceOf[js.Dynamic].selectDynamic("val").asInstanceOf[js.UndefOr[Int]].toOption

  private def bytesToJs(bytes: Vector[Byte]): Uint8Array = {
    val arr = new Uint8Array(bytes.length)
    var i   = 0
    while (i < bytes.length) {
      arr(i) = (bytes(i) & 0xff).toShort
      i += 1
    }
    arr
  }

  private def bytesFromJs(arr: Uint8Array): Vector[Byte] = {
    val b = Vector.newBuilder[Byte]
    var i = 0
    while (i < arr.length) {
      b += arr(i).toByte
      i += 1
    }
    b.result()
  }

  // ===========================================================================
  // Embedded common records
  // ===========================================================================

  private def datetimeToJs(d: Datetime): JsDatetime   = JsDatetime(js.BigInt(d.seconds.toString), d.nanoseconds)
  private def datetimeFromJs(j: JsDatetime): Datetime = Datetime(BigInt(j.seconds.toString).toLong, j.nanoseconds)

  // ===========================================================================
  // Metadata
  // ===========================================================================

  private def roleToJs(r: Role): JsRole =
    r match {
      case Role.Multimodal         => JsRole.multimodal
      case Role.UnstructuredText   => JsRole.unstructuredText
      case Role.UnstructuredBinary => JsRole.unstructuredBinary
      case Role.StandardMultimodal => JsRole.standardMultimodal
      case Role.TaskUpdate         => JsRole.taskUpdate
      case Role.Other(name)        => JsRole.other(name)
    }

  private def roleFromJs(j: JsRole): Role =
    j.tag match {
      case "multimodal"          => Role.Multimodal
      case "unstructured-text"   => Role.UnstructuredText
      case "unstructured-binary" => Role.UnstructuredBinary
      case "standard-multimodal" => Role.StandardMultimodal
      case "task-update"         => Role.TaskUpdate
      case "other"               => Role.Other(valOf(j).asInstanceOf[String])
      case other                 => Role.Other(other)
    }

  private def mdToJs(m: MetadataEnvelope): JsMetadataEnvelope =
    JsMetadataEnvelope(
      m.doc.orUndefined,
      m.aliases.toJSArray,
      m.examples.toJSArray,
      m.deprecated.orUndefined,
      m.role.map(roleToJs).orUndefined
    )

  private def mdFromJs(j: JsMetadataEnvelope): MetadataEnvelope =
    MetadataEnvelope(
      j.doc.toOption,
      j.aliases.toList,
      j.examples.toList,
      j.deprecated.toOption,
      j.role.toOption.map(roleFromJs)
    )

  // ===========================================================================
  // Specs
  // ===========================================================================

  private def numericBoundToJs(b: NumericBound): JsNumericBound =
    b match {
      case NumericBound.Signed(v)    => JsNumericBound.signed(js.BigInt(v.toString))
      case NumericBound.Unsigned(v)  => JsNumericBound.unsigned(js.BigInt(U64.fromRawBits(v).toString))
      case NumericBound.FloatBits(v) => JsNumericBound.floatBits(js.BigInt(U64.fromRawBits(v).toString))
    }

  private def numericBoundFromJs(j: JsNumericBound): NumericBound =
    j.tag match {
      case "signed"     => NumericBound.Signed(BigInt(valOf(j).asInstanceOf[js.BigInt].toString).toLong)
      case "unsigned"   => NumericBound.Unsigned(U64.toRawBits(BigInt(valOf(j).asInstanceOf[js.BigInt].toString)))
      case "float-bits" => NumericBound.FloatBits(U64.toRawBits(BigInt(valOf(j).asInstanceOf[js.BigInt].toString)))
      case other        => throw new IllegalArgumentException(s"Unknown numeric-bound tag: $other")
    }

  private def numericRToJs(r: NumericRestrictions): JsNumericRestrictions =
    JsNumericRestrictions(
      r.min.map(numericBoundToJs).orUndefined,
      r.max.map(numericBoundToJs).orUndefined,
      r.unit.orUndefined
    )

  private def numericRFromJs(j: JsNumericRestrictions): NumericRestrictions =
    NumericRestrictions(j.min.toOption.map(numericBoundFromJs), j.max.toOption.map(numericBoundFromJs), j.unit.toOption)

  private def optNumericVal(o: js.Object): Option[NumericRestrictions] =
    o.asInstanceOf[js.Dynamic]
      .selectDynamic("val")
      .asInstanceOf[js.UndefOr[JsNumericRestrictions]]
      .toOption
      .map(numericRFromJs)

  private def textRToJs(t: TextRestrictions): JsTextRestrictions =
    JsTextRestrictions(
      t.languages.map(_.toJSArray).orUndefined,
      t.minLength.orUndefined,
      t.maxLength.orUndefined,
      t.regex.orUndefined
    )

  private def textRFromJs(j: JsTextRestrictions): TextRestrictions =
    TextRestrictions(j.languages.toOption.map(_.toList), j.minLength.toOption, j.maxLength.toOption, j.regex.toOption)

  private def binRToJs(b: BinaryRestrictions): JsBinaryRestrictions =
    JsBinaryRestrictions(b.mimeTypes.map(_.toJSArray).orUndefined, b.minBytes.orUndefined, b.maxBytes.orUndefined)

  private def binRFromJs(j: JsBinaryRestrictions): BinaryRestrictions =
    BinaryRestrictions(j.mimeTypes.toOption.map(_.toList), j.minBytes.toOption, j.maxBytes.toOption)

  private def pathDirToStr(d: PathDirection): String =
    d match {
      case PathDirection.Input  => "input"
      case PathDirection.Output => "output"
      case PathDirection.InOut  => "in-out"
    }

  private def pathDirFromStr(s: String): PathDirection =
    s match {
      case "input"  => PathDirection.Input
      case "output" => PathDirection.Output
      case "in-out" => PathDirection.InOut
      case other    => throw new IllegalArgumentException(s"Unknown path direction: $other")
    }

  private def pathKindToStr(k: PathKind): String =
    k match {
      case PathKind.File      => "file"
      case PathKind.Directory => "directory"
      case PathKind.Any       => "any"
    }

  private def pathKindFromStr(s: String): PathKind =
    s match {
      case "file"      => PathKind.File
      case "directory" => PathKind.Directory
      case "any"       => PathKind.Any
      case other       => throw new IllegalArgumentException(s"Unknown path kind: $other")
    }

  private def pathToJs(p: PathSpec): JsPathSpec =
    JsPathSpec(
      pathDirToStr(p.direction),
      pathKindToStr(p.kind),
      p.allowedMimeTypes.map(_.toJSArray).orUndefined,
      p.allowedExtensions.map(_.toJSArray).orUndefined
    )

  private def pathFromJs(j: JsPathSpec): PathSpec =
    PathSpec(
      pathDirFromStr(j.direction),
      pathKindFromStr(j.kind),
      j.allowedMimeTypes.toOption.map(_.toList),
      j.allowedExtensions.toOption.map(_.toList)
    )

  private def urlRToJs(u: UrlRestrictions): JsUrlRestrictions =
    JsUrlRestrictions(u.allowedSchemes.map(_.toJSArray).orUndefined, u.allowedHosts.map(_.toJSArray).orUndefined)

  private def urlRFromJs(j: JsUrlRestrictions): UrlRestrictions =
    UrlRestrictions(j.allowedSchemes.toOption.map(_.toList), j.allowedHosts.toOption.map(_.toList))

  private def quantityValueToJs(q: QuantityValue): JsQuantityValue =
    JsQuantityValue(js.BigInt(q.mantissa.toString), q.scale, q.unit)

  private def quantityValueFromJs(j: JsQuantityValue): QuantityValue =
    QuantityValue(BigInt(j.mantissa.toString).toLong, j.scale, j.unit)

  private def quantToJs(q: QuantitySpec): JsQuantitySpec =
    JsQuantitySpec(
      q.baseUnit,
      q.allowedSuffixes.toJSArray,
      q.min.map(quantityValueToJs).orUndefined,
      q.max.map(quantityValueToJs).orUndefined
    )

  private def quantFromJs(j: JsQuantitySpec): QuantitySpec =
    QuantitySpec(
      j.baseUnit,
      j.allowedSuffixes.toList,
      j.min.toOption.map(quantityValueFromJs),
      j.max.toOption.map(quantityValueFromJs)
    )

  private def fieldDiscToJs(f: FieldDiscriminator): JsFieldDiscriminator =
    JsFieldDiscriminator(f.fieldName, f.literal.orUndefined)

  private def fieldDiscFromJs(j: JsFieldDiscriminator): FieldDiscriminator =
    FieldDiscriminator(j.fieldName, j.literal.toOption)

  private def discToJs(d: DiscriminatorRule): JsDiscriminatorRule =
    d match {
      case DiscriminatorRule.Prefix(v)      => JsDiscriminatorRule.prefix(v)
      case DiscriminatorRule.Suffix(v)      => JsDiscriminatorRule.suffix(v)
      case DiscriminatorRule.Contains(v)    => JsDiscriminatorRule.contains(v)
      case DiscriminatorRule.Regex(v)       => JsDiscriminatorRule.regex(v)
      case DiscriminatorRule.FieldEquals(f) => JsDiscriminatorRule.fieldEquals(fieldDiscToJs(f))
      case DiscriminatorRule.FieldAbsent(v) => JsDiscriminatorRule.fieldAbsent(v)
    }

  private def discFromJs(j: JsDiscriminatorRule): DiscriminatorRule =
    j.tag match {
      case "prefix"       => DiscriminatorRule.Prefix(valOf(j).asInstanceOf[String])
      case "suffix"       => DiscriminatorRule.Suffix(valOf(j).asInstanceOf[String])
      case "contains"     => DiscriminatorRule.Contains(valOf(j).asInstanceOf[String])
      case "regex"        => DiscriminatorRule.Regex(valOf(j).asInstanceOf[String])
      case "field-equals" => DiscriminatorRule.FieldEquals(fieldDiscFromJs(valOf(j).asInstanceOf[JsFieldDiscriminator]))
      case "field-absent" => DiscriminatorRule.FieldAbsent(valOf(j).asInstanceOf[String])
      case other          => throw new IllegalArgumentException(s"Unknown discriminator tag: $other")
    }

  private def secretSpecToJs(s: WitSecretSpec): JsSecretSpec   = JsSecretSpec(s.inner, s.category.orUndefined)
  private def secretSpecFromJs(j: JsSecretSpec): WitSecretSpec = WitSecretSpec(j.inner, j.category.toOption)

  private def quotaSpecToJs(s: QuotaTokenSpec): JsQuotaTokenSpec   = JsQuotaTokenSpec(s.resourceName.orUndefined)
  private def quotaSpecFromJs(j: JsQuotaTokenSpec): QuotaTokenSpec = QuotaTokenSpec(j.resourceName.toOption)

  private def permissionCardSpecToJs(s: PermissionCardSpec): JsPermissionCardSpec =
    JsPermissionCardSpec(s.polymorphic)
  private def permissionCardSpecFromJs(j: JsPermissionCardSpec): PermissionCardSpec =
    PermissionCardSpec(j.polymorphic)

  // ===========================================================================
  // Schema graph: defs / fields / cases / type body / node
  // ===========================================================================

  private def defToJs(d: WitSchemaTypeDef): JsSchemaTypeDef   = JsSchemaTypeDef(d.id, d.name.orUndefined, d.body)
  private def defFromJs(j: JsSchemaTypeDef): WitSchemaTypeDef = WitSchemaTypeDef(j.id, j.name.toOption, j.body)

  private def namedFieldToJs(f: WitNamedFieldType): JsNamedFieldType =
    JsNamedFieldType(f.name, f.body, mdToJs(f.metadata))

  private def namedFieldFromJs(j: JsNamedFieldType): WitNamedFieldType =
    WitNamedFieldType(j.name, j.body, mdFromJs(j.metadata))

  private def variantCaseToJs(c: WitVariantCaseType): JsVariantCaseType =
    JsVariantCaseType(c.name, c.payload.orUndefined, mdToJs(c.metadata))

  private def variantCaseFromJs(j: JsVariantCaseType): WitVariantCaseType =
    WitVariantCaseType(j.name, j.payload.toOption, mdFromJs(j.metadata))

  private def resultSpecToJs(s: WitResultSpec): JsResultSpec   = JsResultSpec(s.ok.orUndefined, s.err.orUndefined)
  private def resultSpecFromJs(j: JsResultSpec): WitResultSpec = WitResultSpec(j.ok.toOption, j.err.toOption)

  private def unionBranchToJs(b: WitUnionBranch): JsUnionBranch =
    JsUnionBranch(b.tag, b.body, discToJs(b.discriminator), mdToJs(b.metadata))

  private def unionBranchFromJs(j: JsUnionBranch): WitUnionBranch =
    WitUnionBranch(j.tag, j.body, discFromJs(j.discriminator), mdFromJs(j.metadata))

  private def unionSpecToJs(s: WitUnionSpec): JsUnionSpec   = JsUnionSpec(s.branches.map(unionBranchToJs).toJSArray)
  private def unionSpecFromJs(j: JsUnionSpec): WitUnionSpec =
    WitUnionSpec(j.branches.toList.toVector.map(unionBranchFromJs))

  private def typeNodeToJs(n: WitSchemaTypeNode): JsSchemaTypeNode =
    JsSchemaTypeNode(typeBodyToJs(n.body), mdToJs(n.metadata))

  private def typeNodeFromJs(j: JsSchemaTypeNode): WitSchemaTypeNode =
    WitSchemaTypeNode(typeBodyFromJs(j.body), mdFromJs(j.metadata))

  private def typeBodyToJs(b: WitSchemaTypeBody): JsSchemaTypeBody = {
    import WitSchemaTypeBody._
    b match {
      case RefType(i)            => JsSchemaTypeBody.refType(i)
      case BoolType              => JsSchemaTypeBody.boolType
      case S8Type(r)             => JsSchemaTypeBody.s8Type(r.map(numericRToJs).orUndefined)
      case S16Type(r)            => JsSchemaTypeBody.s16Type(r.map(numericRToJs).orUndefined)
      case S32Type(r)            => JsSchemaTypeBody.s32Type(r.map(numericRToJs).orUndefined)
      case S64Type(r)            => JsSchemaTypeBody.s64Type(r.map(numericRToJs).orUndefined)
      case U8Type(r)             => JsSchemaTypeBody.u8Type(r.map(numericRToJs).orUndefined)
      case U16Type(r)            => JsSchemaTypeBody.u16Type(r.map(numericRToJs).orUndefined)
      case U32Type(r)            => JsSchemaTypeBody.u32Type(r.map(numericRToJs).orUndefined)
      case U64Type(r)            => JsSchemaTypeBody.u64Type(r.map(numericRToJs).orUndefined)
      case F32Type(r)            => JsSchemaTypeBody.f32Type(r.map(numericRToJs).orUndefined)
      case F64Type(r)            => JsSchemaTypeBody.f64Type(r.map(numericRToJs).orUndefined)
      case CharType              => JsSchemaTypeBody.charType
      case StringType            => JsSchemaTypeBody.stringType
      case RecordType(fs)        => JsSchemaTypeBody.recordType(fs.map(namedFieldToJs).toJSArray)
      case VariantType(cs)       => JsSchemaTypeBody.variantType(cs.map(variantCaseToJs).toJSArray)
      case EnumType(cs)          => JsSchemaTypeBody.enumType(cs.toJSArray)
      case FlagsType(ns)         => JsSchemaTypeBody.flagsType(ns.toJSArray)
      case TupleType(es)         => JsSchemaTypeBody.tupleType(es.toJSArray)
      case ListType(e)           => JsSchemaTypeBody.listType(e)
      case FixedListType(s)      => JsSchemaTypeBody.fixedListType(JsFixedListSpec(s.element, s.length))
      case MapType(s)            => JsSchemaTypeBody.mapType(JsMapSpec(s.key, s.value))
      case OptionType(e)         => JsSchemaTypeBody.optionType(e)
      case ResultType(s)         => JsSchemaTypeBody.resultType(resultSpecToJs(s))
      case TextType(r)           => JsSchemaTypeBody.textType(textRToJs(r))
      case BinaryType(r)         => JsSchemaTypeBody.binaryType(binRToJs(r))
      case PathType(s)           => JsSchemaTypeBody.pathType(pathToJs(s))
      case UrlType(r)            => JsSchemaTypeBody.urlType(urlRToJs(r))
      case UuidType              => JsSchemaTypeBody.uuidType
      case JsonType              => JsSchemaTypeBody.jsonType
      case DatetimeType          => JsSchemaTypeBody.datetimeType
      case DurationType          => JsSchemaTypeBody.durationType
      case QuantityType(s)       => JsSchemaTypeBody.quantityType(quantToJs(s))
      case UnionType(s)          => JsSchemaTypeBody.unionType(unionSpecToJs(s))
      case SecretType(s)         => JsSchemaTypeBody.secretType(secretSpecToJs(s))
      case QuotaTokenType(s)     => JsSchemaTypeBody.quotaTokenType(quotaSpecToJs(s))
      case PermissionCardType(s) => JsSchemaTypeBody.permissionCardType(permissionCardSpecToJs(s))
      case FutureType(e)         => JsSchemaTypeBody.futureType(e.orUndefined)
      case StreamType(e)         => JsSchemaTypeBody.streamType(e.orUndefined)
    }
  }

  private def typeBodyFromJs(j: JsSchemaTypeBody): WitSchemaTypeBody = {
    import WitSchemaTypeBody._
    j.tag match {
      case "ref-type"    => RefType(valOf(j).asInstanceOf[Int])
      case "bool-type"   => BoolType
      case "s8-type"     => S8Type(optNumericVal(j))
      case "s16-type"    => S16Type(optNumericVal(j))
      case "s32-type"    => S32Type(optNumericVal(j))
      case "s64-type"    => S64Type(optNumericVal(j))
      case "u8-type"     => U8Type(optNumericVal(j))
      case "u16-type"    => U16Type(optNumericVal(j))
      case "u32-type"    => U32Type(optNumericVal(j))
      case "u64-type"    => U64Type(optNumericVal(j))
      case "f32-type"    => F32Type(optNumericVal(j))
      case "f64-type"    => F64Type(optNumericVal(j))
      case "char-type"   => CharType
      case "string-type" => StringType
      case "record-type" =>
        RecordType(valOf(j).asInstanceOf[js.Array[JsNamedFieldType]].toList.toVector.map(namedFieldFromJs))
      case "variant-type" =>
        VariantType(valOf(j).asInstanceOf[js.Array[JsVariantCaseType]].toList.toVector.map(variantCaseFromJs))
      case "enum-type"       => EnumType(valOf(j).asInstanceOf[js.Array[String]].toList.toVector)
      case "flags-type"      => FlagsType(valOf(j).asInstanceOf[js.Array[String]].toList.toVector)
      case "tuple-type"      => TupleType(valOf(j).asInstanceOf[js.Array[Int]].toList.toVector)
      case "list-type"       => ListType(valOf(j).asInstanceOf[Int])
      case "fixed-list-type" =>
        val s = valOf(j).asInstanceOf[JsFixedListSpec]
        FixedListType(WitFixedListSpec(s.element, s.length))
      case "map-type" =>
        val s = valOf(j).asInstanceOf[JsMapSpec]
        MapType(WitMapSpec(s.key, s.value))
      case "option-type"          => OptionType(valOf(j).asInstanceOf[Int])
      case "result-type"          => ResultType(resultSpecFromJs(valOf(j).asInstanceOf[JsResultSpec]))
      case "text-type"            => TextType(textRFromJs(valOf(j).asInstanceOf[JsTextRestrictions]))
      case "binary-type"          => BinaryType(binRFromJs(valOf(j).asInstanceOf[JsBinaryRestrictions]))
      case "path-type"            => PathType(pathFromJs(valOf(j).asInstanceOf[JsPathSpec]))
      case "url-type"             => UrlType(urlRFromJs(valOf(j).asInstanceOf[JsUrlRestrictions]))
      case "uuid-type"            => UuidType
      case "json-type"            => JsonType
      case "datetime-type"        => DatetimeType
      case "duration-type"        => DurationType
      case "quantity-type"        => QuantityType(quantFromJs(valOf(j).asInstanceOf[JsQuantitySpec]))
      case "union-type"           => UnionType(unionSpecFromJs(valOf(j).asInstanceOf[JsUnionSpec]))
      case "secret-type"          => SecretType(secretSpecFromJs(valOf(j).asInstanceOf[JsSecretSpec]))
      case "quota-token-type"     => QuotaTokenType(quotaSpecFromJs(valOf(j).asInstanceOf[JsQuotaTokenSpec]))
      case "permission-card-type" =>
        PermissionCardType(permissionCardSpecFromJs(valOf(j).asInstanceOf[JsPermissionCardSpec]))
      case "future-type" => FutureType(optIntVal(j))
      case "stream-type" => StreamType(optIntVal(j))
      case other         => throw new IllegalArgumentException(s"Unknown schema-type-body tag: $other")
    }
  }

  // ===========================================================================
  // Schema value nodes
  // ===========================================================================

  private def resultValuePayloadToJs(p: WitResultValuePayload): JsResultValuePayload =
    p match {
      case WitResultValuePayload.OkValue(o)  => JsResultValuePayload.okValue(o.orUndefined)
      case WitResultValuePayload.ErrValue(o) => JsResultValuePayload.errValue(o.orUndefined)
    }

  private def resultValuePayloadFromJs(j: JsResultValuePayload): WitResultValuePayload =
    j.tag match {
      case "ok-value"  => WitResultValuePayload.OkValue(optIntVal(j))
      case "err-value" => WitResultValuePayload.ErrValue(optIntVal(j))
      case other       => throw new IllegalArgumentException(s"Unknown result-value-payload tag: $other")
    }

  /**
   * Validate an entire `WitSchemaValueTree` before [[valueTreeToJs]] moves any
   * owned `quota-token` handle.
   *
   * `valueNodeToJs` performs the affine `handle.take()` in the same `map` pass
   * that also runs conversions which (here or at the component-model boundary
   * the resulting JS tree crosses next) can still reject a sibling: an invalid
   * `char` code point, a textual leaf with a lone surrogate, an out-of-range
   * `u8`/`u16`/`u32`, or an invalid `datetime`. Without this preflight a
   * sibling failure after a handle was taken would silently destroy the token.
   * Running this borrow-only validation first keeps the move atomic: a tree the
   * boundary would reject is rejected before any handle leaves its cell.
   *
   * The check is a flat pass over every node, mirroring the `map` below (which
   * converts — and so takes — each array slot exactly once, regardless of how
   * the nodes reference each other). It deliberately does not validate child
   * indices: `valueNodeToJs` copies them verbatim without dereferencing, so a
   * dangling index cannot strand a taken handle, and several shape tests rely
   * on isolating a single node. Handles are deduplicated by the identity of the
   * underlying owned resource (peeked without consuming), so two distinct
   * holders wrapping the same raw `quota-token` are rejected too, not only the
   * same holder used twice.
   */
  private def preflightValueTree(v: WitSchemaValueTree, includeStreams: Boolean = true): Boolean = {
    import WitSchemaValueNode._
    val seenRaw       = mutable.Set.empty[Any]
    val seenRawStream = mutable.Set.empty[Any]
    var hasResources  = false

    def checkRange(name: String, value: Long, min: Long, max: Long): Unit =
      if (value < min || value > max)
        throw SchemaEncodeError(s"$name value out of range: $value")
    def checkText(what: String, value: String): Unit = {
      UnicodeText.encodeText(what, value)
      ()
    }

    v.valueNodes.foreach {
      case U8Value(value)   => checkRange("u8", value.toLong, 0L, 255L)
      case U16Value(value)  => checkRange("u16", value.toLong, 0L, 65535L)
      case U32Value(value)  => checkRange("u32", value, 0L, 4294967295L)
      case CharValue(value) =>
        // A WIT `char` is a Unicode scalar value; reject anything outside
        // `[0, 0x10FFFF]` or a lone surrogate, both of which the boundary
        // rejects (and which `Character.toChars` would otherwise mishandle).
        if (!UnicodeText.isScalarValue(value))
          throw SchemaEncodeError(s"char value is not a Unicode scalar value: $value")
      case StringValue(value) => checkText("string", value)
      case TextValue(payload) =>
        checkText("text", payload.text)
        payload.language.foreach(checkText("text language", _))
      case BinaryValue(payload)     => payload.mimeType.foreach(checkText("binary MIME type", _))
      case PathValue(value)         => checkText("path", value)
      case UrlValue(value)          => checkText("url", value)
      case QuantityValueNode(value) => checkText("quantity unit", value.unit)
      case UnionValue(payload)      => checkText("union tag", payload.tag)
      case DatetimeValue(dt)        =>
        if (dt.nanoseconds < 0 || dt.nanoseconds >= 1000000000)
          throw SchemaEncodeError(
            s"invalid datetime value: nanoseconds must be in [0, 1_000_000_000), got ${dt.nanoseconds}"
          )
      case SecretValue(h) =>
        hasResources = true
        if (!h.canTransfer)
          throw SchemaEncodeError("secret handle is borrowed or already transferred")
        val raw = h
          .withHandle(identity)
          .getOrElse(
            throw SchemaEncodeError("secret handle was already transferred; an owned secret can only be sent once")
          )
        if (!seenRaw.add(raw))
          throw SchemaEncodeError("the same secret handle appeared more than once in one value tree")
      case QuotaTokenHandle(h) =>
        hasResources = true
        // Peek the underlying owned resource without consuming it so two distinct
        // holders wrapping the same raw handle are also rejected.
        if (!h.canTransfer)
          throw SchemaEncodeError("quota-token handle is borrowed or already transferred")
        val raw = h
          .withHandle(identity)
          .getOrElse(
            throw SchemaEncodeError(
              "quota-token handle was already transferred; an owned quota-token can only be sent once"
            )
          )
        if (!seenRaw.add(raw))
          throw SchemaEncodeError("the same quota-token handle appeared more than once in one value tree")
      case StreamValue(h) if includeStreams =>
        hasResources = true
        val ownershipKey = h.ownershipKey
          .getOrElse(throw SchemaEncodeError("schema value stream was already transferred"))
        if (!seenRawStream.add(ownershipKey))
          throw SchemaEncodeError("the same schema value stream appeared more than once in one value tree")
      case PermissionCardHandle(h) =>
        hasResources = true
        val raw = h
          .withHandle(identity)
          .getOrElse(
            throw SchemaEncodeError(
              "permission-card handle was already transferred; an owned permission-card can only be sent once"
            )
          )
        if (!seenRaw.add(raw))
          throw SchemaEncodeError("the same permission-card handle appeared more than once in one value tree")
      case _ => ()
    }
    hasResources
  }

  private def valueNodeToJs(n: WitSchemaValueNode): JsSchemaValueNode = {
    import WitSchemaValueNode._
    n match {
      case BoolValue(v)       => JsSchemaValueNode.boolValue(v)
      case S8Value(v)         => JsSchemaValueNode.s8Value(v.toInt)
      case S16Value(v)        => JsSchemaValueNode.s16Value(v.toInt)
      case S32Value(v)        => JsSchemaValueNode.s32Value(v)
      case S64Value(v)        => JsSchemaValueNode.s64Value(js.BigInt(v.toString))
      case U8Value(v)         => JsSchemaValueNode.u8Value(v)
      case U16Value(v)        => JsSchemaValueNode.u16Value(v)
      case U32Value(v)        => JsSchemaValueNode.u32Value(v.toDouble)
      case U64Value(v)        => JsSchemaValueNode.u64Value(js.BigInt(U64.fromRawBits(v).toString))
      case F32Value(v)        => JsSchemaValueNode.f32Value(v)
      case F64Value(v)        => JsSchemaValueNode.f64Value(v)
      case CharValue(v)       => JsSchemaValueNode.charValue(new String(Character.toChars(v)))
      case StringValue(v)     => JsSchemaValueNode.stringValue(v)
      case RecordValue(fs)    => JsSchemaValueNode.recordValue(fs.toJSArray)
      case VariantValue(p)    => JsSchemaValueNode.variantValue(JsVariantValuePayload(p.caseIndex, p.payload.orUndefined))
      case EnumValue(ci)      => JsSchemaValueNode.enumValue(ci)
      case FlagsValue(fs)     => JsSchemaValueNode.flagsValue(fs.toJSArray)
      case TupleValue(es)     => JsSchemaValueNode.tupleValue(es.toJSArray)
      case ListValue(es)      => JsSchemaValueNode.listValue(es.toJSArray)
      case FixedListValue(es) => JsSchemaValueNode.fixedListValue(es.toJSArray)
      case MapValue(es)       => JsSchemaValueNode.mapValue(es.map(e => JsMapEntry(e.key, e.value)).toJSArray)
      case OptionValue(o)     => JsSchemaValueNode.optionValue(o.orUndefined)
      case ResultValue(p)     => JsSchemaValueNode.resultValue(resultValuePayloadToJs(p))
      case TextValue(p)       => JsSchemaValueNode.textValue(JsTextValuePayload(p.text, p.language.orUndefined))
      case BinaryValue(p)     =>
        JsSchemaValueNode.binaryValue(JsBinaryValuePayload(bytesToJs(p.bytes), p.mimeType.orUndefined))
      case PathValue(v)     => JsSchemaValueNode.pathValue(v)
      case UrlValue(v)      => JsSchemaValueNode.urlValue(v)
      case UuidValue(v)     => JsSchemaValueNode.uuidValue(JsUuid.fromUuid(v))
      case JsonValue(v)     => JsSchemaValueNode.jsonValue(v)
      case DatetimeValue(v) => JsSchemaValueNode.datetimeValue(datetimeToJs(v))
      case DurationValue(p) =>
        JsSchemaValueNode.durationValue(JsDurationValuePayload(js.BigInt(p.nanoseconds.toString)))
      case QuantityValueNode(v) => JsSchemaValueNode.quantityValueNode(quantityValueToJs(v))
      case UnionValue(p)        => JsSchemaValueNode.unionValue(JsUnionValuePayload(p.tag, p.body))
      case SecretValue(h)       =>
        h.take() match {
          case Some(raw) => JsSchemaValueNode.secretValue(raw.asInstanceOf[js.Any])
          case None      =>
            throw new IllegalStateException(
              "secret handle was already transferred; an owned secret can only be sent once"
            )
        }
      case QuotaTokenHandle(h) =>
        // Move the owned `quota-token` resource out of the opaque handle exactly
        // once. `schemaValueToWit` preflights that every handle is present and
        // unique, so this take always succeeds for a well-formed tree.
        h.take() match {
          case Some(raw) => JsSchemaValueNode.quotaTokenHandle(raw.asInstanceOf[js.Any])
          case None      =>
            throw new IllegalStateException(
              "quota-token handle was already transferred; an owned quota-token can only be sent once"
            )
        }
      case StreamValue(_) =>
        throw SchemaEncodeError("schema value streams require asynchronous encoding")
      case PermissionCardHandle(h) =>
        h.take() match {
          case Some(raw) => JsSchemaValueNode.permissionCardHandle(raw.asInstanceOf[js.Any])
          case None      =>
            throw new IllegalStateException(
              "permission-card handle was already transferred; an owned permission-card can only be sent once"
            )
        }
    }
  }

  private def valueStreamNodeToJsAsync(
    handle: GuestSchemaValueStreamHandle,
    transferred: mutable.ListBuffer[PreparedStream]
  ): Future[JsSchemaValueNode] =
    handle.take() match {
      case Some(stream: GuestSchemaValueStream.Wrapped) =>
        transferred += new PreparedStream(stream)
        Future.successful(JsSchemaValueNode.streamValue(stream.raw.asInstanceOf[js.Any]))
      case Some(stream: GuestSchemaValueStream.Native[?]) =>
        val signal   = InvocationCancellation.current
        val prepared = new PreparedStream(stream)
        transferred += prepared
        val lifecycle = new NativeSchemaValueIteratorLifecycle(stream)
        val outcome   = Promise[js.UndefOr[JsStreamOutcome]]()
        val iterator  = new js.Object {
          private var completed             = false
          private def doneResult: js.Object =
            js.Dynamic.literal("done" -> true).asInstanceOf[js.Object]

          def next(): js.Promise[js.Object] =
            if (completed) FutureInterop.toPromise(Future.successful(doneResult))
            else
              InvocationCancellation.run(signal) {
                val ownership = stream.activeOwnership
                lifecycle.begin() match {
                  case Left(error) => FutureInterop.toPromise(Future.failed(error))
                  case Right(_)    =>
                    val pulling = AgentStreamOwnership.capture(ownership)(stream.pull()).flatMap {
                      case None =>
                        lifecycle.close().map { _ =>
                          completed = true
                          outcome.trySuccess(
                            js.Dynamic.literal("tag" -> "ok", "val" -> js.undefined).asInstanceOf[JsStreamOutcome]
                          )
                          doneResult
                        }
                      case Some(value) =>
                        AgentStreamOwnership
                          .capture(ownership) {
                            prepareValueTreeToJsAsync(value)
                          }
                          .flatMap(lifecycle.accept)
                          .map(tree => js.Dynamic.literal("done" -> false, "value" -> tree).asInstanceOf[js.Object])
                    }

                    FutureInterop.toPromise(
                      pulling.transformWith {
                        case success @ Success(_) => Future.fromTry(success)
                        case Failure(error)       =>
                          completed = true
                          val failure = error match {
                            case StreamError.Failed(value) => value
                            case other                     =>
                              TypedSchemaValue(
                                SchemaGraph(scala.collection.immutable.ListMap.empty, t.string),
                                SchemaValue.StringValue(Option(other.getMessage).getOrElse(other.toString))
                              )
                          }
                          AgentStreamOwnership.cleanup(lifecycle.close()).flatMap { _ =>
                            typedToJsAsync(SchemaWire.typedSchemaValueToWit(failure)).map { value =>
                              outcome.trySuccess(
                                js.Dynamic
                                  .literal(
                                    "tag" -> "err",
                                    "val" -> js.Dynamic.literal("tag" -> "failed", "val" -> value)
                                  )
                                  .asInstanceOf[JsStreamOutcome]
                              )
                              doneResult
                            }
                          }
                      }
                    )
                }
              }

          @scala.scalajs.js.annotation.JSName("return")
          def close(): js.Promise[js.Object] = InvocationCancellation.run(signal) {
            completed = true
            outcome.trySuccess(js.undefined)
            FutureInterop.toPromise(lifecycle.close().map(_ => doneResult))
          }
        }
        val iterable = new js.Object {
          @scala.scalajs.js.annotation.JSName(js.Symbol.asyncIterator)
          def asyncIterator(): js.Object = iterator
        }
        FutureInterop
          .fromPromise(
            JsSchemaValueStreamWrap
              .wrap(iterable.asInstanceOf[JsSchemaValueIterable], FutureInterop.toPromise(outcome.future))
          )
          .map { raw =>
            prepared.setWrappedRaw(raw)
            JsSchemaValueNode.streamValue(raw)
          }
      case None => Future.failed(SchemaEncodeError("schema value stream was already transferred"))
    }

  private def rollbackStreams[A](streams: Iterable[PreparedStream], error: Throwable): Future[A] =
    Future
      .sequence(streams.toList.reverse.map(_.rollback()))
      .flatMap(_ => Future.failed(error))

  private final class PreparedValueTree(val value: JsSchemaValueTree, streams: List[PreparedStream]) {
    private var settled = false

    def commit(): JsSchemaValueTree = {
      if (!settled) {
        streams.foreach(_.commit())
        settled = true
      }
      value
    }

    def rollback(): Future[Unit] =
      if (settled) Future.successful(())
      else {
        settled = true
        Future.sequence(streams.reverse.map(_.rollback())).map(_ => ())
      }
  }

  private final class NativeSchemaValueIteratorLifecycle(endpoint: GuestSchemaValueStream.Native[?]) {
    private var closed: Option[Future[Unit]] = None
    private var active                       = false

    def begin(): Either[Throwable, Unit] =
      if (closed.isDefined) Left(new IllegalStateException("schema value stream iterator was closed"))
      else if (active) Left(new IllegalStateException("schema value stream iterator already has an active pull"))
      else {
        active = true
        Right(())
      }

    def accept(prepared: PreparedValueTree): Future[JsSchemaValueTree] =
      if (closed.isDefined)
        prepared
          .rollback()
          .flatMap(_ => Future.failed(new IllegalStateException("schema value stream iterator was closed")))
      else {
        active = false
        Future.successful(prepared.commit())
      }

    def close(): Future[Unit] =
      closed.getOrElse {
        active = false
        val result =
          try endpoint.dispose()
          catch {
            case error: Throwable => Future.failed(error)
          }
        closed = Some(result)
        result
      }
  }

  private final class PreparedStream(endpoint: GuestSchemaValueStream) {
    private var wrappedRaw: Option[JsSchemaValueStream] = None
    private lazy val rollbackResult: Future[Unit]       = {
      val releaseRaw = wrappedRaw match {
        case Some(raw) =>
          AgentStreamOwnership.cleanup(FutureInterop.fromPromise(JsSchemaValueStreamUnwrap.unwrap(raw)).map(_ => ()))
        case None => Future.successful(())
      }
      releaseRaw.flatMap(_ => AgentStreamOwnership.cleanup(endpoint.dispose()))
    }

    def setWrappedRaw(raw: JsSchemaValueStream): Unit =
      wrappedRaw = Some(raw)

    def commit(): Unit = endpoint.commitTransfer()

    def rollback(): Future[Unit] = rollbackResult
  }

  private def wrappedStreamHandle(raw: JsSchemaValueStream): GuestSchemaValueStreamHandle = {
    object End
    lazy val endpoint: GuestSchemaValueStream.Wrapped = GuestSchemaValueStream.Wrapped(
      raw,
      () =>
        FutureInterop.fromPromise(JsSchemaValueStreamUnwrap.unwrap(raw)).map { pair =>
          val lifecycle = new JsSchemaValueIteratorLifecycle(pair._1.iterator())
          val stream    = Stream
            .unfoldAsync(()) { _ =>
              val next = FutureInterop.fromPromise(lifecycle.iterator.next()).flatMap { result =>
                if (!result.done) Future.successful(result)
                else
                  FutureInterop.fromPromise(pair._2).map { outcome =>
                    if (outcome.tag == "err") {
                      val failure = valOf(outcome)
                      throw failure.selectDynamic("tag").asInstanceOf[String] match {
                        case "failed" =>
                          StreamError.Failed(
                            SchemaWire.typedSchemaValueFromWit(
                              typedFromJs(failure.selectDynamic("val").asInstanceOf[JsTypedSchemaValue])
                            )
                          )
                        case "trapped"            => StreamError.Trapped(failure.selectDynamic("val").asInstanceOf[String])
                        case "cancelled"          => StreamError.Cancelled
                        case "abandoned"          => StreamError.Abandoned
                        case "interrupted"        => StreamError.Interrupted(failure.selectDynamic("val").asInstanceOf[String])
                        case "resource-exhausted" =>
                          StreamError.ResourceExhausted(failure.selectDynamic("val").asInstanceOf[String])
                        case other => SchemaDecodeError(s"invalid stream outcome: $other")
                      }
                    }
                    result
                  }
              }
              next.foreach { result =>
                if (!result.done && !lifecycle.acceptItem()) drainJsCapabilityHandles(result.value.valueNodes)
              }
              Async
                .fromFuture(next)
                .map { result =>
                  if (result.done) {
                    lifecycle.complete()
                    None
                  } else if (lifecycle.acceptItem())
                    Some(result.value -> ())
                  else throw new IllegalStateException("schema value stream iterator was closed")
                }
            }(using JvmType.Infer.boxed[JsSchemaValueTree])
          val reader = stream.startAsync.toFuture
          AgentStream.fromPull(
            () =>
              reader
                .flatMap(_.read[Any](End).toFuture)
                .flatMap { value =>
                  if (value.asInstanceOf[AnyRef] eq End) Future.successful(None)
                  else {
                    val inherited = endpoint.activeOwnership
                    val itemOwner = new AgentStreamOwnership
                    Try(
                      AgentStreamOwnership.capture(itemOwner) {
                        valueTreeFromJs(value.asInstanceOf[JsSchemaValueTree])
                      }
                    ) match {
                      case Failure(error) =>
                        AgentStreamOwnership.cleanup(itemOwner.close()).flatMap(_ => Future.failed(error))
                      case Success(decoded) if lifecycle.acceptItem() =>
                        inherited.fold(itemOwner.handoff())(itemOwner.transferTo)
                        Future.successful(Some(decoded))
                      case Success(_) =>
                        itemOwner
                          .close()
                          .flatMap(_ =>
                            Future.failed(new IllegalStateException("schema value stream iterator was closed"))
                          )
                    }
                  }
                },
            () =>
              lifecycle
                .close()
                .flatMap(_ => reader.flatMap(_.close().toFuture))
                .flatMap(_ => endpoint.closeTransferredOwnership())
          )
        }
    )
    GuestSchemaValueStreamHandle.endpoint(endpoint)
  }

  private final class JsSchemaValueIteratorLifecycle(val iterator: JsSchemaValueIterator) {
    private var finalization: Option[Future[Unit]] = None

    def acceptItem(): Boolean = finalization.isEmpty

    def complete(): Unit =
      if (finalization.isEmpty) finalization = Some(Future.successful(()))

    def close(): Future[Unit] =
      finalization.getOrElse {
        val done = Promise[Unit]()
        finalization = Some(done.future)
        val result =
          try {
            val raw      = iterator.asInstanceOf[js.Dynamic]
            val returnFn = raw.selectDynamic("return")
            if (js.typeOf(returnFn) == "function")
              FutureInterop
                .fromPromise(
                  returnFn
                    .applyDynamic("call")(raw)
                    .asInstanceOf[js.Promise[js.Any]]
                )
                .map(_ => ())
                .recover { case _ => () }
            else Future.successful(())
          } catch {
            case _: Throwable => Future.successful(())
          }
        result.onComplete(done.tryComplete)
        done.future
      }
  }

  private def valueNodeFromJs(j: JsSchemaValueNode): WitSchemaValueNode = {
    import WitSchemaValueNode._
    j.tag match {
      case "bool-value"    => BoolValue(valOf(j).asInstanceOf[Boolean])
      case "s8-value"      => S8Value(valOf(j).asInstanceOf[Int].toByte)
      case "s16-value"     => S16Value(valOf(j).asInstanceOf[Int].toShort)
      case "s32-value"     => S32Value(valOf(j).asInstanceOf[Int])
      case "s64-value"     => S64Value(BigInt(valOf(j).asInstanceOf[js.BigInt].toString).toLong)
      case "u8-value"      => U8Value(valOf(j).asInstanceOf[Int])
      case "u16-value"     => U16Value(valOf(j).asInstanceOf[Int])
      case "u32-value"     => U32Value(valOf(j).asInstanceOf[Double].toLong)
      case "u64-value"     => U64Value(U64.toRawBits(BigInt(valOf(j).asInstanceOf[js.BigInt].toString)))
      case "f32-value"     => F32Value(valOf(j).asInstanceOf[Float])
      case "f64-value"     => F64Value(valOf(j).asInstanceOf[Double])
      case "char-value"    => CharValue(valOf(j).asInstanceOf[String].codePointAt(0))
      case "string-value"  => StringValue(valOf(j).asInstanceOf[String])
      case "record-value"  => RecordValue(valOf(j).asInstanceOf[js.Array[Int]].toList.toVector)
      case "variant-value" =>
        val p = valOf(j).asInstanceOf[JsVariantValuePayload]
        VariantValue(WitVariantValuePayload(p.caseIndex, p.payload.toOption))
      case "enum-value"       => EnumValue(valOf(j).asInstanceOf[Int])
      case "flags-value"      => FlagsValue(valOf(j).asInstanceOf[js.Array[Boolean]].toList.toVector)
      case "tuple-value"      => TupleValue(valOf(j).asInstanceOf[js.Array[Int]].toList.toVector)
      case "list-value"       => ListValue(valOf(j).asInstanceOf[js.Array[Int]].toList.toVector)
      case "fixed-list-value" => FixedListValue(valOf(j).asInstanceOf[js.Array[Int]].toList.toVector)
      case "map-value"        =>
        MapValue(
          valOf(j).asInstanceOf[js.Array[JsMapEntry]].toList.toVector.map(e => WitMapEntry(e.key, e.value))
        )
      case "option-value" => OptionValue(optIntVal(j))
      case "result-value" => ResultValue(resultValuePayloadFromJs(valOf(j).asInstanceOf[JsResultValuePayload]))
      case "text-value"   =>
        val p = valOf(j).asInstanceOf[JsTextValuePayload]
        TextValue(WitTextValuePayload(p.text, p.language.toOption))
      case "binary-value" =>
        val p = valOf(j).asInstanceOf[JsBinaryValuePayload]
        BinaryValue(WitBinaryValuePayload(bytesFromJs(p.bytes), p.mimeType.toOption))
      case "path-value"     => PathValue(valOf(j).asInstanceOf[String])
      case "url-value"      => UrlValue(valOf(j).asInstanceOf[String])
      case "uuid-value"     => UuidValue(JsUuid.toUuid(valOf(j).asInstanceOf[JsUuid]))
      case "json-value"     => JsonValue(valOf(j).asInstanceOf[String])
      case "datetime-value" => DatetimeValue(datetimeFromJs(valOf(j).asInstanceOf[JsDatetime]))
      case "duration-value" =>
        val p = valOf(j).asInstanceOf[JsDurationValuePayload]
        DurationValue(WitDurationValuePayload(BigInt(p.nanoseconds.toString).toLong))
      case "quantity-value-node" => QuantityValueNode(quantityValueFromJs(valOf(j).asInstanceOf[JsQuantityValue]))
      case "union-value"         =>
        val p = valOf(j).asInstanceOf[JsUnionValuePayload]
        UnionValue(WitUnionValuePayload(p.tag, p.body))
      case "secret-value" =>
        SecretValue(GuestSecretHandle.fromRaw(valOf(j)))
      case "quota-token-handle" =>
        // Wrap the owned `quota-token` resource in a fresh take-once handle.
        QuotaTokenHandle(GuestQuotaTokenHandle.fromRaw(takeOwnedVal(j, "quota-token")))
      case "stream-value" =>
        val raw = takeOwnedVal(j, "schema value stream").asInstanceOf[JsSchemaValueStream]
        StreamValue(wrappedStreamHandle(raw))
      case "permission-card-handle" =>
        PermissionCardHandle(GuestPermissionCardHandle.fromRaw(takeOwnedVal(j, "permission-card")))
      case other => throw new IllegalArgumentException(s"Unknown schema-value-node tag: $other")
    }
  }
}
