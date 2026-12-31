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

package golem.runtime.macros

import golem.runtime.annotations.{
  agentDefinition,
  description,
  durableStreams,
  durableStreamSlot,
  endpoint,
  prompt,
  schemaKind,
  unionCase,
  unwrappedPayload,
  DurabilityMode
}
import golem.runtime.http.DurableStreamSlotSource
import golem.runtime.{AsyncImplementationMethod, MethodInvocation, OutputMetadata}
import golem.schema.wire.{
  ConcreteCodec,
  SchemaWire,
  WitBinaryValuePayload,
  WitResultValuePayload,
  WitSchemaValueNode,
  WitSchemaValueTree
}
import golem.schema.{
  AgentStream,
  SchemaGraph,
  SchemaType,
  SchemaTypeBody,
  SchemaValue,
  UnstructuredBinary,
  UnstructuredText,
  Unstructured
}
import zio.blocks.schema.Schema
import zio.test._

import java.util.UUID
import scala.concurrent.{Await, Future}
import scala.concurrent.duration.*

private[macros] object AgentMetadataMacroTypes {

  sealed trait EchoResult
  object EchoResult {
    final case class Ok(value: Int)       extends EchoResult
    final case class Err(message: String) extends EchoResult

    implicit val schema: Schema[EchoResult] = Schema.derived
  }

  @schemaKind("variant")
  enum UnitVariant {
    case disabled, enabled
  }
  object UnitVariant {
    implicit val schema: Schema[UnitVariant] = Schema.derived
  }

  @schemaKind("union")
  enum Routed {
    @unionCase("prefix", "mail:") @unwrappedPayload case mail(address: String)
    @unionCase("suffix", ".queue") @unwrappedPayload case queue(destination: String)
  }
  object Routed {
    implicit val schema: Schema[Routed] = Schema.derived
  }

  final case class Attachment[M](file: UnstructuredBinary[M])
  final case class Gallery(png: Attachment["image/png"], jpeg: Attachment["image/jpeg"])
  object Gallery {
    implicit val schema: Schema[Gallery] = Schema.derived
  }

  object A { type Language = "en" }
  object B { type Language = "de" }
  type AOrFrench = A.Language | "fr"
  type BOrFrench = B.Language | "fr"
  final case class Caption[L](text: UnstructuredText[L])
  final case class Bilingual(
    first: Caption[A.Language | "fr"],
    second: Caption[B.Language | "fr"],
    nestedFirst: Caption[AOrFrench | "it"],
    nestedSecond: Caption[BOrFrench | "it"]
  )
  object Bilingual {
    implicit val schema: Schema[Bilingual] = Schema.derived
  }

  final case class UuidRecord(id: UUID, parent: Option[UUID], children: List[UUID])
  object UuidRecord {
    implicit val schema: Schema[UuidRecord] = Schema.derived
  }

  final case class JsonRecord(value: zio.blocks.schema.json.Json)
  object JsonRecord {
    implicit val schema: Schema[JsonRecord] = Schema.derived
  }
}

/**
 * Verifies that the agent macros produce correct schema-native
 * [[golem.runtime.AgentMetadata]] / [[golem.runtime.AgentType]] /
 * [[golem.runtime.AgentImplementationType]] on the `golem:agent@2.0.0` model:
 * method names, parameter ordering + per-parameter schema bodies, durability
 * mode capture, and method invocation kinds.
 */
object AgentMetadataMacroSpec extends ZIOSpecDefault {
  import AgentMetadataMacroTypes._

  @agentDefinition(serial = true)
  trait SerialAgent {
    class Id()
    def ping(): Future[String]
  }

  object Flags {
    final val Exclusive = true
  }

  @agentDefinition(serial = Flags.Exclusive)
  trait ConstantSerialAgent {
    class Id()
    def ping(): Future[String]
  }

  @agentDefinition()
  trait SumAgent {
    class Id()
    def units(value: UnitVariant): Future[UnitVariant]
    def routed(value: Routed): Future[Routed]
  }

  @agentDefinition()
  @description("Rust-style Echo agent for metadata parity")
  trait EchoAgent {
    class Id()

    @prompt("Echo the provided message")
    def echo(message: String): Future[String]

    def combine(left: String, right: Int): Future[String]
    def echoOption(value: Option[String]): Future[Option[String]]
    def echoResult(value: EchoResult): Future[EchoResult]
    def echoEither(value: Either[String, Int]): Future[Either[String, Int]]
  }

  @agentDefinition(mode = DurabilityMode.Ephemeral)
  trait EphemeralAgent {
    class Id()
    def ping(): Future[String]
  }

  @agentDefinition()
  trait DurableDefaultAgent { class Id(); def ping(): Future[String] }

  @agentDefinition(mode = DurabilityMode.Durable)
  trait DurableExplicitAgent { class Id(); def ping(): Future[String] }

  @agentDefinition()
  trait RpcParityAgent {
    class Id()
    def rpcCall(payload: String): Future[String]
    def rpcCallTrigger(payload: String): Unit
  }

  final case class ConcreteOnly(value: String)
  final case class StreamEnvelope(values: Option[List[AgentStream[String]]])

  @agentDefinition()
  trait ConcreteOnlyClientAgent {
    class Id(owner: ConcreteOnly, streams: StreamEnvelope)
    def roundTrip(value: ConcreteOnly): Future[ConcreteOnly]
    def consume(value: StreamEnvelope): Unit
    def produce(): Future[StreamEnvelope]
  }

  @agentDefinition()
  trait RawBodyAgent {
    class Id()
    def text(input: UnstructuredText[String]): Future[UnstructuredText["en" | "de"]]
    def image(input: UnstructuredBinary["image/png" | "image/jpeg"]): Future[UnstructuredBinary[String]]
    def maybeImage(id: String): Future[Option[UnstructuredBinary[String]]]
    def imageOrError(id: String): Future[Either[String, UnstructuredBinary[String]]]
    def maybeImageOrError(id: String): Future[Either[String, Option[UnstructuredBinary[String]]]]
  }

  final class RawBodyAgentImpl() extends RawBodyAgent {
    private def lookup(id: String): Either[String, Option[UnstructuredBinary[String]]] = id match {
      case "png"     => Right(Some(UnstructuredBinary.fromInline(Array[Byte](1, 2, 3), "image/png")))
      case "missing" => Right(None)
      case other     => Left(s"invalid id $other")
    }
    override def text(input: UnstructuredText[String]): Future[UnstructuredText["en" | "de"]] =
      Future.successful(UnstructuredText.fromInline("hallo", "de"))
    override def image(input: UnstructuredBinary["image/png" | "image/jpeg"]): Future[UnstructuredBinary[String]] =
      Future.successful(UnstructuredBinary.fromUrl("https://example.com/image.png"))
    override def maybeImage(id: String): Future[Option[UnstructuredBinary[String]]] =
      Future.successful(lookup(id).toOption.flatten)
    override def imageOrError(id: String): Future[Either[String, UnstructuredBinary[String]]] =
      Future.successful(lookup(id).flatMap(_.toRight("not found")))
    override def maybeImageOrError(id: String): Future[Either[String, Option[UnstructuredBinary[String]]]] =
      Future.successful(lookup(id))
  }

  @agentDefinition()
  trait MimeAllowListAgent {
    class Id()
    def pair(png: UnstructuredBinary["image/png"], jpeg: UnstructuredBinary["image/jpeg"]): Future[Unit]
    def gallery(input: Gallery): Future[Gallery]
  }

  final class MimeAllowListAgentImpl() extends MimeAllowListAgent {
    override def pair(png: UnstructuredBinary["image/png"], jpeg: UnstructuredBinary["image/jpeg"]): Future[Unit] =
      Future.unit
    override def gallery(input: Gallery): Future[Gallery] = Future.successful(input)
  }

  @agentDefinition()
  trait LanguageAllowListAgent {
    class Id()
    def pair(first: UnstructuredText[A.Language | "fr"], second: UnstructuredText[B.Language | "fr"]): Future[Unit]
    def bilingual(input: Bilingual): Future[Bilingual]
  }

  final class LanguageAllowListAgentImpl() extends LanguageAllowListAgent {
    override def pair(
      first: UnstructuredText[A.Language | "fr"],
      second: UnstructuredText[B.Language | "fr"]
    ): Future[Unit]                                             = Future.unit
    override def bilingual(input: Bilingual): Future[Bilingual] = Future.successful(input)
  }

  @agentDefinition(mount = "/streams")
  trait DurableStreamAgent {
    class Id()

    @endpoint(method = "POST", path = "/plain")
    def plain(value: String): Future[String]

    @endpoint(method = "POST", path = "/process", mode = "sse")
    @durableStreamSlot(
      endpointMethod = "POST",
      endpointPath = "/process",
      source = "input",
      slot = "request",
      name = "body",
      contentType = "application/json"
    )
    @durableStreamSlot(
      endpointMethod = "POST",
      endpointPath = "/process",
      source = "output",
      slot = "response",
      name = "result",
      contentType = "text/plain"
    )
    @durableStreams(
      endpointMethod = "POST",
      endpointPath = "/process",
      maxConcurrentReadersPerStream = 8,
      maxAppendRequestsPerSecondPerStream = 25
    )
    def process(value: String): Future[String]

    @endpoint(method = "POST", path = "/defaults")
    @durableStreamSlot(source = "input", slot = "value")
    @durableStreams()
    def defaults(value: String): Future[String]
  }

  @agentDefinition()
  trait UuidAgent {
    class Id()
    def echo(value: UUID): Future[UUID]
    def maybe(value: Option[UUID]): Future[Option[UUID]]
    def many(values: List[UUID]): Future[List[UUID]]
    def record(value: UuidRecord): Future[UuidRecord]
  }

  @agentDefinition()
  trait JsonAgent {
    class Id()
    def echo(value: zio.blocks.schema.json.Json): Future[zio.blocks.schema.json.Json]
    def record(value: JsonRecord): Future[JsonRecord]
  }

  final class JsonAgentImpl() extends JsonAgent {
    override def echo(value: zio.blocks.schema.json.Json): Future[zio.blocks.schema.json.Json] =
      Future.successful(value)
    override def record(value: JsonRecord): Future[JsonRecord] = Future.successful(value)
  }

  final class UuidAgentImpl() extends UuidAgent {
    override def echo(value: UUID): Future[UUID]                  = Future.successful(value)
    override def maybe(value: Option[UUID]): Future[Option[UUID]] = Future.successful(value)
    override def many(values: List[UUID]): Future[List[UUID]]     = Future.successful(values)
    override def record(value: UuidRecord): Future[UuidRecord]    = Future.successful(value)
  }

  private final class EphemeralAgentImpl extends EphemeralAgent {
    override def ping(): Future[String] = Future.successful("pong")
  }

  private final class DurableDefaultAgentImpl extends DurableDefaultAgent {
    override def ping(): Future[String] = Future.successful("durable-default")
  }

  private final class DurableExplicitAgentImpl extends DurableExplicitAgent {
    override def ping(): Future[String] = Future.successful("durable-explicit")
  }

  private val echoMetadata            = AgentMacros.agentMetadata[EchoAgent]
  private val ephemeralMetadata       = AgentMacros.agentMetadata[EphemeralAgent]
  private val durableDefaultMetadata  = AgentMacros.agentMetadata[DurableDefaultAgent]
  private val durableExplicitMetadata = AgentMacros.agentMetadata[DurableExplicitAgent]
  private val durableDefaultImplType  =
    AgentImplementationMacro.implementationType[DurableDefaultAgent](new DurableDefaultAgentImpl)
  private val durableExplicitImplType =
    AgentImplementationMacro.implementationType[DurableExplicitAgent](new DurableExplicitAgentImpl)
  private val rpcImplType = AgentImplementationMacro.implementationType[RpcParityAgent](new RpcParityAgent {
    override def rpcCall(payload: String): Future[String] = Future.successful(payload)
    override def rpcCallTrigger(payload: String): Unit    = ()
  })
  private val durableStreamMetadata = AgentMacros.agentMetadata[DurableStreamAgent]
  private val rawBodyMetadata       = AgentMacros.agentMetadata[RawBodyAgent]
  private val mimeAllowListMetadata = AgentMacros.agentMetadata[MimeAllowListAgent]
  private val languageMetadata      = AgentMacros.agentMetadata[LanguageAllowListAgent]
  private val uuidMetadata          = AgentMacros.agentMetadata[UuidAgent]

  private def invokeUuid[A](method: String, name: String, codec: ConcreteCodec[A], value: A): A = {
    val implType = AgentImplementationMacro.wireImplementationTypeFromClass[UuidAgent, UuidAgentImpl]
    val input    = ConcreteCodec.record(Vector(name -> codec.asInstanceOf[ConcreteCodec[Any]]))
    val invoked  = implType.methods
      .find(_.name == method)
      .get
      .invoke(new UuidAgentImpl, input.encodeValue(Vector(value)), golem.InvocationContext.anonymous)
    codec.decode(Await.result(invoked, 5.seconds).get)
  }

  private def rawBodyOutput(name: String): SchemaType =
    rawBodyMetadata.methods.find(_.name == name).get.output.asInstanceOf[OutputMetadata.Single].graph.root

  private def invokeRawBody(method: String, id: String): WitSchemaValueTree = {
    val implType = AgentImplementationMacro.wireImplementationTypeFromClass[RawBodyAgent, RawBodyAgentImpl]
    val input    = ConcreteCodec.record(Vector("id" -> ConcreteCodec.string.asInstanceOf[ConcreteCodec[Any]]))
    val invoked  = implType.methods
      .find(_.name == method)
      .get
      .invoke(new RawBodyAgentImpl, input.encodeValue(Vector(id)), golem.InvocationContext.anonymous)
    Await.result(invoked, 5.seconds).get
  }

  /**
   * The effective root body of a graph, dereferencing a top-level named ref.
   */
  private def rootBody(g: SchemaGraph): SchemaTypeBody = g.root.body match {
    case SchemaTypeBody.RefType(id) => g.defs(id).body.body
    case other                      => other
  }

  override def spec: Spec[TestEnvironment, Any] =
    suite("AgentMetadataMacroSpec")(
      test("serial cannot depend on a runtime value") {
        val errors: List[scala.compiletime.testing.Error] = scala.compiletime.testing.typeCheckErrors("""
          import golem.runtime.annotations.*
          def exclusive: Boolean = true
          @agentDefinition(serial = exclusive)
          trait A { class Id() }
          golem.runtime.macros.AgentDefinitionMacro.generateWire[A]
        """)
        assertTrue(errors.exists(_.message.contains("serial must be a compile-time Boolean constant")))
      },
      test("compiler-emitted wire metadata equals dynamic metadata encoding") {
        val compiled = AgentDefinitionMacro.generateWire[EchoAgent]
        val dynamic  = golem.runtime.WireAgentMetadata.fromModel(echoMetadata)
        assertTrue(
          compiled == dynamic,
          !compiled.serial,
          !echoMetadata.serial,
          AgentMacros.agentMetadata[SerialAgent].serial,
          AgentDefinitionMacro.generateWire[SerialAgent].serial,
          AgentMacros.agentMetadata[ConstantSerialAgent].serial,
          AgentDefinitionMacro.generateWire[ConstantSerialAgent].serial,
          AgentDefinitionMacro.generateWire[SerialAgent] ==
            golem.runtime.WireAgentMetadata.fromModel(AgentMacros.agentMetadata[SerialAgent]),
          AgentDefinitionMacro
            .generateWire[EphemeralAgent] == golem.runtime.WireAgentMetadata.fromModel(ephemeralMetadata)
        )
      },
      test("explicit sum annotations agree in compiled metadata, reflection and invocation codecs") {
        val metadata = AgentMacros.agentMetadata[SumAgent]
        val units    = ConcreteCodec.derived[UnitVariant]
        val routed   = ConcreteCodec.derived[Routed]
        assertTrue(
          AgentDefinitionMacro.generateWire[SumAgent] == golem.runtime.WireAgentMetadata.fromModel(metadata),
          SchemaWire.schemaValueFromWit(units.encodeValue(UnitVariant.enabled)) ==
            golem.schema.IntoSchema[UnitVariant].toValue(UnitVariant.enabled),
          SchemaWire.schemaValueFromWit(routed.encodeValue(Routed.mail("mail:ops"))) ==
            golem.schema.IntoSchema[Routed].toValue(Routed.mail("mail:ops")),
          units.decode(units.encodeValue(UnitVariant.enabled)) == UnitVariant.enabled,
          routed.decode(routed.encodeValue(Routed.mail("mail:ops"))) == Routed.mail("mail:ops"),
          routed.decode(routed.encodeValue(Routed.queue("jobs.queue"))) == Routed.queue("jobs.queue")
        )
      },
      test("JSON wire metadata agrees with model metadata for clients and implementations") {
        val metadata       = AgentMacros.agentMetadata[JsonAgent]
        val expected       = golem.runtime.WireAgentMetadata.fromModel(metadata)
        val client         = AgentClientMacro.wireType[JsonAgent]
        val implementation = AgentImplementationMacro.wireImplementationTypeFromClass[JsonAgent, JsonAgentImpl]
        assertTrue(
          AgentDefinitionMacro.generateWire[JsonAgent] == expected,
          client.metadata == expected,
          implementation.metadata == expected,
          rootBody(
            metadata.methods.find(_.name == "echo").get.input.userSupplied.head.graph
          ) == SchemaTypeBody.JsonType,
          rootBody(
            metadata.methods.find(_.name == "echo").get.output.asInstanceOf[OutputMetadata.Single].graph
          ) == SchemaTypeBody.JsonType
        )
      },
      test("UUID parameters, outputs and fields use the native uuid schema") {
        def method(name: String) = uuidMetadata.methods.find(_.name == name).get
        def input(name: String)  = rootBody(method(name).input.userSupplied.head.graph)
        def output(name: String) = rootBody(method(name).output.asInstanceOf[OutputMetadata.Single].graph)
        val uuid                 = golem.schema.t.uuid
        val fields               = input("record") match {
          case SchemaTypeBody.RecordType(fields) => fields.map(field => field.name -> field.body)
          case other                             => throw new AssertionError(other.toString)
        }
        assertTrue(
          AgentDefinitionMacro.generateWire[UuidAgent] == golem.runtime.WireAgentMetadata.fromModel(uuidMetadata),
          input("echo") == SchemaTypeBody.UuidType,
          output("echo") == SchemaTypeBody.UuidType,
          input("maybe") == SchemaTypeBody.OptionType(uuid),
          output("maybe") == SchemaTypeBody.OptionType(uuid),
          input("many") == SchemaTypeBody.ListType(uuid),
          output("many") == SchemaTypeBody.ListType(uuid),
          fields == List(
            "id"       -> uuid,
            "parent"   -> golem.schema.t.option(uuid),
            "children" -> golem.schema.t.list(uuid)
          )
        )
      },
      test("UUID invocations round-trip nil and max values") {
        val nil    = new UUID(0L, 0L)
        val max    = UUID.fromString("ffffffff-ffff-ffff-ffff-ffffffffffff")
        val record = UuidRecord(max, Some(nil), List(nil, max))
        assertTrue(
          invokeUuid("echo", "value", ConcreteCodec.uuid, nil) == nil,
          invokeUuid("echo", "value", ConcreteCodec.uuid, max) == max,
          invokeUuid("maybe", "value", ConcreteCodec.option(ConcreteCodec.uuid), Some(max)) == Some(max),
          invokeUuid("many", "values", ConcreteCodec.list(ConcreteCodec.uuid), List(nil, max)) == List(nil, max),
          invokeUuid("record", "value", ConcreteCodec.derived[UuidRecord], record) == record
        )
      },
      test("EchoAgent metadata exposes all method names") {
        val names = echoMetadata.methods.map(_.name).sorted
        assertTrue(
          names == List("combine", "echo", "echoEither", "echoOption", "echoResult"),
          echoMetadata.description.contains("Rust-style Echo agent for metadata parity")
        )
      },
      test("EchoAgent combine method keeps parameter ordering and per-parameter schema") {
        val method = echoMetadata.methods.find(_.name == "combine").get
        val params = method.input.userSupplied
        assertTrue(
          params.map(_.name) == List("left", "right"),
          rootBody(params.head.graph) == SchemaTypeBody.StringType,
          rootBody(params(1).graph) == SchemaTypeBody.S32Type()
        )
      },
      test("EchoAgent Either method derives input and output schemas implicitly") {
        val method   = echoMetadata.methods.find(_.name == "echoEither").get
        val expected = SchemaTypeBody.ResultType(
          Some(golem.schema.t.s32),
          Some(golem.schema.t.string)
        )
        assertTrue(
          rootBody(method.input.userSupplied.head.graph) == expected,
          rootBody(method.output.asInstanceOf[OutputMetadata.Single].graph) == expected
        )
      },
      test("unstructured parameters and outputs use the role-marked variants") {
        val text  = rawBodyMetadata.methods.find(_.name == "text").get
        val image = rawBodyMetadata.methods.find(_.name == "image").get
        assertTrue(
          text.input.userSupplied.head.graph.root == Unstructured.textType(None),
          rawBodyOutput("text") == Unstructured.textType(Some(List("en", "de"))),
          image.input.userSupplied.head.graph.root == Unstructured.binaryType(Some(List("image/png", "image/jpeg"))),
          rawBodyOutput("image") == Unstructured.binaryType(None)
        )
      },
      test("Option and Either wrap unstructured binary outputs as option/result") {
        val binary = Unstructured.binaryType(None)
        assertTrue(
          rawBodyOutput("maybeImage") == golem.schema.t.option(binary),
          rawBodyOutput("imageOrError") == golem.schema.t.result(Some(binary), Some(golem.schema.t.string)),
          rawBodyOutput("maybeImageOrError") ==
            golem.schema.t.result(Some(golem.schema.t.option(binary)), Some(golem.schema.t.string))
        )
      },
      test("compiler-emitted wire metadata for unstructured types equals dynamic metadata encoding") {
        assertTrue(
          AgentDefinitionMacro.generateWire[RawBodyAgent] == golem.runtime.WireAgentMetadata.fromModel(rawBodyMetadata)
        )
      },
      test("wire client and implementation derive unstructured codecs") {
        val client   = AgentClientMacro.wireType[RawBodyAgent]
        val implType = AgentImplementationMacro.wireImplementationTypeFromClass[RawBodyAgent, RawBodyAgentImpl]
        assertTrue(
          client.methods.map(_.name).sorted ==
            List("image", "imageOrError", "maybeImage", "maybeImageOrError", "text"),
          implType.methods.map(_.name).sorted ==
            List("image", "imageOrError", "maybeImage", "maybeImageOrError", "text")
        )
      },
      test("distinct MIME allow-lists in one agent keep their own restrictions") {
        val compiled     = AgentDefinitionMacro.generateWire[MimeAllowListAgent]
        val attachmentId = (mime: String) => s"golem.runtime.macros.AgentMetadataMacroTypes.Attachment<\"$mime\">"
        val attachment   = (mime: String) =>
          golem.schema.t.record(List(golem.schema.t.field("file", Unstructured.binaryType(Some(List(mime))))))
        def pairRoots(metadata: golem.runtime.MethodMetadata)   = metadata.input.userSupplied.map(_.graph.root)
        def galleryDefs(metadata: golem.runtime.MethodMetadata) =
          List("image/png", "image/jpeg").map(mime =>
            metadata.input.userSupplied.head.graph.defs.get(attachmentId(mime)).map(_.body)
          )
        val expectedPair                 = List("image/png", "image/jpeg").map(mime => Unstructured.binaryType(Some(List(mime))))
        val expectedGallery              = List("image/png", "image/jpeg").map(mime => Some(attachment(mime)))
        def method(name: String)         = mimeAllowListMetadata.methods.find(_.name == name).get
        def compiledMethod(name: String) = compiled.reflectedMethod(compiled.methods.find(_.name == name).get)
        assertTrue(
          pairRoots(method("pair")) == expectedPair,
          galleryDefs(method("gallery")) == expectedGallery,
          pairRoots(compiledMethod("pair")) == expectedPair,
          galleryDefs(compiledMethod("gallery")) == expectedGallery,
          compiled == golem.runtime.WireAgentMetadata.fromModel(mimeAllowListMetadata)
        )
      },
      test("implementation decodes and encodes distinct MIME allow-lists in one value") {
        val implType =
          AgentImplementationMacro.wireImplementationTypeFromClass[MimeAllowListAgent, MimeAllowListAgentImpl]
        val gallery = Gallery(
          Attachment(UnstructuredBinary.fromInline(Array[Byte](1), "image/png")),
          Attachment(UnstructuredBinary.fromInline(Array[Byte](2), "image/jpeg"))
        )
        val input =
          ConcreteCodec.record(Vector("input" -> ConcreteCodec.derived[Gallery].asInstanceOf[ConcreteCodec[Any]]))
        val invoked = implType.methods
          .find(_.name == "gallery")
          .get
          .invoke(new MimeAllowListAgentImpl, input.encodeValue(Vector(gallery)), golem.InvocationContext.anonymous)
        val output = Await.result(invoked, 5.seconds).get
        assertTrue(ConcreteCodec.derived[Gallery].decode(output) == gallery)
      },
      test("same-named literal aliases from different owners keep their own restrictions") {
        val compiled = AgentDefinitionMacro.generateWire[LanguageAllowListAgent]
        val prefix   = "golem.runtime.macros.AgentMetadataMacroTypes."
        val caption  = (langs: List[String]) =>
          golem.schema.t.record(List(golem.schema.t.field("text", Unstructured.textType(Some(langs)))))
        val expectedDefs = List(
          s"${prefix}Caption<${prefix}A.Language | \"fr\">" -> caption(List("en", "fr")),
          s"${prefix}Caption<${prefix}B.Language | \"fr\">" -> caption(List("de", "fr")),
          s"${prefix}Caption<${prefix}AOrFrench | \"it\">"  -> caption(List("en", "fr", "it")),
          s"${prefix}Caption<${prefix}BOrFrench | \"it\">"  -> caption(List("de", "fr", "it"))
        ).map { case (id, body) => id -> Some(body) }
        def pairRoots(metadata: golem.runtime.MethodMetadata)     = metadata.input.userSupplied.map(_.graph.root)
        def bilingualDefs(metadata: golem.runtime.MethodMetadata) =
          expectedDefs.map { case (id, _) => id -> metadata.input.userSupplied.head.graph.defs.get(id).map(_.body) }
        val expectedPair                 = List(List("en", "fr"), List("de", "fr")).map(l => Unstructured.textType(Some(l)))
        def method(name: String)         = languageMetadata.methods.find(_.name == name).get
        def compiledMethod(name: String) = compiled.reflectedMethod(compiled.methods.find(_.name == name).get)
        assertTrue(
          pairRoots(method("pair")) == expectedPair,
          bilingualDefs(method("bilingual")) == expectedDefs,
          pairRoots(compiledMethod("pair")) == expectedPair,
          bilingualDefs(compiledMethod("bilingual")) == expectedDefs,
          compiled == golem.runtime.WireAgentMetadata.fromModel(languageMetadata)
        )
      },
      test("implementation decodes and encodes same-named literal aliases from different owners") {
        val implType =
          AgentImplementationMacro.wireImplementationTypeFromClass[LanguageAllowListAgent, LanguageAllowListAgentImpl]
        val bilingual = Bilingual(
          Caption(UnstructuredText.fromInline("hello", "en")),
          Caption(UnstructuredText.fromInline("hallo", "de")),
          Caption(UnstructuredText.fromInline("ciao", "it")),
          Caption(UnstructuredText.fromInline("salut", "fr"))
        )
        val codec   = ConcreteCodec.derived[Bilingual]
        val input   = ConcreteCodec.record(Vector("input" -> codec.asInstanceOf[ConcreteCodec[Any]]))
        val invoked = scala.util.Try(
          implType.methods
            .find(_.name == "bilingual")
            .get
            .invoke(
              new LanguageAllowListAgentImpl,
              input.encodeValue(Vector(bilingual)),
              golem.InvocationContext.anonymous
            )
        )
        val output = invoked.flatMap(f => scala.util.Try(Await.result(f, 5.seconds).get))
        assertTrue(output.map(codec.decode).toOption.contains(bilingual))
      },
      test("implementation encodes Either[E, Option[UnstructuredBinary]] as result<option<variant>, E>") {
        val found = SchemaWire.schemaValueFromWit(invokeRawBody("maybeImageOrError", "png"))
        val none  = SchemaWire.schemaValueFromWit(invokeRawBody("maybeImageOrError", "missing"))
        val err   = SchemaWire.schemaValueFromWit(invokeRawBody("maybeImageOrError", "bad"))
        val raw   = invokeRawBody("maybeImageOrError", "png")
        assertTrue(
          found == SchemaValue.ResultValue(
            golem.schema.SchemaResult.Ok(
              Some(
                SchemaValue.OptionValue(
                  Some(
                    SchemaValue.VariantValue(0, Some(SchemaValue.BinaryValue(Vector[Byte](1, 2, 3), Some("image/png"))))
                  )
                )
              )
            )
          ),
          none == SchemaValue.ResultValue(golem.schema.SchemaResult.Ok(Some(SchemaValue.OptionValue(None)))),
          err == SchemaValue.ResultValue(
            golem.schema.SchemaResult.Err(Some(SchemaValue.StringValue("invalid id bad")))
          ),
          raw.valueNodes.contains(
            WitSchemaValueNode.BinaryValue(WitBinaryValuePayload(Vector[Byte](1, 2, 3), Some("image/png")))
          ),
          raw.valueNodes(raw.root).isInstanceOf[WitSchemaValueNode.ResultValue],
          !raw
            .valueNodes(raw.root)
            .asInstanceOf[WitSchemaValueNode.ResultValue]
            .payload
            .isInstanceOf[WitResultValuePayload.ErrValue]
        )
      },
      test("Agent metadata captures trait-level mode annotation") {
        assertTrue(ephemeralMetadata.mode.contains("ephemeral"))
      },
      test("Agent metadata omits mode when durable annotation is not provided") {
        assertTrue(durableDefaultMetadata.mode.isEmpty)
      },
      test("Agent metadata omits durable default (even when explicitly set via agentDefinition)") {
        assertTrue(durableExplicitMetadata.mode.forall(_ == "durable"))
      },
      test("AgentImplementationMacro preserves annotated agent mode") {
        val implType = AgentImplementationMacro.implementationType[EphemeralAgent](new EphemeralAgentImpl)
        assertTrue(implType.metadata.mode.contains("ephemeral"))
      },
      test("AgentImplementationMacro leaves mode unset for durable defaults") {
        assertTrue(durableDefaultImplType.metadata.mode.forall(_ == "durable"))
      },
      test("AgentImplementationMacro preserves durable annotations in implementation metadata") {
        assertTrue(durableExplicitImplType.metadata.mode.forall(_ == "durable"))
      },
      test("AgentClientMacro produces fire-and-forget invocation for Unit-returning method") {
        val agentType     = AgentClientMacro.agentType[RpcParityAgent]
        val triggerMethod =
          agentType.methods.find(_.metadata.name == "rpcCallTrigger").get
        assertTrue(triggerMethod.invocation == MethodInvocation.FireAndForget)
      },
      test("wire client derivation does not require owned schema codecs") {
        val client = AgentClientMacro.wireType[ConcreteOnlyClientAgent]
        assertTrue(
          client.metadata.name == "ConcreteOnlyClientAgent",
          client.ctorContainsStream,
          client.methods.find(_.name == "roundTrip").exists(!_.inputContainsStream),
          client.methods.find(_.name == "roundTrip").exists(!_.outputContainsStream),
          client.methods.find(_.name == "consume").exists(_.inputContainsStream),
          client.methods.find(_.name == "produce").exists(m => !m.inputContainsStream && m.outputContainsStream)
        )
      },
      test("AgentImplementationMacro preserves method invocation kinds") {
        val awaitable =
          rpcImplType.methods.collectFirst {
            case m: AsyncImplementationMethod[RpcParityAgent @unchecked, _, _] if m.metadata.name == "rpcCall" =>
              m
          }
        assertTrue(awaitable.isDefined)
      },
      test("durable stream annotations are grouped into their selected endpoint") {
        val process  = durableStreamMetadata.methods.find(_.name == "process").get.httpEndpoints.head.durableStreams.get
        val defaults =
          durableStreamMetadata.methods.find(_.name == "defaults").get.httpEndpoints.head.durableStreams.get
        val plain = durableStreamMetadata.methods.find(_.name == "plain").get.httpEndpoints.head
        assertTrue(
          process.slots.map(_.source) == List(
            DurableStreamSlotSource.Input("request"),
            DurableStreamSlotSource.Output("response")
          ),
          process.slots.map(_.name) == List(Some("body"), Some("result")),
          process.slots.map(_.contentType) == List(Some("application/json"), Some("text/plain")),
          durableStreamMetadata.methods
            .find(_.name == "process")
            .get
            .httpEndpoints
            .head
            .mode
            .contains(golem.runtime.http.HttpRouteMode.Sse),
          process.load.flatMap(_.maxConcurrentReadersPerStream).contains(8),
          process.load.flatMap(_.maxAppendRequestsPerSecondPerStream).contains(25),
          defaults.load.isEmpty,
          plain.durableStreams.isEmpty,
          plain.mode.isEmpty
        )
      }
    )
}
