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

package golem.codegen.pipeline

import golem.codegen.discovery.SourceDiscovery

class CodegenPipelineSpec extends munit.FunSuite {

  private val agentSource = SourceDiscovery.SourceInput(
    "Counter.scala",
    """|package example
       |
       |@agentDefinition("counter-agent")
       |trait CounterAgent {
       |  class Id(val value: String)
       |  def increment(amount: Int): Int
       |}
       |
       |@agentImplementation()
       |final class CounterAgentImpl(private val value: String) extends CounterAgent {
       |  def increment(amount: Int): Int = amount
       |}
       |""".stripMargin
  )

  private val toolSource = SourceDiscovery.SourceInput(
    "Grep.scala",
    """|package example
       |
       |import golem.runtime.annotations._
       |
       |@toolDefinition(version = "1.0.0")
       |trait Grep {
       |  def grep(pattern: String): String
       |}
       |
       |@toolImplementation()
       |final class GrepImpl extends Grep {
       |  def grep(pattern: String): String = pattern
       |}
       |""".stripMargin
  )

  private def discover(sources: SourceDiscovery.SourceInput*): SourceDiscovery.Result =
    SourceDiscovery.discover(sources)

  test("guest export roots follow implementations, including every mixed capability combination") {
    val middleware = SourceDiscovery.SourceInput(
      "Middleware.scala",
      """package example
        |import golem.runtime.annotations._
        |@universalToolMiddleware(name = "pass-through")
        |final class PassThrough extends golem.tool.UniversalToolMiddleware
        |""".stripMargin
    )
    for {
      agents      <- List(false, true)
      tools       <- List(false, true)
      middlewares <- List(false, true)
    } {
      val sources = List(
        if (agents) Some(agentSource) else None,
        if (tools) Some(toolSource) else None,
        if (middlewares) Some(middleware) else None
      ).flatten
      val exports = CodegenPipeline
        .run(discover(sources: _*), Some("example"), rpcEnabled = true)
        .autoRegister
        .get
        .files
        .find(_.relativePath.endsWith("RegisterAgents.scala"))
        .get
        .content
      assertEquals(exports.contains("Guest.golemAgent200Guest"), agents)
      assertEquals(exports.contains("Guest.SaveSnapshot.save()"), agents)
      assertEquals(exports.contains("Guest.LoadSnapshot.load("), agents)
      assertEquals(exports.contains("Guest.golemTool010Guest"), tools)
      assertEquals(exports.contains("ToolMiddlewareGuest.golemTool010ToolMiddlewareGuest"), middlewares)
      List("golemAgent200Guest", "golemTool010Guest", "golemTool010ToolMiddlewareGuest", "saveSnapshot", "loadSnapshot")
        .foreach(name => assert(exports.contains(s"""@JSExportTopLevel("$name")"""), exports))
    }
  }

  test("client-only traits and middleware tool projections do not retain local guest implementations") {
    val source = SourceDiscovery.SourceInput(
      "Client.scala",
      """package example
        |import golem.runtime.annotations._
        |@agentDefinition("remote")
        |trait Remote { class Id(val id: String); def call(): String }
        |@toolDefinition(name = "remote-tool")
        |trait RemoteTool { def echo(value: String): String }
        |@toolMiddleware(name = "transparent")
        |final class Transparent extends RemoteToolMiddleware
        |""".stripMargin
    )
    val generated = CodegenPipeline.run(discover(source), Some("example"), rpcEnabled = true)
    val exports   = generated.autoRegister.get.files.find(_.relativePath.endsWith("RegisterAgents.scala")).get.content
    assert(!exports.contains("Guest.golemAgent200Guest"), exports)
    assert(!exports.contains("Guest.golemTool010Guest"), exports)
    assert(!exports.contains("Guest.SaveSnapshot"), exports)
    assert(exports.contains("ToolMiddlewareGuest.golemTool010ToolMiddlewareGuest"), exports)
    assert(generated.rpc.files.exists(_.relativePath.endsWith("RemoteToolClient.scala")))
  }

  test("pipeline with both auto-register and rpc enabled") {
    val discovered = discover(agentSource)
    val result     = CodegenPipeline.run(discovered, Some("example"), rpcEnabled = true)

    assert(result.autoRegister.isDefined)
    assert(result.autoRegister.get.files.nonEmpty)
    assert(result.autoRegister.get.implCount == 1)

    assert(result.rpc.files.nonEmpty)
    assertEquals(result.rpc.files.size, 1)
    assert(result.rpc.files.head.content.contains("CounterAgentClient"))
  }

  test("creation overrides retain config-package types throughout composite type expressions") {
    val config = SourceDiscovery.SourceInput(
      "Settings.scala",
      """package settings
        |import golem.schema.WrapperMapping
        |case class Detail(count: Int)
        |case class Pair[A, B](first: A, second: B)
        |case class WrappedDetail(value: Detail)
        |object WrappedDetail { given mapping: WrapperMapping[WrappedDetail, Detail] = supplied }
        |type DetailAlias = Detail
        |case class Values(
        |  detail: Detail,
        |  optional: Option[Detail],
        |  many: List[Detail],
        |  pair: (Detail, Option[Detail]),
        |  nested: Option[List[(Detail, List[Option[Detail]])]],
        |  aliased: List[DetailAlias],
        |  infix: Int Pair String,
        |  wrapped: WrappedDetail
        |)
        |case class WrappedValues(value: Values)
        |object WrappedValues { given mapping: WrapperMapping[WrappedValues, Values] = supplied }
        |""".stripMargin
    )
    val agent = SourceDiscovery.SourceInput(
      "Agent.scala",
      """package demo
        |case class Detail(label: String)
        |case class DetailAlias(label: String)
        |case class Pair[A, B](second: B)
        |@agentDefinition()
        |trait ConfigAgent extends AgentConfig[settings.WrappedValues] {
        |  class Id()
        |  def read(): String
        |}
        |""".stripMargin
    )
    val generated = CodegenPipeline.run(discover(config, agent), None, rpcEnabled = true)
    assertEquals(generated.rpc.files.map(_.relativePath), Seq("demo/ConfigAgentClient.scala"))
    val content = generated.rpc.files.head.content
    List(
      "detail"   -> "_root_.settings.Detail",
      "optional" -> "_root_.scala.Option[_root_.settings.Detail]",
      "many"     -> "_root_.scala.List[_root_.settings.Detail]",
      "pair"     -> "(_root_.settings.Detail, _root_.scala.Option[_root_.settings.Detail])",
      "nested"   -> "_root_.scala.Option[_root_.scala.List[(_root_.settings.Detail, _root_.scala.List[_root_.scala.Option[_root_.settings.Detail]])]]",
      "aliased"  -> "_root_.scala.List[_root_.settings.DetailAlias]",
      "infix"    -> "_root_.settings.Pair[_root_.scala.Int, _root_.java.lang.String]",
      "wrapped"  -> "_root_.settings.WrappedDetail"
    ).foreach { case (name, tpe) =>
      assert(content.contains(s"$name: _root_.scala.Option[$tpe] = _root_.scala.None"), content)
      assert(content.contains(s"""ConfigOverride[$tpe](_root_.scala.List("$name"), v)"""), content)
    }
    assert(!content.contains("_root_.demo.Detail"), content)
    assert(!content.contains("List[Detail]"), content)
    assert(!content.contains("Option[Detail]"), content)
  }

  test("external wildcard static config types stop generation before a client can bind a colliding type") {
    val config = SourceDiscovery.SourceInput(
      "Settings.scala",
      """package settings
        |import com.vendor.limits._
        |case class Values(limit: RateLimit, maybe: Option[RateLimit], nested: Map[String, List[(Int, RateLimit)]])
        |""".stripMargin
    )
    val agent = SourceDiscovery.SourceInput(
      "Agent.scala",
      """package demo
        |case class RateLimit(label: String)
        |@agentDefinition() trait ConfigAgent extends AgentConfig[settings.Values] { class Id() }
        |""".stripMargin
    )
    val error = intercept[CodegenPipeline.PipelineException] {
      CodegenPipeline.run(discover(config, agent), Some("demo"), rpcEnabled = true)
    }
    List("limit", "maybe", "nested").foreach { path =>
      assert(error.getMessage.contains(s"Unresolved static config type RateLimit at $path;"), error.getMessage)
    }
    assert(error.getMessage.contains("explicit import"), error.getMessage)
    assert(error.getMessage.contains("fully qualified"), error.getMessage)
  }

  test("external static config explicit imports and fully qualified names generate rooted overrides") {
    List("import com.vendor.limits.RateLimit", "import com.vendor.limits.{RateLimit => Limit}").foreach { imported =>
      val name   = if (imported.contains("=>")) "Limit" else "RateLimit"
      val config = SourceDiscovery.SourceInput(
        "Settings.scala",
        s"""package settings
           |$imported
           |case class Values(limit: $name, nested: Option[List[(Int, $name)]], fully: com.vendor.limits.RateLimit)
           |""".stripMargin
      )
      val agent = SourceDiscovery.SourceInput(
        "Agent.scala",
        """package demo
          |case class RateLimit(label: String)
          |@agentDefinition() trait ConfigAgent extends AgentConfig[settings.Values] { class Id(); def read(): String }
          |""".stripMargin
      )
      val generated = CodegenPipeline.run(discover(config, agent), None, rpcEnabled = true)
      val content   = generated.rpc.files.head.content
      List(
        "limit"  -> "_root_.com.vendor.limits.RateLimit",
        "nested" -> "_root_.scala.Option[_root_.scala.List[(_root_.scala.Int, _root_.com.vendor.limits.RateLimit)]]",
        "fully"  -> "_root_.com.vendor.limits.RateLimit"
      ).foreach { case (field, tpe) =>
        assert(content.contains(s"$field: _root_.scala.Option[$tpe] = _root_.scala.None"), content)
        assert(content.contains(s"""ConfigOverride[$tpe](_root_.scala.List("$field"), v)"""), content)
      }
      assert(!content.contains("_root_.demo.RateLimit"), content)
    }
  }

  test("unsupported config mapping discovery stops the pipeline before emitting files") {
    val source = SourceDiscovery.SourceInput(
      "Dependency.scala",
      "package demo; @agentDefinition() trait ConfigAgent extends AgentConfig[dependency.Wrapped] { class Id() }"
    )
    val error = intercept[CodegenPipeline.PipelineException] {
      CodegenPipeline.run(discover(source), None, rpcEnabled = true)
    }
    assert(error.getMessage.contains("source-visible"), error.getMessage)
  }

  test("auto-register includes tool implementations") {
    val discovered = discover(toolSource)
    val result     = CodegenPipeline.run(discovered, Some("example"), rpcEnabled = false)

    assert(result.autoRegister.isDefined)
    val autoRegister = result.autoRegister.get
    assertEquals(autoRegister.implCount, 1)

    val content = autoRegister.files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example.scala"))
      .get
      .content

    assert(content.contains("import golem.runtime.autowire.ToolImplementation"))
    assert(content.contains("ToolImplementation.registerClass[example.Grep, example.GrepImpl]"))
    assert(!content.contains("AgentImplementation.registerClass[Grep"))
  }

  test("auto-register can mix agent and tool implementations in one package") {
    val discovered = discover(agentSource, toolSource)
    val result     = CodegenPipeline.run(discovered, Some("example"), rpcEnabled = false)

    assert(result.autoRegister.isDefined)
    val autoRegister = result.autoRegister.get
    assertEquals(autoRegister.implCount, 2)
    assertEquals(autoRegister.packageCount, 1)

    val content = autoRegister.files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example.scala"))
      .get
      .content

    assert(content.contains("AgentImplementation.registerClass[example.CounterAgent, example.CounterAgentImpl]"))
    assert(content.contains("ToolImplementation.registerClass[example.Grep, example.GrepImpl]"))
  }

  test("auto-register splits registrations into bounded helper methods") {
    val implementations = (0 until 17).map { index =>
      s"""|@agentImplementation()
          |final class CounterAgentImpl$index extends CounterAgent {
          |  def increment(amount: Int): Int = amount
          |}
          |""".stripMargin
    }
      .mkString("\n")
    val source = SourceDiscovery.SourceInput(
      "Counters.scala",
      s"""|package example
          |
          |@agentDefinition("counter-agent")
          |trait CounterAgent {
          |  class Id(val value: String)
          |  def increment(amount: Int): Int
          |}
          |
          |$implementations
          |""".stripMargin
    )

    val result  = CodegenPipeline.run(discover(source), Some("example"), rpcEnabled = false)
    val content = result.autoRegister.get.files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example.scala"))
      .get
      .content

    assertEquals(result.autoRegister.get.implCount, 17)
    assertEquals("private def __golemRegisterBatch".r.findAllIn(content).length, 3)
    assert(content.contains("__golemRegisterBatch0()"))
    assert(content.contains("__golemRegisterBatch1()"))
    assert(content.contains("__golemRegisterBatch2()"))
  }

  test("auto-register emits transparent, adapter, and universal middleware helpers") {
    val source = SourceDiscovery.SourceInput(
      "Middleware.scala",
      """|package example.middleware
         |import golem.runtime.annotations._
         |
         |@toolDefinition(name = "presented", version = "1.0.0")
         |trait Presented { def call(value: String): String }
         |
         |@toolDefinition(name = "expected", version = "1.0.0")
         |trait Expected { def execute(value: String): Long }
         |
         |@toolMiddleware(name = "transparent")
         |final class Transparent extends PresentedMiddleware
         |
         |@toolMiddleware(name = "adapter")
         |final class Adapter extends PresentedMiddleware.Adapter[ExpectedUnderlying]
         |
         |@universalToolMiddleware(name = "universal")
         |final class Universal extends golem.tool.UniversalToolMiddleware
         |""".stripMargin
    )
    val result       = CodegenPipeline.run(discover(source), Some("example"), rpcEnabled = true)
    val autoRegister = result.autoRegister.get
    val content      = autoRegister.files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example_middleware.scala"))
      .get
      .content

    assertEquals(autoRegister.implCount, 3)
    assert(content.contains("import golem.runtime.autowire.ToolMiddlewareImplementation"), content)
    assert(
      content.contains(
        "ToolMiddlewareImplementation.registerTransparent[example.middleware.Presented, example.middleware.PresentedUnderlying, example.middleware.PresentedMiddleware, example.middleware.Transparent](example.middleware.PresentedUnderlying.__golemFromRaw)"
      ),
      content
    )
    assert(
      content.contains(
        "ToolMiddlewareImplementation.registerAdapter[example.middleware.Presented, example.middleware.Expected, example.middleware.ExpectedUnderlying, example.middleware.PresentedMiddleware.Adapter[example.middleware.ExpectedUnderlying], example.middleware.Adapter](example.middleware.ExpectedUnderlying.__golemFromRaw)"
      ),
      content
    )
    assert(
      content.contains(
        "ToolMiddlewareImplementation.registerUniversal[example.middleware.Universal]"
      ),
      content
    )
    assert(
      content.indexOf("private def __golemRegisterToolMiddleware0") <
        content.indexOf("private def __golemRegisterBatch0"),
      content
    )
    val initializer = autoRegister.files.find(_.relativePath.endsWith("RegisterAgents.scala")).get.content
    assert(initializer.contains("private var registered = false"), initializer)
    assert(initializer.contains("if (!registered)"), initializer)
  }

  test("auto-register preserves and resolves structured middleware parameter types") {
    val source = SourceDiscovery.SourceInput(
      "ParameterizedMiddleware.scala",
      """|package example.middleware
         |import external.parameters.ImportedParameters
         |import golem.runtime.annotations._
         |import golem.tool.UniversalToolMiddleware
         |
         |@toolDefinition(name = "presented", version = "1.0.0")
         |trait Presented { def call(value: String): String }
         |@toolDefinition(name = "expected", version = "1.0.0")
         |trait Expected { def call(value: String): String }
         |
         |@toolMiddleware(name = "map")
         |final class MapParameters extends PresentedMiddleware.WithParameters[Map[String, Int]]
         |@toolMiddleware(name = "tuple-adapter")
         |final class TupleParameters
         |    extends PresentedMiddleware.AdapterWithParameters[ExpectedUnderlying, (String, Int)]
         |@universalToolMiddleware(name = "imported")
         |final class Imported extends UniversalToolMiddleware.WithParameters[ImportedParameters]
         |""".stripMargin
    )
    val content = CodegenPipeline
      .run(discover(source), Some("example"), rpcEnabled = true)
      .autoRegister
      .get
      .files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example_middleware.scala"))
      .get
      .content

    assert(content.contains("Map[String, Int]"), content)
    assert(content.contains("(String, Int)"), content)
    assert(content.contains("external.parameters.ImportedParameters"), content)
    assert(content.contains("registerTransparentWithParameters"), content)
    assert(content.contains("registerAdapterWithParameters"), content)
    assert(content.contains("registerUniversalWithParameters"), content)
  }

  test("pure universal middleware generates registration without agent or tool implementations") {
    val source = SourceDiscovery.SourceInput(
      "Universal.scala",
      """|package example.pure
         |import golem.runtime.annotations.universalToolMiddleware
         |
         |@universalToolMiddleware(name = "universal-only")
         |final class UniversalOnly extends golem.tool.UniversalToolMiddleware
         |""".stripMargin
    )
    val autoRegister = CodegenPipeline.run(discover(source), Some("example"), rpcEnabled = true).autoRegister.get
    val content      = autoRegister.files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example_pure.scala"))
      .get
      .content

    assertEquals(autoRegister.implCount, 1)
    assertEquals(autoRegister.packageCount, 1)
    assert(content.contains("import golem.runtime.autowire.ToolMiddlewareImplementation"), content)
    assert(content.contains("ToolMiddlewareImplementation.registerUniversal[example.pure.UniversalOnly]"), content)
    assert(!content.contains("AgentImplementation"), content)
    assert(!content.contains("ToolImplementation.registerClass"), content)
  }

  test("universal middleware surface changes invalidate auto-registration") {
    def generated(description: String): String = {
      val source = SourceDiscovery.SourceInput(
        "Universal.scala",
        s"""|package example.pure
            |import golem.runtime.annotations._
            |
            |@universalToolMiddleware(name = "universal-only")
            |@description("$description")
            |final class UniversalOnly extends golem.tool.UniversalToolMiddleware
            |""".stripMargin
      )
      CodegenPipeline
        .run(discover(source), Some("example"), rpcEnabled = false)
        .autoRegister
        .get
        .files
        .find(_.relativePath.endsWith("__GolemAutoRegister_example_pure.scala"))
        .get
        .content
    }

    assertNotEquals(generated("first"), generated("second"))
  }

  test("auto-register keeps a no-op initializer when no implementations remain") {
    val autoRegister = CodegenPipeline.run(discover(), Some("example"), rpcEnabled = false).autoRegister.get

    assertEquals(autoRegister.implCount, 0)
    assertEquals(autoRegister.packageCount, 0)
    assertEquals(
      autoRegister.files.map(_.relativePath),
      Seq("golem/runtime/__generated/autoregister/example/RegisterAgents.scala")
    )
    val initializer = autoRegister.files.head.content
    assert(initializer.contains("private var registered = false"), initializer)
    assert(initializer.contains("def main(): Unit = registerAll()"), initializer)
    assert(!initializer.contains("__GolemAutoRegister_"), initializer)
  }

  test("auto-register disambiguates package names with the same sanitized suffix") {
    val nested = SourceDiscovery.SourceInput(
      "Nested.scala",
      """|package example.a.b
         |import golem.runtime.annotations.universalToolMiddleware
         |@universalToolMiddleware(name = "nested")
         |final class Nested extends golem.tool.UniversalToolMiddleware
         |""".stripMargin
    )
    val underscored = SourceDiscovery.SourceInput(
      "Underscored.scala",
      """|package example.a_b
         |import golem.runtime.annotations.universalToolMiddleware
         |@universalToolMiddleware(name = "underscored")
         |final class Underscored extends golem.tool.UniversalToolMiddleware
         |""".stripMargin
    )
    val hashShaped = SourceDiscovery.SourceInput(
      "HashShaped.scala",
      """|package example.a_b_f90db42a12efee4ae48754aedbe534e7232876209a0e3714ae790604a97b41cf
         |import golem.runtime.annotations.universalToolMiddleware
         |@universalToolMiddleware(name = "hash-shaped")
         |final class HashShaped extends golem.tool.UniversalToolMiddleware
         |""".stripMargin
    )
    val autoRegister =
      CodegenPipeline
        .run(discover(nested, underscored, hashShaped), Some("example"), rpcEnabled = false)
        .autoRegister
        .get
    val packageFiles = autoRegister.files.filterNot(_.relativePath.endsWith("RegisterAgents.scala"))
    val initializer  = autoRegister.files.find(_.relativePath.endsWith("RegisterAgents.scala")).get.content

    assertEquals(packageFiles.size, 3)
    assertEquals(packageFiles.map(_.relativePath).distinct.size, 3)
    assertEquals(packageFiles.map(_.relativePath).map(_.contains('$')).count(identity), 2)
    assert(packageFiles.exists(_.content.contains("registerUniversal[example.a.b.Nested]")), packageFiles)
    assert(packageFiles.exists(_.content.contains("registerUniversal[example.a_b.Underscored]")), packageFiles)
    assert(
      packageFiles.exists(
        _.content.contains(
          "registerUniversal[example.a_b_f90db42a12efee4ae48754aedbe534e7232876209a0e3714ae790604a97b41cf.HashShaped]"
        )
      ),
      packageFiles
    )
    packageFiles.foreach { file =>
      val objectName = file.relativePath.split('/').last.stripSuffix(".scala")
      assertEquals(java.util.regex.Pattern.quote(objectName).r.findAllMatchIn(initializer).length, 1)
    }
  }

  test("auto-register source changes when tool definition version changes") {
    def source(version: String) = SourceDiscovery.SourceInput(
      "Grep.scala",
      s"""|package example
          |
          |import golem.runtime.annotations._
          |
          |@toolDefinition(version = "$version")
          |trait Grep {
          |  def grep(pattern: String): String
          |}
          |
          |@toolImplementation()
          |final class GrepImpl extends Grep {
          |  def grep(pattern: String): String = pattern
          |}
          |""".stripMargin
    )

    val originalAutoRegister = CodegenPipeline
      .run(discover(source("1.0.0")), Some("example"), rpcEnabled = false)
      .autoRegister
      .get
      .files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example.scala"))
      .get
      .content

    val updatedAutoRegister = CodegenPipeline
      .run(discover(source("1.0.1")), Some("example"), rpcEnabled = false)
      .autoRegister
      .get
      .files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example.scala"))
      .get
      .content

    assert(originalAutoRegister.contains("__golemSurfaceVersion"))
    assert(updatedAutoRegister.contains("__golemSurfaceVersion"))
    assertNotEquals(originalAutoRegister, updatedAutoRegister)
  }

  test("auto-register source changes when positional tool definition version changes") {
    def source(version: String) = SourceDiscovery.SourceInput(
      "Grep.scala",
      s"""|package example
          |
          |import golem.runtime.annotations._
          |
          |@toolDefinition("grep", "$version")
          |trait Grep {
          |  def grep(pattern: String): String
          |}
          |
          |@toolImplementation()
          |final class GrepImpl extends Grep {
          |  def grep(pattern: String): String = pattern
          |}
          |""".stripMargin
    )

    val originalAutoRegister = CodegenPipeline
      .run(discover(source("1.0.0")), Some("example"), rpcEnabled = false)
      .autoRegister
      .get
      .files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example.scala"))
      .get
      .content

    val updatedAutoRegister = CodegenPipeline
      .run(discover(source("1.0.1")), Some("example"), rpcEnabled = false)
      .autoRegister
      .get
      .files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example.scala"))
      .get
      .content

    assert(originalAutoRegister.contains("__golemSurfaceVersion"))
    assert(updatedAutoRegister.contains("__golemSurfaceVersion"))
    assertNotEquals(originalAutoRegister, updatedAutoRegister)
  }

  test("auto-register source changes when tool argument short option changes") {
    def source(short: Char) = SourceDiscovery.SourceInput(
      "Grep.scala",
      s"""|package example
          |
          |import golem.runtime.annotations._
          |
          |@toolDefinition(version = "1.0.0")
          |trait Grep {
          |  @arg("pattern", scope = "option", short = '$short')
          |  def grep(pattern: String): String
          |}
          |
          |@toolImplementation()
          |final class GrepImpl extends Grep {
          |  def grep(pattern: String): String = pattern
          |}
          |""".stripMargin
    )

    val originalAutoRegister = CodegenPipeline
      .run(discover(source('p')), Some("example"), rpcEnabled = false)
      .autoRegister
      .get
      .files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example.scala"))
      .get
      .content

    val updatedAutoRegister = CodegenPipeline
      .run(discover(source('q')), Some("example"), rpcEnabled = false)
      .autoRegister
      .get
      .files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example.scala"))
      .get
      .content

    assert(originalAutoRegister.contains("__golemSurfaceVersion"))
    assert(updatedAutoRegister.contains("__golemSurfaceVersion"))
    assertNotEquals(originalAutoRegister, updatedAutoRegister)
  }

  test("auto-register chooses tool trait when implementation has a base class") {
    val source = SourceDiscovery.SourceInput(
      "Grep.scala",
      """|package example
         |
         |import golem.runtime.annotations._
         |
         |abstract class ToolBase
         |
         |@toolDefinition(version = "1.0.0")
         |trait Grep {
         |  def grep(pattern: String): String
         |}
         |
         |@toolImplementation()
         |final class GrepImpl extends ToolBase with Grep {
         |  def grep(pattern: String): String = pattern
         |}
         |""".stripMargin
    )

    val result  = CodegenPipeline.run(discover(source), Some("example"), rpcEnabled = false)
    val content = result.autoRegister.get.files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example.scala"))
      .get
      .content

    assert(content.contains("ToolImplementation.registerClass[example.Grep, example.GrepImpl]"), content)
    assert(!content.contains("ToolImplementation.registerClass[ToolBase"), content)
  }

  test("auto-register ignores unrelated discovered tool traits when implementation has a same-named base class") {
    val unrelated = SourceDiscovery.SourceInput(
      "other/ToolBase.scala",
      """|package example.other
         |
         |import golem.runtime.annotations._
         |
         |@toolDefinition(version = "1.0.0")
         |trait ToolBase {
         |  def unrelated(): String
         |}
         |""".stripMargin
    )

    val impl = SourceDiscovery.SourceInput(
      "impl/Grep.scala",
      """|package example.impl
         |
         |import golem.runtime.annotations._
         |
         |abstract class ToolBase
         |
         |@toolDefinition(version = "1.0.0")
         |trait Grep {
         |  def grep(pattern: String): String
         |}
         |
         |@toolImplementation()
         |final class GrepImpl extends ToolBase with Grep {
         |  def grep(pattern: String): String = pattern
         |}
         |""".stripMargin
    )

    val result  = CodegenPipeline.run(discover(unrelated, impl), Some("example"), rpcEnabled = false)
    val content = result.autoRegister.get.files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example_impl.scala"))
      .get
      .content

    assert(content.contains("ToolImplementation.registerClass[example.impl.Grep, example.impl.GrepImpl]"), content)
    assert(!content.contains("ToolImplementation.registerClass[other.ToolBase"), content)
  }

  test("auto-register source changes when tool result formatter metadata changes") {
    def source(defaultFormatter: String) = SourceDiscovery.SourceInput(
      "Grep.scala",
      s"""|package example
          |
          |import golem.runtime.annotations._
          |
          |@toolDefinition(version = "1.0.0")
          |trait Grep {
          |  @result(formatters = Array("human", "json"), default = "$defaultFormatter")
          |  def grep(pattern: String): String
          |}
          |
          |@toolImplementation()
          |final class GrepImpl extends Grep {
          |  def grep(pattern: String): String = pattern
          |}
          |""".stripMargin
    )

    val humanAutoRegister = CodegenPipeline
      .run(discover(source("human")), Some("example"), rpcEnabled = false)
      .autoRegister
      .get
      .files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example.scala"))
      .get
      .content

    val jsonAutoRegister = CodegenPipeline
      .run(discover(source("json")), Some("example"), rpcEnabled = false)
      .autoRegister
      .get
      .files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example.scala"))
      .get
      .content

    assert(humanAutoRegister.contains("__golemSurfaceVersion"))
    assert(jsonAutoRegister.contains("__golemSurfaceVersion"))
    assertNotEquals(humanAutoRegister, jsonAutoRegister)
  }

  test("auto-register source changes when tool constraint metadata changes") {
    def source(requiredArg: String) = SourceDiscovery.SourceInput(
      "Grep.scala",
      s"""|package example
          |
          |import golem.runtime.annotations._
          |
          |@toolDefinition(version = "1.0.0")
          |trait Grep {
          |  @arg("pattern", scope = "option")
          |  @arg("mode", scope = "option")
          |  @constraint(requiresAll = Array("$requiredArg"))
          |  def grep(pattern: Option[String], mode: Option[String]): String
          |}
          |
          |@toolImplementation()
          |final class GrepImpl extends Grep {
          |  def grep(pattern: Option[String], mode: Option[String]): String = pattern.orElse(mode).getOrElse("")
          |}
          |""".stripMargin
    )

    val patternAutoRegister = CodegenPipeline
      .run(discover(source("pattern")), Some("example"), rpcEnabled = false)
      .autoRegister
      .get
      .files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example.scala"))
      .get
      .content

    val modeAutoRegister = CodegenPipeline
      .run(discover(source("mode")), Some("example"), rpcEnabled = false)
      .autoRegister
      .get
      .files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example.scala"))
      .get
      .content

    assert(patternAutoRegister.contains("__golemSurfaceVersion"))
    assert(modeAutoRegister.contains("__golemSurfaceVersion"))
    assertNotEquals(patternAutoRegister, modeAutoRegister)
  }

  test("auto-register source changes when tool command annotations metadata changes") {
    def source(readOnly: Boolean) = SourceDiscovery.SourceInput(
      "Grep.scala",
      s"""|package example
          |
          |import golem.runtime.annotations._
          |
          |@toolDefinition(version = "1.0.0")
          |trait Grep {
          |  @annotations(readOnly = $readOnly, destructive = ${!readOnly})
          |  def grep(pattern: String): String
          |}
          |
          |@toolImplementation()
          |final class GrepImpl extends Grep {
          |  def grep(pattern: String): String = pattern
          |}
          |""".stripMargin
    )

    val readOnlyAutoRegister = CodegenPipeline
      .run(discover(source(readOnly = true)), Some("example"), rpcEnabled = false)
      .autoRegister
      .get
      .files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example.scala"))
      .get
      .content

    val destructiveAutoRegister = CodegenPipeline
      .run(discover(source(readOnly = false)), Some("example"), rpcEnabled = false)
      .autoRegister
      .get
      .files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example.scala"))
      .get
      .content

    assert(readOnlyAutoRegister.contains("__golemSurfaceVersion"))
    assert(destructiveAutoRegister.contains("__golemSurfaceVersion"))
    assertNotEquals(readOnlyAutoRegister, destructiveAutoRegister)
  }

  test("auto-register source changes when tool method documentation changes") {
    def source(doc: String) = SourceDiscovery.SourceInput(
      "Grep.scala",
      s"""|package example
          |
          |import golem.runtime.annotations._
          |
          |@toolDefinition(version = "1.0.0")
          |trait Grep {
          |  /** $doc */
          |  def grep(pattern: String): String
          |}
          |
          |@toolImplementation()
          |final class GrepImpl extends Grep {
          |  def grep(pattern: String): String = pattern
          |}
          |""".stripMargin
    )

    val firstDocAutoRegister = CodegenPipeline
      .run(discover(source("Search for a regex pattern.")), Some("example"), rpcEnabled = false)
      .autoRegister
      .get
      .files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example.scala"))
      .get
      .content

    val secondDocAutoRegister = CodegenPipeline
      .run(discover(source("Find matching lines in input files.")), Some("example"), rpcEnabled = false)
      .autoRegister
      .get
      .files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example.scala"))
      .get
      .content

    assert(firstDocAutoRegister.contains("__golemSurfaceVersion"))
    assert(secondDocAutoRegister.contains("__golemSurfaceVersion"))
    assertNotEquals(firstDocAutoRegister, secondDocAutoRegister)
  }

  test("auto-register source changes when subtree tool command metadata changes") {
    def sources(childCommand: String) = Seq(
      SourceDiscovery.SourceInput(
        "Root.scala",
        """|package example
           |
           |import golem.runtime.annotations._
           |
           |@toolDefinition(version = "1.0.0")
           |trait Root {
           |  def child(): Child
           |}
           |
           |@toolImplementation()
           |final class RootImpl extends Root {
           |  def child(): Child = ???
           |}
           |""".stripMargin
      ),
      SourceDiscovery.SourceInput(
        "Child.scala",
        s"""|package example
            |
            |import golem.runtime.annotations._
            |
            |@toolDefinition(version = "1.0.0")
            |trait Child {
            |  @command(name = "$childCommand")
            |  def run(pattern: String): String
            |}
            |""".stripMargin
      )
    )

    def generated(childCommand: String) = CodegenPipeline
      .run(SourceDiscovery.discover(sources(childCommand)), Some("example"), rpcEnabled = false)
      .autoRegister
      .get
      .files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example.scala"))
      .get
      .content

    assertNotEquals(generated("run"), generated("execute"))
  }

  test("auto-register source changes when separate tool error metadata changes") {
    def sources(exitCode: Int) = Seq(
      SourceDiscovery.SourceInput(
        "Grep.scala",
        """|package example
           |
           |import golem.runtime.annotations._
           |
           |@toolDefinition(version = "1.0.0")
           |trait Grep {
           |  def grep(pattern: String): Either[GrepError, String]
           |}
           |
           |@toolImplementation()
           |final class GrepImpl extends Grep {
           |  def grep(pattern: String): Either[GrepError, String] = Right(pattern)
           |}
           |""".stripMargin
      ),
      SourceDiscovery.SourceInput(
        "GrepError.scala",
        s"""|package example
            |
            |import golem.runtime.annotations._
            |
            |enum GrepError {
            |  @error(kind = "usage-error", exitCode = $exitCode)
            |  case BadPattern
            |}
            |""".stripMargin
      )
    )

    def generated(exitCode: Int) = CodegenPipeline
      .run(SourceDiscovery.discover(sources(exitCode)), Some("example"), rpcEnabled = false)
      .autoRegister
      .get
      .files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example.scala"))
      .get
      .content

    assertNotEquals(generated(64), generated(65))
  }

  test("auto-register resolves imported tool trait package") {
    val api = SourceDiscovery.SourceInput(
      "api/Grep.scala",
      """|package example.api
         |
         |import golem.runtime.annotations._
         |
         |@toolDefinition(version = "1.0.0")
         |trait Grep {
         |  def grep(pattern: String): String
         |}
         |""".stripMargin
    )

    val impl = SourceDiscovery.SourceInput(
      "impl/GrepImpl.scala",
      """|package example.impl
         |
         |import golem.runtime.annotations._
         |import example.api.Grep
         |
         |@toolImplementation()
         |final class GrepImpl extends Grep {
         |  def grep(pattern: String): String = pattern
         |}
         |""".stripMargin
    )

    val result  = CodegenPipeline.run(discover(api, impl), Some("example"), rpcEnabled = false)
    val content = result.autoRegister.get.files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example_impl.scala"))
      .get
      .content

    assert(content.contains("ToolImplementation.registerClass[example.api.Grep, example.impl.GrepImpl]"), content)
  }

  test("auto-register preserves named import for external tool trait") {
    val impl = SourceDiscovery.SourceInput(
      "impl/GrepImpl.scala",
      """|package example.impl
         |
         |import golem.runtime.annotations._
         |import external.api.Grep
         |
         |@toolImplementation()
         |final class GrepImpl extends Grep {
         |  def grep(pattern: String): String = pattern
         |}
         |""".stripMargin
    )

    val result  = CodegenPipeline.run(discover(impl), Some("example"), rpcEnabled = false)
    val content = result.autoRegister.get.files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example_impl.scala"))
      .get
      .content

    assert(content.contains("ToolImplementation.registerClass[external.api.Grep, example.impl.GrepImpl]"), content)
    assert(!content.contains("ToolImplementation.registerClass[example.impl.Grep"), content)
  }

  test("auto-register resolves relative imported tool trait before root package collision") {
    val rootApi = SourceDiscovery.SourceInput(
      "root-api/Grep.scala",
      """|package api
         |
         |import golem.runtime.annotations._
         |
         |@toolDefinition(version = "1.0.0")
         |trait Grep {
         |  def rootOnly(): String
         |}
         |""".stripMargin
    )

    val nestedApi = SourceDiscovery.SourceInput(
      "example/api/Grep.scala",
      """|package example.api
         |
         |import golem.runtime.annotations._
         |
         |@toolDefinition(version = "1.0.0")
         |trait Grep {
         |  def nestedOnly(): String
         |}
         |""".stripMargin
    )

    val impl = SourceDiscovery.SourceInput(
      "example/impl/GrepImpl.scala",
      """|package example
         |package impl
         |
         |import golem.runtime.annotations._
         |import api.Grep
         |
         |@toolImplementation()
         |final class GrepImpl extends Grep {
         |  def nestedOnly(): String = "ok"
         |}
         |""".stripMargin
    )

    val result  = CodegenPipeline.run(discover(rootApi, nestedApi, impl), Some("example"), rpcEnabled = false)
    val content = result.autoRegister.get.files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example_impl.scala"))
      .get
      .content

    assert(content.contains("ToolImplementation.registerClass[example.api.Grep, example.impl.GrepImpl]"), content)
    assert(!content.contains("ToolImplementation.registerClass[api.Grep"), content)
  }

  test("auto-register resolves relatively imported tool trait package from nested package") {
    val api = SourceDiscovery.SourceInput(
      "api/Grep.scala",
      """|package example.api
         |
         |import golem.runtime.annotations._
         |
         |@toolDefinition(version = "1.0.0")
         |trait Grep {
         |  def grep(pattern: String): String
         |}
         |""".stripMargin
    )

    val other = SourceDiscovery.SourceInput(
      "other/Grep.scala",
      """|package example.other
         |
         |import golem.runtime.annotations._
         |
         |@toolDefinition(version = "1.0.0")
         |trait Grep {
         |  def other(pattern: String): String
         |}
         |""".stripMargin
    )

    val impl = SourceDiscovery.SourceInput(
      "impl/GrepImpl.scala",
      """|package example
         |package impl
         |
         |import golem.runtime.annotations._
         |import api.Grep
         |
         |@toolImplementation()
         |final class GrepImpl extends Grep {
         |  def grep(pattern: String): String = pattern
         |}
         |""".stripMargin
    )

    val result  = CodegenPipeline.run(discover(api, other, impl), Some("example"), rpcEnabled = false)
    val content = result.autoRegister.get.files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example_impl.scala"))
      .get
      .content

    assert(content.contains("ToolImplementation.registerClass[example.api.Grep, example.impl.GrepImpl]"), content)
  }

  test("auto-register resolves tool trait through an imported package qualifier") {
    val api = SourceDiscovery.SourceInput(
      "api/Grep.scala",
      """|package example.api
         |
         |import golem.runtime.annotations._
         |
         |@toolDefinition(version = "1.0.0")
         |trait Grep {
         |  def grep(pattern: String): String
         |}
         |""".stripMargin
    )

    val other = SourceDiscovery.SourceInput(
      "other/Grep.scala",
      """|package example.other
         |
         |import golem.runtime.annotations._
         |
         |@toolDefinition(version = "1.0.0")
         |trait Grep {
         |  def other(pattern: String): String
         |}
         |""".stripMargin
    )

    val impl = SourceDiscovery.SourceInput(
      "impl/GrepImpl.scala",
      """|package example.impl
         |
         |import golem.runtime.annotations._
         |import example.api
         |
         |@toolImplementation()
         |final class GrepImpl extends api.Grep {
         |  def grep(pattern: String): String = pattern
         |}
         |""".stripMargin
    )

    val result  = CodegenPipeline.run(discover(api, other, impl), Some("example"), rpcEnabled = false)
    val content = result.autoRegister.get.files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example_impl.scala"))
      .get
      .content

    assert(content.contains("ToolImplementation.registerClass[example.api.Grep, example.impl.GrepImpl]"), content)
  }

  test("auto-register preserves imported package qualifier for external tool trait") {
    val impl = SourceDiscovery.SourceInput(
      "impl/GrepImpl.scala",
      """|package example.impl
         |
         |import golem.runtime.annotations._
         |import external.api
         |
         |@toolImplementation()
         |final class GrepImpl extends api.Grep {
         |  def grep(pattern: String): String = pattern
         |}
         |""".stripMargin
    )

    val result  = CodegenPipeline.run(discover(impl), Some("example"), rpcEnabled = false)
    val content = result.autoRegister.get.files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example_impl.scala"))
      .get
      .content

    assert(content.contains("ToolImplementation.registerClass[external.api.Grep, example.impl.GrepImpl]"), content)
    assert(!content.contains("ToolImplementation.registerClass[api.Grep"), content)
  }

  test("auto-register resolves relative package-qualified tool trait parent") {
    val api = SourceDiscovery.SourceInput(
      "api/Grep.scala",
      """|package example.api
         |
         |import golem.runtime.annotations._
         |
         |@toolDefinition(version = "1.0.0")
         |trait Grep {
         |  def grep(pattern: String): String
         |}
         |""".stripMargin
    )

    val other = SourceDiscovery.SourceInput(
      "other/Grep.scala",
      """|package example.other
         |
         |import golem.runtime.annotations._
         |
         |@toolDefinition(version = "1.0.0")
         |trait Grep {
         |  def other(pattern: String): String
         |}
         |""".stripMargin
    )

    val impl = SourceDiscovery.SourceInput(
      "impl/GrepImpl.scala",
      """|package example
         |package impl
         |
         |import golem.runtime.annotations._
         |
         |@toolImplementation()
         |final class GrepImpl extends api.Grep {
         |  def grep(pattern: String): String = pattern
         |}
         |""".stripMargin
    )

    val result  = CodegenPipeline.run(discover(api, other, impl), Some("example"), rpcEnabled = false)
    val content = result.autoRegister.get.files
      .map(file => s"${file.relativePath}\n${file.content}")
      .mkString("\n---\n")

    assert(
      content.contains("ToolImplementation.registerClass[example.api.Grep, example.impl.GrepImpl]"),
      s"generated auto-register files:\n$content"
    )
  }

  test("auto-register resolves imported tool trait when another discovered trait has the same name") {
    val api = SourceDiscovery.SourceInput(
      "api/Grep.scala",
      """|package example.api
         |
         |import golem.runtime.annotations._
         |
         |@toolDefinition(version = "1.0.0")
         |trait Grep {
         |  def grep(pattern: String): String
         |}
         |""".stripMargin
    )

    val other = SourceDiscovery.SourceInput(
      "other/Grep.scala",
      """|package example.other
         |
         |import golem.runtime.annotations._
         |
         |@toolDefinition(version = "1.0.0")
         |trait Grep {
         |  def grep(pattern: String): String
         |}
         |""".stripMargin
    )

    val impl = SourceDiscovery.SourceInput(
      "impl/GrepImpl.scala",
      """|package example.impl
         |
         |import golem.runtime.annotations._
         |import example.api.Grep
         |
         |@toolImplementation()
         |final class GrepImpl extends Grep {
         |  def grep(pattern: String): String = pattern
         |}
         |""".stripMargin
    )

    val result  = CodegenPipeline.run(discover(api, other, impl), Some("example"), rpcEnabled = false)
    val content = result.autoRegister.get.files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example_impl.scala"))
      .get
      .content

    assert(content.contains("ToolImplementation.registerClass[example.api.Grep, example.impl.GrepImpl]"), content)
  }

  test("auto-register keeps local tool trait precedence over an imported trait with the same name") {
    val api = SourceDiscovery.SourceInput(
      "api/Grep.scala",
      """|package example.api
         |
         |import golem.runtime.annotations._
         |
         |@toolDefinition(version = "1.0.0")
         |trait Grep {
         |  def api(pattern: String): String
         |}
         |""".stripMargin
    )

    val local = SourceDiscovery.SourceInput(
      "impl/Grep.scala",
      """|package example.impl
         |
         |import golem.runtime.annotations._
         |
         |@toolDefinition(version = "1.0.0")
         |trait Grep {
         |  def local(pattern: String): String
         |}
         |""".stripMargin
    )

    val impl = SourceDiscovery.SourceInput(
      "impl/GrepImpl.scala",
      """|package example.impl
         |
         |import golem.runtime.annotations._
         |import example.api.Grep
         |
         |@toolImplementation()
         |final class GrepImpl extends Grep {
         |  def local(pattern: String): String = pattern
         |}
         |""".stripMargin
    )

    val result  = CodegenPipeline.run(discover(api, local, impl), Some("example"), rpcEnabled = false)
    val content = result.autoRegister.get.files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example_impl.scala"))
      .get
      .content

    assert(content.contains("ToolImplementation.registerClass[example.impl.Grep, example.impl.GrepImpl]"), content)
  }

  test("auto-register resolves wildcard-imported tool trait when another discovered trait has the same name") {
    val api = SourceDiscovery.SourceInput(
      "api/Grep.scala",
      """|package example.api
         |
         |import golem.runtime.annotations._
         |
         |@toolDefinition(version = "1.0.0")
         |trait Grep {
         |  def grep(pattern: String): String
         |}
         |""".stripMargin
    )

    val other = SourceDiscovery.SourceInput(
      "other/Grep.scala",
      """|package example.other
         |
         |import golem.runtime.annotations._
         |
         |@toolDefinition(version = "1.0.0")
         |trait Grep {
         |  def other(pattern: String): String
         |}
         |""".stripMargin
    )

    val impl = SourceDiscovery.SourceInput(
      "impl/GrepImpl.scala",
      """|package example.impl
         |
         |import golem.runtime.annotations._
         |import example.api._
         |
         |@toolImplementation()
         |final class GrepImpl extends Grep {
         |  def grep(pattern: String): String = pattern
         |}
         |""".stripMargin
    )

    val result  = CodegenPipeline.run(discover(api, other, impl), Some("example"), rpcEnabled = false)
    val content = result.autoRegister.get.files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example_impl.scala"))
      .get
      .content

    assert(content.contains("ToolImplementation.registerClass[example.api.Grep, example.impl.GrepImpl]"), content)
  }

  test("auto-register honors wildcard import exclusions when resolving tool traits") {
    val api = SourceDiscovery.SourceInput(
      "api/Grep.scala",
      """|package example.api
         |
         |import golem.runtime.annotations._
         |
         |@toolDefinition(version = "1.0.0")
         |trait Grep {
         |  def api(pattern: String): String
         |}
         |""".stripMargin
    )

    val other = SourceDiscovery.SourceInput(
      "other/Grep.scala",
      """|package example.other
         |
         |import golem.runtime.annotations._
         |
         |@toolDefinition(version = "1.0.0")
         |trait Grep {
         |  def other(pattern: String): String
         |}
         |""".stripMargin
    )

    val impl = SourceDiscovery.SourceInput(
      "impl/GrepImpl.scala",
      """|package example.impl
         |
         |import golem.runtime.annotations._
         |import example.api.{Grep => _, _}
         |import example.other._
         |
         |@toolImplementation()
         |final class GrepImpl extends Grep {
         |  def other(pattern: String): String = pattern
         |}
         |""".stripMargin
    )

    val result  = CodegenPipeline.run(discover(api, other, impl), Some("example"), rpcEnabled = false)
    val content = result.autoRegister.get.files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example_impl.scala"))
      .get
      .content

    assert(content.contains("ToolImplementation.registerClass[example.other.Grep, example.impl.GrepImpl]"), content)
  }

  test("auto-register honors wildcard import renamed selectors when resolving tool traits") {
    val api = SourceDiscovery.SourceInput(
      "api/Grep.scala",
      """|package example.api
         |
         |import golem.runtime.annotations._
         |
         |@toolDefinition(version = "1.0.0")
         |trait Grep {
         |  def api(pattern: String): String
         |}
         |""".stripMargin
    )

    val other = SourceDiscovery.SourceInput(
      "other/Grep.scala",
      """|package example.other
         |
         |import golem.runtime.annotations._
         |
         |@toolDefinition(version = "1.0.0")
         |trait Grep {
         |  def other(pattern: String): String
         |}
         |""".stripMargin
    )

    val impl = SourceDiscovery.SourceInput(
      "impl/GrepImpl.scala",
      """|package example.impl
         |
         |import golem.runtime.annotations._
         |import example.api.{Grep => ApiGrep, _}
         |import example.other._
         |
         |@toolImplementation()
         |final class GrepImpl extends Grep {
         |  def other(pattern: String): String = pattern
         |}
         |""".stripMargin
    )

    val result  = CodegenPipeline.run(discover(api, other, impl), Some("example"), rpcEnabled = false)
    val content = result.autoRegister.get.files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example_impl.scala"))
      .get
      .content

    assert(content.contains("ToolImplementation.registerClass[example.other.Grep, example.impl.GrepImpl]"), content)
  }

  test("auto-register source changes when root-qualified tool definition version changes") {
    def source(version: String) = Seq(
      SourceDiscovery.SourceInput(
        "api/Grep.scala",
        s"""|package example.api
            |
            |import golem.runtime.annotations._
            |
            |@toolDefinition(version = "$version")
            |trait Grep {
            |  def grep(pattern: String): String
            |}
            |""".stripMargin
      ),
      SourceDiscovery.SourceInput(
        "impl/GrepImpl.scala",
        """|package example.impl
           |
           |import golem.runtime.annotations._
           |
           |@toolImplementation()
           |final class GrepImpl extends _root_.example.api.Grep {
           |  def grep(pattern: String): String = pattern
           |}
           |""".stripMargin
      )
    )

    val originalAutoRegister = CodegenPipeline
      .run(SourceDiscovery.discover(source("1.0.0")), Some("example"), rpcEnabled = false)
      .autoRegister
      .get
      .files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example_impl.scala"))
      .get
      .content

    val updatedAutoRegister = CodegenPipeline
      .run(SourceDiscovery.discover(source("1.0.1")), Some("example"), rpcEnabled = false)
      .autoRegister
      .get
      .files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example_impl.scala"))
      .get
      .content

    assert(originalAutoRegister.contains("__golemSurfaceVersion"))
    assert(updatedAutoRegister.contains("__golemSurfaceVersion"))
    assertNotEquals(originalAutoRegister, updatedAutoRegister)
  }

  test("auto-register does not expand imports inside root-qualified tool trait parent") {
    val api = SourceDiscovery.SourceInput(
      "api/Grep.scala",
      """|package api
         |
         |import golem.runtime.annotations._
         |
         |@toolDefinition(version = "1.0.0")
         |trait Grep {
         |  def grep(pattern: String): String
         |}
         |""".stripMargin
    )

    val impl = SourceDiscovery.SourceInput(
      "impl/GrepImpl.scala",
      """|package example.impl
         |
         |import golem.runtime.annotations._
         |import external.api
         |
         |@toolImplementation()
         |final class GrepImpl extends _root_.api.Grep {
         |  def grep(pattern: String): String = pattern
         |}
         |""".stripMargin
    )

    val result  = CodegenPipeline.run(discover(api, impl), Some("example"), rpcEnabled = false)
    val content = result.autoRegister.get.files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example_impl.scala"))
      .get
      .content

    assert(content.contains("ToolImplementation.registerClass[api.Grep, example.impl.GrepImpl]"), content)
    assert(!content.contains("ToolImplementation.registerClass[external.api.Grep"), content)
  }

  test("auto-register resolves root-qualified tool trait parent from root package before relative package collision") {
    val rootApi = SourceDiscovery.SourceInput(
      "root-api/Grep.scala",
      """|package api
         |
         |import golem.runtime.annotations._
         |
         |@toolDefinition(version = "1.0.0")
         |trait Grep {
         |  def root(pattern: String): String
         |}
         |""".stripMargin
    )

    val relativeApi = SourceDiscovery.SourceInput(
      "relative-api/Grep.scala",
      """|package example.api
         |
         |import golem.runtime.annotations._
         |
         |@toolDefinition(version = "1.0.0")
         |trait Grep {
         |  def relative(pattern: String): String
         |}
         |""".stripMargin
    )

    val impl = SourceDiscovery.SourceInput(
      "impl/GrepImpl.scala",
      """|package example.impl
         |
         |import golem.runtime.annotations._
         |
         |@toolImplementation()
         |final class GrepImpl extends _root_.api.Grep {
         |  def root(pattern: String): String = pattern
         |}
         |""".stripMargin
    )

    val result  = CodegenPipeline.run(discover(rootApi, relativeApi, impl), Some("example"), rpcEnabled = false)
    val content = result.autoRegister.get.files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example_impl.scala"))
      .get
      .content

    assert(content.contains("ToolImplementation.registerClass[api.Grep, example.impl.GrepImpl]"), content)
    assert(!content.contains("ToolImplementation.registerClass[example.api.Grep"), content)
  }

  test("auto-register preserves root-qualified imported package qualifier before relative collision") {
    val rootApi = SourceDiscovery.SourceInput(
      "root-api/Grep.scala",
      """|package api
         |
         |import golem.runtime.annotations._
         |
         |@toolDefinition(version = "1.0.0")
         |trait Grep {
         |  def root(pattern: String): String
         |}
         |""".stripMargin
    )

    val relativeApi = SourceDiscovery.SourceInput(
      "relative-api/Grep.scala",
      """|package example.api
         |
         |import golem.runtime.annotations._
         |
         |@toolDefinition(version = "1.0.0")
         |trait Grep {
         |  def relative(pattern: String): String
         |}
         |""".stripMargin
    )

    val impl = SourceDiscovery.SourceInput(
      "impl/GrepImpl.scala",
      """|package example.impl
         |
         |import golem.runtime.annotations._
         |import _root_.api
         |
         |@toolImplementation()
         |final class GrepImpl extends api.Grep {
         |  def root(pattern: String): String = pattern
         |}
         |""".stripMargin
    )

    val result  = CodegenPipeline.run(discover(rootApi, relativeApi, impl), Some("example"), rpcEnabled = false)
    val content = result.autoRegister.get.files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example_impl.scala"))
      .get
      .content

    assert(content.contains("ToolImplementation.registerClass[api.Grep, example.impl.GrepImpl]"), content)
    assert(!content.contains("ToolImplementation.registerClass[example.api.Grep"), content)
  }

  test("auto-register chooses agent trait when implementation has a base class") {
    val source = SourceDiscovery.SourceInput(
      "Agent.scala",
      """|package example
         |
         |abstract class AgentBase
         |
         |@agentDefinition()
         |trait CounterAgent {
         |  class Id()
         |  def increment(): Int
         |}
         |
         |@agentImplementation()
         |final class CounterAgentImpl extends AgentBase with CounterAgent {
         |  def increment(): Int = 1
         |}
         |""".stripMargin
    )

    val result  = CodegenPipeline.run(discover(source), Some("example"), rpcEnabled = false)
    val content = result.autoRegister.get.files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example.scala"))
      .get
      .content

    assert(
      content.contains("AgentImplementation.registerClass[example.CounterAgent, example.CounterAgentImpl]"),
      content
    )
    assert(!content.contains("AgentImplementation.registerClass[AgentBase"), content)
  }

  test("auto-register resolves wildcard-imported agent trait when another discovered trait has the same name") {
    val api = SourceDiscovery.SourceInput(
      "api/CounterAgent.scala",
      """|package example.api
         |
         |@agentDefinition()
         |trait CounterAgent {
         |  class Id()
         |  def increment(): Int
         |}
         |""".stripMargin
    )

    val other = SourceDiscovery.SourceInput(
      "other/CounterAgent.scala",
      """|package example.other
         |
         |@agentDefinition()
         |trait CounterAgent {
         |  class Id()
         |  def other(): Int
         |}
         |""".stripMargin
    )

    val impl = SourceDiscovery.SourceInput(
      "impl/CounterAgentImpl.scala",
      """|package example.impl
         |
         |import example.api._
         |
         |@agentImplementation()
         |final class CounterAgentImpl extends CounterAgent {
         |  def increment(): Int = 1
         |}
         |""".stripMargin
    )

    val result  = CodegenPipeline.run(discover(api, other, impl), Some("example"), rpcEnabled = false)
    val content = result.autoRegister.get.files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example_impl.scala"))
      .get
      .content

    assert(
      content.contains("AgentImplementation.registerClass[example.api.CounterAgent, example.impl.CounterAgentImpl]"),
      content
    )
  }

  test("auto-register source changes when root-qualified agent definition changes") {
    def source(extraMethod: String) = Seq(
      SourceDiscovery.SourceInput(
        "api/CounterAgent.scala",
        s"""|package example.api
            |
            |@agentDefinition()
            |trait CounterAgent {
            |  class Id()
            |  def increment(): Int
            |$extraMethod
            |}
            |""".stripMargin
      ),
      SourceDiscovery.SourceInput(
        "impl/CounterAgentImpl.scala",
        """|package example.impl
           |
           |@agentImplementation()
           |final class CounterAgentImpl extends _root_.example.api.CounterAgent {
           |  def increment(): Int = 1
           |}
           |""".stripMargin
      )
    )

    val originalAutoRegister = CodegenPipeline
      .run(SourceDiscovery.discover(source("")), Some("example"), rpcEnabled = false)
      .autoRegister
      .get
      .files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example_impl.scala"))
      .get
      .content

    val updatedAutoRegister = CodegenPipeline
      .run(SourceDiscovery.discover(source("  def decrement(): Int")), Some("example"), rpcEnabled = false)
      .autoRegister
      .get
      .files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example_impl.scala"))
      .get
      .content

    assert(originalAutoRegister.contains("__golemSurfaceVersion"))
    assert(updatedAutoRegister.contains("__golemSurfaceVersion"))
    assertNotEquals(originalAutoRegister, updatedAutoRegister)
  }

  test("pipeline with only auto-register") {
    val discovered = discover(agentSource)
    val result     = CodegenPipeline.run(discovered, Some("example"), rpcEnabled = false)

    assert(result.autoRegister.isDefined)
    assert(result.rpc.files.isEmpty)
  }

  test("pipeline with only rpc enabled") {
    val discovered = discover(agentSource)
    val result     = CodegenPipeline.run(discovered, None, rpcEnabled = true)

    assert(result.autoRegister.isEmpty)
    assert(result.rpc.files.nonEmpty)
  }

  test("pipeline with nothing enabled") {
    val discovered = discover(agentSource)
    val result     = CodegenPipeline.run(discovered, None, rpcEnabled = false)

    assert(result.autoRegister.isEmpty)
    assert(result.rpc.files.isEmpty)
  }

  test("pipeline emits typed middleware projections with ordinary tool clients") {
    val discovered = discover(toolSource)
    val result     = CodegenPipeline.run(discovered, None, rpcEnabled = true)

    assertEquals(
      result.rpc.files.map(_.relativePath),
      Seq("example/GrepCallProjection.scala", "example/GrepClient.scala", "example/GrepMiddleware.scala")
    )
    assert(result.rpc.files.last.content.contains("trait GrepUnderlying"))
    assert(
      result.rpc.files.last.content.contains("trait GrepMiddleware extends GrepMiddleware.Adapter[GrepUnderlying]")
    )
  }

  test("pipeline rejects an existing object that collides with the generated call projection") {
    val source = SourceDiscovery.SourceInput(
      "ProjectionCollision.scala",
      """|package example
         |import golem.runtime.annotations._
         |@toolDefinition(name = "grep")
         |trait Grep { def run(): String }
         |object GrepCallProjection
         |""".stripMargin
    )

    val error = intercept[CodegenPipeline.PipelineException] {
      CodegenPipeline.run(discover(source), None, rpcEnabled = true)
    }
    assert(error.getMessage.contains("GrepCallProjection"), error.getMessage)
  }

  test("pipeline rejects ambiguous flattened middleware methods") {
    val source = SourceDiscovery.SourceInput(
      "Collision.scala",
      """|package example
         |import golem.runtime.annotations._
         |@toolDefinition(name = "root")
         |trait Root {
         |  def first(): First
         |  def second(): Second
         |}
         |@toolDefinition(name = "first")
         |trait First { def run(): String }
         |@toolDefinition(name = "second")
         |trait Second { def run(): String }
         |""".stripMargin
    )

    val error = intercept[CodegenPipeline.PipelineException] {
      CodegenPipeline.run(discover(source), None, rpcEnabled = true)
    }
    assert(error.getMessage.contains("first run"), error.getMessage)
    assert(error.getMessage.contains("second run"), error.getMessage)
  }

  test("pipeline rejects middleware subtree cycles with path and trait cycle") {
    val source = SourceDiscovery.SourceInput(
      "Cycle.scala",
      """|package example
         |import golem.runtime.annotations._
         |@toolDefinition(name = "a")
         |trait A { def b(): B }
         |@toolDefinition(name = "b")
         |trait B { def a(): A }
         |""".stripMargin
    )

    val error = intercept[CodegenPipeline.PipelineException] {
      CodegenPipeline.run(discover(source), None, rpcEnabled = true)
    }
    assert(error.getMessage.contains("subtree cycle"), error.getMessage)
    assert(error.getMessage.contains("b a"), error.getMessage)
    assert(error.getMessage.contains("example.A -> example.B -> example.A"), error.getMessage)
  }

  test("pipeline rejects middleware parameters in the generated internal namespace") {
    val source = SourceDiscovery.SourceInput(
      "Reserved.scala",
      """|package example
         |import golem.runtime.annotations._
         |@toolDefinition(name = "reserved")
         |trait Reserved { def call(__golemInput: String): String }
         |""".stripMargin
    )

    val error = intercept[CodegenPipeline.PipelineException] {
      CodegenPipeline.run(discover(source), None, rpcEnabled = true)
    }
    assert(error.getMessage.contains("parameter name `__golemInput` is reserved"), error.getMessage)
  }

  test("pipeline converts discovery methods to IR with contextParams") {
    val source = SourceDiscovery.SourceInput(
      "Agent.scala",
      """|package example
         |
         |@agentDefinition()
         |trait MyAgent {
         |  class Id()
         |  def process(caller: InvocationContext, data: String): String
         |}
         |""".stripMargin
    )

    val discovered = discover(source)
    val result     = CodegenPipeline.run(discovered, None, rpcEnabled = true)

    assert(result.rpc.files.nonEmpty)
    val content = result.rpc.files.head.content
    // InvocationContext param should be filtered out
    assert(
      content.contains("def apply(data: String, signal: _root_.golem.CancellationSignal"),
      s"missing filtered apply in:\n$content"
    )
    assert(!content.contains("caller: InvocationContext"), s"context param should be filtered:\n$content")
  }

  private def rpcClient(source: String): String = {
    val result =
      CodegenPipeline.run(discover(SourceDiscovery.SourceInput("Agent.scala", source)), None, rpcEnabled = true)
    assertEquals(result.rpc.files.size, 1)
    result.rpc.files.head.content
  }

  test("rpc client carries an explicit import of a type used in a signature") {
    val content = rpcClient(
      """|package example
         |
         |import java.util.UUID
         |import scala.concurrent.Future
         |
         |@agentDefinition()
         |trait Users {
         |  class Id(val tenant: UUID)
         |  def find(id: UUID): Future[Option[UUID]]
         |}
         |""".stripMargin
    )

    assert(
      content.startsWith("package example\n\nimport java.util.UUID\nimport scala.concurrent.Future\n\n"),
      content
    )
    assert(
      content.contains(
        "def apply(id: UUID, signal: _root_.golem.CancellationSignal = _root_.golem.CancellationSignal.never): _root_.scala.concurrent.Future[Option[UUID]]"
      ),
      content
    )
    assert(content.contains("def upsert(tenant: UUID): _root_.scala.concurrent.Future[UsersRemote]"), content)
    assert(content.contains("_root_.golem.AgentCompanionBase[_root_.example.Users]"), content)
  }

  test("rpc client carries wildcard, given and renamed imports verbatim") {
    val content = rpcClient(
      """|package example
         |
         |import golem.schema.*
         |import codecs.given
         |import java.util.{UUID => Key, List as JList}
         |import scala.collection.immutable._
         |
         |@agentDefinition()
         |trait Store {
         |  class Id(val name: String)
         |  def put(key: Key, amount: Quantity): Unit
         |}
         |""".stripMargin
    )

    assert(
      content.contains(
        "import golem.schema.*\nimport codecs.given\nimport java.util.{UUID => Key, List as JList}\n" +
          "import scala.collection.immutable._\n"
      ),
      content
    )
    assert(content.contains("def apply(key: Key, amount: Quantity, signal: _root_.golem.CancellationSignal"), content)
  }

  test("rpc client keeps package-level imports at their package clause") {
    val content = rpcClient(
      """|package com.example
         |
         |import java.util.UUID
         |
         |package agents {
         |  import golem.schema.Quantity
         |
         |  object Helper {
         |    import scala.collection.mutable.Buffer
         |  }
         |
         |  @agentDefinition()
         |  trait Ledger {
         |    import scala.util.Try
         |    class Id(val owner: UUID)
         |    def add(amount: Quantity): Unit
         |  }
         |
         |  import scala.util.Either
         |}
         |""".stripMargin
    )

    assertEquals(
      content.linesIterator.takeWhile(!_.startsWith("/**")).mkString("\n"),
      """|package com.example
         |
         |import java.util.UUID
         |
         |package agents {
         |
         |import golem.schema.Quantity
         |""".stripMargin
    )
    assert(content.trim.endsWith("}\n}"), content)
    assert(content.contains("_root_.golem.AgentCompanionBase[_root_.com.example.agents.Ledger]"), content)
    assert(!content.contains("Buffer"), content)
    assert(!content.contains("scala.util.Try"), content)
    assert(!content.contains("scala.util.Either"), content)
  }

  test("rpc client of a trait in a file without imports has only the package clause") {
    val content = rpcClient(
      """|package a
         |package b
         |
         |@agentDefinition()
         |trait Plain {
         |  class Id()
         |  def ping(): Int
         |}
         |""".stripMargin
    )

    assert(content.startsWith("package a\n\npackage b\n\n/**"), content)
  }

  test("pipeline converts mode to IR") {
    val source = SourceDiscovery.SourceInput(
      "Eph.scala",
      """|package example
         |
         |@agentDefinition(mode = DurabilityMode.Ephemeral)
         |trait EphAgent {
         |  class Id()
         |  def hello(): String
         |}
         |""".stripMargin
    )

    val discovered = discover(source)
    val result     = CodegenPipeline.run(discovered, None, rpcEnabled = true)

    assert(result.rpc.files.nonEmpty)
    val content = result.rpc.files.head.content
    assert(content.contains("def upsert("), s"ephemeral agent should have upsert:\n$content")
    assert(!content.contains("def create("), s"ephemeral agent should not have create:\n$content")
    assert(!content.contains("Phantom"), s"no phantom constructors:\n$content")
  }

  test("auto-register source changes when agent trait surface changes") {
    val original = SourceDiscovery.SourceInput(
      "Counter.scala",
      """|package example
         |
         |@agentDefinition()
         |trait CounterAgent {
         |  class Id(val value: String)
         |  def increment(): Int
         |}
         |
         |@agentImplementation()
         |final class CounterAgentImpl(private val value: String) extends CounterAgent {
         |  def increment(): Int = 1
         |}
         |""".stripMargin
    )

    val updated = SourceDiscovery.SourceInput(
      "Counter.scala",
      """|package example
         |
         |@agentDefinition()
         |trait CounterAgent {
         |  class Id(val value: String)
         |  def increment(): Int
         |  def recordMessageViaHttp(message: String): String
         |}
         |
         |@agentImplementation()
         |final class CounterAgentImpl(private val value: String) extends CounterAgent {
         |  def increment(): Int = 1
         |  def recordMessageViaHttp(message: String): String = message
         |}
         |""".stripMargin
    )

    val originalAutoRegister = CodegenPipeline
      .run(discover(original), Some("example"), rpcEnabled = false)
      .autoRegister
      .get
      .files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example.scala"))
      .get
      .content

    val updatedAutoRegister = CodegenPipeline
      .run(discover(updated), Some("example"), rpcEnabled = false)
      .autoRegister
      .get
      .files
      .find(_.relativePath.endsWith("__GolemAutoRegister_example.scala"))
      .get
      .content

    assert(originalAutoRegister.contains("__golemSurfaceVersion"))
    assert(updatedAutoRegister.contains("__golemSurfaceVersion"))
    assertNotEquals(originalAutoRegister, updatedAutoRegister)
  }
}
