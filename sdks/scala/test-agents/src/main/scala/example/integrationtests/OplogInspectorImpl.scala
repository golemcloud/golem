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

import golem.HostApi
import golem.concurrent.Implicits.global
import golem.host.OplogApi
import golem.runtime.annotations.agentImplementation
import golem.schema.TypedSchemaValue

import scala.annotation.unused
import scala.concurrent.Future

@agentImplementation()
final class OplogInspectorImpl(@unused private val name: String) extends OplogInspector {

  override def inspectRecent(): Future[String] = HostApi.getSelfMetadata().flatMap { meta =>
    val sb       = new StringBuilder
    val startIdx = BigInt(0)

    sb.append(s"=== Oplog Inspector (agent=${meta.agentId}) ===\n")
    sb.append(s"Reading from index $startIdx\n\n")

    OplogApi.GetOplog(meta.agentId, startIdx).getNext().map {
      case None =>
        sb.append("No entries found.\n").toString()
      case Some(entries) =>
        entries.zipWithIndex.foreach { case (entry, i) =>
          sb.append(s"[$i] ${describeAttribution(entry.attribution)} ${describeEntry(entry.entry)}\n")
        }
        sb.toString()
    }
  }

  override def searchOplog(text: String): Future[String] = HostApi.getSelfMetadata().flatMap { meta =>
    val sb = new StringBuilder
    sb.append(s"=== Searching oplog for '$text' ===\n")

    val search = OplogApi.SearchOplog(meta.agentId, text)
    // A page is empty when the search stops at its scan budget before a match, so read on until
    // a page has results or the search ends.
    def firstResults(): Future[Option[List[(OplogApi.OplogIndex, OplogApi.AttributedOplogEntry)]]] =
      search.getNext().flatMap {
        case Some(results) if results.isEmpty => firstResults()
        case page                             => Future.successful(page)
      }
    firstResults().map {
      case None =>
        sb.append("No matching entries.\n").toString()
      case Some(results) =>
        results.foreach { case (idx, entry) =>
          sb.append(s"  [oplog#$idx] ${describeAttribution(entry.attribution)} ${describeEntry(entry.entry)}\n")
        }
        sb.toString()
    }
  }

  private def describeAttribution(attribution: OplogApi.Attribution): String =
    attribution match {
      case OplogApi.Attribution.Agent           => "by=agent"
      case OplogApi.Attribution.Entity(context) =>
        val chain = (context.ancestors :+ context.invocation).map(i => s"${i.entity.name}#${i.startIndex}")
        s"by=entity(${chain.mkString(">")})"
    }

  private def describeEntry(e: OplogApi.OplogEntry): String = {
    val ts = s"${e.timestamp.seconds}s"
    e match {
      case OplogApi.OplogEntry.Create(p) =>
        s"CREATE @ $ts revision=${p.componentRevision}"

      case OplogApi.OplogEntry.Start(p) =>
        s"START @ $ts func=${p.functionName} type=${p.wrappedFunctionType.tag}"

      case OplogApi.OplogEntry.End(p) =>
        s"END @ $ts start=${p.startIndex} forced=${p.forcedCommit}"

      case OplogApi.OplogEntry.Cancelled(p) =>
        s"CANCELLED @ $ts start=${p.startIndex}"

      case OplogApi.OplogEntry.CompletionDiscarded(p) =>
        s"COMPLETION_DISCARDED @ $ts start=${p.startIndex}"

      case OplogApi.OplogEntry.CompletionDelivered(p) =>
        s"COMPLETION_DELIVERED @ $ts start=${p.startIndex}"

      case OplogApi.OplogEntry.HostCall(p) =>
        val reqSummary = summarizeTyped(p.request)
        val resSummary = summarizeTyped(p.response)
        s"IMPORT @ $ts func=${p.functionName} req=$reqSummary res=$resSummary type=${p.wrappedFunctionType.tag}"

      case OplogApi.OplogEntry.AgentInvocationStarted(p) =>
        val reqCount = p.request.size
        s"EXPORT @ $ts func=${p.functionName} params=$reqCount inv=${p.invocationId}"

      case OplogApi.OplogEntry.AgentInvocationReturned(p) =>
        s"RETURNED @ $ts inv=${p.invocationId} result=${summarizeTyped(p.result)}"

      case OplogApi.OplogEntry.AgentInvocationFinished(p) =>
        val resp = p.response.map(summarizeTyped).getOrElse("void")
        s"COMPLETED @ $ts response=$resp fuel=${p.consumedFuel}"

      case OplogApi.OplogEntry.AgentInvocationSettled(p) =>
        s"SETTLED @ $ts inv=${p.invocationId} fuel=${p.consumedFuel}"

      case OplogApi.OplogEntry.Suspend(t) => s"SUSPEND @ ${t.seconds}s"
      case OplogApi.OplogEntry.Error(p)   =>
        s"ERROR @ $ts kind=${p.kind} '${p.error}' retryFrom=${p.retryFrom}"
      case OplogApi.OplogEntry.RecoverySucceeded(t)      => s"RECOVERY_SUCCEEDED @ ${t.seconds}s"
      case OplogApi.OplogEntry.Interrupted(_)            => s"INTERRUPTED @ $ts"
      case OplogApi.OplogEntry.Exited(t)                 => s"EXITED @ ${t.seconds}s"
      case OplogApi.OplogEntry.SetRetryPolicy(p)         => s"SET_RETRY_POLICY @ $ts name=${p.name}"
      case OplogApi.OplogEntry.RemoveRetryPolicy(p)      => s"REMOVE_RETRY_POLICY @ $ts name=${p.name}"
      case OplogApi.OplogEntry.BeginRemoteWrite(t)       => s"BEGIN_REMOTE_WRITE @ ${t.seconds}s"
      case OplogApi.OplogEntry.EndRemoteWrite(p)         => s"END_REMOTE_WRITE @ $ts begin=${p.beginIndex}"
      case OplogApi.OplogEntry.PendingAgentInvocation(p) =>
        val invDesc = p.invocation match {
          case OplogApi.AgentInvocation.ExportedFunction(params)    => s"func(${params.functionName})"
          case OplogApi.AgentInvocation.AgentInitialization(key, _) => s"agent-init(key=$key)"
          case OplogApi.AgentInvocation.ExternalTool(id, _)         => s"external-tool(id=$id)"
          case OplogApi.AgentInvocation.SaveSnapshot(_)             => "save-snapshot"
          case OplogApi.AgentInvocation.LoadSnapshot(_)             => "load-snapshot"
          case OplogApi.AgentInvocation.ProcessOplogEntries(key, _) => s"process-oplog(key=$key)"
          case OplogApi.AgentInvocation.ManualUpdate(rev, _)        => s"manual-update(rev=$rev)"
        }
        s"PENDING_INVOCATION @ $ts $invDesc"
      case OplogApi.OplogEntry.PendingUpdate(p) =>
        val desc = p.updateDescription match {
          case OplogApi.UpdateDescription.AutoUpdate           => "auto"
          case OplogApi.UpdateDescription.SnapshotBased(d, fs) =>
            s"snapshot(${d.length}B fs=${fs.getOrElse("none")})"
        }
        s"PENDING_UPDATE @ $ts rev=${p.targetRevision} $desc"
      case OplogApi.OplogEntry.SuccessfulUpdate(p) =>
        s"SUCCESS_UPDATE @ $ts rev=${p.targetRevision} size=${p.newComponentSize} plugins=${p.newActivePlugins.size}"
      case OplogApi.OplogEntry.FailedUpdate(p) =>
        s"FAILED_UPDATE @ $ts rev=${p.targetRevision} detail=${p.details.getOrElse("none")}"
      case OplogApi.OplogEntry.GrowMemory(p)     => s"GROW_MEMORY @ $ts delta=${p.delta}"
      case OplogApi.OplogEntry.CreateResource(p) => s"CREATE_RES @ $ts id=${p.resourceId} ${p.owner}.${p.name}"
      case OplogApi.OplogEntry.DropResource(p)   => s"DROP_RES @ $ts id=${p.resourceId} ${p.owner}.${p.name}"
      case OplogApi.OplogEntry.Log(p)            =>
        val level = p.level match {
          case OplogApi.LogLevel.Stdout   => "STDOUT"
          case OplogApi.LogLevel.Stderr   => "STDERR"
          case OplogApi.LogLevel.Trace    => "TRACE"
          case OplogApi.LogLevel.Debug    => "DEBUG"
          case OplogApi.LogLevel.Info     => "INFO"
          case OplogApi.LogLevel.Warn     => "WARN"
          case OplogApi.LogLevel.Error    => "ERROR"
          case OplogApi.LogLevel.Critical => "CRITICAL"
        }
        s"LOG @ $ts [$level] ${p.context}: ${p.message}"
      case OplogApi.OplogEntry.Restart(t)                                                      => s"RESTART @ ${t.seconds}s"
      case OplogApi.OplogEntry.Resumed(_)                                                      => s"RESUMED @ $ts"
      case OplogApi.OplogEntry.ResumeRequested(_)                                              => s"RESUME_REQUESTED @ $ts"
      case OplogApi.OplogEntry.SimulatedCrash(_)                                               => s"SIMULATED_CRASH @ $ts"
      case OplogApi.OplogEntry.ActivatePlugin(p)                                               => s"ACTIVATE_PLUGIN @ $ts ${p.plugin.name}@${p.plugin.version}"
      case OplogApi.OplogEntry.DeactivatePlugin(p)                                             => s"DEACTIVATE_PLUGIN @ $ts ${p.plugin.name}@${p.plugin.version}"
      case OplogApi.OplogEntry.Revert(p)                                                       => s"REVERT @ $ts range=[${p.start},${p.end}]"
      case OplogApi.OplogEntry.CancelPendingInvocation(p)                                      => s"CANCEL @ $ts inv=${p.invocationId}"
      case OplogApi.OplogEntry.BeginRemoteTransaction(p)                                       => s"BEGIN_TX @ $ts id=${p.transactionId}"
      case OplogApi.OplogEntry.PreCommitRemoteTransaction(p)                                   => s"PRE_COMMIT_TX @ $ts begin=${p.beginIndex}"
      case OplogApi.OplogEntry.PreRollbackRemoteTransaction(p)                                 => s"PRE_ROLLBACK_TX @ $ts begin=${p.beginIndex}"
      case OplogApi.OplogEntry.CommittedRemoteTransaction(p)                                   => s"COMMITTED_TX @ $ts begin=${p.beginIndex}"
      case OplogApi.OplogEntry.RolledBackRemoteTransaction(p)                                  => s"ROLLED_BACK_TX @ $ts begin=${p.beginIndex}"
      case OplogApi.OplogEntry.Snapshot(t, OplogApi.SnapshotState.Application(data, mime), fs) =>
        s"SNAPSHOT @ ${t.seconds}s ${data.length}B mime=$mime fs=${fs.getOrElse("none")}"
      case OplogApi.OplogEntry.Snapshot(t, OplogApi.SnapshotState.RuntimeImage(_, base, size, _, _), fs) =>
        s"SNAPSHOT @ ${t.seconds}s runtime-image ${size}B base=$base fs=${fs.getOrElse("none")}"
      case OplogApi.OplogEntry.SnapshotConfirmed(t, fs)               => s"SNAPSHOT_CONFIRMED @ ${t.seconds}s fs=$fs"
      case OplogApi.OplogEntry.PeriodicSnapshotRejections(t, indexes) =>
        s"PERIODIC_SNAPSHOT_REJECTIONS @ ${t.seconds}s indexes=${indexes.mkString(",")}"
      case OplogApi.OplogEntry.SpanClosed(t, idx, sf) =>
        s"SPAN_CLOSED @ ${t.seconds}s start=${idx.getOrElse("none")} span=${sf.spanId} outcome=${sf.outcome}"
      case OplogApi.OplogEntry.FilesystemOrderingPoint(t, anchor, point) =>
        s"FILESYSTEM_ORDERING_POINT @ ${t.seconds}s anchor=$anchor point=$point"
      case OplogApi.OplogEntry.RpcWaiterRegistered(t, inv, waiter, _, _) =>
        s"RPC_WAITER_REGISTERED @ ${t.seconds}s inv=$inv waiter=$waiter"
      case OplogApi.OplogEntry.RpcWaitersWoken(t, inv)             => s"RPC_WAITERS_WOKEN @ ${t.seconds}s inv=$inv"
      case OplogApi.OplogEntry.InvocationCancelRequested(t, id, _) =>
        s"INVOCATION_CANCEL_REQUESTED @ ${t.seconds}s invocation=$id"
      case OplogApi.OplogEntry.InvocationCancelDelivered(t, id) =>
        s"INVOCATION_CANCEL_DELIVERED @ ${t.seconds}s invocation=$id"
      case OplogApi.OplogEntry.AwaitedRpc(t, id, kind) =>
        s"AWAITED_RPC @ ${t.seconds}s invocation=$id kind=$kind"
      case OplogApi.OplogEntry.OplogProcessorCheckpoint(p) =>
        s"OPLOG_CHECKPOINT @ $ts plugin=${p.plugin.name} confirmed=${p.confirmedUpTo}"
    }
  }

  private def summarizeTyped(tv: TypedSchemaValue): String = {
    val typeCount = tv.graph.defs.size + 1
    s"TYPED(${tv.value.productPrefix}, $typeCount types)"
  }
}
