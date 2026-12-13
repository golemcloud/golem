package golem

import golem.runtime.function.{
  FunctionInvocationResult,
  JsFunctionInputStream,
  JsFunctionOutputStream,
  JsMiddlewareInputStream,
  JsMiddlewareOutputStream
}
import golem.runtime.function.client.{FunctionRpcClient, FunctionRpcConstructionException}
import scala.concurrent.Future
import zio.test.*

object ActorContractSpec extends ZIOSpecDefault {
  @actorDefinition("same-user-name")
  trait Contract extends BaseActor {
    class Id()
    def ping(): Future[String]
  }

  @actorImplementation
  final class ContractImpl extends Contract {
    def ping(): Future[String] = Future.successful("pong")
  }

  private lazy val definition = ActorImplementation.registerClass[Contract, ContractImpl]

  @actorDefinition("phantom-options", mount = "/{agent-type}", phantomActor = true)
  trait PhantomContract extends BaseActor {
    class Id()
    def ping(): Future[String]
  }

  @actorImplementation
  final class PhantomImpl extends PhantomContract {
    def ping(): Future[String] = Future.successful("pong")
  }

  private lazy val phantom = ActorImplementation.registerClass[PhantomContract, PhantomImpl]

  @functionDefinition(name = "synonym-contract-function")
  trait Service {
    def call(value: String): String
  }

  @functionImplementation
  final class ServiceImpl extends Service {
    def call(value: String): String = value
  }

  def spec = suite("ActorContractSpec")(
    test("function runtime package imports preserve public types and companion identity") {
      summon[JsFunctionInputStream =:= golem.runtime.tool.JsToolInputStream]
      summon[JsFunctionOutputStream =:= golem.runtime.tool.JsToolOutputStream]
      summon[JsMiddlewareInputStream =:= golem.runtime.tool.JsMiddlewareInputStream]
      summon[JsMiddlewareOutputStream =:= golem.runtime.tool.JsMiddlewareOutputStream]
      summon[FunctionInvocationResult =:= golem.runtime.tool.ToolInvocationResult]
      summon[FunctionRpcConstructionException =:= golem.runtime.tool.client.ToolRpcConstructionException]
      val client: golem.runtime.tool.client.ToolRpcClient.type = FunctionRpcClient
      val result: golem.runtime.tool.ToolInvocationResult      = FunctionInvocationResult(None).copy(result = None)
      val FunctionInvocationResult(value)                      = result
      val failure                                              = golem.function.FunctionRpcFailure.ProtocolError("same-user-message")
      val exception                                            = new FunctionRpcConstructionException(failure)
      assertTrue(
        client eq golem.runtime.tool.client.ToolRpcClient,
        FunctionInvocationResult eq golem.runtime.tool.ToolInvocationResult,
        JsFunctionOutputStream eq golem.runtime.tool.JsToolOutputStream,
        JsMiddlewareOutputStream eq golem.runtime.tool.JsMiddlewareOutputStream,
        value.isEmpty,
        exception.failure == failure
      )
    },
    test("synonymous phantom options cannot both be supplied") {
      val errors: List[scala.compiletime.testing.Error] = scala.compiletime.testing.typeCheckErrors("""
        import golem.*
        object DuplicateOptions {
          @actorDefinition("duplicate", mount = "/", phantomAgent = false, phantomActor = true)
          trait Definition extends BaseActor { class Id() }
          @actorImplementation final class Impl extends Definition
          val value: ActorDefinition[Definition] = ActorImplementation.registerClass[Definition, Impl]
        }
      """)
      assertTrue(errors.exists(_.message.contains("Specify only one of phantomAgent and phantomActor")))
    },
    test("new annotation aliases drive the existing implementation macro") {
      assertTrue(
        definition.typeName == "same-user-name",
        phantom.metadata.httpMount.exists(_.phantomAgent),
        ActorImplementation eq AgentImplementation,
        ActorMode eq AgentMode,
        host.Retry.Props.targetActorType == host.Retry.Props.targetAgentType,
        HostApi.ActorIdParts eq HostApi.AgentIdParts,
        HostApi.ActorStatus eq HostApi.AgentStatus,
        golem.runtime.rpc.ActorClientRuntime.ResolvedActor eq golem.runtime.rpc.AgentClientRuntime.ResolvedAgent
      )
    },
    test("function annotation aliases use one existing registration path") {
      golem.runtime.autowire.FunctionImplementation.registerClass[Service, ServiceImpl]
      assertTrue(
        golem.runtime.tool.ToolRegistry.allTools.count(_.commands.nodes.head.name == "synonym-contract-function") == 1,
        golem.runtime.autowire.FunctionImplementation eq golem.runtime.autowire.ToolImplementation
      )
    }
  )
}
