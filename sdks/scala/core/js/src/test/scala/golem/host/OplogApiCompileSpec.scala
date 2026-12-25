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

package golem.host

import golem.HostApi
import golem.schema.{IntoSchema, TypedSchemaValue}
import zio.test._

import scala.scalajs.js

object OplogApiCompileSpec extends ZIOSpecDefault {
  import OplogApi._

  private val ts                            = ContextApi.DateTime(BigInt(1700000000L), 500000000)
  private val attr                          = ContextApi.Attribute("k", ContextApi.AttributeValue.StringValue("v"))
  private val sampleTyped: TypedSchemaValue = IntoSchema[String].toTyped("test")

  private val invocationUuid = new java.util.UUID(1L, 2L)
  private val pluginDesc     = PluginInstallationDescription(invocationUuid, "first", "plug", "1.0", Map("key" -> "val"))
  private val oplogRegion    = OplogRegion(BigInt(0), BigInt(10))
  private val walletPin      = PublicInvocationWalletPin(
    PermissionsApi.WalletVersionToken(Vector[Byte](1, 2, 3), BigInt(7)),
    Some(new java.util.UUID(10L, 20L))
  )

  private val localSpan                 = LocalSpanData("span1", ts, Some("parent"), Some(BigInt(1)), List(attr), inherited = false)
  private val externalSpan              = ExternalSpanData("span2")
  private val spanDatas: List[SpanData] = List(SpanData.LocalSpan(localSpan), SpanData.ExternalSpan(externalSpan))

  private val sampleCaller = PublicCaller(
    original = PublicPrincipal.User(PublicPrincipalRef("https://idp.example", "bob"), ts),
    immediate = PublicPrincipal.Agent(
      PublicPrincipalRef("https://golem.example", "agent:relay"),
      golem.AgentId(new java.util.UUID(3L, 4L)),
      "Relay",
      new java.util.UUID(5L, 6L)
    ),
    tokens = List(PublicTokenProvenance(new java.util.UUID(7L, 8L), None))
  )

  private val agentInvocations: List[AgentInvocation] = List(
    AgentInvocation.ExportedFunction(
      AgentMethodInvocationParameters(
        invocationUuid,
        "func",
        Some(List(sampleTyped)),
        "trace1",
        List("state1"),
        List(spanDatas),
        sampleCaller
      )
    ),
    AgentInvocation.ManualUpdate(BigInt(2), sampleCaller),
    AgentInvocation.SaveSnapshot(sampleCaller),
    AgentInvocation.WebhookDelivery(
      invocationUuid,
      BigInt(3),
      ts,
      WebhookRequest("POST", List(WebhookHeader("content-type", "text/plain".getBytes)), "hi".getBytes),
      sampleCaller
    )
  )

  private val updateDescs: List[UpdateDescription] = List(
    UpdateDescription.AutoUpdate,
    UpdateDescription.SnapshotBased(Array[Byte](1, 2, 3), Some("u-3f2a1b0c-9d8e-4f7a-b6c5-d4e3f2a1b0c9"))
  )

  private val logLevels: List[LogLevel] = List(
    LogLevel.Stdout,
    LogLevel.Stderr,
    LogLevel.Trace,
    LogLevel.Debug,
    LogLevel.Info,
    LogLevel.Warn,
    LogLevel.Error,
    LogLevel.Critical
  )

  private def describeLogLevel(l: LogLevel): String = l match {
    case LogLevel.Stdout   => "stdout"
    case LogLevel.Stderr   => "stderr"
    case LogLevel.Trace    => "trace"
    case LogLevel.Debug    => "debug"
    case LogLevel.Info     => "info"
    case LogLevel.Warn     => "warn"
    case LogLevel.Error    => "error"
    case LogLevel.Critical => "critical"
  }

  @SuppressWarnings(Array("all"))
  private def describeEntry(e: OplogEntry): String = e match {
    case OplogEntry.Create(p)                                                               => s"create(${p.componentRevision})"
    case OplogEntry.Start(p)                                                                => s"start(${p.functionName})"
    case OplogEntry.End(p)                                                                  => s"end(${p.startIndex})"
    case OplogEntry.Cancelled(p)                                                            => s"cancelled(${p.startIndex})"
    case OplogEntry.CompletionDiscarded(p)                                                  => s"completion-discarded(${p.startIndex})"
    case OplogEntry.CompletionDelivered(p)                                                  => s"completion-delivered(${p.startIndex})"
    case OplogEntry.HostCall(p)                                                             => s"import(${p.functionName})"
    case OplogEntry.AgentInvocationStarted(p)                                               => s"export(${p.functionName})"
    case OplogEntry.AgentInvocationReturned(p)                                              => s"returned(${p.invocationId})"
    case OplogEntry.AgentInvocationFinished(p)                                              => s"completed(${p.consumedFuel})"
    case OplogEntry.AgentInvocationFailed(p)                                                => s"failed(${p.error})"
    case OplogEntry.AgentInvocationSettled(p)                                               => s"settled(${p.consumedFuel})"
    case OplogEntry.Suspend(t)                                                              => s"suspend(${t.seconds})"
    case OplogEntry.Error(p)                                                                => s"error(${p.kind},${p.error})"
    case OplogEntry.RecoverySucceeded(t)                                                    => s"recovery-succeeded(${t.seconds})"
    case OplogEntry.Interrupted(t)                                                          => s"interrupted(${t.seconds})"
    case OplogEntry.Exited(t)                                                               => s"exited(${t.seconds})"
    case OplogEntry.SetRetryPolicy(p)                                                       => s"set-retry(${p.name})"
    case OplogEntry.RemoveRetryPolicy(p)                                                    => s"remove-retry(${p.name})"
    case OplogEntry.BeginRemoteWrite(t)                                                     => s"begin-rw(${t.seconds})"
    case OplogEntry.EndRemoteWrite(p)                                                       => s"end-rw(${p.beginIndex})"
    case OplogEntry.PendingAgentInvocation(p)                                               => s"pending-inv(${p.invocation})"
    case OplogEntry.PendingUpdate(p)                                                        => s"pending-upd(${p.targetRevision})"
    case OplogEntry.SuccessfulUpdate(p)                                                     => s"success-upd(${p.targetRevision})"
    case OplogEntry.FailedUpdate(p)                                                         => s"failed-upd(${p.details})"
    case OplogEntry.GrowMemory(p)                                                           => s"grow(${p.delta})"
    case OplogEntry.CreateResource(p)                                                       => s"create-res(${p.name})"
    case OplogEntry.DropResource(p)                                                         => s"drop-res(${p.name})"
    case OplogEntry.Log(p)                                                                  => s"log(${p.level},${p.message})"
    case OplogEntry.Restart(t)                                                              => s"restart(${t.seconds})"
    case OplogEntry.Resumed(p)                                                              => s"resumed(${p.timestamp.seconds}, ${p.requester.isDefined})"
    case OplogEntry.SimulatedCrash(p)                                                       => s"simulated-crash(${p.requester})"
    case OplogEntry.ResumeRequested(p)                                                      => s"resume-requested(${p.requester})"
    case OplogEntry.ActivatePlugin(p)                                                       => s"activate(${p.plugin.name})"
    case OplogEntry.DeactivatePlugin(p)                                                     => s"deactivate(${p.plugin.name})"
    case OplogEntry.Revert(p)                                                               => s"revert(${p.start})"
    case OplogEntry.CancelPendingInvocation(p)                                              => s"cancel(${p.invocationId})"
    case OplogEntry.BeginRemoteTransaction(p)                                               => s"begin-tx(${p.transactionId})"
    case OplogEntry.PreCommitRemoteTransaction(p)                                           => s"pre-commit(${p.beginIndex})"
    case OplogEntry.PreRollbackRemoteTransaction(p)                                         => s"pre-rollback(${p.beginIndex})"
    case OplogEntry.CommittedRemoteTransaction(p)                                           => s"committed(${p.beginIndex})"
    case OplogEntry.RolledBackRemoteTransaction(p)                                          => s"rolled-back(${p.beginIndex})"
    case OplogEntry.Snapshot(ts, SnapshotState.Application(_, mime), fs)                    => s"snapshot($ts,$mime,$fs)"
    case OplogEntry.Snapshot(ts, SnapshotState.RuntimeImage(binding, base, size, _, _), fs) =>
      s"runtime-image($ts,${binding.formatVersion},$base,$size,$fs)"
    case OplogEntry.SnapshotConfirmed(ts, fs)               => s"snapshot-confirmed($ts,$fs)"
    case OplogEntry.PeriodicSnapshotRejections(ts, indexes) =>
      s"periodic-snapshot-rejections($ts,$indexes)"
    case OplogEntry.SecretStandInCreated(ts, secret)    => s"secret-stand-in-created($ts,$secret)"
    case OplogEntry.WebhookCreated(p)                   => s"webhook-created(${p.number},${p.kind})"
    case OplogEntry.PromiseCreated(p)                   => s"promise-created(${p.number},${p.creatingInvocationId})"
    case OplogEntry.WebhookClosed(p)                    => s"webhook-closed(${p.number})"
    case OplogEntry.PromiseCompleted(p)                 => s"promise-completed(${p.number})"
    case OplogEntry.WebhookGate(p)                      => s"webhook-gate(${p.number},${p.open})"
    case OplogEntry.SpanClosed(ts, idx, sf)             => s"span-closed($ts,$idx,${sf.outcome})"
    case e: OplogEntry.FilesystemOrderingPoint          => s"filesystem-ordering-point(${e.anchor},${e.point})"
    case e: OplogEntry.RpcWaiterRegistered              => s"rpc-waiter-registered(${e.invocationId},${e.waiterAgentId})"
    case e: OplogEntry.RpcWaitersWoken                  => s"rpc-waiters-woken(${e.invocationId})"
    case OplogEntry.InvocationCancelRequested(_, id, _) => s"cancel-requested($id)"
    case OplogEntry.InvocationCancelDelivered(_, id)    => s"cancel-delivered($id)"
    case OplogEntry.AwaitedRpc(_, id, kind)             => s"awaited-rpc($id,$kind)"
    case OplogEntry.OplogProcessorCheckpoint(p)         => s"checkpoint(${p.confirmedUpTo})"
  }

  private val mockAgentId = golem.AgentId(java.util.UUID.fromString("0a1b2c3d-4e5f-8a6b-9c7d-0e1f2a3b4c5d"))

  private val allEntries: List[OplogEntry] =
    List(
      OplogEntry.Create(
        CreateParameters(
          ts,
          mockAgentId,
          Some("test-agent"),
          OwnerKind.ComponentAgent,
          BigInt(1),
          Map("env" -> "val"),
          "golem",
          "test-env",
          None,
          BigInt(1024),
          BigInt(65536),
          List(pluginDesc),
          neverLive = true
        )
      ),
      OplogEntry.Suspend(ts),
      OplogEntry.Interrupted(ts),
      OplogEntry.Exited(ts),
      OplogEntry.BeginRemoteWrite(ts),
      OplogEntry.Restart(ts),
      OplogEntry.Resumed(ResumedParameters(ts, None)),
      OplogEntry.Error(ErrorParameters(ts, OplogErrorKind.Invocation, Some(invocationUuid), "boom", BigInt(5))),
      OplogEntry.Error(ErrorParameters(ts, OplogErrorKind.Recovery, None, "replay failed", BigInt(5))),
      OplogEntry.RecoverySucceeded(ts),
      OplogEntry.SetRetryPolicy(
        SetRetryPolicyParameters(ts, None, "default", 0, """{"nodes":[]}""", """{"nodes":[]}""")
      ),
      OplogEntry.RemoveRetryPolicy(RemoveRetryPolicyParameters(ts, None, "default")),
      OplogEntry.EndRemoteWrite(EndRemoteWriteParameters(ts, BigInt(2))),
      OplogEntry.GrowMemory(GrowMemoryParameters(ts, BigInt(65536))),
      OplogEntry.CancelPendingInvocation(CancelPendingInvocationParameters(ts, invocationUuid, None, None)),
      OplogEntry.CancelPendingInvocation(
        CancelPendingInvocationParameters(ts, invocationUuid, None, Some(PendingInvocationRemovalReason.Age))
      ),
      OplogEntry.WebhookCreated(
        WebhookCreatedParameters(
          ts,
          BigInt(3),
          WebhookKind.Multishot,
          WebhookOptions(List("POST"), BigInt(1024), BigInt(8)),
          Some(invocationUuid)
        )
      ),
      OplogEntry.PromiseCreated(PromiseCreatedParameters(ts, BigInt(4), sampleTyped.graph, invocationUuid, None)),
      OplogEntry.WebhookClosed(WebhookClosedParameters(ts, BigInt(3))),
      OplogEntry.PromiseCompleted(PromiseCompletedParameters(ts, BigInt(4), sampleTyped)),
      OplogEntry.WebhookGate(WebhookGateParameters(ts, BigInt(3), open = false)),
      OplogEntry.BeginRemoteTransaction(BeginRemoteTransactionParameters(ts, "tx-1")),
      OplogEntry.PreCommitRemoteTransaction(RemoteTransactionParameters(ts, BigInt(10))),
      OplogEntry.PreRollbackRemoteTransaction(RemoteTransactionParameters(ts, BigInt(11))),
      OplogEntry.CommittedRemoteTransaction(RemoteTransactionParameters(ts, BigInt(12))),
      OplogEntry.RolledBackRemoteTransaction(RemoteTransactionParameters(ts, BigInt(13))),
      OplogEntry.Snapshot(
        ts,
        SnapshotState.Application(Array[Byte](1), "application/octet-stream"),
        Some("p-3f2a1b0c-9d8e-4f7a-b6c5-d4e3f2a1b0c9")
      ),
      OplogEntry.Snapshot(
        ts,
        SnapshotState.RuntimeImage(
          RuntimeImageBinding(componentRevision = 2L, wasmHash = Array[Byte](7), formatVersion = 1L),
          RuntimeImageBase.Link(BigInt(4)),
          BigInt(512),
          Array[Byte](5, 6),
          RuntimeImageOpenEntries(List(BigInt(2)), List(BigInt(3)))
        ),
        None
      ),
      OplogEntry.SnapshotConfirmed(ts, "p-3f2a1b0c-9d8e-4f7a-b6c5-d4e3f2a1b0c9"),
      OplogEntry.PeriodicSnapshotRejections(ts, List(BigInt(3), BigInt(5))),
      OplogEntry.SecretStandInCreated(ts, "‹secret config.api-key›"),
      OplogEntry.SpanClosed(ts, Some(BigInt(7)), SpanFinished("span-1", ts, SpanOutcome.Completed)),
      OplogEntry.FilesystemOrderingPoint(ts, BigInt(21), BigInt(1)),
      OplogEntry.RpcWaiterRegistered(ts, invocationUuid, mockAgentId, invocationUuid, invocationUuid),
      OplogEntry.RpcWaitersWoken(ts, invocationUuid),
      OplogEntry.InvocationCancelRequested(ts, invocationUuid, Some(BigInt(7))),
      OplogEntry.InvocationCancelDelivered(ts, invocationUuid),
      OplogEntry.AwaitedRpc(ts, invocationUuid, "bound"),
      OplogEntry.AgentInvocationFinished(
        AgentInvocationFinishedParameters(ts, invocationUuid, Some(sampleTyped), 1000L, true)
      ),
      OplogEntry.AgentInvocationFinished(AgentInvocationFinishedParameters(ts, invocationUuid, None, 0L, false)),
      OplogEntry.HostCall(
        HostCallParameters(
          ts,
          "wasi:io/read",
          sampleTyped,
          sampleTyped,
          DurabilityApi.DurableFunctionType.ReadRemote
        )
      ),
      OplogEntry.Start(
        StartParameters(
          ts,
          None,
          "wasi:io/read",
          None,
          None,
          Some(sampleTyped),
          DurabilityApi.DurableFunctionType.ReadRemote
        )
      ),
      OplogEntry.End(EndParameters(ts, BigInt(4), Some(sampleTyped), forcedCommit = true)),
      OplogEntry.Cancelled(CancelledParameters(ts, BigInt(5), None)),
      OplogEntry.CompletionDiscarded(CompletionDiscardedParameters(ts, BigInt(6))),
      OplogEntry.CompletionDelivered(CompletionDeliveredParameters(ts, BigInt(7))),
      OplogEntry.AgentInvocationStarted(
        AgentInvocationStartedParameters(
          ts,
          "increment",
          List(sampleTyped),
          Some(invocationUuid),
          "trace-1",
          List("state"),
          List(spanDatas),
          walletPin,
          Some(sampleCaller)
        )
      ),
      OplogEntry.PendingAgentInvocation(PendingAgentInvocationParameters(ts, agentInvocations.head, None)),
      OplogEntry.PendingUpdate(PendingUpdateParameters(ts, BigInt(3), UpdateDescription.AutoUpdate, sampleCaller)),
      OplogEntry.SuccessfulUpdate(SuccessfulUpdateParameters(ts, BigInt(3), BigInt(1024), List(pluginDesc))),
      OplogEntry.FailedUpdate(FailedUpdateParameters(ts, BigInt(3), Some("compile error"))),
      OplogEntry.FailedUpdate(FailedUpdateParameters(ts, BigInt(3), None)),
      OplogEntry.CreateResource(CreateResourceParameters(ts, BigInt(1), "handle", "golem:api")),
      OplogEntry.DropResource(DropResourceParameters(ts, BigInt(1), "handle", "golem:api")),
      OplogEntry.Log(
        LogParameters(ts, None, LogLevel.Info, "main", "started", Some(LogTraceContext("trace-1", "span-1")))
      ),
      OplogEntry.ActivatePlugin(ActivatePluginParameters(ts, pluginDesc, sampleCaller)),
      OplogEntry.DeactivatePlugin(DeactivatePluginParameters(ts, pluginDesc, sampleCaller)),
      OplogEntry.Revert(RevertParameters(ts, BigInt(0), BigInt(10), BigInt(3), sampleCaller)),
      OplogEntry.Resumed(ResumedParameters(ts, Some(sampleCaller))),
      OplogEntry.CancelPendingInvocation(
        CancelPendingInvocationParameters(ts, invocationUuid, Some(sampleCaller), None)
      ),
      OplogEntry.SimulatedCrash(SimulatedCrashParameters(ts, sampleCaller)),
      OplogEntry.ResumeRequested(ResumeRequestedParameters(ts, sampleCaller)),
      OplogEntry.Start(
        StartParameters(
          ts,
          None,
          "span-operation",
          None,
          None,
          None,
          DurabilityApi.DurableFunctionType.ReadLocal,
          Some(SpanStarted("span-1", "trace-1", Nil, None, Nil, ts, List(attr), SpanKind.Internal))
        )
      ),
      OplogEntry.End(
        EndParameters(
          ts,
          BigInt(4),
          None,
          forcedCommit = false,
          Some(SpanFinished("span-1", ts, SpanOutcome.Completed)),
          Some(SpanAttributes("span-1", List(attr)))
        )
      )
    )

  def spec = suite("OplogApiCompileSpec")(
    test("all OplogEntry variants constructed") {
      val distinctTags = allEntries.map(describeEntry).map(_.takeWhile(_ != '(')).distinct
      assertTrue(distinctTags.size == 56)
    },
    test("periodic snapshot rejections decode unsigned oplog indexes in order") {
      val raw = js.Dynamic.literal(
        tag = "periodic-snapshot-rejections",
        `val` = js.Dynamic.literal(
          timestamp = js.Dynamic.literal(seconds = js.BigInt("1700000000"), nanoseconds = 500000000),
          indexes = js.Array(js.BigInt("18446744073709551615"), js.BigInt("9"))
        )
      )
      assertTrue(
        OplogEntry
          .fromJs(raw) == OplogEntry.PeriodicSnapshotRejections(ts, List(BigInt("18446744073709551615"), BigInt(9)))
      )
    },
    test("secret stand-in hint decodes its public redaction") {
      val raw = js.Dynamic.literal(
        tag = "secret-stand-in-created",
        `val` = js.Dynamic.literal(
          timestamp = js.Dynamic.literal(seconds = js.BigInt("1700000000"), nanoseconds = 500000000),
          secret = "‹secret config.api-key›"
        )
      )
      assertTrue(OplogEntry.fromJs(raw) == OplogEntry.SecretStandInCreated(ts, "‹secret config.api-key›"))
    },
    test("webhook entries and a removal reason decode from their WIT form") {
      val timestamp = js.Dynamic.literal(seconds = js.BigInt("1700000000"), nanoseconds = 500000000)
      val created   = js.Dynamic.literal(
        tag = "webhook-created",
        `val` = js.Dynamic.literal(
          timestamp = timestamp,
          number = js.BigInt("3"),
          kind = "one-shot",
          options = js.Dynamic.literal(
            methods = js.Array("POST", "PUT"),
            maxBodyBytes = js.BigInt("1024"),
            bufferedCount = js.BigInt("8")
          )
        )
      )
      val cancelled = js.Dynamic.literal(
        tag = "cancel-pending-invocation",
        `val` = js.Dynamic.literal(
          timestamp = timestamp,
          invocationId = js.Dynamic.literal(highBits = js.BigInt("1"), lowBits = js.BigInt("2")),
          removalReason = "failed"
        )
      )
      assertTrue(
        OplogEntry.fromJs(created) == OplogEntry.WebhookCreated(
          WebhookCreatedParameters(
            ts,
            BigInt(3),
            WebhookKind.OneShot,
            WebhookOptions(List("POST", "PUT"), BigInt(1024), BigInt(8)),
            None
          )
        ),
        OplogEntry.fromJs(cancelled) == OplogEntry.CancelPendingInvocation(
          CancelPendingInvocationParameters(ts, invocationUuid, None, Some(PendingInvocationRemovalReason.Failed))
        )
      )
    },
    test("exhaustive OplogEntry match compiles") {
      allEntries.foreach(e => Predef.assert(describeEntry(e).nonEmpty))
      assertCompletes
    },
    test("every entry has timestamp") {
      allEntries.foreach(e => Predef.assert(e.timestamp.seconds >= BigInt(0)))
      assertCompletes
    },
    test("SpanData exhaustive match") {
      spanDatas.foreach {
        case SpanData.LocalSpan(d)    => Predef.assert(d.spanId.nonEmpty)
        case SpanData.ExternalSpan(d) => Predef.assert(d.spanId.nonEmpty)
      }
      assertCompletes
    },
    test("AgentInvocation exhaustive match") {
      agentInvocations.foreach {
        case AgentInvocation.ExportedFunction(p)       => Predef.assert(p.functionName.nonEmpty)
        case AgentInvocation.ManualUpdate(rev, r)      => Predef.assert(rev > 0 && r.tokens.nonEmpty)
        case AgentInvocation.AgentInitialization(k, _) => Predef.assert(k == invocationUuid)
        case AgentInvocation.ExternalTool(k, _)        => Predef.assert(k == invocationUuid)
        case AgentInvocation.SaveSnapshot(c)           => Predef.assert(c.tokens.nonEmpty)
        case AgentInvocation.LoadSnapshot(c)           => Predef.assert(c.tokens.nonEmpty)
        case AgentInvocation.ProcessOplogEntries(k, _) => Predef.assert(k == invocationUuid)
        case d: AgentInvocation.WebhookDelivery        => Predef.assert(d.request.body.nonEmpty)
      }
      assertCompletes
    },
    test("PublicPrincipal exhaustive match") {
      List(sampleCaller.original, sampleCaller.immediate, PublicPrincipal.Anonymous).foreach {
        case PublicPrincipal.User(pair, _)        => Predef.assert(pair.subject.nonEmpty)
        case PublicPrincipal.Account(pair, _, _)  => Predef.assert(pair.subject.nonEmpty)
        case PublicPrincipal.Agent(pair, _, _, _) => Predef.assert(pair.subject.nonEmpty)
        case PublicPrincipal.Tool(pair, _, _)     => Predef.assert(pair.subject.nonEmpty)
        case PublicPrincipal.Anonymous            => ()
      }
      assertCompletes
    },
    test("UpdateDescription exhaustive match") {
      updateDescs.foreach {
        case UpdateDescription.AutoUpdate          => Predef.assert(true)
        case UpdateDescription.SnapshotBased(d, _) => Predef.assert(d.nonEmpty)
      }
      assertCompletes
    },
    test("LogLevel exhaustive match") {
      logLevels.foreach(l => Predef.assert(describeLogLevel(l).nonEmpty))
      assertTrue(logLevels.size == 8)
    },
    test("supporting record construction") {
      assertTrue(
        pluginDesc.name == "plug",
        oplogRegion.start == BigInt(0),
        localSpan.spanId == "span1",
        externalSpan.spanId == "span2"
      )
    },
    test("OplogIndex type alias") {
      val idx: OplogIndex = BigInt(99)
      assertTrue(idx == BigInt(99))
    },
    test("owner kinds preserve the WIT discriminant") {
      assertTrue(
        OwnerKind.fromJs("component-agent") == OwnerKind.ComponentAgent,
        OwnerKind.fromJs("oplog-processor") == OwnerKind.OplogProcessor,
        OwnerKind.fromJs("standalone-tool") == OwnerKind.StandaloneTool,
        OwnerKind.values.length == 3
      )
    }
  )
}
