package golem.codegen.discovery

class SynonymDiscoverySpec extends munit.FunSuite {
  test("third-party function annotation does not change agent discovery") {
    val source = """package sample
                   |@domain.functionDefinition(name = "domain-name")
                   |@golem.agentDefinition(typeName = "agent-name")
                   |trait Agent { class Id(); def run(): String }
                   |""".stripMargin
    val result = SourceDiscovery.discover(Seq(SourceDiscovery.SourceInput("Agent.scala", source)))
    assertEquals(result.errors, Nil)
    assertEquals(result.traits.map(_.typeName).toList, List(Some("agent-name")))
    assertEquals(result.tools.size, 0)
  }

  test("qualified synonym annotations require a Golem owner") {
    for (owner <- List("domain", "domain.golem", "golem.domain")) {
      val source = s"""package sample
                      |@$owner.actorDefinition trait Actor { def run(): String }
                      |@$owner.actorImplementation class ActorImpl extends Actor
                      |@$owner.functionDefinition trait Function { def run(): String }
                      |@$owner.functionImplementation class FunctionImpl extends Function
                      |@$owner.functionMiddleware class Middleware
                      |@$owner.universalFunctionMiddleware class UniversalMiddleware
                      |""".stripMargin
      val result = SourceDiscovery.discover(Seq(SourceDiscovery.SourceInput("Domain.scala", source)))
      assertEquals(result.errors, Nil)
      assertEquals(result.traits.size, 0)
      assertEquals(result.implementations.size, 0)
      assertEquals(result.tools.size, 0)
      assertEquals(result.toolImplementations.size, 0)
      assertEquals(result.toolMiddlewares.size, 0)
      assertEquals(result.universalToolMiddlewares.size, 0)
    }
  }

  test("function stream imports retain injected stream classification") {
    val source = """package sample
                   |import golem.function.{FunctionInputStream, FunctionOutputStream}
                   |@functionDefinition(name = "unchanged")
                   |trait Same { def call(input: FunctionInputStream, output: FunctionOutputStream): String }
                   |""".stripMargin
    val discovered = SourceDiscovery.discover(Seq(SourceDiscovery.SourceInput("Same.scala", source)))
    val result     = golem.codegen.rpc.ToolRpcCodegen.generate(discovered.tools.toList, discovered.objects)
    assertEquals(result.errors, Nil)
    val content = result.files.head.content
    assert(!content.contains("output:"), content)
    assert(content.contains("input:"), content)
    assert(content.contains("ToolInvocation"), content)
  }

  test("function middleware annotation and parent aliases use existing discovery") {
    val source = golem.codegen.fixtures.ToolMiddlewareContractFixtures.universalMiddleware
      .replace("@universalToolMiddleware", "@universalFunctionMiddleware")
      .replace("import golem.tool._", "import golem.function._")
      .replace("UniversalTool", "UniversalFunction")
      .replace("ToolInvokeError", "FunctionInvokeError")
      .replace("ToolMiddlewareResult", "FunctionMiddlewareResult")
    val result = SourceDiscovery.discover(Seq(SourceDiscovery.SourceInput("Middleware.scala", source)))
    assertEquals(result.errors, Nil)
    assertEquals(result.universalToolMiddlewares.size, 1)
    assertEquals(result.universalToolMiddlewares.head.middlewareName, "audit-all-tools")
  }

  test("literal old, new and mixed annotations retain options and single discovery") {
    for {
      definition <- List(
                      "agentDefinition",
                      "domain.agentDefinition",
                      "actorDefinition",
                      "golem.actorDefinition",
                      "golem.runtime.annotations.actorDefinition",
                      "_root_.golem.actorDefinition",
                      "_root_.golem.runtime.annotations.actorDefinition"
                    )
      implementation     <- List("agentImplementation", "actorImplementation", "golem.actorImplementation")
      functionDefinition <- List(
                              "toolDefinition",
                              "domain.toolDefinition",
                              "functionDefinition",
                              "golem.functionDefinition",
                              "golem.runtime.annotations.functionDefinition",
                              "_root_.golem.functionDefinition",
                              "_root_.golem.runtime.annotations.functionDefinition"
                            )
      functionImplementation <- List("toolImplementation", "functionImplementation")
    } {
      val source = s"""package sample
                      |@$definition(typeName = "keep-user-name", mode = DurabilityMode.Ephemeral)
                      |trait OriginalName { class Id(val key: String); def run(): String }
                      |@$implementation class OriginalImpl extends OriginalName
                      |@$functionDefinition(name = "keep-function-name", version = "2.3.4")
                      |trait OriginalTool { def run(): String }
                      |@$functionImplementation class OriginalToolImpl extends OriginalTool
                      |""".stripMargin
      val result = SourceDiscovery.discover(Seq(SourceDiscovery.SourceInput("sample.scala", source)))
      assertEquals(result.errors, Nil)
      assertEquals(result.traits.size, 1)
      assertEquals(result.traits.head.typeName, Some("keep-user-name"))
      assertEquals(result.traits.head.mode, Some("ephemeral"))
      assertEquals(result.implementations.size, 1)
      assertEquals(result.tools.size, 1)
      assertEquals(result.tools.head.toolName, Some("keep-function-name"))
      assertEquals(result.tools.head.version, Some("2.3.4"))
      assertEquals(result.toolImplementations.size, 1)
    }
  }
}
