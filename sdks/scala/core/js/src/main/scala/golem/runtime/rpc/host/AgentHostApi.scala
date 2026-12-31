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

package golem.runtime.rpc.host

import golem.host.js._
import golem.host.js.schema.{JsSchemaGraph, JsSchemaValueTree}

import java.util.UUID
import scala.annotation.unused

import scala.scalajs.js
import scala.scalajs.js.BigInt
import scala.scalajs.js.JSConverters._
import scala.scalajs.js.annotation.JSImport
import scala.scalajs.js.typedarray.Uint8Array

object AgentHostApi {
  type OplogIndex       = BigInt
  type ComponentVersion = BigInt

  // --- Type aliases pointing to golem.host.js facades ---
  type AgentMetadata          = JsAgentMetadata
  type AgentStatus            = JsAgentStatus
  type UpdateMode             = JsUpdateMode
  type FilterComparator       = JsFilterComparator
  type StringFilterComparator = JsStringFilterComparator
  type AgentPropertyFilter    = JsAgentPropertyFilter
  type RevertAgentTarget      = JsRevertAgentTarget
  type RegisteredAgentType    = golem.host.js.schema.JsRegisteredAgentType
  type ComponentIdLiteral     = JsComponentId
  type AgentIdLiteral         = JsAgentId
  type UuidLiteral            = JsUuid
  type PromiseIdLiteral       = JsPromiseId
  type AgentKeyFilter         = JsAgentKeyFilter
  type AgentStatusFilter      = JsAgentStatusFilter
  type AgentVersionFilter     = JsAgentVersionFilter
  type AgentCreatedAtFilter   = JsAgentCreatedAtFilter
  type AgentEnvFilter         = JsAgentEnvFilter
  type AgentConfigFilter      = JsAgentConfigFilter
  type AgentAllFilter         = JsAgentAllFilter
  type AgentAnyFilter         = JsAgentAnyFilter

  @js.native
  @JSImport("golem:api/host@1.5.0", "GetAgents")
  class GetAgentsHandle(
    @unused agentTypeName: String,
    @unused filter: js.UndefOr[JsAgentAnyFilter],
    @unused precise: Boolean
  ) extends js.Object {
    def getNext(): js.Promise[js.UndefOr[js.Array[AgentMetadata]]] = js.native
  }

  @js.native
  trait GetPromiseResultHandle extends js.Object {
    def get(): js.Promise[Uint8Array] = js.native
  }

  def registeredAgentType(typeName: String): scala.concurrent.Future[Option[RegisteredAgentType]] =
    golem.FutureInterop
      .fromPromise(AgentRegistryModule.getAgentType(typeName))
      .map(toOption[RegisteredAgentType])(golem.concurrent.Implicits.global)

  def registeredAgentTypeFor(agentId: AgentIdLiteral): scala.concurrent.Future[Option[RegisteredAgentType]] =
    golem.FutureInterop
      .fromPromise(AgentRegistryModule.getAgentTypeByAgentId(agentId))
      .map(toOption[RegisteredAgentType])(golem.concurrent.Implicits.global)

  def getAllAgentTypes(): scala.concurrent.Future[List[RegisteredAgentType]] =
    golem.FutureInterop
      .fromPromise(AgentRegistryModule.getAllAgentTypes())
      .map(_.toList)(golem.concurrent.Implicits.global)

  def resolveComponentId(componentReference: String): scala.concurrent.Future[Option[ComponentIdLiteral]] =
    golem.FutureInterop
      .fromPromise(HostModule.resolveComponentId(componentReference))
      .map(toOption[ComponentIdLiteral])(golem.concurrent.Implicits.global)

  def getSelfMetadata(): scala.concurrent.Future[AgentMetadata] =
    golem.FutureInterop
      .fromPromise(HostModule.getSelfMetadata())
      .map(_.asInstanceOf[AgentMetadata])(golem.concurrent.Implicits.global)

  def getAgentMetadata(agentId: AgentIdLiteral): scala.concurrent.Future[Option[AgentMetadata]] =
    golem.FutureInterop
      .fromPromise(HostModule.getAgentMetadata(agentId))
      .map(toOption[AgentMetadata])(golem.concurrent.Implicits.global)

  private def toOption[A](value: js.Any): Option[A] =
    if (value == null || js.isUndefined(value)) None else Some(value.asInstanceOf[A])

  def getAgents(agentTypeName: String, filter: Option[AgentAnyFilter], precise: Boolean): GetAgentsHandle =
    new GetAgentsHandle(agentTypeName, filter.orUndefined, precise)

  def nextAgentBatch(handle: GetAgentsHandle): scala.concurrent.Future[Option[List[AgentMetadata]]] =
    golem.FutureInterop
      .fromPromise(handle.getNext())
      .map(_.toOption.map(_.toList))(golem.concurrent.Implicits.global)

  def createPromise(): js.Promise[PromiseIdLiteral] =
    HostModule.createPromise().asInstanceOf[js.Promise[PromiseIdLiteral]]

  def getPromise(promiseId: PromiseIdLiteral): GetPromiseResultHandle =
    HostModule.getPromise(promiseId).asInstanceOf[GetPromiseResultHandle]

  def completePromise(promiseId: PromiseIdLiteral, data: Uint8Array): js.Promise[Boolean] =
    HostModule.completePromise(promiseId, data)

  def createWebhook(promiseId: PromiseIdLiteral): js.Promise[String] =
    AgentRegistryModule.createWebhook(promiseId)

  def getConfigValue(key: List[String], expected: JsSchemaGraph): JsSchemaValueTree =
    AgentRegistryModule.getConfigValue(js.Array(key*), expected)

  def trap(reason: String): Unit =
    HostModule.trap(reason)

  def oplogCommit(replicas: Int): js.Promise[Unit] =
    HostModule.oplogCommit(replicas)

  def generateIdempotencyKey(): UuidLiteral =
    HostModule.generateIdempotencyKey()

  def updateAgent(
    agentId: AgentIdLiteral,
    targetVersion: ComponentVersion,
    mode: UpdateMode
  ): scala.concurrent.Future[Unit] =
    golem.FutureInterop.fromPromise(HostModule.updateAgent(agentId, targetVersion, mode))

  def forkAgent(sourceAgentId: AgentIdLiteral, cutOff: OplogIndex): scala.concurrent.Future[AgentIdLiteral] =
    golem.FutureInterop.fromPromise(HostModule.forkAgent(sourceAgentId, cutOff))

  def revertAgent(agentId: AgentIdLiteral, target: RevertAgentTarget): scala.concurrent.Future[Unit] =
    golem.FutureInterop.fromPromise(HostModule.revertAgent(agentId, target))

  def fork(): scala.concurrent.Future[(String, AgentIdLiteral)] =
    golem.FutureInterop
      .fromPromise(HostModule.fork())
      .map { value =>
        val raw     = value.asInstanceOf[JsForkResult]
        val details = raw.asInstanceOf[JsForkResultOriginal].value
        (raw.tag, details.forkedAgentId)
      }(golem.concurrent.Implicits.global)

  object AgentStatus {
    def Running: AgentStatus = "running"

    def Idle: AgentStatus = "idle"

    def Suspended: AgentStatus = "suspended"

    def Interrupted: AgentStatus = "interrupted"

    def Retrying: AgentStatus = "retrying"

    def Failed: AgentStatus = "failed"

    def Exited: AgentStatus = "exited"

    def Sandboxed: AgentStatus = "sandboxed"
  }

  object UpdateMode {
    def Automatic: UpdateMode = "automatic"

    def SnapshotBased: UpdateMode = "snapshot-based"

  }

  object FilterComparator {
    def Equal: FilterComparator = "equal"

    def NotEqual: FilterComparator = "not-equal"

    def GreaterEqual: FilterComparator = "greater-equal"

    def Greater: FilterComparator = "greater"

    def LessEqual: FilterComparator = "less-equal"

    def Less: FilterComparator = "less"
  }

  object StringFilterComparator {
    def Equal: StringFilterComparator = "equal"

    def NotEqual: StringFilterComparator = "not-equal"

    def Like: StringFilterComparator = "like"

    def NotLike: StringFilterComparator = "not-like"

    def StartsWith: StringFilterComparator = "starts-with"
  }

  object AgentKeyFilter {
    def apply(comparator: StringFilterComparator, value: String): AgentKeyFilter =
      JsAgentKeyFilter(comparator, value)
  }

  object AgentStatusFilter {
    def apply(comparator: FilterComparator, value: AgentStatus): AgentStatusFilter =
      JsAgentStatusFilter(comparator, value)
  }

  object AgentVersionFilter {
    def apply(comparator: FilterComparator, value: BigInt): AgentVersionFilter =
      JsAgentVersionFilter(comparator, value)
  }

  object AgentCreatedAtFilter {
    def apply(comparator: FilterComparator, value: BigInt): AgentCreatedAtFilter =
      JsAgentCreatedAtFilter(comparator, value)
  }

  object AgentEnvFilter {
    def apply(name: String, comparator: StringFilterComparator, value: String): AgentEnvFilter =
      JsAgentEnvFilter(name, comparator, value)
  }

  object AgentConfigFilter {
    def apply(name: String, comparator: StringFilterComparator, value: String): AgentConfigFilter =
      JsAgentConfigFilter(name, comparator, value)
  }

  object AgentPropertyFilter {
    def key(filter: AgentKeyFilter): AgentPropertyFilter =
      JsAgentPropertyFilter.key(filter)

    def status(filter: AgentStatusFilter): AgentPropertyFilter =
      JsAgentPropertyFilter.status(filter)

    def version(filter: AgentVersionFilter): AgentPropertyFilter =
      JsAgentPropertyFilter.version(filter)

    def createdAt(filter: AgentCreatedAtFilter): AgentPropertyFilter =
      JsAgentPropertyFilter.createdAt(filter)

    def env(filter: AgentEnvFilter): AgentPropertyFilter =
      JsAgentPropertyFilter.env(filter)

    def config(filter: AgentConfigFilter): AgentPropertyFilter =
      JsAgentPropertyFilter.config(filter)
  }

  object AgentAllFilter {
    def apply(filters: List[AgentPropertyFilter]): AgentAllFilter =
      JsAgentAllFilter(filters.toJSArray)
  }

  object AgentAnyFilter {
    def apply(filters: List[AgentAllFilter]): AgentAnyFilter =
      JsAgentAnyFilter(filters.toJSArray)
  }

  object RevertAgentTarget {
    def RevertToOplogIndex(index: OplogIndex): RevertAgentTarget =
      JsRevertAgentTarget.revertToOplogIndex(index)

    def RevertLastInvocations(count: BigInt): RevertAgentTarget =
      JsRevertAgentTarget.revertLastInvocations(count)
  }

  object ComponentIdLiteral {
    def apply(uuid: UuidLiteral): ComponentIdLiteral =
      JsComponentId(uuid)
  }

  object PromiseIdLiteral {
    def apply(agentId: golem.AgentId, fingerprint: UuidLiteral, oplogIndex: OplogIndex): PromiseIdLiteral =
      JsPromiseId(JsAgentId.fromAgentId(agentId), fingerprint, oplogIndex)
  }

  object UuidLiteral {
    def apply(highBits: BigInt, lowBits: BigInt): UuidLiteral =
      JsUuid(highBits, lowBits)

    def apply(uuid: UUID): UuidLiteral =
      JsUuid.fromUuid(uuid)
  }

  @js.native
  @JSImport("golem:api/host@1.5.0", JSImport.Namespace)
  private object HostModule extends js.Object {
    def resolveComponentId(componentReference: String): js.Promise[js.Any] = js.native

    def getSelfMetadata(): js.Promise[js.Any] = js.native

    def getAgentMetadata(agentId: AgentIdLiteral): js.Promise[js.Any] = js.native

    def createPromise(): js.Promise[js.Any] = js.native

    def getPromise(promiseId: PromiseIdLiteral): js.Any = js.native

    def completePromise(promiseId: PromiseIdLiteral, data: Uint8Array): js.Promise[Boolean] = js.native

    def trap(reason: String): Unit = js.native

    def oplogCommit(replicas: Int): js.Promise[Unit] = js.native

    def generateIdempotencyKey(): UuidLiteral = js.native

    def updateAgent(
      agentId: AgentIdLiteral,
      targetVersion: ComponentVersion,
      mode: UpdateMode
    ): js.Promise[Unit] = js.native

    def forkAgent(sourceAgentId: AgentIdLiteral, oplogIdxCutOff: OplogIndex): js.Promise[AgentIdLiteral] =
      js.native

    def revertAgent(agentId: AgentIdLiteral, target: RevertAgentTarget): js.Promise[Unit] = js.native

    def fork(): js.Promise[js.Any] = js.native
  }

  @js.native
  @JSImport("golem:agent/host@2.0.0", JSImport.Namespace)
  private object AgentRegistryModule extends js.Object {
    def getAgentType(typeName: String): js.Promise[RegisteredAgentType] = js.native

    def getAllAgentTypes(): js.Promise[js.Array[RegisteredAgentType]] = js.native

    def getAgentTypeByAgentId(agentId: AgentIdLiteral): js.Promise[RegisteredAgentType] = js.native

    def createWebhook(promiseId: PromiseIdLiteral): js.Promise[String] = js.native

    def getConfigValue(key: js.Array[String], expected: JsSchemaGraph): JsSchemaValueTree = js.native
  }
}
