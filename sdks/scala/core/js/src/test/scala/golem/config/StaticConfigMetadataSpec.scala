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

import golem.runtime.annotations.agentDefinition
import golem.runtime.macros.{AgentDefinitionMacro, AgentImplementationMacro}
import golem.schema.*
import golem.schema.wire.*
import zio.blocks.schema.{Modifier, Schema}
import zio.ZIO
import zio.test.*
import scala.concurrent.Future

object StaticConfigMetadataSpec extends ZIOSpecDefault {
  final case class Settings(label: String, count: golem.UInt) derives Schema
  final case class Node(display_name: String, next: Option[Node]) derives Schema
  final case class Values(
    @Modifier.config("golem.config.default", "{\"label\":\"code-default\",\"count\":31}") settings: Settings,
    @Modifier.config("golem.config.default", "[null,7,\"retained\"]") slots: (Option[Int], Option[Int], String),
    @Modifier.config(value = "null", key = "golem.config.default") cleared: Option[String],
    omitted: Option[String],
    recursive_tree: Node
  ) derives Schema

  @agentDefinition()
  trait StaticAgent extends AgentConfig[Values] {
    class Id()
    def read(): Future[String]
  }

  final class StaticImpl(config: Config[Values]) extends StaticAgent {
    def read(): Future[String] = Future.successful(config.settings.label)
  }

  final case class FreshValues(label: String) derives Schema
  @agentDefinition() trait FreshAgent extends AgentConfig[FreshValues] {
    class Id()
    def label(): String
  }
  final class FreshImpl(config: Config[FreshValues]) extends FreshAgent {
    def label(): String = config.label
  }

  final case class BadInteger(@Modifier.config("golem.config.default", "\"bad\"") value: BigInt) derives Schema
  final case class BadDecimals(@Modifier.config("golem.config.default", "[\"1.25\",\"bad\"]") values: List[BigDecimal])
      derives Schema
  final case class NativeNumbers(
    @Modifier.config("golem.config.default", "\"123456789012345678901234567890\"") integer: BigInt,
    @Modifier.config("golem.config.default", "[\"1.25\",\"-0.5\"]") decimals: List[BigDecimal]
  ) derives Schema
  @agentDefinition() trait BadIntegerAgent    extends AgentConfig[BadInteger]    { class Id() }
  @agentDefinition() trait BadDecimalsAgent   extends AgentConfig[BadDecimals]   { class Id() }
  @agentDefinition() trait NativeNumbersAgent extends AgentConfig[NativeNumbers] { class Id() }

  final case class Checked(value: String)
  object Checked {
    given mapping: WrapperMapping[Checked, String] with {
      def wrap(value: String): Checked = {
        require(value.startsWith("valid:"), "Expected a valid prefix")
        Checked(value)
      }
      def unwrap(value: Checked): String = value.value
    }
    implicit lazy val schema: Schema[Checked] = Schema[String].transform(mapping.wrap, mapping.unwrap)
  }
  final case class WrappedValues(value: Values)
  object WrappedValues {
    given mapping: WrapperMapping[WrappedValues, Values] with {
      def wrap(value: Values): WrappedValues   = WrappedValues(value)
      def unwrap(value: WrappedValues): Values = value.value
    }
    implicit lazy val schema: Schema[WrappedValues] = Schema[Values].transform(mapping.wrap, mapping.unwrap)
  }
  @agentDefinition() trait WrappedAgent extends AgentConfig[WrappedValues] {
    class Id()
    def checked(): Future[Checked]
  }
  final class WrappedImpl(config: Config[WrappedValues]) extends WrappedAgent {
    def checked(): Future[Checked] = Future.successful(Checked("valid:" + config.value.value.settings.label))
  }
  final case class UnmappedRoot(value: FreshValues)
  object UnmappedRoot {
    implicit lazy val schema: Schema[UnmappedRoot] = Schema[FreshValues].transform(UnmappedRoot(_), _.value)
  }
  final case class UnmappedScalar(value: String)
  object UnmappedScalar {
    implicit lazy val schema: Schema[UnmappedScalar] = Schema[String].transform(UnmappedScalar(_), _.value)
  }
  final case class UnmappedFields(limit: UnmappedScalar, many: List[Option[UnmappedScalar]]) derives Schema
  @agentDefinition() trait UnmappedRootAgent   extends AgentConfig[UnmappedRoot]   { class Id() }
  @agentDefinition() trait UnmappedFieldsAgent extends AgentConfig[UnmappedFields] { class Id() }
  final case class Plain(value: String) derives Schema
  final case class Group(
    key: Secret[String],
    @Modifier.config("golem.config.default", "\"valid:group\"") label: Checked
  ) derives Schema
  final case class WrappedGroup(value: Group)
  object WrappedGroup {
    given mapping: WrapperMapping[WrappedGroup, Group] with {
      def wrap(value: Group): WrappedGroup   = WrappedGroup(value)
      def unwrap(value: WrappedGroup): Group = value.value
    }
    implicit lazy val schema: Schema[WrappedGroup] = Schema[Group].transform(mapping.wrap, mapping.unwrap)
  }
  final case class GroupValues(
    group: WrappedGroup,
    @Modifier.config("golem.config.default", "\"valid:scalar\"") scalar: Checked,
    @Modifier.config("golem.config.default", "[\"valid:list\"]") many: List[Checked],
    plain: Plain
  ) derives Schema
  @agentDefinition() trait GroupAgent                extends AgentConfig[GroupValues] { class Id(); def read(): Future[String] }
  final class GroupImpl(config: Config[GroupValues]) extends GroupAgent               {
    def read(): Future[String] = Future.successful(config.value.group.value.label.value)
  }
  final case class InvalidWrapper(@Modifier.config("golem.config.default", "[\"invalid\"]") many: List[Checked])
      derives Schema
  @agentDefinition() trait InvalidWrapperAgent extends AgentConfig[InvalidWrapper] { class Id() }

  private val model = AgentDefinitionMacro.generate[StaticAgent].config
  private val wire  = AgentDefinitionMacro.generateWire[StaticAgent].reflected.config

  override def spec = suite("StaticConfigMetadataSpec")(
    test("generated fresh constructors load before user access and retain the construction value") {
      val global   = scala.scalajs.js.Dynamic.global.globalThis
      val previous = global.selectDynamic("__golemScalaTestHost")
      var current  = "construction"
      var loaded   = false
      global.updateDynamic("__golemScalaTestHost")(
        scala.scalajs.js.Dynamic.literal(
          "getConfigValue" -> scala.scalajs.js.Any.fromFunction2 { (_: scala.scalajs.js.Any, _: scala.scalajs.js.Any) =>
            loaded = true
            golem.host.SchemaWireInterop.valueTreeToJs(ConcreteCodec.string.encodeValue(current))
          }
        )
      )
      try {
        val implementation = AgentImplementationMacro
          .wireImplementationTypeFromClass[FreshAgent, FreshImpl]
          .asInstanceOf[golem.runtime.WireAgentImplementationType[FreshAgent, Unit]]
        val instance           = implementation.buildInstance((), golem.InvocationContext.anonymous)
        val loadedBeforeAccess = loaded
        current = "changed"
        val first  = instance.label()
        val second = instance.label()
        assertTrue(loadedBeforeAccess, first == "construction", second == "construction")
      } finally global.updateDynamic("__golemScalaTestHost")(previous)
    },
    test("mapped config roots and method wrappers match native schemas") {
      val native     = AgentDefinitionMacro.generate[WrappedAgent]
      val direct     = AgentDefinitionMacro.generateWire[WrappedAgent].reflected
      val sameOutput = (direct.methods.head.output, native.methods.head.output) match {
        case (golem.runtime.OutputMetadata.Single(d), golem.runtime.OutputMetadata.Single(n)) =>
          d.root.body == SchemaTypeBody.StringType && SchemaFingerprintV1.compute(d, Some(d.root)) ==
            SchemaFingerprintV1.compute(n, Some(n.root))
        case _ => false
      }
      assertTrue(
        direct.config.map(_.path) == native.config.map(_.path),
        direct.config.map(_.defaultValue) == native.config.map(_.defaultValue),
        sameOutput
      )
    },
    test("unmapped native transforms fail explicitly instead of changing compiled config shapes") {
      val root   = scala.util.Try(AgentDefinitionMacro.generate[UnmappedRootAgent])
      val fields = scala.util.Try(AgentDefinitionMacro.generate[UnmappedFieldsAgent])
      val direct = AgentDefinitionMacro.generateWire[UnmappedRootAgent].reflected
      val leaves = AgentDefinitionMacro.generateWire[UnmappedFieldsAgent].reflected.config
      val scalar = leaves.head.valueType
      val body   = scalar.root.body match {
        case SchemaTypeBody.RefType(id) => scalar.defs(id).body.body
        case value                      => value
      }
      assertTrue(
        root.failed.toOption.exists(_.getMessage.contains("WrapperMapping")),
        fields.failed.toOption.exists(e => e.getMessage.contains("limit") && e.getMessage.contains("WrapperMapping")),
        direct.config.map(_.path) == List(List("value")),
        body match {
          case SchemaTypeBody.RecordType(fields) =>
            fields.map(f => f.name -> f.body.body) ==
              List("value" -> SchemaTypeBody.StringType)
          case _ => false
        }
      )
    },
    test("compiled config builder decodes whole static captures without consulting defaults") {
      val supplied =
        Values(Settings("creation", golem.UInt(0)), (Some(-4), None, ""), None, Some("set"), Node("head", None))
      val loader = new ConfigFieldLoader {
        def loadLocal[A](path: List[String])(implicit into: IntoSchema[A], from: FromSchema[A]): A =
          throw new AssertionError("Compiled builder must use wire captures")
        def loadSecret[A](path: List[String])(implicit into: IntoSchema[A], from: FromSchema[A]): Secret[A] =
          throw new AssertionError("Static data must not read secrets")
        def loadLocalWire[A](path: List[String], graph: WitSchemaGraph, codec: ConcreteCodec[A]): A = {
          val encoded = path match {
            case List("settings")      => ConcreteCodec.derived[Settings].encodeValue(supplied.settings)
            case List("slots")         => ConcreteCodec.derived[(Option[Int], Option[Int], String)].encodeValue(supplied.slots)
            case List("cleared")       => ConcreteCodec.derived[Option[String]].encodeValue(supplied.cleared)
            case List("omitted")       => ConcreteCodec.derived[Option[String]].encodeValue(supplied.omitted)
            case List("recursiveTree") => ConcreteCodec.derived[Node].encodeValue(supplied.recursive_tree)
            case other                 => throw new AssertionError(other.mkString("."))
          }
          codec.decode(encoded)
        }
        def loadSecretWire[A](
          path: List[String],
          graph: WitSchemaGraph,
          handleGraph: WitSchemaGraph,
          codec: ConcreteCodec[A]
        ): Secret[A] =
          throw new AssertionError("Static data must not read secrets")
      }
      val implementation = AgentImplementationMacro.wireImplementationTypeFromClass[StaticAgent, StaticImpl]
      val wrapped        = AgentImplementationMacro.wireImplementationTypeFromClass[WrappedAgent, WrappedImpl]
      assertTrue(
        implementation.configBuilder.get.asInstanceOf[ConfigBuilder[Values]].build(Nil, loader) == supplied,
        wrapped.configBuilder.get.asInstanceOf[ConfigBuilder[WrappedValues]].build(Nil, loader) == WrappedValues(
          supplied
        )
      )
    },
    test("mapped secret groups and static wrapper defaults match native declarations and construction") {
      val native  = AgentDefinitionMacro.generate[GroupAgent].config
      val direct  = AgentDefinitionMacro.generateWire[GroupAgent].reflected.config
      val reads   = scala.collection.mutable.ListBuffer.empty[List[String]]
      var reveals = 0
      val loader  = new ConfigFieldLoader {
        def loadLocal[A](path: List[String])(implicit into: IntoSchema[A], from: FromSchema[A]): A =
          throw new AssertionError("Compiled builder must use wire captures")
        def loadSecret[A](path: List[String])(implicit into: IntoSchema[A], from: FromSchema[A]): Secret[A] =
          throw new AssertionError("Compiled builder must use wire secrets")
        def loadLocalWire[A](path: List[String], graph: WitSchemaGraph, codec: ConcreteCodec[A]): A = {
          reads += path
          val value = path match {
            case List("group", "label") => ConcreteCodec.string.encodeValue("valid:loaded-group")
            case List("scalar")         => ConcreteCodec.string.encodeValue("valid:loaded-scalar")
            case List("many")           => ConcreteCodec.list(ConcreteCodec.string).encodeValue(List("valid:loaded-list"))
            case List("plain")          => ConcreteCodec.derived[Plain].encodeValue(Plain("record"))
            case other                  => throw new AssertionError(other.mkString("."))
          }
          codec.decode(value)
        }
        def loadSecretWire[A](
          path: List[String],
          graph: WitSchemaGraph,
          handleGraph: WitSchemaGraph,
          codec: ConcreteCodec[A]
        ): Secret[A] = {
          reads += path
          new Secret[A](
            path,
            () => {
              reveals += 1; Future.successful(codec.decode(ConcreteCodec.string.encodeValue(s"secret:$reveals")))
            },
            () => throw new AssertionError("No handle requested"),
            (_, _, _) => throw new AssertionError("No signature check requested")
          )
        }
      }
      val implementation  = AgentImplementationMacro.wireImplementationTypeFromClass[GroupAgent, GroupImpl]
      val built           = implementation.configBuilder.get.asInstanceOf[ConfigBuilder[GroupValues]].build(Nil, loader)
      val revealedOnBuild = reveals
      ZIO.fromFuture { implicit ec =>
        for {
          first  <- built.group.value.key.get
          second <- built.group.value.key.get
        } yield (first, second)
      }.map { case (first, second) =>
        assertTrue(
          direct.map(d => (d.source, d.path, d.defaultValue)) == native.map(d => (d.source, d.path, d.defaultValue)),
          direct.zip(native).forall { (d, n) =>
            SchemaFingerprintV1.compute(d.valueType, Some(d.valueType.root)) ==
              SchemaFingerprintV1.compute(n.valueType, Some(n.valueType.root))
          },
          direct.map(_.path) == List(
            List("group", "key"),
            List("group", "label"),
            List("scalar"),
            List("many"),
            List("plain")
          ),
          reads.toList == direct.map(_.path),
          built.group.value.label == Checked("valid:loaded-group"),
          built.scalar == Checked("valid:loaded-scalar"),
          built.many == List(Checked("valid:loaded-list")),
          built.plain == Plain("record"),
          revealedOnBuild == 0,
          first == "secret:1",
          second == "secret:2"
        )
      }
    },
    test("native and compiled defaults both run nested wrapper validation") {
      val native = scala.util.Try(AgentDefinitionMacro.generate[InvalidWrapperAgent])
      val direct = scala.util.Try(AgentDefinitionMacro.generateWire[InvalidWrapperAgent])
      assertTrue(
        native.failed.get.getMessage.contains("Invalid config default"),
        direct.failed.get.getMessage.contains("Invalid config default")
      )
    },
    test("compiler metadata preserves static shapes and canonical defaults like reflection") {
      assertTrue(
        wire.map(d => d.path -> d.defaultValue) == model.map(d => d.path -> d.defaultValue),
        wire.map(_.defaultValue) == List(
          Some(SchemaValue.RecordValue(List(SchemaValue.StringValue("code-default"), SchemaValue.U32Value(31)))),
          Some(
            SchemaValue.TupleValue(
              List(
                SchemaValue.OptionValue(None),
                SchemaValue.OptionValue(Some(SchemaValue.S32Value(7))),
                SchemaValue.StringValue("retained")
              )
            )
          ),
          Some(SchemaValue.OptionValue(None)),
          None,
          None
        ),
        wire.map(_.path) == List("settings", "slots", "cleared", "omitted", "recursiveTree").map(List(_)),
        wire.forall { d =>
          val other  = model.find(_.path == d.path).get.valueType
          val actual = SchemaFingerprintV1.compute(d.valueType, Some(d.valueType.root))
          actual.isRight && actual == SchemaFingerprintV1.compute(other, Some(other.root))
        }
      )
    },
    test("compiled and reflective metadata reject malformed native numbers before export") {
      val compiledInteger  = scala.util.Try(AgentDefinitionMacro.generateWire[BadIntegerAgent])
      val compiledDecimals = scala.util.Try(AgentDefinitionMacro.generateWire[BadDecimalsAgent])
      val modelInteger     = scala.util.Try(AgentDefinitionMacro.generate[BadIntegerAgent])
      val modelDecimals    = scala.util.Try(AgentDefinitionMacro.generate[BadDecimalsAgent])
      val valid            = AgentDefinitionMacro.generateWire[NativeNumbersAgent].reflected.config
      assertTrue(
        List(compiledInteger, compiledDecimals, modelInteger, modelDecimals).forall(
          _.failed.get.getMessage.contains("Invalid config default")
        ),
        valid.map(_.defaultValue) == List(
          Some(SchemaValue.StringValue("123456789012345678901234567890")),
          Some(SchemaValue.ListValue(List(SchemaValue.StringValue("1.25"), SchemaValue.StringValue("-0.5"))))
        )
      )
    },
    test("invalid static defaults fail compilation rather than becoming read fallbacks") {
      val errors: List[scala.compiletime.testing.Error] = scala.compiletime.testing.typeCheckErrors("""
        import golem.config.*
        import golem.runtime.annotations.agentDefinition
        import golem.runtime.macros.AgentDefinitionMacro
        import zio.blocks.schema.Modifier
        case class Bad(@Modifier.config("golem.config.default", "false") count: Int)
        @agentDefinition() trait BadAgent extends AgentConfig[Bad] { class Id() }
        AgentDefinitionMacro.generateWire[BadAgent]
      """)
      assertTrue(errors.exists(_.message.contains("Invalid config default")))
    },
    test("invalid static field names produce config diagnostics rather than macro exceptions") {
      val collisions: List[scala.compiletime.testing.Error] = scala.compiletime.testing.typeCheckErrors("""
        import golem.config.*
        import golem.runtime.annotations.agentDefinition
        import golem.runtime.macros.AgentDefinitionMacro
        case class Detail(fooBar: Int, foo_bar: Int)
        case class Values(detail: Detail)
        @agentDefinition() trait CollisionAgent extends AgentConfig[Values] { class Id() }
        AgentDefinitionMacro.generateWire[CollisionAgent]
      """)
      val invalid: List[scala.compiletime.testing.Error] = scala.compiletime.testing.typeCheckErrors("""
        import golem.config.*
        import golem.runtime.annotations.agentDefinition
        import golem.runtime.macros.AgentDefinitionMacro
        case class Detail(`field.one`: Int)
        case class Values(detail: Detail)
        @agentDefinition() trait InvalidNameAgent extends AgentConfig[Values] { class Id() }
        AgentDefinitionMacro.generateWire[InvalidNameAgent]
      """)
      assertTrue(
        collisions.exists(_.message.contains("Duplicate canonical config fields")),
        invalid.exists(_.message.contains("Invalid config field field.one")),
        (collisions ++ invalid).forall(!_.message.contains("Exception occurred"))
      )
    },
    test("named defaults inside a whole static value are rejected") {
      val errors: List[scala.compiletime.testing.Error] = scala.compiletime.testing.typeCheckErrors("""
        import golem.config.*
        import golem.runtime.annotations.agentDefinition
        import golem.runtime.macros.AgentDefinitionMacro
        import zio.blocks.schema.Modifier
        case class Inner(@Modifier.config(value = "3", key = "golem.config.default") count: Int)
        case class Values(inner: Inner)
        @agentDefinition() trait NamedAgent extends AgentConfig[Values] { class Id() }
        AgentDefinitionMacro.generateWire[NamedAgent]
      """)
      assertTrue(errors.exists(_.message.contains("owning static field")))
    }
  )
}
