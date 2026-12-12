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

package example.integrationtests

import example.templates.CounterClient
import golem.HostApi
import golem.runtime.annotations.agentImplementation

import scala.annotation.unused
import scala.concurrent.Future
import golem.concurrent.Implicits.global
import scala.scalajs.js

@agentImplementation()
final class AgentRegistryDemoImpl(@unused private val name: String) extends AgentRegistryDemo {

  override def exploreRegistry(): Future[String] = for {
    allTypes    <- HostApi.getAllAgentTypes()
    counterType <- HostApi.registeredAgentType("counter")
    unknownType <- HostApi.registeredAgentType("nonexistent-agent")
    selfMeta    <- HostApi.getSelfMetadata()
    selfType    <- HostApi.registeredAgentTypeFor(selfMeta.agentId)
    componentId <- HostApi
                     .resolveComponentId("self")
                     .map(id => s"resolveComponentId('self')=$id\n")
                     .recover { case e: Throwable => s"resolveComponentId('self') error: ${e.getMessage}\n" }
  } yield {
    val sb = new StringBuilder
    sb.append("=== Agent Registry Demo ===\n")

    // registeredAgentType
    sb.append(s"registeredAgentType('counter')=$counterType\n")
    counterType.foreach { rt =>
      sb.append(s"  typeName=${rt.typeName}\n")
    }

    sb.append(s"registeredAgentType('nonexistent-agent')=$unknownType\n")

    // getAllAgentTypes
    sb.append(s"getAllAgentTypes count=${allTypes.size}\n")
    allTypes.foreach { t =>
      sb.append(s"  type: ${t.typeName}\n")
    }

    // registeredAgentTypeFor
    sb.append(s"registeredAgentTypeFor('${selfMeta.agentId}')=$selfType\n")

    // resolveComponentId
    sb.append(componentId)

    sb.result()
  }

  override def exploreAgentQuery(): Future[String] = {
    val sb = new StringBuilder
    sb.append("=== Agent Query Demo ===\n")
    for {
      // getSelfMetadata
      self <- HostApi.getSelfMetadata()
      _     = {
        sb.append(s"self.agentType=${self.agentTypeName.getOrElse("")}\n")
        sb.append(s"self.agentId=${self.agentId}\n")
        sb.append(s"self.retryCount=${self.retryCount}\n")
        sb.append(s"self.componentRevision=${self.componentRevision}\n")
        sb.append(s"self.args=${self.args}\n")
        sb.append(s"self.env.size=${self.env.size}\n")
        sb.append(s"self.config.size=${self.config.size}\n")
      }
      // getAgentMetadata for self
      selfAgentMeta <- HostApi.getAgentMetadata(self.agentId)
      _              = sb.append(s"getAgentMetadata(self.agentId)=${selfAgentMeta.map(_.agentId)}\n")
      // getAgents + nextAgentBatch
      _ <- Future(HostApi.getAgents(self.agentTypeName.getOrElse(""), None, false))
             .flatMap { handle =>
               sb.append(s"getAgents handle obtained\n")
               HostApi.nextAgentBatch(handle)
             }
             .map { batch =>
               sb.append(s"nextAgentBatch count=${batch.map(_.size).getOrElse(0)}\n")
               batch.foreach { agents =>
                 agents.take(3).foreach { a =>
                   sb.append(s"  agent: ${a.agentId} (type=${a.agentTypeName.getOrElse("")})\n")
                 }
                 if (agents.size > 3) sb.append(s"  ... and ${agents.size - 3} more\n")
               }
             }
             .recover { case e: Throwable => sb.append(s"getAgents error: ${e.getMessage}\n") }
    } yield {
      // generateIdempotencyKey
      val key1 = HostApi.generateIdempotencyKey()
      val key2 = HostApi.generateIdempotencyKey()
      sb.append(s"idempotencyKey1=$key1\n")
      sb.append(s"idempotencyKey2=$key2\n")
      sb.append(s"keys are distinct=${key1 != key2}\n")

      sb.result()
    }
  }

  override def exploreLifecycle(): Future[String] = {
    val sb = new StringBuilder
    sb.append("=== Agent Lifecycle Demo ===\n")

    def attempt[A](name: String)(call: => Future[A])(success: A => String): Future[Unit] =
      Future(call).flatten
        .map(value => sb.append(success(value)))
        .recover { case e: Throwable => sb.append(s"$name: ${e.getMessage}\n") }
        .map(_ => ())

    for {
      self <- HostApi.getSelfMetadata()
      // updateAgent (may not work locally)
      _ <- attempt("updateAgent")(
             HostApi.updateAgent(self.agentId, self.componentRevision, HostApi.UpdateMode.Automatic)
           )(_ => "updateAgent: succeeded\n")
      // forkAgent (may not work locally)
      _ <- attempt("forkAgent")(HostApi.forkAgent(self.agentId, BigInt(2)))(forkedId =>
             s"forkAgent: succeeded, forked agent $forkedId\n"
           )
      // revertAgent (may not work locally)
      _ <- attempt("revertAgent")(
             HostApi.revertAgent(self.agentId, HostApi.RevertAgentTarget.RevertLastInvocations(BigInt(0)))
           )(_ => "revertAgent: succeeded\n")
    } yield sb.result()
  }

  override def createDemo(): Future[String] = {
    val sb = new StringBuilder
    sb.append("=== Create and getById RPC Demo ===\n")

    val result = for {
      created <- CounterClient.create("created-counter-instance")
      id      <- created.agentId()
      _        = sb.append(s"created counter $id\n")
      first   <- created.increment()
      again   <- CounterClient.getById(id)
      second  <- again.increment()
    } yield {
      sb.append(s"counter.increment() = $first\n")
      sb.append(s"getById counter.increment() = $second\n")
      sb.result()
    }
    result.recover { case e: Throwable =>
      sb.append(s"create error: ${e.getMessage}\n")
      sb.result()
    }
  }

}
