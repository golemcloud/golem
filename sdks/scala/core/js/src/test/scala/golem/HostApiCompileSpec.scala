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

package golem

import golem.host.js.JsEnvironmentId
import zio.ZIO
import zio.test._

import scala.concurrent.Promise
import scala.scalajs.js
import scala.scalajs.js.JSConverters._

object HostApiCompileSpec extends ZIOSpecDefault {

  def spec = suite("HostApiCompileSpec")(
    // ---------------------------------------------------------------------------
    // ForkResult
    // ---------------------------------------------------------------------------

    test("ForkResult.Original and Forked variants compile") {
      val forkedId                     = AgentId(new java.util.UUID(1L, 2L))
      val original: HostApi.ForkResult = HostApi.ForkResult.Original(forkedId)
      val forked: HostApi.ForkResult   = HostApi.ForkResult.Forked(forkedId)
      assertTrue(
        original.forkedAgentId == forkedId,
        forked.forkedAgentId == forkedId
      )
    },

    test("ForkResult pattern match compiles") {
      val result: HostApi.ForkResult =
        HostApi.ForkResult.Original(AgentId(new java.util.UUID(0L, 0L)))
      val label = result match {
        case HostApi.ForkResult.Original(_) => "original"
        case HostApi.ForkResult.Forked(_)   => "forked"
      }
      assertTrue(label == "original")
    },

    // ---------------------------------------------------------------------------
    // AgentMetadata
    // ---------------------------------------------------------------------------

    test("AgentMetadata construction with all fields") {
      val meta = HostApi.AgentMetadata(
        agentId = AgentId(new java.util.UUID(1L, 2L)),
        agentTypeName = Some("my-agent"),
        fingerprint = new java.util.UUID(3L, 4L),
        args = List("arg1", "arg2"),
        env = Map("KEY" -> "VALUE"),
        config = Map("cfg" -> "val"),
        status = null.asInstanceOf[HostApi.AgentStatus],
        componentRevision = BigInt(3),
        retryCount = BigInt(0),
        environmentId = null.asInstanceOf[JsEnvironmentId]
      )
      assertTrue(
        meta.args == List("arg1", "arg2"),
        meta.env == Map("KEY" -> "VALUE"),
        meta.agentTypeName.contains("my-agent"),
        meta.componentRevision == BigInt(3)
      )
    },

    // ---------------------------------------------------------------------------
    // AgentStatus
    // ---------------------------------------------------------------------------

    test("all AgentStatus variants accessible") {
      val statuses = List(
        HostApi.AgentStatus.Running,
        HostApi.AgentStatus.Idle,
        HostApi.AgentStatus.Suspended,
        HostApi.AgentStatus.Interrupted,
        HostApi.AgentStatus.Retrying,
        HostApi.AgentStatus.Failed,
        HostApi.AgentStatus.Exited
      )
      assertTrue(statuses.size == 7)
    },

    // ---------------------------------------------------------------------------
    // UpdateMode
    // ---------------------------------------------------------------------------

    test("UpdateMode variants accessible") {
      val modes = List(
        HostApi.UpdateMode.Automatic,
        HostApi.UpdateMode.SnapshotBased
      )
      assertTrue(modes.size == 2)
    },

    // ---------------------------------------------------------------------------
    // Filter types
    // ---------------------------------------------------------------------------

    test("FilterComparator variants accessible") {
      val comparators = List(
        HostApi.FilterComparator.Equal,
        HostApi.FilterComparator.NotEqual,
        HostApi.FilterComparator.GreaterEqual,
        HostApi.FilterComparator.Greater,
        HostApi.FilterComparator.LessEqual,
        HostApi.FilterComparator.Less
      )
      assertTrue(comparators.size == 6)
    },

    test("StringFilterComparator variants accessible") {
      val comparators = List(
        HostApi.StringFilterComparator.Equal,
        HostApi.StringFilterComparator.NotEqual,
        HostApi.StringFilterComparator.Like,
        HostApi.StringFilterComparator.NotLike,
        HostApi.StringFilterComparator.StartsWith
      )
      assertTrue(comparators.size == 5)
    },

    // ---------------------------------------------------------------------------
    // RevertAgentTarget
    // ---------------------------------------------------------------------------

    test("RevertAgentTarget factory methods") {
      val byIndex: HostApi.RevertAgentTarget = HostApi.RevertAgentTarget.RevertToOplogIndex(BigInt(42))
      val byCount: HostApi.RevertAgentTarget = HostApi.RevertAgentTarget.RevertLastInvocations(BigInt(3))
      assertTrue(byIndex != null, byCount != null)
    },

    // ---------------------------------------------------------------------------
    // RegisteredAgentType (Scala case class, no js.Object)
    // ---------------------------------------------------------------------------

    test("RegisteredAgentType construction") {
      val rat = HostApi.RegisteredAgentType(typeName = "my-agent")
      assertTrue(rat.typeName == "my-agent")
    },

    test("agent enumeration waits for the host and maps the returned types") {
      import golem.concurrent.Implicits.global

      val pending = Promise[js.Array[js.Dynamic]]()
      js.Dynamic.global.globalThis.updateDynamic("__golemScalaTestHost")(
        js.Dynamic.literal(getAllAgentTypes = (() => pending.future.toJSPromise): js.Function0[js.Any])
      )
      val result = HostApi.getAllAgentTypes()
      val waited = result.value.isEmpty
      pending.success(
        js.Array(
          js.Dynamic.literal(agentType = js.Dynamic.literal(typeName = "Second")),
          js.Dynamic.literal(agentType = js.Dynamic.literal(typeName = "First"))
        )
      )
      ZIO.fromFuture(_ => result).map(types => assertTrue(waited, types.map(_.typeName) == List("Second", "First")))
    },

    test("reflection reports rejected asynchronous agent discovery") {
      import golem.concurrent.Implicits.global

      val pending = Promise[js.Array[js.Dynamic]]()
      js.Dynamic.global.globalThis.updateDynamic("__golemScalaTestHost")(
        js.Dynamic.literal(getAllAgentTypes = (() => pending.future.toJSPromise): js.Function0[js.Any])
      )
      val result = golem.reflection.Reflection.getAllAgentTypes()
      val waited = result.value.isEmpty
      pending.failure(new RuntimeException("discovery unavailable"))
      ZIO
        .fromFuture(_ => result)
        .map(value =>
          assertTrue(
            waited,
            value == Left(golem.reflection.GolemReflectError.Discovery("discovery unavailable"))
          )
        )
    },

    // ---------------------------------------------------------------------------
    // Filter construction APIs
    // ---------------------------------------------------------------------------

    test("AgentKeyFilter construction with StringFilterComparator") {
      val f: HostApi.AgentKeyFilter = HostApi.AgentKeyFilter(HostApi.StringFilterComparator.Equal, "my-agent")
      assertTrue(f != null)
    },

    test("AgentStatusFilter construction with FilterComparator") {
      val f: HostApi.AgentStatusFilter =
        HostApi.AgentStatusFilter(HostApi.FilterComparator.Equal, HostApi.AgentStatus.Running)
      assertTrue(f != null)
    },

    test("AgentVersionFilter construction") {
      val f: HostApi.AgentVersionFilter = HostApi.AgentVersionFilter(HostApi.FilterComparator.GreaterEqual, BigInt(2))
      assertTrue(f != null)
    },

    test("AgentCreatedAtFilter construction") {
      val f: HostApi.AgentCreatedAtFilter =
        HostApi.AgentCreatedAtFilter(HostApi.FilterComparator.Less, BigInt(1700000000))
      assertTrue(f != null)
    },

    test("AgentEnvFilter construction") {
      val f: HostApi.AgentEnvFilter = HostApi.AgentEnvFilter("ENV_VAR", HostApi.StringFilterComparator.Like, "prod%")
      assertTrue(f != null)
    },

    test("AgentConfigFilter construction") {
      val f: HostApi.AgentConfigFilter =
        HostApi.AgentConfigFilter("config-key", HostApi.StringFilterComparator.StartsWith, "prefix")
      assertTrue(f != null)
    },

    test("AgentPropertyFilter.key wraps AgentKeyFilter") {
      val keyFilter                       = HostApi.AgentKeyFilter(HostApi.StringFilterComparator.Equal, "test")
      val pf: HostApi.AgentPropertyFilter = HostApi.AgentPropertyFilter.key(keyFilter)
      assertTrue(pf != null)
    },

    test("AgentPropertyFilter.status wraps AgentStatusFilter") {
      val statusFilter                    = HostApi.AgentStatusFilter(HostApi.FilterComparator.Equal, HostApi.AgentStatus.Idle)
      val pf: HostApi.AgentPropertyFilter = HostApi.AgentPropertyFilter.status(statusFilter)
      assertTrue(pf != null)
    },

    test("AgentPropertyFilter.version wraps AgentVersionFilter") {
      val versionFilter                   = HostApi.AgentVersionFilter(HostApi.FilterComparator.GreaterEqual, BigInt(1))
      val pf: HostApi.AgentPropertyFilter = HostApi.AgentPropertyFilter.version(versionFilter)
      assertTrue(pf != null)
    },

    test("AgentPropertyFilter.createdAt wraps AgentCreatedAtFilter") {
      val createdAtFilter                 = HostApi.AgentCreatedAtFilter(HostApi.FilterComparator.Greater, BigInt(0))
      val pf: HostApi.AgentPropertyFilter = HostApi.AgentPropertyFilter.createdAt(createdAtFilter)
      assertTrue(pf != null)
    },

    test("AgentPropertyFilter.env wraps AgentEnvFilter") {
      val envFilter                       = HostApi.AgentEnvFilter("KEY", HostApi.StringFilterComparator.NotEqual, "val")
      val pf: HostApi.AgentPropertyFilter = HostApi.AgentPropertyFilter.env(envFilter)
      assertTrue(pf != null)
    },

    test("AgentPropertyFilter.config wraps AgentConfigFilter") {
      val configFilter                    = HostApi.AgentConfigFilter("cfg", HostApi.StringFilterComparator.Equal, "v")
      val pf: HostApi.AgentPropertyFilter = HostApi.AgentPropertyFilter.config(configFilter)
      assertTrue(pf != null)
    },

    test("AgentAllFilter combines multiple AgentPropertyFilters") {
      val nameFilter =
        HostApi.AgentPropertyFilter.key(HostApi.AgentKeyFilter(HostApi.StringFilterComparator.Equal, "a"))
      val statusFilter = HostApi.AgentPropertyFilter.status(
        HostApi.AgentStatusFilter(HostApi.FilterComparator.Equal, HostApi.AgentStatus.Running)
      )
      val all: HostApi.AgentAllFilter = HostApi.AgentAllFilter(List(nameFilter, statusFilter))
      assertTrue(all != null)
    },

    test("AgentAnyFilter combines multiple AgentAllFilters") {
      val all1 = HostApi.AgentAllFilter(
        List(HostApi.AgentPropertyFilter.key(HostApi.AgentKeyFilter(HostApi.StringFilterComparator.Equal, "a")))
      )
      val all2 = HostApi.AgentAllFilter(
        List(HostApi.AgentPropertyFilter.key(HostApi.AgentKeyFilter(HostApi.StringFilterComparator.Equal, "b")))
      )
      val any: HostApi.AgentAnyFilter = HostApi.AgentAnyFilter(List(all1, all2))
      assertTrue(any != null)
    },

    // ---------------------------------------------------------------------------
    // Literal companion object construction
    // ---------------------------------------------------------------------------

    test("UuidLiteral companion constructs from js.BigInts") {
      val uuid: HostApi.UuidLiteral = HostApi.UuidLiteral(js.BigInt(123), js.BigInt(456))
      assertTrue(uuid != null)
    },

    test("ComponentIdLiteral companion constructs from UuidLiteral") {
      val uuid                            = HostApi.UuidLiteral(js.BigInt(1), js.BigInt(2))
      val cid: HostApi.ComponentIdLiteral = HostApi.ComponentIdLiteral(uuid)
      assertTrue(cid != null)
    },

    test("PromiseIdLiteral companion constructs from AgentId, fingerprint and oplog index") {
      val aid         = AgentId(new java.util.UUID(1L, 2L))
      val fingerprint = HostApi.UuidLiteral(js.BigInt(3), js.BigInt(4))
      val pid         = HostApi.PromiseIdLiteral(aid, fingerprint, js.BigInt(42))
      assertTrue(
        golem.host.js.JsAgentId.toAgentId(pid.agentId) == aid,
        pid.fingerprint.highBits == js.BigInt(3),
        pid.fingerprint.lowBits == js.BigInt(4),
        pid.oplogIdx == js.BigInt(42)
      )
    }
  ) @@ TestAspect.sequential
}
