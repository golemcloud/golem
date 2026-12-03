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

package golem.codegen.discovery

class SourceDiscoverySpec extends munit.FunSuite {

  private def src(path: String, content: String): SourceDiscovery.SourceInput =
    SourceDiscovery.SourceInput(path, content)

  test("discover @agentDefinition trait with no arguments") {
    val code =
      """|package example
         |
         |import golem.runtime.annotations.agentDefinition
         |
         |@agentDefinition()
         |trait MyAgent
         |""".stripMargin

    val result = SourceDiscovery.discover(Seq(src("MyAgent.scala", code)))

    assertEquals(result.traits.size, 1)
    val t = result.traits.head
    assertEquals(t.pkg, "example")
    assertEquals(t.name, "MyAgent")
    assertEquals(t.typeName, None)
    assertEquals(t.constructorParams, Nil)
    assertEquals(t.hasDescription, false)
    assertEquals(t.descriptionValue, None)
    assertEquals(t.mode, None)
    assertEquals(t.methods, Nil)
  }

  test("discover @agentDefinition trait with typeName") {
    val code =
      """|package example.templates
         |
         |import golem.runtime.annotations.{agentDefinition, description}
         |
         |@agentDefinition(typeName = "Human")
         |@description("A human agent.")
         |trait HumanAgent {
         |  class Id(val value: String)
         |}
         |""".stripMargin

    val result = SourceDiscovery.discover(Seq(src("HumanAgent.scala", code)))

    assertEquals(result.traits.size, 1)
    val t = result.traits.head
    assertEquals(t.pkg, "example.templates")
    assertEquals(t.name, "HumanAgent")
    assertEquals(t.typeName, Some("Human"))
    assertEquals(t.constructorParams, List(SourceDiscovery.ConstructorParam("value", "String")))
    assertEquals(t.hasDescription, true)
    assertEquals(t.descriptionValue, Some("A human agent."))
  }

  test("discover @agentDefinition trait with multi-param constructor") {
    val code =
      """|package example
         |
         |@agentDefinition()
         |trait Shard {
         |  class Id(val tableName: String, val shardId: Int)
         |}
         |""".stripMargin

    val result = SourceDiscovery.discover(Seq(src("Shard.scala", code)))

    assertEquals(result.traits.size, 1)
    val t = result.traits.head
    assertEquals(
      t.constructorParams,
      List(
        SourceDiscovery.ConstructorParam("tableName", "String"),
        SourceDiscovery.ConstructorParam("shardId", "Int")
      )
    )
  }

  test("discover @agentImplementation class") {
    val code =
      """|package example
         |
         |@agentImplementation()
         |final class ShardImpl(private val tableName: String, private val shardId: Int) extends Shard {
         |  def get(key: String): String = key
         |}
         |""".stripMargin

    val result = SourceDiscovery.discover(Seq(src("ShardImpl.scala", code)))

    assertEquals(result.implementations.size, 1)
    val impl = result.implementations.head
    assertEquals(impl.pkg, "example")
    assertEquals(impl.implClass, "ShardImpl")
    assertEquals(impl.traitType, "Shard")
    assertEquals(impl.ctorTypes, List("String", "Int"))
  }

  test("discover top-level objects") {
    val code =
      """|package example
         |
         |object MyAgent
         |
         |object OtherThing {
         |  val x = 1
         |}
         |""".stripMargin

    val result = SourceDiscovery.discover(Seq(src("objects.scala", code)))

    assertEquals(result.objects.size, 2)
    assertEquals(result.objects.map(_.name).toSet, Set("MyAgent", "OtherThing"))
    assert(result.objects.forall(_.pkg == "example"))
  }

  test("discover multiple items from single file") {
    val code =
      """|package example
         |
         |@agentDefinition()
         |@description("A counter agent.")
         |trait Counter {
         |  class Id(val value: String)
         |}
         |
         |object Counter
         |
         |@agentImplementation()
         |final class CounterImpl(private val value: String) extends Counter
         |""".stripMargin

    val result = SourceDiscovery.discover(Seq(src("Counter.scala", code)))

    assertEquals(result.traits.size, 1)
    assertEquals(result.implementations.size, 1)
    assertEquals(result.objects.size, 1)
    assertEquals(result.traits.head.name, "Counter")
    assertEquals(result.implementations.head.implClass, "CounterImpl")
    assertEquals(result.objects.head.name, "Counter")
  }

  test("discover from multiple source files") {
    val code1 =
      """|package example.a
         |
         |@agentDefinition()
         |trait AgentA {
         |  class Id(val value: String)
         |}
         |""".stripMargin

    val code2 =
      """|package example.b
         |
         |@agentDefinition(typeName = "BeeAgent")
         |trait AgentB {
         |  class Id()
         |}
         |""".stripMargin

    val result = SourceDiscovery.discover(
      Seq(
        src("AgentA.scala", code1),
        src("AgentB.scala", code2)
      )
    )

    assertEquals(result.traits.size, 2)
    assertEquals(result.traits.map(_.name), Seq("AgentA", "AgentB"))
  }

  test("results are sorted by package and name") {
    val code =
      """|package z.pkg
         |
         |@agentDefinition()
         |trait ZAgent {
         |  class Id()
         |}
         |""".stripMargin

    val code2 =
      """|package a.pkg
         |
         |@agentDefinition()
         |trait AAgent {
         |  class Id()
         |}
         |""".stripMargin

    val result = SourceDiscovery.discover(
      Seq(
        src("Z.scala", code),
        src("A.scala", code2)
      )
    )

    assertEquals(result.traits.map(_.pkg), Seq("a.pkg", "z.pkg"))
  }

  test("unparseable source produces a warning") {
    val code = "this is not valid scala at all {{{"

    val result = SourceDiscovery.discover(Seq(src("bad.scala", code)))

    assertEquals(result.traits.size, 0)
    assertEquals(result.warnings.size, 1)
    assert(result.warnings.head.message.contains("Failed to parse"))
  }

  test("@agentImplementation class without a package produces no impl") {
    val code =
      """|@agentImplementation()
         |final class BadImpl(private val value: String) extends SomeTrait
         |""".stripMargin

    val result = SourceDiscovery.discover(Seq(src("BadImpl.scala", code)))

    assertEquals(result.implementations.size, 0)
  }

  test("trait without @agentDefinition is not discovered") {
    val code =
      """|package example
         |
         |trait PlainTrait {
         |  def foo(): String
         |}
         |""".stripMargin

    val result = SourceDiscovery.discover(Seq(src("Plain.scala", code)))

    assertEquals(result.traits.size, 0)
  }

  test("class without @agentImplementation is not discovered") {
    val code =
      """|package example
         |
         |final class PlainClass(val x: Int) extends SomeTrait
         |""".stripMargin

    val result = SourceDiscovery.discover(Seq(src("Plain.scala", code)))

    assertEquals(result.implementations.size, 0)
  }

  test("description without value") {
    val code =
      """|package example
         |
         |@agentDefinition()
         |@description()
         |trait NoDescValue {
         |  class Id()
         |}
         |""".stripMargin

    val result = SourceDiscovery.discover(Seq(src("NoDesc.scala", code)))

    assertEquals(result.traits.size, 1)
    val t = result.traits.head
    assertEquals(t.hasDescription, true)
    assertEquals(t.descriptionValue, None)
  }

  test("discover trait with fully qualified annotation") {
    val code =
      """|package example
         |
         |@golem.runtime.annotations.agentDefinition()
         |trait FqnAgent
         |""".stripMargin

    val result = SourceDiscovery.discover(Seq(src("Fqn.scala", code)))

    assertEquals(result.traits.size, 1)
    assertEquals(result.traits.head.name, "FqnAgent")
  }

  test("extract mode from @agentDefinition named argument") {
    val code =
      """|package example
         |
         |@agentDefinition(mode = DurabilityMode.Ephemeral)
         |trait EphemeralAgent {
         |  class Id()
         |}
         |""".stripMargin

    val result = SourceDiscovery.discover(Seq(src("Ephemeral.scala", code)))

    assertEquals(result.traits.size, 1)
    assertEquals(result.traits.head.mode, Some("ephemeral"))
  }

  test("extract mode durable from @agentDefinition named argument") {
    val code =
      """|package example
         |
         |@agentDefinition(mode = DurabilityMode.Durable)
         |trait DurableAgent {
         |  class Id()
         |}
         |""".stripMargin

    val result = SourceDiscovery.discover(Seq(src("Durable.scala", code)))

    assertEquals(result.traits.size, 1)
    assertEquals(result.traits.head.mode, Some("durable"))
  }

  test("mode defaults to None when not specified") {
    val code =
      """|package example
         |
         |@agentDefinition()
         |trait DefaultAgent {
         |  class Id()
         |}
         |""".stripMargin

    val result = SourceDiscovery.discover(Seq(src("Default.scala", code)))

    assertEquals(result.traits.size, 1)
    assertEquals(result.traits.head.mode, None)
  }

  test("extract mode from imported enum value (Ident)") {
    val code =
      """|package example
         |
         |import DurabilityMode.Ephemeral
         |
         |@agentDefinition(mode = Ephemeral)
         |trait ImportedModeAgent {
         |  class Id()
         |}
         |""".stripMargin

    val result = SourceDiscovery.discover(Seq(src("Imported.scala", code)))

    assertEquals(result.traits.size, 1)
    assertEquals(result.traits.head.mode, Some("ephemeral"))
  }

  test("extract methods from trait") {
    val code =
      """|package example
         |
         |@agentDefinition()
         |trait MethodAgent {
         |  class Id()
         |  def get(key: String): String
         |  def put(key: String, value: Int): Unit
         |}
         |""".stripMargin

    val result = SourceDiscovery.discover(Seq(src("MethodAgent.scala", code)))

    assertEquals(result.traits.size, 1)
    val methods = result.traits.head.methods
    assertEquals(methods.size, 2)

    assertEquals(methods(0).name, "get")
    assertEquals(methods(0).params, List(SourceDiscovery.ConstructorParam("key", "String")))
    assertEquals(methods(0).returnTypeExpr, "String")

    assertEquals(methods(1).name, "put")
    assertEquals(
      methods(1).params,
      List(
        SourceDiscovery.ConstructorParam("key", "String"),
        SourceDiscovery.ConstructorParam("value", "Int")
      )
    )
    assertEquals(methods(1).returnTypeExpr, "Unit")
  }

  test("Constructor class members are excluded from methods list") {
    val code =
      """|package example
         |
         |@agentDefinition()
         |trait MixedAgent {
         |  class Id(val value: String)
         |  def get(key: String): String
         |}
         |""".stripMargin

    val result = SourceDiscovery.discover(Seq(src("MixedAgent.scala", code)))

    assertEquals(result.traits.size, 1)
    val methods = result.traits.head.methods
    assertEquals(methods.size, 1)
    assertEquals(methods.head.name, "get")
  }

  test("detect InvocationContext param type") {
    val code =
      """|package example
         |
         |@agentDefinition()
         |trait InvocationContextAgent {
         |  class Id()
         |  def foo(context: InvocationContext): String
         |}
         |""".stripMargin

    val result = SourceDiscovery.discover(Seq(src("InvocationContextAgent.scala", code)))

    assertEquals(result.traits.size, 1)
    val methods = result.traits.head.methods
    assertEquals(methods.size, 1)
    assertEquals(methods.head.contextParams, List(true))
  }

  test("detect golem.InvocationContext param type") {
    val code =
      """|package example
         |
         |@agentDefinition()
         |trait QualifiedInvocationContextAgent {
         |  class Id()
         |  def bar(p: golem.InvocationContext, key: String): String
         |}
         |""".stripMargin

    val result = SourceDiscovery.discover(Seq(src("QualifiedInvocationContext.scala", code)))

    assertEquals(result.traits.size, 1)
    val methods = result.traits.head.methods
    assertEquals(methods.size, 1)
    assertEquals(methods.head.contextParams, List(true, false))
  }

  test("extract config fields from AgentConfig trait parent") {
    val code =
      """|package example
         |
         |import golem.config.{AgentConfig, Secret}
         |
         |final case class DbConfig(
         |  host: String,
         |  port: Int,
         |  password: Secret[String]
         |)
         |
         |final case class MyAppConfig(
         |  appName: String,
         |  apiKey: Secret[String],
         |  db: DbConfig
         |)
         |
         |@agentDefinition()
         |trait ConfigAgent extends BaseAgent with AgentConfig[MyAppConfig] {
         |  class Id(val value: String)
         |  def greet(): Future[String]
         |}
         |""".stripMargin

    val result = SourceDiscovery.discover(Seq(src("ConfigAgent.scala", code)))

    assertEquals(result.traits.size, 1)
    val t = result.traits.head
    assertEquals(t.configFields.size, 3)
    assertEquals(t.configFields(0), SourceDiscovery.ConfigField(List("appName"), "_root_.java.lang.String"))
    assertEquals(t.configFields(1), SourceDiscovery.ConfigField(List("db", "host"), "_root_.java.lang.String"))
    assertEquals(t.configFields(2), SourceDiscovery.ConfigField(List("db", "port"), "_root_.scala.Int"))
  }

  test("static and recursive config records remain whole override values") {
    val code =
      """package example
        |case class Settings(label: String, count: Int)
        |case class Node(displayName: String, next: Option[Node])
        |case class Values(settings: Settings, recursive: Node, slots: (Option[Int], Option[Int], String))
        |@agentDefinition()
        |trait ConfigAgent extends AgentConfig[Values] {
        |  class Id()
        |  def read(): String
        |}
        |""".stripMargin
    val result = SourceDiscovery.discover(Seq(src("Static.scala", code)))
    assertEquals(
      result.traits.head.configFields,
      List(
        SourceDiscovery.ConfigField(List("settings"), "_root_.example.Settings"),
        SourceDiscovery.ConfigField(List("recursive"), "_root_.example.Node"),
        SourceDiscovery.ConfigField(
          List("slots"),
          "(_root_.scala.Option[_root_.scala.Int], _root_.scala.Option[_root_.scala.Int], _root_.java.lang.String)"
        )
      )
    )
  }

  test("companion wrapper mappings expand roots and secret groups but retain static override types") {
    val models = """package data
                   |import golem.schema.WrapperMapping
                   |case class Checked(value: String)
                   |object Checked {
                   |  given mapping: WrapperMapping[Checked, String] with {
                   |    def wrap(value: String): Checked = Checked(value)
                   |    def unwrap(value: Checked): String = value.value
                   |  }
                   |}
                   |case class Group(password: golem.config.Secret[String], label: Checked)
                   |case class WrappedGroup(value: Group)
                   |object WrappedGroup {
                   |  given mapping: WrapperMapping[WrappedGroup, Group] = supplied
                   |}
                   |case class Plain(value: String)
                   |case class Values(group: WrappedGroup, checked: Checked, plain: Plain)
                   |case class WrappedValues(value: Values)
                   |object WrappedValues {
                   |  given mapping: WrapperMapping[WrappedValues, Values] = supplied
                   |}
                   |""".stripMargin
    val agent = """package demo
                  |@agentDefinition() trait ConfigAgent extends AgentConfig[data.WrappedValues] { class Id() }
                  |""".stripMargin
    val result = SourceDiscovery.discover(Seq(src("Models.scala", models), src("Agent.scala", agent)))
    assertEquals(result.errors, Nil)
    assertEquals(
      result.traits.head.configFields,
      List(
        SourceDiscovery.ConfigField(List("group", "label"), "_root_.data.Checked"),
        SourceDiscovery.ConfigField(List("checked"), "_root_.data.Checked"),
        SourceDiscovery.ConfigField(List("plain"), "_root_.data.Plain")
      )
    )
  }

  test("config fields resolve wildcard imports before unrelated enclosing packages") {
    val result = SourceDiscovery.discover(
      Seq(
        src("Parent.scala", "package company; case class Detail(wrong: Boolean)"),
        src("Imported.scala", "package other; case class Detail(count: Int)"),
        src("Values.scala", "package company.settings; import other.*; case class Values(detail: Detail)"),
        src(
          "Agent.scala",
          "package demo; @agentDefinition() trait ConfigAgent extends AgentConfig[company.settings.Values] { class Id() }"
        )
      )
    )
    assertEquals(result.errors, Nil)
    assertEquals(
      result.traits.head.configFields,
      List(SourceDiscovery.ConfigField(List("detail"), "_root_.other.Detail"))
    )
  }

  test("config roots retain lexical package clauses without searching unrelated parent packages") {
    List(
      "package example { case class Values(label: String); package agents { @agentDefinition() trait ConfigAgent extends AgentConfig[Values] { class Id() } } }",
      "package example; case class Values(label: String); package object agents { @agentDefinition() trait ConfigAgent extends AgentConfig[Values] { class Id() } }"
    ).foreach { code =>
      val result = SourceDiscovery.discover(Seq(src("Lexical.scala", code)))
      assertEquals(result.errors, Nil)
      assertEquals(
        result.traits.head.configFields,
        List(SourceDiscovery.ConfigField(List("label"), "_root_.java.lang.String"))
      )
    }
  }

  test("secret-bearing generic records fail instead of exposing an undeclared whole-value override") {
    val code = """package example
                 |case class Pair[A, B](first: A, second: B)
                 |case class Values(pair: Pair[golem.config.Secret[String], Int])
                 |@agentDefinition() trait ConfigAgent extends AgentConfig[Values] { class Id() }
                 |""".stripMargin
    val result = SourceDiscovery.discover(Seq(src("Generic.scala", code)))
    assert(result.errors.exists(_.message.contains("Secret-bearing generic config group")), result.errors)
  }

  test("secret-bearing containers stay whole while required record groups expand") {
    val code =
      """package example
        |import golem.config.Secret
        |case class Group(password: Secret[String], label: String)
        |case class Values(group: Group, optional: Option[Group], secrets: List[Secret[String]], byName: Map[String, Secret[String]])
        |@agentDefinition() trait ConfigAgent extends AgentConfig[Values] { class Id() }
        |""".stripMargin
    val result = SourceDiscovery.discover(Seq(src("Containers.scala", code)))
    assertEquals(result.errors, Nil)
    assertEquals(
      result.traits.head.configFields,
      List(
        SourceDiscovery.ConfigField(List("group", "label"), "_root_.java.lang.String"),
        SourceDiscovery.ConfigField(List("optional"), "_root_.scala.Option[_root_.example.Group]"),
        SourceDiscovery
          .ConfigField(List("secrets"), "_root_.scala.List[_root_.golem.config.Secret[_root_.java.lang.String]]"),
        SourceDiscovery.ConfigField(
          List("byName"),
          "_root_.scala.collection.immutable.Map[_root_.java.lang.String, _root_.golem.config.Secret[_root_.java.lang.String]]"
        )
      )
    )
  }

  test("secret-bearing variants expand their owning group but stay whole themselves") {
    List(
      "enum Choice { case Empty; case Present(password: Secret[String]) }",
      "sealed trait Choice; object Choice { sealed trait Nested extends Choice; case class Present(password: Secret[String]) extends Nested; case object Empty extends Choice }"
    ).foreach { variant =>
      val code = s"""package example
                    |import golem.config.Secret
                    |$variant
                    |case class Group(choice: Choice, label: String)
                    |case class Values(group: Group)
                    |@agentDefinition() trait ConfigAgent extends AgentConfig[Values] { class Id() }
                    |""".stripMargin
      val result = SourceDiscovery.discover(Seq(src("Variants.scala", code)))
      assertEquals(result.errors, Nil)
      assertEquals(
        result.traits.head.configFields,
        List(
          SourceDiscovery.ConfigField(List("group", "choice"), "_root_.example.Choice"),
          SourceDiscovery.ConfigField(List("group", "label"), "_root_.java.lang.String")
        )
      )
    }
  }

  test("config discovery rejects misplaced duplicate cyclic and missing source mappings") {
    val variants = List(
      "object Elsewhere { given mapping: WrapperMapping[Wrapped, Values] = supplied }"                                                       -> "source-visible wrapper companion",
      "object Wrapped { given first: WrapperMapping[Wrapped, Values] = supplied; given second: WrapperMapping[Wrapped, Values] = supplied }" -> "source-visible wrapper companion",
      "object Wrapped { given mapping: WrapperMapping[Wrapped, Wrapped] = supplied }"                                                        -> "Cyclic",
      "object Wrapped { given mapping: WrapperMapping[Wrapped, dependency.Values] = supplied }"                                              -> "dependency-defined mappings"
    )
    variants.foreach { case (mapping, message) =>
      val code = s"""package demo
                    |import golem.schema.WrapperMapping
                    |case class Values(label: String)
                    |case class Wrapped(value: Values)
                    |$mapping
                    |@agentDefinition() trait ConfigAgent extends AgentConfig[Wrapped] { class Id() }
                    |""".stripMargin
      val result = SourceDiscovery.discover(Seq(src("Invalid.scala", code)))
      assert(result.errors.exists(_.message.contains(message)), result.errors)
    }
    val missing = SourceDiscovery.discover(
      Seq(
        src(
          "Missing.scala",
          "package demo; @agentDefinition() trait ConfigAgent extends AgentConfig[dependency.Wrapped] { class Id() }"
        )
      )
    )
    assert(missing.errors.exists(_.message.contains("source-visible")), missing.errors)
  }

  test("static record overrides retain the config class package despite agent name collisions") {
    val configCode =
      """package settings
        |case class Detail(count: Int)
        |case class Values(
        |  detail: Detail,
        |  optional: Option[Detail],
        |  many: List[Detail],
        |  pair: (Detail, Option[Detail]),
        |  nested: Option[List[(Detail, List[Option[Detail]])]]
        |)
        |""".stripMargin
    val agentCode =
      """package demo
        |case class Detail(label: String)
        |@agentDefinition()
        |trait ConfigAgent extends AgentConfig[settings.Values] {
        |  class Id()
        |  def read(): String
        |}
        |""".stripMargin
    val result = SourceDiscovery.discover(
      Seq(src("Settings.scala", configCode), src("Agent.scala", agentCode))
    )
    assertEquals(result.errors, Nil)
    assertEquals(
      result.traits.head.configFields,
      List(
        SourceDiscovery.ConfigField(List("detail"), "_root_.settings.Detail"),
        SourceDiscovery.ConfigField(List("optional"), "_root_.scala.Option[_root_.settings.Detail]"),
        SourceDiscovery.ConfigField(List("many"), "_root_.scala.List[_root_.settings.Detail]"),
        SourceDiscovery
          .ConfigField(List("pair"), "(_root_.settings.Detail, _root_.scala.Option[_root_.settings.Detail])"),
        SourceDiscovery.ConfigField(
          List("nested"),
          "_root_.scala.Option[_root_.scala.List[(_root_.settings.Detail, _root_.scala.List[_root_.scala.Option[_root_.settings.Detail]])]]"
        )
      )
    )
  }

  test("config type qualification uses declaring imports and preserves type aliases") {
    val models =
      """package data
        |object Shapes {
        |  case class Detail(count: Int)
        |}
        |""".stripMargin
    val config =
      """package settings
        |import data.{Shapes => Model}
        |import data.Shapes.{Detail => ImportedDetail}
        |type DetailAlias = ImportedDetail
        |type Container[A] = List[A]
        |case class Values(
        |  direct: ImportedDetail,
        |  aliased: DetailAlias,
        |  many: Container[Option[DetailAlias]],
        |  pair: (ImportedDetail, Model.Detail)
        |)
        |""".stripMargin
    val agent =
      """package demo
        |import settings.{Values => ConfigValues}
        |case class Detail(label: String)
        |case class DetailAlias(label: String)
        |@agentDefinition()
        |trait ConfigAgent extends AgentConfig[ConfigValues] { class Id() }
        |""".stripMargin
    val result = SourceDiscovery.discover(
      Seq(src("Models.scala", models), src("Config.scala", config), src("Agent.scala", agent))
    )
    assertEquals(result.errors, Nil)
    assertEquals(
      result.traits.head.configFields,
      List(
        SourceDiscovery.ConfigField(List("direct"), "_root_.data.Shapes.Detail"),
        SourceDiscovery.ConfigField(List("aliased"), "_root_.settings.DetailAlias"),
        SourceDiscovery
          .ConfigField(List("many"), "_root_.settings.Container[_root_.scala.Option[_root_.settings.DetailAlias]]"),
        SourceDiscovery.ConfigField(List("pair"), "(_root_.data.Shapes.Detail, _root_.data.Shapes.Detail)")
      )
    )
  }

  test("nested secret groups qualify static composites in each group's declaring scope") {
    val models =
      """package data
        |case class Detail(count: Int)
        |case class Group(password: golem.config.Secret[String], payload: List[Option[Detail]])
        |""".stripMargin
    val config =
      """package settings
        |import data.*
        |case class Detail(label: String)
        |case class Values(group: Group, own: Option[Detail])
        |""".stripMargin
    val agent =
      """package demo
        |import settings.*
        |case class Detail(flag: Boolean)
        |@agentDefinition()
        |trait ConfigAgent extends AgentConfig[Values] { class Id() }
        |""".stripMargin
    val result = SourceDiscovery.discover(
      Seq(src("Models.scala", models), src("Config.scala", config), src("Agent.scala", agent))
    )
    assertEquals(result.errors, Nil)
    assertEquals(
      result.traits.head.configFields,
      List(
        SourceDiscovery
          .ConfigField(List("group", "payload"), "_root_.scala.List[_root_.scala.Option[_root_.data.Detail]]"),
        SourceDiscovery.ConfigField(List("own"), "_root_.scala.Option[_root_.settings.Detail]")
      )
    )
  }

  test("static config default imports keep their identity despite agent-package collisions") {
    val result = SourceDiscovery.discover(
      Seq(
        src("Settings.scala", "package settings; case class Values(pair: Tuple2[Int, String], names: List[String])"),
        src(
          "Agent.scala",
          """package demo
            |case class String(value: Int)
            |case class List(value: Int)
            |@agentDefinition() trait ConfigAgent extends AgentConfig[settings.Values] { class Id() }
            |""".stripMargin
        )
      )
    )
    assertEquals(result.errors, Nil)
    assertEquals(
      result.traits.head.configFields,
      List(
        SourceDiscovery.ConfigField(List("pair"), "_root_.scala.Tuple2[_root_.scala.Int, _root_.java.lang.String]"),
        SourceDiscovery.ConfigField(List("names"), "_root_.scala.List[_root_.java.lang.String]")
      )
    )
  }

  test("external wildcard static config types report each field path despite agent-package collisions") {
    List("_", "*").foreach { wildcard =>
      val result = SourceDiscovery.discover(
        Seq(
          src(
            "Settings.scala",
            s"""package settings
               |import com.vendor.limits.$wildcard
               |case class Group(secret: golem.config.Secret[String], nested: Map[String, List[(Int, Option[RateLimit])]])
               |case class Values(limit: RateLimit, maybe: Option[RateLimit], group: Group)
               |""".stripMargin
          ),
          src(
            "Agent.scala",
            """package demo
              |case class RateLimit(label: String)
              |@agentDefinition() trait ConfigAgent extends AgentConfig[settings.Values] { class Id() }
              |""".stripMargin
          )
        )
      )
      assertEquals(result.errors.size, 3)
      List("limit", "maybe", "group.nested").foreach { path =>
        assert(
          result.errors.exists(error =>
            error.message.contains(s"RateLimit at $path;") &&
              error.message.contains("explicit import") && error.message.contains("fully qualified")
          ),
          result.errors
        )
      }
    }
  }

  test("external static config types accept explicit imports aliases and fully qualified names") {
    val result = SourceDiscovery.discover(
      Seq(
        src(
          "Settings.scala",
          """package settings
            |import com.vendor.limits.RateLimit
            |import com.vendor.limits.{RateLimit => Limit}
            |type LimitAlias = Limit
            |case class Values(
            |  limit: RateLimit,
            |  maybe: Option[Limit],
            |  nested: Map[String, List[(LimitAlias, com.vendor.limits.RateLimit)]],
            |  rooted: _root_.com.vendor.limits.RateLimit,
            |  standard: Either[Int, Vector[Boolean]]
            |)
            |""".stripMargin
        ),
        src(
          "Agent.scala",
          """package demo
            |case class RateLimit(label: String)
            |@agentDefinition() trait ConfigAgent extends AgentConfig[settings.Values] { class Id() }
            |""".stripMargin
        )
      )
    )
    assertEquals(result.errors, Nil)
    assertEquals(
      result.traits.head.configFields,
      List(
        SourceDiscovery.ConfigField(List("limit"), "_root_.com.vendor.limits.RateLimit"),
        SourceDiscovery.ConfigField(List("maybe"), "_root_.scala.Option[_root_.com.vendor.limits.RateLimit]"),
        SourceDiscovery.ConfigField(
          List("nested"),
          "_root_.scala.collection.immutable.Map[_root_.java.lang.String, _root_.scala.List[(_root_.settings.LimitAlias, _root_.com.vendor.limits.RateLimit)]]"
        ),
        SourceDiscovery.ConfigField(List("rooted"), "_root_.com.vendor.limits.RateLimit"),
        SourceDiscovery.ConfigField(
          List("standard"),
          "_root_.scala.Either[_root_.scala.Int, _root_.scala.Vector[_root_.scala.Boolean]]"
        )
      )
    )
  }

  test("config discovery does not select unrelated or ambiguous global simple names") {
    val first  = src("First.scala", "package first; case class Detail(count: Int); case class Values(detail: Detail)")
    val second =
      src("Second.scala", "package second; case class Detail(label: String); case class Values(detail: Detail)")
    val config = src(
      "Config.scala",
      """package settings
        |case class Values(direct: Detail, optional: Option[Detail])
        |""".stripMargin
    )
    val agent = src(
      "Agent.scala",
      """package demo
        |@agentDefinition()
        |trait ConfigAgent extends AgentConfig[settings.Values] { class Id() }
        |@agentDefinition()
        |trait UnresolvedAgent extends AgentConfig[Values] { class Id() }
        |""".stripMargin
    )
    List(List(first, second), List(second, first)).foreach { models =>
      List("", "import first.*\nimport second.*\n").foreach { imports =>
        val scopedConfig =
          config.copy(content = config.content.replace("case class Values", imports + "case class Values"))
        val result = SourceDiscovery.discover(models ++ List(scopedConfig, agent))
        assertEquals(
          result.traits.find(_.name == "ConfigAgent").get.configFields,
          List(
            SourceDiscovery.ConfigField(List("direct"), "Detail"),
            SourceDiscovery.ConfigField(List("optional"), "_root_.scala.Option[Detail]")
          )
        )
        assertEquals(result.traits.find(_.name == "UnresolvedAgent").get.configFields, Nil)
        List("direct", "optional").foreach { path =>
          assert(result.errors.exists(_.message.contains(s"Unresolved static config type Detail at $path;")))
        }
      }
    }
  }

  test("agent without AgentConfig has no config fields") {
    val code =
      """|package example
         |
         |@agentDefinition()
         |trait SimpleAgent {
         |  class Id()
         |  def hello(): String
         |}
         |""".stripMargin

    val result = SourceDiscovery.discover(Seq(src("SimpleAgent.scala", code)))

    assertEquals(result.traits.size, 1)
    assertEquals(result.traits.head.configFields, Nil)
  }

  test("config fields from multiple source files") {
    val configCode =
      """|package example
         |
         |final case class AppConfig(
         |  host: String,
         |  port: Int
         |)
         |""".stripMargin

    val agentCode =
      """|package example
         |
         |@agentDefinition()
         |trait MyAgent extends BaseAgent with AgentConfig[AppConfig] {
         |  class Id(val name: String)
         |  def hello(): String
         |}
         |""".stripMargin

    val result = SourceDiscovery.discover(
      Seq(
        src("AppConfig.scala", configCode),
        src("MyAgent.scala", agentCode)
      )
    )

    assertEquals(result.traits.size, 1)
    val t = result.traits.head
    assertEquals(t.configFields.size, 2)
    assertEquals(t.configFields(0), SourceDiscovery.ConfigField(List("host"), "_root_.java.lang.String"))
    assertEquals(t.configFields(1), SourceDiscovery.ConfigField(List("port"), "_root_.scala.Int"))
  }

  test("concrete methods with explicit return type are discovered") {
    val code =
      """|package example
         |
         |@agentDefinition()
         |trait ConcreteAgent {
         |  class Id()
         |  def hello(name: String): String = s"Hello, $name"
         |}
         |""".stripMargin

    val result = SourceDiscovery.discover(Seq(src("ConcreteAgent.scala", code)))

    assertEquals(result.traits.size, 1)
    val methods = result.traits.head.methods
    assertEquals(methods.size, 1)
    assertEquals(methods.head.name, "hello")
    assertEquals(methods.head.returnTypeExpr, "String")
  }
}
