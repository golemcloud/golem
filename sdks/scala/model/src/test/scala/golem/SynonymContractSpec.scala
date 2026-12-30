package golem

import zio.test.*
import golem.runtime as sdkRuntime

object SynonymContractSpec extends ZIOSpecDefault {
  @sdkRuntime.annotations.actorDefinition(
    typeName = "unchanged",
    mode = sdkRuntime.annotations.DurabilityMode.Ephemeral
  )
  trait AnnotatedActor

  @sdkRuntime.annotations.functionDefinition(name = "unchanged", version = "1.0.0")
  trait AnnotatedFunction

  def spec = suite("SynonymContractSpec")(
    test("aliases preserve types, companion identity, extractors and named copy arguments") {
      summon[ActorApi[Unit] =:= AgentApi[Unit]]
      summon[sdkRuntime.ActorTypeKind =:= sdkRuntime.AgentTypeKind]
      summon[function.FunctionLiteral =:= tool.ToolLiteral]
      summon[function.CommandAnnotations =:= tool.CommandAnnotations]
      summon[function.wire.WitFunction =:= tool.wire.WitTool]
      summon[sdkRuntime.annotations.actorDefinition =:= sdkRuntime.annotations.agentDefinition]
      summon[sdkRuntime.annotations.functionDefinition =:= sdkRuntime.annotations.toolDefinition]
      val literal: function.FunctionLiteral = function.FunctionLiteral.StrLiteral("same")
      val matched                           = literal match {
        case function.FunctionLiteral.StrLiteral(value) => value
        case _                                          => "wrong"
      }
      val uuid                       = new java.util.UUID(0L, 0L)
      val principal: Principal.Actor =
        Principal.Actor(PrincipalRef("same-issuer", "same-subject"), AgentId(uuid), "same", uuid)
      val error: function.FunctionError[String] = function.FunctionError.Function("same")
      val errorMatched                          = error match {
        case function.FunctionError.Function(value) => value == "same"
        case _                                      => false
      }
      assertTrue(
        function.FunctionLiteral eq tool.ToolLiteral,
        function.wire.WitFunction eq tool.wire.WitTool,
        sdkRuntime.ActorTypeKind eq sdkRuntime.AgentTypeKind,
        config.ActorConfigSource eq config.AgentConfigSource,
        Principal.Actor eq Principal.Agent,
        function.FunctionError.Function eq tool.ToolError.Tool,
        errorMatched,
        matched == "same",
        principal.copy(agentType = "copy").agentType == "copy"
      )
    },
    test("function forwarding methods preserve validation and encoding results") {
      val value = function.ExtendedFunctionType("1.0.0", Vector.empty)
      assertTrue(
        value.functionName == value.toolName,
        value.tryToFunction == value.tryToTool,
        schema.SchemaBuilder.mergeActorGraphs(Nil) == schema.SchemaBuilder.mergeAgentGraphs(Nil)
      )
    }
  )
}
