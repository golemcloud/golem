package golem.codegen.discovery

class SynonymDiscoverySpec extends munit.FunSuite {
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
      definition             <- List("agentDefinition", "actorDefinition", "golem.actorDefinition")
      implementation         <- List("agentImplementation", "actorImplementation", "golem.actorImplementation")
      functionDefinition     <- List("toolDefinition", "functionDefinition", "golem.runtime.annotations.functionDefinition")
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
