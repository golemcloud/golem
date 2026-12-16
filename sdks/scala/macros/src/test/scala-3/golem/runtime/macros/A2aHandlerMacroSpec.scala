// Copyright 2024-2026 Golem Cloud
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
package golem.runtime.macros

import golem.runtime.{A2aDetails, A2aSkillDetails}
import golem.runtime.annotations.*
import golem.schema.{Multimodal, TaskUpdate}
import golem.schema.AgentStream
import zio.test.*

import scala.concurrent.Future

object A2aHandlerMacroSpec extends ZIOSpecDefault {
  @agentDefinition(
    typeName = "OrderDesk",
    a2a = A2a(
      handler = "onMessage",
      accepts = Array("text/plain", "application/json"),
      skills = Array(
        A2aSkill(id = "order-help", name = "Order help", tags = Array("orders")),
        A2aSkill("refunds", "Refunds", "Handles refunds", Array("orders", "money"), Array("refund order 7"))
      )
    )
  )
  trait OrderDesk {
    class Id()
    def onMessage(message: Multimodal): Future[Either[String, Multimodal]]
    def updates(message: Multimodal): Future[AgentStream[TaskUpdate]]
  }

  @agentDefinition()
  trait Plain { class Id(); def ping(): Future[Unit] }

  private val expected = Some(
    A2aDetails(
      "onMessage",
      List("text/plain", "application/json"),
      Nil,
      List(
        A2aSkillDetails("order-help", "Order help", None, List("orders"), Nil),
        A2aSkillDetails("refunds", "Refunds", Some("Handles refunds"), List("orders", "money"), List("refund order 7"))
      )
    )
  )

  def spec = suite("A2aHandlerMacroSpec")(
    test("the A2A handler declaration reaches both metadata paths") {
      assertTrue(
        AgentDefinitionMacro.generate[OrderDesk].a2a == expected,
        AgentDefinitionMacro.generateWire[OrderDesk].a2a == expected,
        AgentDefinitionMacro.generateWire[OrderDesk].reflected.a2a == expected,
        AgentDefinitionMacro.generate[Plain].a2a.isEmpty,
        AgentDefinitionMacro.generateWire[Plain].a2a.isEmpty
      )
    },
    test("a handler that is not a method fails to compile") {
      val errors: List[scala.compiletime.testing.Error] = scala.compiletime.testing.typeCheckErrors("""
        import golem.runtime.annotations.*
        @agentDefinition(typeName = "Desk", a2a = A2a(handler = "onMesage"))
        trait A { class Id(); def onMessage(message: golem.schema.Multimodal): scala.concurrent.Future[Unit] }
        golem.runtime.macros.AgentDefinitionMacro.generateWire[A]
      """)
      assertTrue(
        errors.exists(
          _.message.contains("agent 'Desk' declares A2A handler 'onMesage', but it has no method with that name")
        )
      )
    },
    test("a handler without exactly one Multimodal parameter fails to compile") {
      val twoParameters: List[scala.compiletime.testing.Error] = scala.compiletime.testing.typeCheckErrors("""
        import golem.runtime.annotations.*
        @agentDefinition(typeName = "Desk", a2a = A2a(handler = "onMessage"))
        trait A {
          class Id()
          def onMessage(message: golem.schema.Multimodal, extra: String): scala.concurrent.Future[Unit]
        }
        golem.runtime.macros.AgentDefinitionMacro.generateWire[A]
      """)
      val wrongType: List[scala.compiletime.testing.Error] = scala.compiletime.testing.typeCheckErrors("""
        import golem.runtime.annotations.*
        @agentDefinition(typeName = "Desk", a2a = A2a(handler = "onMessage"))
        trait A { class Id(); def onMessage(message: String): scala.concurrent.Future[Unit] }
        golem.runtime.macros.AgentDefinitionMacro.generateWire[A]
      """)
      val message = "agent 'Desk' A2A handler 'onMessage' must take exactly one golem.schema.Multimodal parameter"
      assertTrue(twoParameters.exists(_.message.contains(message)), wrongType.exists(_.message.contains(message)))
    }
  )
}
