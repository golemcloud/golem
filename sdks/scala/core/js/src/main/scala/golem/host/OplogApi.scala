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

import golem.{AgentId, FutureInterop, HostApi}
import golem.host.js._
import golem.host.js.schema.JsTypedSchemaValue
import golem.schema.{SchemaGraph, TypedSchemaValue}
import golem.schema.wire.SchemaWire

import java.util.UUID
import scala.concurrent.Future
import scala.scalajs.js
import scala.scalajs.js.annotation.JSImport

/**
 * Scala.js facade for `golem:api/oplog@1.5.0`.
 *
 * Provides typed access to the oplog via `GetOplog` and `SearchOplog`
 * resources. Each `OplogEntry` variant is a full Scala sealed trait case,
 * matching the WIT definition.
 */
object OplogApi {

  type ActorInvocationStartedParameters = AgentInvocationStartedParameters
  val ActorInvocationStartedParameters: AgentInvocationStartedParameters.type = AgentInvocationStartedParameters
  type ActorInvocationFinishedParameters = AgentInvocationFinishedParameters
  val ActorInvocationFinishedParameters: AgentInvocationFinishedParameters.type = AgentInvocationFinishedParameters
  type ActorMethodInvocationParameters = AgentMethodInvocationParameters
  val ActorMethodInvocationParameters: AgentMethodInvocationParameters.type = AgentMethodInvocationParameters
  type ActorInvocation = AgentInvocation
  val ActorInvocation: AgentInvocation.type = AgentInvocation
  type PendingActorInvocationParameters = PendingAgentInvocationParameters
  val PendingActorInvocationParameters: PendingAgentInvocationParameters.type = PendingAgentInvocationParameters

  type OplogIndex = BigInt

  // ---------------------------------------------------------------------------
  // Supporting record types
  // ---------------------------------------------------------------------------

  final case class PluginInstallationDescription(
    installationId: java.util.UUID,
    installationName: String,
    name: String,
    version: String,
    parameters: Map[String, String]
  )

  enum OwnerKind {
    case ComponentAgent, OplogProcessor, StandaloneTool
  }

  object OwnerKind {
    private[host] def fromJs(raw: String): OwnerKind = raw match {
      case "component-agent" => ComponentAgent
      case "oplog-processor" => OplogProcessor
      case "standalone-tool" => StandaloneTool
      case other             => throw new IllegalArgumentException(s"Unknown owner kind: $other")
    }
  }

  final case class CreateParameters(
    timestamp: ContextApi.DateTime,
    agentId: AgentId,
    agentTypeName: Option[String],
    ownerKind: OwnerKind,
    componentRevision: BigInt,
    env: Map[String, String],
    createdBy: String,
    environmentId: String,
    parent: Option[AgentId],
    componentSize: BigInt,
    initialTotalLinearMemorySize: BigInt,
    initialActivePlugins: List[PluginInstallationDescription],
    neverLive: Boolean
  )

  final case class HostCallParameters(
    timestamp: ContextApi.DateTime,
    functionName: String,
    request: TypedSchemaValue,
    response: TypedSchemaValue,
    wrappedFunctionType: DurabilityApi.DurableFunctionType
  )

  enum SpanKind {
    case Internal, Client, Server
  }

  enum SpanOutcome {
    case Completed, Failed, Cancelled, Abandoned, Denied
  }

  final case class SpanLink(traceId: String, spanId: String, traceStates: List[String])

  final case class SpanStarted(
    spanId: String,
    traceId: String,
    traceStates: List[String],
    parentSpanId: Option[String],
    links: List[SpanLink],
    startedAt: ContextApi.DateTime,
    attributes: List[ContextApi.Attribute],
    kind: SpanKind
  )

  final case class SpanFinished(spanId: String, finishedAt: ContextApi.DateTime, outcome: SpanOutcome)

  final case class SpanAttributes(spanId: String, attributes: List[ContextApi.Attribute])

  /**
   * Identifies a durable call by its place in a call order: `anchor` is the
   * oplog index of the record that numbers the call, and `ordinal` is the place
   * of the call under it.
   */
  final case class DurableInvocationId(anchor: OplogIndex, ordinal: BigInt)

  final case class StartParameters(
    timestamp: ContextApi.DateTime,
    parentStartIndex: Option[OplogIndex],
    functionName: String,
    invocationId: Option[DurableInvocationId],
    observationalOwner: Option[OplogIndex],
    request: Option[TypedSchemaValue],
    wrappedFunctionType: DurabilityApi.DurableFunctionType,
    spanStarted: Option[SpanStarted] = None,
    denial: Option[String] = None
  )

  final case class EndParameters(
    timestamp: ContextApi.DateTime,
    startIndex: OplogIndex,
    response: Option[TypedSchemaValue],
    forcedCommit: Boolean,
    spanFinished: Option[SpanFinished] = None,
    spanAttributes: Option[SpanAttributes] = None
  )

  final case class CancelledParameters(
    timestamp: ContextApi.DateTime,
    startIndex: OplogIndex,
    partial: Option[TypedSchemaValue],
    spanFinished: Option[SpanFinished] = None
  )

  final case class CompletionDiscardedParameters(
    timestamp: ContextApi.DateTime,
    startIndex: OplogIndex
  )

  final case class CompletionDeliveredParameters(
    timestamp: ContextApi.DateTime,
    startIndex: OplogIndex
  )

  final case class LocalSpanData(
    spanId: String,
    start: ContextApi.DateTime,
    parent: Option[String],
    linkedContext: Option[BigInt],
    attributes: List[ContextApi.Attribute],
    inherited: Boolean
  )

  final case class ExternalSpanData(spanId: String)

  sealed trait SpanData extends Product with Serializable
  object SpanData {
    final case class LocalSpan(data: LocalSpanData)       extends SpanData
    final case class ExternalSpan(data: ExternalSpanData) extends SpanData
  }

  final case class PublicInvocationWalletPin(
    walletToken: PermissionsApi.WalletVersionToken,
    scopeCardId: Option[UUID]
  )

  /** The (issuer, subject) pair of a principal in an oplog record. */
  final case class PublicPrincipalRef(issuer: String, subject: String)

  /**
   * One principal of an invocation's caller, as the oplog shows it to a guest.
   * It never holds a user's claims.
   */
  sealed trait PublicPrincipal extends Product with Serializable
  object PublicPrincipal {
    final case class User(pair: PublicPrincipalRef, authenticatedAt: ContextApi.DateTime)       extends PublicPrincipal
    final case class Account(pair: PublicPrincipalRef, accountId: UUID, authentication: String) extends PublicPrincipal
    final case class Agent(
      pair: PublicPrincipalRef,
      agentId: AgentId,
      agentType: String,
      environmentId: UUID
    ) extends PublicPrincipal
    final case class Tool(pair: PublicPrincipalRef, environmentId: UUID, toolName: String) extends PublicPrincipal
    case object Anonymous                                                                  extends PublicPrincipal
  }

  /** A token that the request presented, and the pair of its maker. */
  final case class PublicTokenProvenance(id: UUID, maker: Option[PublicPrincipalRef])

  /**
   * The caller of a recorded invocation: the principal that started the chain,
   * the principal that made the call, and the tokens presented at the entry
   * point. Both roles are always present.
   */
  final case class PublicCaller(
    original: PublicPrincipal,
    immediate: PublicPrincipal,
    tokens: List[PublicTokenProvenance]
  )

  final case class AgentInvocationStartedParameters(
    timestamp: ContextApi.DateTime,
    functionName: String,
    request: List[TypedSchemaValue],
    invocationId: Option[UUID],
    traceId: String,
    traceStates: List[String],
    invocationContext: List[List[SpanData]],
    walletPin: PublicInvocationWalletPin,
    caller: Option[PublicCaller] = None
  )

  final case class AgentInvocationReturnedParameters(
    timestamp: ContextApi.DateTime,
    invocationId: UUID,
    result: TypedSchemaValue,
    methodName: Option[String],
    componentRevision: Long
  )

  final case class AgentInvocationFinishedParameters(
    timestamp: ContextApi.DateTime,
    invocationId: UUID,
    response: Option[TypedSchemaValue],
    consumedFuel: Long,
    awaitsSettlement: Boolean
  )

  final case class AgentInvocationFailedParameters(
    timestamp: ContextApi.DateTime,
    invocationId: UUID,
    error: String,
    startIndex: OplogIndex,
    awaitsSettlement: Boolean
  )

  final case class AgentInvocationSettledParameters(
    timestamp: ContextApi.DateTime,
    invocationId: UUID,
    consumedFuel: Long
  )

  sealed trait OplogErrorKind extends Product with Serializable
  object OplogErrorKind {
    case object Invocation extends OplogErrorKind
    case object Recovery   extends OplogErrorKind
  }

  final case class ErrorParameters(
    timestamp: ContextApi.DateTime,
    kind: OplogErrorKind,
    invocationId: Option[UUID],
    error: String,
    retryFrom: OplogIndex
  )

  final case class OplogRegion(start: OplogIndex, end: OplogIndex)

  final case class SetRetryPolicyParameters(
    timestamp: ContextApi.DateTime,
    invocationId: Option[DurableInvocationId],
    name: String,
    priority: Long,
    predicateJson: String,
    policyJson: String
  )

  final case class RemoveRetryPolicyParameters(
    timestamp: ContextApi.DateTime,
    invocationId: Option[DurableInvocationId],
    name: String
  )

  final case class EndRemoteWriteParameters(
    timestamp: ContextApi.DateTime,
    beginIndex: OplogIndex
  )

  final case class AgentMethodInvocationParameters(
    invocationId: UUID,
    functionName: String,
    input: Option[List[TypedSchemaValue]],
    traceId: String,
    traceStates: List[String],
    invocationContext: List[List[SpanData]],
    caller: PublicCaller
  )

  sealed trait AgentInvocation extends Product with Serializable
  object AgentInvocation {
    final case class ExportedFunction(params: AgentMethodInvocationParameters)     extends AgentInvocation
    final case class AgentInitialization(invocationId: UUID, caller: PublicCaller) extends AgentInvocation
    final case class ExternalTool(invocationId: UUID, caller: PublicCaller)        extends AgentInvocation
    final case class SaveSnapshot(caller: PublicCaller)                            extends AgentInvocation
    final case class LoadSnapshot(caller: PublicCaller)                            extends AgentInvocation
    final case class ProcessOplogEntries(invocationId: UUID, caller: PublicCaller) extends AgentInvocation

    /** A manual update. Its requester is who asked for it, not a caller. */
    final case class ManualUpdate(componentRevision: BigInt, requester: PublicCaller) extends AgentInvocation

    /** The delivery of a request that the webhook `webhookNumber` accepted. */
    final case class WebhookDelivery(
      invocationId: UUID,
      webhookNumber: BigInt,
      acceptedAt: ContextApi.DateTime,
      request: WebhookRequest,
      caller: PublicCaller
    ) extends AgentInvocation
  }

  final case class PendingAgentInvocationParameters(
    timestamp: ContextApi.DateTime,
    invocation: AgentInvocation,
    notBefore: Option[ContextApi.DateTime]
  )

  /** What a snapshot holds. */
  sealed trait SnapshotState extends Product with Serializable
  object SnapshotState {

    /** The state that the agent's `save-snapshot` hook returned. */
    final case class Application(data: Array[Byte], mimeType: String) extends SnapshotState

    /**
     * An image of the agent's Wasm runtime state, described without its bytes.
     * `digest` is the BLAKE3 hash of the image bytes.
     */
    final case class RuntimeImage(
      binding: RuntimeImageBinding,
      base: RuntimeImageBase,
      size: BigInt,
      digest: Array[Byte],
      openEntries: RuntimeImageOpenEntries
    ) extends SnapshotState
  }

  /**
   * The entries before a runtime image that were still open when it was taken:
   * the `AgentInvocationStarted` entry of each invocation in flight, and the
   * entries of the durable calls in flight that the guest had not received.
   */
  final case class RuntimeImageOpenEntries(invocations: List[OplogIndex], calls: List[OplogIndex])

  /**
   * What a runtime image belongs to: it restores only into the same component
   * revision and Wasm, with a decoder of the same image format.
   */
  final case class RuntimeImageBinding(componentRevision: Long, wasmHash: Array[Byte], formatVersion: Long)

  /** What a runtime image is stored against. */
  sealed trait RuntimeImageBase extends Product with Serializable
  object RuntimeImageBase {

    /** The image stands alone. */
    case object Full extends RuntimeImageBase

    /**
     * The image holds the changes since the image of the snapshot at this oplog
     * index.
     */
    final case class Link(base: OplogIndex) extends RuntimeImageBase
  }

  sealed trait UpdateDescription extends Product with Serializable
  object UpdateDescription {
    case object AutoUpdate                                                                extends UpdateDescription
    final case class SnapshotBased(data: Array[Byte], filesystemSnapshot: Option[String]) extends UpdateDescription
  }

  /**
   * A pending update. The requester is who asked for the update; it is never
   * the caller of the update's snapshot save or load.
   */
  final case class PendingUpdateParameters(
    timestamp: ContextApi.DateTime,
    targetRevision: BigInt,
    updateDescription: UpdateDescription,
    requester: PublicCaller
  )

  final case class SuccessfulUpdateParameters(
    timestamp: ContextApi.DateTime,
    targetRevision: BigInt,
    newComponentSize: BigInt,
    newActivePlugins: List[PluginInstallationDescription]
  )

  final case class FailedUpdateParameters(
    timestamp: ContextApi.DateTime,
    targetRevision: BigInt,
    details: Option[String]
  )

  final case class GrowMemoryParameters(
    timestamp: ContextApi.DateTime,
    delta: BigInt
  )

  final case class MemorySizeReconciledParameters(
    timestamp: ContextApi.DateTime,
    bytes: BigInt
  )

  final case class CreateResourceParameters(
    timestamp: ContextApi.DateTime,
    resourceId: BigInt,
    name: String,
    owner: String
  )

  final case class DropResourceParameters(
    timestamp: ContextApi.DateTime,
    resourceId: BigInt,
    name: String,
    owner: String
  )

  sealed trait LogLevel extends Product with Serializable
  object LogLevel {
    case object Stdout   extends LogLevel
    case object Stderr   extends LogLevel
    case object Trace    extends LogLevel
    case object Debug    extends LogLevel
    case object Info     extends LogLevel
    case object Warn     extends LogLevel
    case object Error    extends LogLevel
    case object Critical extends LogLevel

    def fromString(s: String): LogLevel = s match {
      case "stdout"   => Stdout
      case "stderr"   => Stderr
      case "trace"    => Trace
      case "debug"    => Debug
      case "info"     => Info
      case "warn"     => Warn
      case "error"    => Error
      case "critical" => Critical
      case _          => Info
    }
  }

  final case class LogTraceContext(traceId: String, spanId: String)

  final case class LogParameters(
    timestamp: ContextApi.DateTime,
    invocationId: Option[UUID],
    level: LogLevel,
    context: String,
    message: String,
    traceContext: Option[LogTraceContext]
  )

  /** A plugin activation. The requester is who asked for it. */
  final case class ActivatePluginParameters(
    timestamp: ContextApi.DateTime,
    plugin: PluginInstallationDescription,
    requester: PublicCaller
  )

  /** A plugin deactivation. The requester is who asked for it. */
  final case class DeactivatePluginParameters(
    timestamp: ContextApi.DateTime,
    plugin: PluginInstallationDescription,
    requester: PublicCaller
  )

  /**
   * A revert of the region from `start` to `end`. The requester is who asked
   * for it.
   */
  final case class RevertParameters(
    timestamp: ContextApi.DateTime,
    start: OplogIndex,
    end: OplogIndex,
    restoredRevision: BigInt,
    requester: PublicCaller
  )

  /** Why the owner removed a pending invocation without running it. */
  enum PendingInvocationRemovalReason {
    case Age, Failed
  }

  object PendingInvocationRemovalReason {
    private[host] def fromJs(raw: String): PendingInvocationRemovalReason = raw match {
      case "age"    => Age
      case "failed" => Failed
      case other    => throw new IllegalArgumentException(s"Unknown pending invocation removal reason: $other")
    }
  }

  /**
   * A start that continues an interrupted invocation. The requester is who
   * asked for it with a management resume, and is empty for a start that no
   * resume asked for.
   */
  final case class ResumedParameters(
    timestamp: ContextApi.DateTime,
    requester: Option[PublicCaller]
  )

  /** An accepted simulated crash and who requested it. */
  final case class SimulatedCrashParameters(
    timestamp: ContextApi.DateTime,
    requester: PublicCaller
  )

  /**
   * An accepted management resume that continues no interrupted invocation, and
   * who requested it.
   */
  final case class ResumeRequestedParameters(
    timestamp: ContextApi.DateTime,
    requester: PublicCaller
  )

  /**
   * The cancellation of a pending invocation. The requester is who asked for
   * it, and is empty for internal cleanup.
   */
  final case class CancelPendingInvocationParameters(
    timestamp: ContextApi.DateTime,
    invocationId: UUID,
    requester: Option[PublicCaller],
    removalReason: Option[PendingInvocationRemovalReason]
  )

  enum WebhookKind {
    case OneShot, Multishot
  }

  object WebhookKind {
    private[host] def fromJs(raw: String): WebhookKind = raw match {
      case "one-shot"  => OneShot
      case "multishot" => Multishot
      case other       => throw new IllegalArgumentException(s"Unknown webhook kind: $other")
    }
  }

  final case class WebhookOptions(methods: List[String], maxBodyBytes: BigInt, bufferedCount: BigInt)

  final case class WebhookHeader(name: String, value: Array[Byte])

  /**
   * A request that a webhook accepted: the method, the headers in the order
   * sent, and the exact body.
   */
  final case class WebhookRequest(method: String, headers: List[WebhookHeader], body: Array[Byte])

  final case class WebhookCreatedParameters(
    timestamp: ContextApi.DateTime,
    number: BigInt,
    kind: WebhookKind,
    options: WebhookOptions,
    creationCardId: Option[UUID]
  )

  final case class PromiseCreatedParameters(
    timestamp: ContextApi.DateTime,
    number: BigInt,
    schema: SchemaGraph,
    creatingInvocationId: UUID,
    creationCardId: Option[UUID]
  )

  final case class WebhookClosedParameters(timestamp: ContextApi.DateTime, number: BigInt)

  final case class PromiseCompletedParameters(timestamp: ContextApi.DateTime, number: BigInt, value: TypedSchemaValue)

  final case class WebhookGateParameters(timestamp: ContextApi.DateTime, number: BigInt, open: Boolean)

  final case class BeginRemoteTransactionParameters(
    timestamp: ContextApi.DateTime,
    transactionId: String
  )

  final case class RemoteTransactionParameters(
    timestamp: ContextApi.DateTime,
    beginIndex: OplogIndex
  )

  final case class OplogProcessorCheckpointParameters(
    timestamp: ContextApi.DateTime,
    plugin: PluginInstallationDescription,
    sourceComponentRevision: BigInt,
    targetAgentId: AgentId,
    confirmedUpTo: OplogIndex,
    sendingUpTo: OplogIndex,
    lastBatchStart: OplogIndex
  )

  // ---------------------------------------------------------------------------
  // OplogEntry sealed trait — 37+ variants
  // ---------------------------------------------------------------------------

  sealed trait OplogEntry extends Product with Serializable {
    def timestamp: ContextApi.DateTime
  }

  object OplogEntry {
    final case class Create(params: CreateParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class HostCall(params: HostCallParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class AgentInvocationStarted(params: AgentInvocationStartedParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class AgentInvocationReturned(params: AgentInvocationReturnedParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class AgentInvocationFinished(params: AgentInvocationFinishedParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class AgentInvocationFailed(params: AgentInvocationFailedParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class AgentInvocationSettled(params: AgentInvocationSettledParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class Suspend(ts: ContextApi.DateTime) extends OplogEntry {
      def timestamp: ContextApi.DateTime = ts
    }
    final case class Error(params: ErrorParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class RecoverySucceeded(ts: ContextApi.DateTime) extends OplogEntry {
      def timestamp: ContextApi.DateTime = ts
    }
    final case class Interrupted(ts: ContextApi.DateTime) extends OplogEntry {
      def timestamp: ContextApi.DateTime = ts
    }
    final case class Exited(ts: ContextApi.DateTime) extends OplogEntry {
      def timestamp: ContextApi.DateTime = ts
    }
    final case class SetRetryPolicy(params: SetRetryPolicyParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class RemoveRetryPolicy(params: RemoveRetryPolicyParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class BeginRemoteWrite(ts: ContextApi.DateTime) extends OplogEntry {
      def timestamp: ContextApi.DateTime = ts
    }
    final case class EndRemoteWrite(params: EndRemoteWriteParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class PendingAgentInvocation(params: PendingAgentInvocationParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class PendingUpdate(params: PendingUpdateParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class SuccessfulUpdate(params: SuccessfulUpdateParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class FailedUpdate(params: FailedUpdateParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class GrowMemory(params: GrowMemoryParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class MemorySizeReconciled(params: MemorySizeReconciledParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class CreateResource(params: CreateResourceParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class DropResource(params: DropResourceParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class Log(params: LogParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class Restart(ts: ContextApi.DateTime) extends OplogEntry {
      def timestamp: ContextApi.DateTime = ts
    }
    final case class Resumed(params: ResumedParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class ActivatePlugin(params: ActivatePluginParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class DeactivatePlugin(params: DeactivatePluginParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class Revert(params: RevertParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class CancelPendingInvocation(params: CancelPendingInvocationParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class BeginRemoteTransaction(params: BeginRemoteTransactionParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class PreCommitRemoteTransaction(params: RemoteTransactionParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class PreRollbackRemoteTransaction(params: RemoteTransactionParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class CommittedRemoteTransaction(params: RemoteTransactionParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class RolledBackRemoteTransaction(params: RemoteTransactionParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class Snapshot(
      ts: ContextApi.DateTime,
      state: SnapshotState,
      filesystemSnapshot: Option[String]
    ) extends OplogEntry {
      def timestamp: ContextApi.DateTime = ts
    }
    final case class SnapshotConfirmed(ts: ContextApi.DateTime, filesystemSnapshot: String) extends OplogEntry {
      def timestamp: ContextApi.DateTime = ts
    }
    final case class PeriodicSnapshotRejections(ts: ContextApi.DateTime, indexes: List[OplogIndex]) extends OplogEntry {
      def timestamp: ContextApi.DateTime = ts
    }
    final case class SecretStandInCreated(ts: ContextApi.DateTime, secret: String) extends OplogEntry {
      def timestamp: ContextApi.DateTime = ts
    }
    final case class WebhookCreated(params: WebhookCreatedParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class PromiseCreated(params: PromiseCreatedParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class WebhookClosed(params: WebhookClosedParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class PromiseCompleted(params: PromiseCompletedParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class WebhookGate(params: WebhookGateParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class SpanClosed(
      ts: ContextApi.DateTime,
      resourceStartIndex: Option[OplogIndex],
      spanFinished: SpanFinished
    ) extends OplogEntry {
      def timestamp: ContextApi.DateTime = ts
    }
    final case class FilesystemOrderingPoint(ts: ContextApi.DateTime, anchor: OplogIndex, point: BigInt)
        extends OplogEntry {
      def timestamp: ContextApi.DateTime = ts
    }
    final case class RpcWaiterRegistered(
      ts: ContextApi.DateTime,
      invocationId: UUID,
      waiterAgentId: AgentId,
      waiterEnvironmentId: UUID,
      waiterFingerprint: UUID
    ) extends OplogEntry {
      def timestamp: ContextApi.DateTime = ts
    }
    final case class RpcWaitersWoken(ts: ContextApi.DateTime, invocationId: UUID) extends OplogEntry {
      def timestamp: ContextApi.DateTime = ts
    }
    final case class InvocationCancelRequested(
      ts: ContextApi.DateTime,
      invocationId: UUID,
      entityParentStartIndex: Option[BigInt]
    ) extends OplogEntry {
      def timestamp: ContextApi.DateTime = ts
    }
    final case class InvocationCancelDelivered(ts: ContextApi.DateTime, invocationId: UUID) extends OplogEntry {
      def timestamp: ContextApi.DateTime = ts
    }
    final case class AwaitedRpc(ts: ContextApi.DateTime, invocationId: UUID, recordKind: String) extends OplogEntry {
      def timestamp: ContextApi.DateTime = ts
    }
    final case class OplogProcessorCheckpoint(params: OplogProcessorCheckpointParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class SimulatedCrash(params: SimulatedCrashParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class ResumeRequested(params: ResumeRequestedParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class Start(params: StartParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class End(params: EndParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class Cancelled(params: CancelledParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class CompletionDiscarded(params: CompletionDiscardedParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }
    final case class CompletionDelivered(params: CompletionDeliveredParameters) extends OplogEntry {
      def timestamp: ContextApi.DateTime = params.timestamp
    }

    // --- Parsing ---

    def fromJs(raw: js.Any): OplogEntry = {
      val entry = raw.asInstanceOf[JsPublicOplogEntry]
      val tag   = entry.tag
      def v     = entry.asInstanceOf[JsPublicOplogEntryWithValue].value
      tag match {
        case "create"               => Create(parseCreateParameters(v.asInstanceOf[JsCreateParameters]))
        case "start"                => Start(parseStartParameters(v.asInstanceOf[JsStartParameters]))
        case "end"                  => End(parseEndParameters(v.asInstanceOf[JsEndParameters]))
        case "cancelled"            => Cancelled(parseCancelledParameters(v.asInstanceOf[JsCancelledParameters]))
        case "completion-discarded" =>
          CompletionDiscarded(
            parseCompletionDiscardedParameters(v.asInstanceOf[JsCompletionDiscardedParameters])
          )
        case "completion-delivered" =>
          CompletionDelivered(
            parseCompletionDeliveredParameters(v.asInstanceOf[JsCompletionDeliveredParameters])
          )
        case "host-call" | "imported-function-invoked" =>
          HostCall(parseHostCallParameters(v.asInstanceOf[JsHostCallParameters]))
        case "agent-invocation-started" | "exported-function-invoked" =>
          AgentInvocationStarted(
            parseAgentInvocationStartedParameters(v.asInstanceOf[JsAgentInvocationStartedParameters])
          )
        case "agent-invocation-returned" =>
          val p = v.asInstanceOf[JsAgentInvocationReturnedParameters]
          AgentInvocationReturned(
            AgentInvocationReturnedParameters(
              timestamp = parseDateTime(p.timestamp),
              invocationId = JsUuid.toUuid(p.invocationId),
              result = typedFromJs(p.result),
              methodName = p.methodName.toOption,
              componentRevision = BigInt(p.componentRevision.toString).toLong
            )
          )
        case "agent-invocation-finished" | "exported-function-completed" =>
          AgentInvocationFinished(
            parseAgentInvocationFinishedParameters(v.asInstanceOf[JsAgentInvocationFinishedParameters])
          )
        case "agent-invocation-failed" =>
          val p = v.asInstanceOf[JsAgentInvocationFailedParameters]
          AgentInvocationFailed(
            AgentInvocationFailedParameters(
              timestamp = parseDateTime(p.timestamp),
              invocationId = JsUuid.toUuid(p.invocationId),
              error = p.error,
              startIndex = BigInt(p.startIndex.toString),
              awaitsSettlement = p.awaitsSettlement
            )
          )
        case "agent-invocation-settled" =>
          val p = v.asInstanceOf[JsAgentInvocationSettledParameters]
          AgentInvocationSettled(
            AgentInvocationSettledParameters(
              timestamp = parseDateTime(p.timestamp),
              invocationId = JsUuid.toUuid(p.invocationId),
              consumedFuel = BigInt(p.consumedFuel.toString).toLong
            )
          )
        case "suspend"            => Suspend(parseTimestamp(v.asInstanceOf[JsOplogTimestamp]))
        case "error"              => Error(parseErrorParameters(v.asInstanceOf[JsErrorParameters]))
        case "recovery-succeeded" => RecoverySucceeded(parseTimestamp(v.asInstanceOf[JsOplogTimestamp]))
        case "interrupted"        => Interrupted(parseTimestamp(v.asInstanceOf[JsOplogTimestamp]))
        case "exited"             => Exited(parseTimestamp(v.asInstanceOf[JsOplogTimestamp]))
        case "set-retry-policy"   =>
          SetRetryPolicy(parseSetRetryPolicyParameters(v.asInstanceOf[JsSetRetryPolicyParameters]))
        case "remove-retry-policy" =>
          RemoveRetryPolicy(parseRemoveRetryPolicyParameters(v.asInstanceOf[JsRemoveRetryPolicyParameters]))
        case "begin-remote-write" => BeginRemoteWrite(parseTimestamp(v.asInstanceOf[JsOplogTimestamp]))
        case "end-remote-write"   =>
          EndRemoteWrite(parseEndRemoteWriteParameters(v.asInstanceOf[JsEndRemoteWriteParameters]))
        case "pending-agent-invocation" =>
          PendingAgentInvocation(
            parsePendingAgentInvocationParameters(v.asInstanceOf[JsPendingAgentInvocationParameters])
          )
        case "pending-update"    => PendingUpdate(parsePendingUpdateParameters(v.asInstanceOf[JsPendingUpdateParameters]))
        case "successful-update" =>
          SuccessfulUpdate(parseSuccessfulUpdateParameters(v.asInstanceOf[JsSuccessfulUpdateParameters]))
        case "failed-update"          => FailedUpdate(parseFailedUpdateParameters(v.asInstanceOf[JsFailedUpdateParameters]))
        case "grow-memory"            => GrowMemory(parseGrowMemoryParameters(v.asInstanceOf[JsGrowMemoryParameters]))
        case "memory-size-reconciled" =>
          MemorySizeReconciled(parseMemorySizeReconciledParameters(v.asInstanceOf[JsMemorySizeReconciledParameters]))
        case "create-resource" =>
          CreateResource(parseCreateResourceParameters(v.asInstanceOf[JsCreateResourceParameters]))
        case "drop-resource"   => DropResource(parseDropResourceParameters(v.asInstanceOf[JsDropResourceParameters]))
        case "log"             => Log(parseLogParameters(v.asInstanceOf[JsLogParameters]))
        case "restart"         => Restart(parseTimestamp(v.asInstanceOf[JsOplogTimestamp]))
        case "resumed"         => Resumed(parseResumedParameters(v.asInstanceOf[JsResumedParameters]))
        case "activate-plugin" =>
          ActivatePlugin(parseActivatePluginParameters(v.asInstanceOf[JsActivatePluginParameters]))
        case "deactivate-plugin" =>
          DeactivatePlugin(parseDeactivatePluginParameters(v.asInstanceOf[JsDeactivatePluginParameters]))
        case "revert"                                          => Revert(parseRevertParameters(v.asInstanceOf[JsRevertParameters]))
        case "cancel-pending-invocation" | "cancel-invocation" =>
          CancelPendingInvocation(
            parseCancelPendingInvocationParameters(v.asInstanceOf[JsCancelPendingInvocationParameters])
          )
        case "begin-remote-transaction" =>
          BeginRemoteTransaction(
            parseBeginRemoteTransactionParameters(v.asInstanceOf[JsBeginRemoteTransactionParameters])
          )
        case "pre-commit-remote-transaction" =>
          PreCommitRemoteTransaction(parseRemoteTransactionParameters(v.asInstanceOf[JsRemoteTransactionParameters]))
        case "pre-rollback-remote-transaction" =>
          PreRollbackRemoteTransaction(parseRemoteTransactionParameters(v.asInstanceOf[JsRemoteTransactionParameters]))
        case "committed-remote-transaction" =>
          CommittedRemoteTransaction(parseRemoteTransactionParameters(v.asInstanceOf[JsRemoteTransactionParameters]))
        case "rolled-back-remote-transaction" =>
          RolledBackRemoteTransaction(parseRemoteTransactionParameters(v.asInstanceOf[JsRemoteTransactionParameters]))
        case "snapshot" =>
          val sp = v.asInstanceOf[JsSnapshotParameters]
          Snapshot(
            ts = parseDateTime(sp.timestamp),
            state = parseSnapshotState(sp.state),
            filesystemSnapshot = sp.filesystemSnapshot.toOption
          )
        case "snapshot-confirmed" =>
          val sc = v.asInstanceOf[JsSnapshotConfirmedParameters]
          SnapshotConfirmed(ts = parseDateTime(sc.timestamp), filesystemSnapshot = sc.filesystemSnapshot)
        case "periodic-snapshot-rejections" =>
          val rejections = v.asInstanceOf[JsPeriodicSnapshotRejectionsParameters]
          PeriodicSnapshotRejections(
            parseDateTime(rejections.timestamp),
            rejections.indexes.toList.map(i => BigInt(i.toString))
          )
        case "secret-stand-in-created" =>
          val sc = v.asInstanceOf[JsSecretStandInCreatedParameters]
          SecretStandInCreated(ts = parseDateTime(sc.timestamp), secret = sc.secret)
        case "webhook-created" =>
          val p = v.asInstanceOf[JsWebhookCreatedParameters]
          WebhookCreated(
            WebhookCreatedParameters(
              timestamp = parseDateTime(p.timestamp),
              number = BigInt(p.number.toString),
              kind = WebhookKind.fromJs(p.kind),
              options = WebhookOptions(
                methods = p.options.methods.toList,
                maxBodyBytes = BigInt(p.options.maxBodyBytes.toString),
                bufferedCount = BigInt(p.options.bufferedCount.toString)
              ),
              creationCardId = p.creationCardId.toOption.map(cardId => JsUuid.toUuid(cardId.uuid))
            )
          )
        case "promise-created" =>
          val p = v.asInstanceOf[JsPromiseCreatedParameters]
          PromiseCreated(
            PromiseCreatedParameters(
              timestamp = parseDateTime(p.timestamp),
              number = BigInt(p.number.toString),
              schema = SchemaWire.schemaGraphFromWit(SchemaWireInterop.graphFromJs(p.schema)),
              creatingInvocationId = JsUuid.toUuid(p.creatingInvocationId),
              creationCardId = p.creationCardId.toOption.map(cardId => JsUuid.toUuid(cardId.uuid))
            )
          )
        case "webhook-closed" =>
          val p = v.asInstanceOf[JsWebhookClosedParameters]
          WebhookClosed(WebhookClosedParameters(parseDateTime(p.timestamp), BigInt(p.number.toString)))
        case "promise-completed" =>
          val p = v.asInstanceOf[JsPromiseCompletedParameters]
          PromiseCompleted(
            PromiseCompletedParameters(parseDateTime(p.timestamp), BigInt(p.number.toString), typedFromJs(p.value))
          )
        case "webhook-gate" =>
          val p = v.asInstanceOf[JsWebhookGateParameters]
          WebhookGate(WebhookGateParameters(parseDateTime(p.timestamp), BigInt(p.number.toString), p.open))
        case "span-closed" =>
          val sc = v.asInstanceOf[JsSpanClosedParameters]
          SpanClosed(
            ts = parseDateTime(sc.timestamp),
            resourceStartIndex = sc.resourceStartIndex.toOption.map(index => BigInt(index.toString)),
            spanFinished = parseSpanFinished(sc.spanFinished)
          )
        case "filesystem-ordering-point" =>
          val fp = v.asInstanceOf[JsFilesystemOrderingPointParameters]
          FilesystemOrderingPoint(
            ts = parseDateTime(fp.timestamp),
            anchor = BigInt(fp.anchor.toString),
            point = BigInt(fp.point.toString)
          )
        case "rpc-waiter-registered" =>
          val rw = v.asInstanceOf[JsRpcWaiterRegisteredParameters]
          RpcWaiterRegistered(
            ts = parseDateTime(rw.timestamp),
            invocationId = JsUuid.toUuid(rw.invocationId),
            waiterAgentId = parseAgentId(rw.waiterAgentId),
            waiterEnvironmentId = JsUuid.toUuid(rw.waiterEnvironmentId.uuid),
            waiterFingerprint = JsUuid.toUuid(rw.waiterFingerprint)
          )
        case "rpc-waiters-woken" =>
          val ww = v.asInstanceOf[JsRpcWaitersWokenParameters]
          RpcWaitersWoken(ts = parseDateTime(ww.timestamp), invocationId = JsUuid.toUuid(ww.invocationId))
        case "invocation-cancel-requested" =>
          val ic = v.asInstanceOf[JsInvocationCancelRequestedParameters]
          InvocationCancelRequested(
            ts = parseDateTime(ic.timestamp),
            invocationId = JsUuid.toUuid(ic.invocationId),
            entityParentStartIndex = ic.entityParentStartIndex.toOption.map(index => BigInt(index.toString))
          )
        case "invocation-cancel-delivered" =>
          val ic = v.asInstanceOf[JsInvocationCancelDeliveredParameters]
          InvocationCancelDelivered(ts = parseDateTime(ic.timestamp), invocationId = JsUuid.toUuid(ic.invocationId))
        case "awaited-rpc" =>
          val ar = v.asInstanceOf[JsAwaitedRpcParameters]
          AwaitedRpc(
            ts = parseDateTime(ar.timestamp),
            invocationId = JsUuid.toUuid(ar.invocationId),
            recordKind = ar.recordKind
          )
        case "oplog-processor-checkpoint" =>
          val cp = v.asInstanceOf[JsOplogProcessorCheckpointParameters]
          OplogProcessorCheckpoint(
            OplogProcessorCheckpointParameters(
              timestamp = parseDateTime(cp.timestamp),
              plugin = parsePluginInstallationDescription(cp.plugin),
              sourceComponentRevision = BigInt(cp.sourceComponentRevision.toString),
              targetAgentId = parseAgentId(cp.targetAgentId),
              confirmedUpTo = BigInt(cp.confirmedUpTo.toString),
              sendingUpTo = BigInt(cp.sendingUpTo.toString),
              lastBatchStart = BigInt(cp.lastBatchStart.toString)
            )
          )
        case "simulated-crash" =>
          SimulatedCrash(parseSimulatedCrashParameters(v.asInstanceOf[JsSimulatedCrashParameters]))
        case "resume-requested" =>
          ResumeRequested(parseResumeRequestedParameters(v.asInstanceOf[JsResumeRequestedParameters]))
        case other =>
          throw new IllegalArgumentException(s"Unknown oplog entry tag: $other")
      }
    }
  }

  // ---------------------------------------------------------------------------
  // Parsing helpers
  // ---------------------------------------------------------------------------

  private def typedFromJs(value: JsTypedSchemaValue): TypedSchemaValue =
    SchemaWire.typedSchemaValueFromWit(SchemaWireInterop.typedFromJs(value))

  private def parsePublicCaller(raw: JsPublicCaller): PublicCaller =
    PublicCaller(
      original = parsePublicPrincipal(raw.original),
      immediate = parsePublicPrincipal(raw.immediate),
      tokens = raw.tokens.toList.map { token =>
        PublicTokenProvenance(
          id = JsUuid.toUuid(token.id),
          maker = token.maker.toOption.map(parsePublicPrincipalRef)
        )
      }
    )

  private def parsePublicPrincipalRef(raw: JsPublicPrincipalRef): PublicPrincipalRef =
    PublicPrincipalRef(raw.issuer, raw.subject)

  private def parsePublicPrincipal(raw: JsPublicPrincipal): PublicPrincipal = {
    def value[T]: T = raw.asInstanceOf[JsPublicPrincipalWithValue].value.asInstanceOf[T]
    raw.tag match {
      case "user" =>
        val p = value[JsPublicUserPrincipal]
        PublicPrincipal.User(parsePublicPrincipalRef(p.pair), parseDateTime(p.authenticatedAt))
      case "account" =>
        val p = value[JsPublicAccountPrincipal]
        PublicPrincipal.Account(parsePublicPrincipalRef(p.pair), JsUuid.toUuid(p.accountId.uuid), p.authentication)
      case "agent" =>
        val p = value[JsPublicAgentPrincipal]
        PublicPrincipal.Agent(
          pair = parsePublicPrincipalRef(p.pair),
          agentId = JsAgentId.toAgentId(p.agentId),
          agentType = p.agentType,
          environmentId = JsUuid.toUuid(p.environmentId.uuid)
        )
      case "tool" =>
        val p = value[JsPublicToolPrincipal]
        PublicPrincipal.Tool(parsePublicPrincipalRef(p.pair), JsUuid.toUuid(p.environmentId.uuid), p.toolName)
      case "anonymous" =>
        PublicPrincipal.Anonymous
      case other =>
        throw new IllegalArgumentException(s"Unknown PublicPrincipal tag: $other")
    }
  }

  private def parseSnapshotState(raw: JsSnapshotState): SnapshotState =
    raw.tag match {
      case "application" =>
        val data = raw.asInstanceOf[JsSnapshotStateApplication].value
        SnapshotState.Application(
          data = new scala.scalajs.js.typedarray.Int8Array(data.data.buffer).toArray,
          mimeType = data.mimeType
        )
      case "runtime-image" =>
        val image   = raw.asInstanceOf[JsSnapshotStateRuntimeImage].value
        val binding = image.binding
        SnapshotState.RuntimeImage(
          binding = RuntimeImageBinding(
            componentRevision = BigInt(binding.componentRevision.toString).toLong,
            wasmHash = new scala.scalajs.js.typedarray.Int8Array(binding.wasmHash.buffer).toArray,
            formatVersion = binding.formatVersion.toLong
          ),
          base = image.base.tag match {
            case "full" => RuntimeImageBase.Full
            case "link" =>
              RuntimeImageBase.Link(BigInt(image.base.asInstanceOf[JsRuntimeImageBaseLink].value.toString))
            case other => throw new IllegalArgumentException(s"Unknown runtime image base: $other")
          },
          size = BigInt(image.size.toString),
          digest = new scala.scalajs.js.typedarray.Int8Array(image.digest.buffer).toArray,
          openEntries = RuntimeImageOpenEntries(
            invocations = image.openEntries.invocations.toList.map(index => BigInt(index.toString)),
            calls = image.openEntries.calls.toList.map(index => BigInt(index.toString))
          )
        )
      case other => throw new IllegalArgumentException(s"Unknown snapshot state: $other")
    }

  private def parseDateTime(raw: JsDatetime): ContextApi.DateTime = {
    val secs  = BigInt(raw.seconds.toString)
    val nanos = raw.nanoseconds.toInt
    ContextApi.DateTime(secs, nanos)
  }

  private def parseTimestamp(raw: JsOplogTimestamp): ContextApi.DateTime =
    parseDateTime(raw.timestamp)

  private def parsePluginInstallationDescription(raw: JsPluginInstallationDescription): PluginInstallationDescription =
    PluginInstallationDescription(
      installationId = JsUuid.toUuid(raw.installationId.uuid),
      installationName = raw.installationName,
      name = raw.pluginName,
      version = raw.pluginVersion,
      parameters = raw.parameters.toSeq.map(t => t._1 -> t._2).toMap
    )

  private def parseAgentId(raw: JsAgentId): AgentId =
    JsAgentId.toAgentId(raw)

  private def parseCreateParameters(raw: JsCreateParameters): CreateParameters =
    CreateParameters(
      timestamp = parseDateTime(raw.timestamp),
      agentId = parseAgentId(raw.agentId),
      agentTypeName = raw.agentTypeName.toOption,
      ownerKind = OwnerKind.fromJs(raw.ownerKind),
      componentRevision = BigInt(raw.componentRevision.toString),
      env = raw.env.toSeq.map(t => t._1 -> t._2).toMap,
      createdBy = raw.createdBy.toString,
      environmentId = raw.environmentId.toString,
      parent = raw.parent.toOption.map(parseAgentId),
      componentSize = BigInt(raw.componentSize.toString),
      initialTotalLinearMemorySize = BigInt(raw.initialTotalLinearMemorySize.toString),
      initialActivePlugins = raw.initialActivePlugins.toList.map(parsePluginInstallationDescription),
      neverLive = raw.neverLive
    )

  private def parseHostCallParameters(raw: JsHostCallParameters): HostCallParameters =
    HostCallParameters(
      timestamp = parseDateTime(raw.timestamp),
      functionName = raw.functionName,
      request = typedFromJs(raw.request),
      response = typedFromJs(raw.response),
      wrappedFunctionType = DurabilityApi.DurableFunctionType.fromJs(raw.durableFunctionType)
    )

  private def parseDurableInvocationId(raw: JsDurableInvocationId): DurableInvocationId =
    DurableInvocationId(BigInt(raw.anchor.toString), BigInt(raw.ordinal.toString))

  private def parseStartParameters(raw: JsStartParameters): StartParameters =
    StartParameters(
      timestamp = parseDateTime(raw.timestamp),
      parentStartIndex = raw.parentStartIndex.toOption.map(index => BigInt(index.toString)),
      functionName = raw.functionName,
      invocationId = raw.invocationId.toOption.map(parseDurableInvocationId),
      observationalOwner = raw.observationalOwner.toOption.map(index => BigInt(index.toString)),
      request = raw.request.toOption.map(typedFromJs),
      wrappedFunctionType = DurabilityApi.DurableFunctionType.fromJs(raw.durableFunctionType),
      spanStarted = raw.spanStarted.toOption.map(parseSpanStarted),
      denial = raw.denial.toOption
    )

  private def parseEndParameters(raw: JsEndParameters): EndParameters =
    EndParameters(
      timestamp = parseDateTime(raw.timestamp),
      startIndex = BigInt(raw.startIndex.toString),
      response = raw.response.toOption.map(typedFromJs),
      forcedCommit = raw.forcedCommit,
      spanFinished = raw.spanFinished.toOption.map(parseSpanFinished),
      spanAttributes = raw.spanAttributes.toOption.map(parseSpanAttributes)
    )

  private def parseCancelledParameters(raw: JsCancelledParameters): CancelledParameters =
    CancelledParameters(
      timestamp = parseDateTime(raw.timestamp),
      startIndex = BigInt(raw.startIndex.toString),
      partial = raw.partial.toOption.map(typedFromJs),
      spanFinished = raw.spanFinished.toOption.map(parseSpanFinished)
    )

  private def parseAttributes(raw: js.Array[JsAttribute]): List[ContextApi.Attribute] =
    raw.toList.map(a => ContextApi.Attribute(a.key, ContextApi.AttributeValue.fromJs(a.value)))

  private def parseSpanStarted(raw: JsSpanStarted): SpanStarted =
    SpanStarted(
      raw.spanId,
      raw.traceId,
      raw.traceStates.toList,
      raw.parentSpanId.toOption,
      raw.links.toList.map(l => SpanLink(l.traceId, l.spanId, l.traceStates.toList)),
      parseDateTime(raw.startedAt),
      parseAttributes(raw.attributes),
      SpanKind.valueOf(raw.kind.capitalize)
    )

  private def parseSpanFinished(raw: JsSpanFinished): SpanFinished =
    SpanFinished(raw.spanId, parseDateTime(raw.finishedAt), SpanOutcome.valueOf(raw.outcome.capitalize))

  private def parseSpanAttributes(raw: JsSpanAttributes): SpanAttributes =
    SpanAttributes(raw.spanId, parseAttributes(raw.attributes))

  private def parseCompletionDiscardedParameters(
    raw: JsCompletionDiscardedParameters
  ): CompletionDiscardedParameters =
    CompletionDiscardedParameters(
      timestamp = parseDateTime(raw.timestamp),
      startIndex = BigInt(raw.startIndex.toString)
    )

  private def parseCompletionDeliveredParameters(
    raw: JsCompletionDeliveredParameters
  ): CompletionDeliveredParameters =
    CompletionDeliveredParameters(
      timestamp = parseDateTime(raw.timestamp),
      startIndex = BigInt(raw.startIndex.toString)
    )

  private def parseSpanData(raw: JsSpanData): SpanData =
    raw.tag match {
      case "local-span" =>
        val v = raw.asInstanceOf[JsSpanDataLocalSpan].value
        SpanData.LocalSpan(
          LocalSpanData(
            spanId = v.spanId,
            start = parseDateTime(v.start),
            parent = v.parent.toOption,
            linkedContext = v.linkedContext.toOption.map(bi => BigInt(bi.toString)),
            attributes = v.attributes.toList.map { a =>
              ContextApi.Attribute(a.key, ContextApi.AttributeValue.fromJs(a.value))
            },
            inherited = v.inherited
          )
        )
      case "external-span" =>
        val v = raw.asInstanceOf[JsSpanDataExternalSpan].value
        SpanData.ExternalSpan(ExternalSpanData(v.spanId))
      case other =>
        throw new IllegalArgumentException(s"Unknown SpanData tag: $other")
    }

  private def parseSpanDataLists(raw: js.Array[js.Array[JsSpanData]]): List[List[SpanData]] =
    raw.toList.map(_.toList.map(parseSpanData))

  private def parseWalletPin(raw: JsPublicInvocationWalletPin): PublicInvocationWalletPin =
    PublicInvocationWalletPin(
      walletToken = PermissionsApi.WalletVersionToken(
        walletIdHash = raw.walletToken.walletIdHash.toArray.iterator.map(_.toByte).toVector,
        generation = BigInt(raw.walletToken.generation.toString)
      ),
      scopeCardId = raw.scopeCardId.toOption.map(cardId => JsUuid.toUuid(cardId.uuid))
    )

  private def parseAgentInvocationStartedParameters(
    raw: JsAgentInvocationStartedParameters
  ): AgentInvocationStartedParameters = {
    val inv          = raw.invocation
    val walletPin    = parseWalletPin(raw.walletPin)
    val invocationId = Some(JsUuid.toUuid(raw.invocationId))
    inv.tag match {
      case "agent-method-invocation" | "exported-function" =>
        val p = inv.asInstanceOf[JsAgentInvocationWithValue].value.asInstanceOf[JsAgentMethodInvocationParameters]
        AgentInvocationStartedParameters(
          timestamp = parseDateTime(raw.timestamp),
          functionName = p.methodName,
          request = {
            val fi = p.functionInput.asInstanceOf[js.Any]
            if (js.isUndefined(fi) || fi == null) Nil
            else List(typedFromJs(fi.asInstanceOf[JsTypedSchemaValue]))
          },
          invocationId = invocationId,
          traceId = p.traceId,
          traceStates = p.traceStates.toList,
          invocationContext = parseSpanDataLists(p.invocationContext),
          walletPin = walletPin,
          caller = Some(parsePublicCaller(p.caller))
        )
      case "agent-initialization" =>
        val p = inv.asInstanceOf[JsAgentInvocationWithValue].value.asInstanceOf[JsAgentInitializationParameters]
        AgentInvocationStartedParameters(
          timestamp = parseDateTime(raw.timestamp),
          functionName = "<agent-initialization>",
          request = Nil,
          invocationId = invocationId,
          traceId = p.traceId,
          traceStates = p.traceStates.toList,
          invocationContext = parseSpanDataLists(p.invocationContext),
          walletPin = walletPin,
          caller = Some(parsePublicCaller(p.caller))
        )
      case "external-tool" =>
        val p = inv.asInstanceOf[JsAgentInvocationWithValue].value.asInstanceOf[JsExternalToolInvocationParameters]
        AgentInvocationStartedParameters(
          timestamp = parseDateTime(raw.timestamp),
          functionName = p.toolName,
          request = List(typedFromJs(p.input)),
          invocationId = invocationId,
          traceId = p.traceId,
          traceStates = p.traceStates.toList,
          invocationContext = parseSpanDataLists(p.invocationContext),
          walletPin = walletPin,
          caller = Some(parsePublicCaller(p.caller))
        )
      case "save-snapshot" =>
        val p = inv.asInstanceOf[JsAgentInvocationWithValue].value.asInstanceOf[JsSaveSnapshotParameters]
        AgentInvocationStartedParameters(
          timestamp = parseDateTime(raw.timestamp),
          functionName = "<save-snapshot>",
          request = Nil,
          invocationId = invocationId,
          traceId = "",
          traceStates = Nil,
          invocationContext = Nil,
          walletPin = walletPin,
          caller = Some(parsePublicCaller(p.caller))
        )
      case "load-snapshot" =>
        val p = inv.asInstanceOf[JsAgentInvocationWithValue].value.asInstanceOf[JsLoadSnapshotParameters]
        AgentInvocationStartedParameters(
          timestamp = parseDateTime(raw.timestamp),
          functionName = "<load-snapshot>",
          request = Nil,
          invocationId = invocationId,
          traceId = "",
          traceStates = Nil,
          invocationContext = Nil,
          walletPin = walletPin,
          caller = Some(parsePublicCaller(p.caller))
        )
      case "process-oplog-entries" =>
        val p = inv.asInstanceOf[JsAgentInvocationWithValue].value.asInstanceOf[JsProcessOplogEntriesParameters]
        AgentInvocationStartedParameters(
          timestamp = parseDateTime(raw.timestamp),
          functionName = "<process-oplog-entries>",
          request = Nil,
          invocationId = invocationId,
          traceId = "",
          traceStates = Nil,
          invocationContext = Nil,
          walletPin = walletPin,
          caller = Some(parsePublicCaller(p.caller))
        )
      case "webhook-delivery" =>
        val p = inv.asInstanceOf[JsAgentInvocationWithValue].value.asInstanceOf[JsWebhookDeliveryParameters]
        AgentInvocationStartedParameters(
          timestamp = parseDateTime(raw.timestamp),
          functionName = "<webhook-delivery>",
          request = Nil,
          invocationId = Some(JsUuid.toUuid(p.invocationId)),
          traceId = "",
          traceStates = Nil,
          invocationContext = Nil,
          walletPin = walletPin,
          caller = Some(parsePublicCaller(p.caller))
        )
      case other =>
        AgentInvocationStartedParameters(
          timestamp = parseDateTime(raw.timestamp),
          functionName = s"<$other>",
          request = Nil,
          invocationId = invocationId,
          traceId = "",
          traceStates = Nil,
          invocationContext = Nil,
          walletPin = walletPin
        )
    }
  }

  private def parseAgentInvocationFinishedParameters(
    raw: JsAgentInvocationFinishedParameters
  ): AgentInvocationFinishedParameters = {
    val result   = raw.result
    val response = result.tag match {
      case "agent-initialization" | "agent-method" =>
        val p =
          result.asInstanceOf[JsAgentInvocationResultWithValue].value.asInstanceOf[JsAgentInvocationOutputParameters]
        Some(typedFromJs(p.output))
      case _ => None
    }
    AgentInvocationFinishedParameters(
      timestamp = parseDateTime(raw.timestamp),
      invocationId = JsUuid.toUuid(raw.invocationId),
      response = response,
      consumedFuel = BigInt(raw.consumedFuel.toString).toLong,
      awaitsSettlement = raw.awaitsSettlement
    )
  }

  private def parseErrorParameters(raw: JsErrorParameters): ErrorParameters =
    ErrorParameters(
      timestamp = parseDateTime(raw.timestamp),
      kind = raw.kind match {
        case "invocation" => OplogErrorKind.Invocation
        case "recovery"   => OplogErrorKind.Recovery
        case other        => throw new IllegalArgumentException(s"Unknown oplog error kind: $other")
      },
      invocationId = raw.invocationId.toOption.map(JsUuid.toUuid),
      error = raw.error,
      retryFrom = BigInt(raw.retryFrom.toString)
    )

  private def parseSetRetryPolicyParameters(raw: JsSetRetryPolicyParameters): SetRetryPolicyParameters = {
    val p = raw.policy
    SetRetryPolicyParameters(
      timestamp = parseDateTime(raw.timestamp),
      invocationId = raw.invocationId.toOption.map(parseDurableInvocationId),
      name = p.name,
      priority =
        if (
          !p.priority.isFinite || p.priority < 0 || p.priority > 0xffffffffL.toDouble || p.priority != p.priority.floor
        ) {
          throw new IllegalArgumentException(s"Invalid retry policy priority in oplog entry: ${p.priority}")
        } else {
          p.priority.toLong
        },
      predicateJson = js.JSON.stringify(p.predicate.asInstanceOf[js.Any]),
      policyJson = js.JSON.stringify(p.policy.asInstanceOf[js.Any])
    )
  }

  private def parseRemoveRetryPolicyParameters(raw: JsRemoveRetryPolicyParameters): RemoveRetryPolicyParameters =
    RemoveRetryPolicyParameters(
      timestamp = parseDateTime(raw.timestamp),
      invocationId = raw.invocationId.toOption.map(parseDurableInvocationId),
      name = raw.name
    )

  private def parseEndRemoteWriteParameters(raw: JsEndRemoteWriteParameters): EndRemoteWriteParameters =
    EndRemoteWriteParameters(
      timestamp = parseDateTime(raw.timestamp),
      beginIndex = BigInt(raw.beginIndex.toString)
    )

  private def parsePendingAgentInvocationParameters(
    raw: JsPendingAgentInvocationParameters
  ): PendingAgentInvocationParameters = {
    val inv      = raw.invocation
    val agentInv = inv.tag match {
      case "agent-method-invocation" | "exported-function" =>
        val p = inv.asInstanceOf[JsAgentInvocationWithValue].value.asInstanceOf[JsAgentMethodInvocationParameters]
        AgentInvocation.ExportedFunction(
          AgentMethodInvocationParameters(
            invocationId = JsUuid.toUuid(p.invocationId),
            functionName = p.methodName,
            input = Some(List(typedFromJs(p.functionInput))),
            traceId = p.traceId,
            traceStates = p.traceStates.toList,
            invocationContext = parseSpanDataLists(p.invocationContext),
            caller = parsePublicCaller(p.caller)
          )
        )
      case "agent-initialization" =>
        val p = inv.asInstanceOf[JsAgentInvocationWithValue].value.asInstanceOf[JsAgentInitializationParameters]
        AgentInvocation.AgentInitialization(
          invocationId = JsUuid.toUuid(p.invocationId),
          caller = parsePublicCaller(p.caller)
        )
      case "external-tool" =>
        val p = inv.asInstanceOf[JsAgentInvocationWithValue].value.asInstanceOf[JsExternalToolInvocationParameters]
        AgentInvocation.ExternalTool(JsUuid.toUuid(p.invocationId), parsePublicCaller(p.caller))
      case "save-snapshot" =>
        val p = inv.asInstanceOf[JsAgentInvocationWithValue].value.asInstanceOf[JsSaveSnapshotParameters]
        AgentInvocation.SaveSnapshot(parsePublicCaller(p.caller))
      case "load-snapshot" =>
        val p = inv.asInstanceOf[JsAgentInvocationWithValue].value.asInstanceOf[JsLoadSnapshotParameters]
        AgentInvocation.LoadSnapshot(parsePublicCaller(p.caller))
      case "process-oplog-entries" =>
        val p = inv.asInstanceOf[JsAgentInvocationWithValue].value.asInstanceOf[JsProcessOplogEntriesParameters]
        AgentInvocation.ProcessOplogEntries(
          invocationId = JsUuid.toUuid(p.invocationId),
          caller = parsePublicCaller(p.caller)
        )
      case "manual-update" =>
        val p = inv.asInstanceOf[JsAgentInvocationWithValue].value.asInstanceOf[JsManualUpdateParameters]
        AgentInvocation.ManualUpdate(BigInt(p.targetRevision.toString), parsePublicCaller(p.requester))
      case "webhook-delivery" =>
        val p = inv.asInstanceOf[JsAgentInvocationWithValue].value.asInstanceOf[JsWebhookDeliveryParameters]
        AgentInvocation.WebhookDelivery(
          invocationId = JsUuid.toUuid(p.invocationId),
          webhookNumber = BigInt(p.webhookNumber.toString),
          acceptedAt = parseDateTime(p.acceptedAt),
          request = parseWebhookRequest(p.request),
          caller = parsePublicCaller(p.caller)
        )
      case other =>
        throw new IllegalArgumentException(s"Unknown AgentInvocation tag: $other")
    }
    PendingAgentInvocationParameters(
      timestamp = parseDateTime(raw.timestamp),
      invocation = agentInv,
      notBefore = raw.notBefore.toOption.map(parseDateTime)
    )
  }

  private def parsePendingUpdateParameters(raw: JsPendingUpdateParameters): PendingUpdateParameters = {
    val desc = raw.description
    val ud   = desc.tag match {
      case "auto-update"    => UpdateDescription.AutoUpdate
      case "snapshot-based" =>
        val snapshot = desc.asInstanceOf[JsUpdateDescriptionSnapshotBased].value
        UpdateDescription.SnapshotBased(
          new scala.scalajs.js.typedarray.Int8Array(snapshot.payload.buffer).toArray,
          snapshot.filesystemSnapshot.toOption
        )
      case other =>
        throw new IllegalArgumentException(s"Unknown UpdateDescription tag: $other")
    }
    PendingUpdateParameters(
      timestamp = parseDateTime(raw.timestamp),
      targetRevision = BigInt(raw.targetRevision.toString),
      updateDescription = ud,
      requester = parsePublicCaller(raw.requester)
    )
  }

  private def parseSuccessfulUpdateParameters(raw: JsSuccessfulUpdateParameters): SuccessfulUpdateParameters =
    SuccessfulUpdateParameters(
      timestamp = parseDateTime(raw.timestamp),
      targetRevision = BigInt(raw.targetRevision.toString),
      newComponentSize = BigInt(raw.newComponentSize.toString),
      newActivePlugins = raw.newActivePlugins.toList.map(parsePluginInstallationDescription)
    )

  private def parseFailedUpdateParameters(raw: JsFailedUpdateParameters): FailedUpdateParameters =
    FailedUpdateParameters(
      timestamp = parseDateTime(raw.timestamp),
      targetRevision = BigInt(raw.targetRevision.toString),
      details = raw.details.toOption
    )

  private def parseGrowMemoryParameters(raw: JsGrowMemoryParameters): GrowMemoryParameters =
    GrowMemoryParameters(
      timestamp = parseDateTime(raw.timestamp),
      delta = BigInt(raw.delta.toString)
    )

  private def parseMemorySizeReconciledParameters(
    raw: JsMemorySizeReconciledParameters
  ): MemorySizeReconciledParameters =
    MemorySizeReconciledParameters(
      timestamp = parseDateTime(raw.timestamp),
      bytes = BigInt(raw.bytes.toString)
    )

  private def parseCreateResourceParameters(raw: JsCreateResourceParameters): CreateResourceParameters =
    CreateResourceParameters(
      timestamp = parseDateTime(raw.timestamp),
      resourceId = BigInt(raw.id.toString),
      name = raw.name,
      owner = raw.owner
    )

  private def parseDropResourceParameters(raw: JsDropResourceParameters): DropResourceParameters =
    DropResourceParameters(
      timestamp = parseDateTime(raw.timestamp),
      resourceId = BigInt(raw.id.toString),
      name = raw.name,
      owner = raw.owner
    )

  private def parseLogParameters(raw: JsLogParameters): LogParameters =
    LogParameters(
      timestamp = parseDateTime(raw.timestamp),
      invocationId = raw.invocationId.toOption.map(JsUuid.toUuid),
      level = LogLevel.fromString(raw.level),
      context = raw.context,
      message = raw.message,
      traceContext = raw.traceContext.toOption.map(context => LogTraceContext(context.traceId, context.spanId))
    )

  private def parseActivatePluginParameters(raw: JsActivatePluginParameters): ActivatePluginParameters =
    ActivatePluginParameters(
      timestamp = parseDateTime(raw.timestamp),
      plugin = parsePluginInstallationDescription(raw.plugin),
      requester = parsePublicCaller(raw.requester)
    )

  private def parseDeactivatePluginParameters(raw: JsDeactivatePluginParameters): DeactivatePluginParameters =
    DeactivatePluginParameters(
      timestamp = parseDateTime(raw.timestamp),
      plugin = parsePluginInstallationDescription(raw.plugin),
      requester = parsePublicCaller(raw.requester)
    )

  private def parseRevertParameters(raw: JsRevertParameters): RevertParameters =
    RevertParameters(
      timestamp = parseDateTime(raw.timestamp),
      start = BigInt(raw.droppedRegion.start.toString),
      end = BigInt(raw.droppedRegion.end.toString),
      restoredRevision = BigInt(raw.restoredRevision.toString),
      requester = parsePublicCaller(raw.requester)
    )

  private def parseResumedParameters(raw: JsResumedParameters): ResumedParameters =
    ResumedParameters(
      timestamp = parseDateTime(raw.timestamp),
      requester = raw.requester.toOption.map(parsePublicCaller)
    )

  private def parseSimulatedCrashParameters(raw: JsSimulatedCrashParameters): SimulatedCrashParameters =
    SimulatedCrashParameters(
      timestamp = parseDateTime(raw.timestamp),
      requester = parsePublicCaller(raw.requester)
    )

  private def parseResumeRequestedParameters(raw: JsResumeRequestedParameters): ResumeRequestedParameters =
    ResumeRequestedParameters(
      timestamp = parseDateTime(raw.timestamp),
      requester = parsePublicCaller(raw.requester)
    )

  private def parseCancelPendingInvocationParameters(
    raw: JsCancelPendingInvocationParameters
  ): CancelPendingInvocationParameters =
    CancelPendingInvocationParameters(
      timestamp = parseDateTime(raw.timestamp),
      invocationId = JsUuid.toUuid(raw.invocationId),
      requester = raw.requester.toOption.map(parsePublicCaller),
      removalReason = raw.removalReason.toOption.map(PendingInvocationRemovalReason.fromJs)
    )

  private def bytesFromJs(raw: scala.scalajs.js.typedarray.Uint8Array): Array[Byte] =
    new scala.scalajs.js.typedarray.Int8Array(raw.buffer, raw.byteOffset, raw.length).toArray

  private def parseWebhookRequest(raw: JsWebhookRequest): WebhookRequest =
    WebhookRequest(
      method = raw.method,
      headers = raw.headers.toList.map(header => WebhookHeader(header.name, bytesFromJs(header.value))),
      body = bytesFromJs(raw.body)
    )

  private def parseBeginRemoteTransactionParameters(
    raw: JsBeginRemoteTransactionParameters
  ): BeginRemoteTransactionParameters =
    BeginRemoteTransactionParameters(
      timestamp = parseDateTime(raw.timestamp),
      transactionId = raw.transactionId
    )

  private def parseRemoteTransactionParameters(raw: JsRemoteTransactionParameters): RemoteTransactionParameters =
    RemoteTransactionParameters(
      timestamp = parseDateTime(raw.timestamp),
      beginIndex = BigInt(raw.beginIndex.toString)
    )

  // ---------------------------------------------------------------------------
  // Attribution
  // ---------------------------------------------------------------------------

  enum AgentEntityKind {
    case Tool, ToolMiddleware
  }

  enum EntityCallMode {
    case Synchronous, Asynchronous, FireAndForget
  }

  /** An entity that runs inside an agent. */
  final case class AgentEntity(kind: AgentEntityKind, name: String)

  /** The tool command that an entity invocation ran. */
  final case class ToolInvocationOperation(
    commandPath: List[String],
    hasStdin: Boolean,
    hasStdout: Boolean,
    declaresStdout: Boolean,
    hasStderr: Boolean,
    declaresStderr: Boolean
  )

  /** One entity invocation; `startIndex` is the index of its `start` entry. */
  final case class EntityInvocation(
    entity: AgentEntity,
    startIndex: OplogIndex,
    callMode: EntityCallMode,
    operation: Option[ToolInvocationOperation]
  )

  /**
   * The entity invocation that executed an entry. `ancestors` are ordered from
   * the root entity invocation to the immediate parent of `invocation`.
   */
  final case class EntityInvocationContext(invocation: EntityInvocation, ancestors: List[EntityInvocation])

  /**
   * What executed an oplog entry: the agent itself, or an entity that runs
   * inside it.
   */
  sealed trait Attribution extends Product with Serializable
  object Attribution {
    case object Agent                                         extends Attribution
    final case class Entity(context: EntityInvocationContext) extends Attribution

    private[host] def fromJs(raw: js.Any): Attribution = {
      val dyn = raw.asInstanceOf[js.Dynamic]
      dyn.tag.asInstanceOf[String] match {
        case "agent"  => Agent
        case "entity" =>
          val context = dyn.selectDynamic("val")
          Entity(
            EntityInvocationContext(
              invocation = parseEntityInvocation(context.invocation),
              ancestors = context.ancestors.asInstanceOf[js.Array[js.Dynamic]].toList.map(parseEntityInvocation)
            )
          )
        case other => throw new IllegalArgumentException(s"Unknown oplog entry attribution: $other")
      }
    }

    private def parseEntityInvocation(raw: js.Dynamic): EntityInvocation = {
      val entity    = raw.entity
      val operation = raw.operation
      EntityInvocation(
        entity = AgentEntity(
          kind = entity.kind.asInstanceOf[String] match {
            case "tool"            => AgentEntityKind.Tool
            case "tool-middleware" => AgentEntityKind.ToolMiddleware
            case other             => throw new IllegalArgumentException(s"Unknown agent entity kind: $other")
          },
          name = entity.name.asInstanceOf[String]
        ),
        startIndex = BigInt(raw.startIndex.toString),
        callMode = raw.callMode.asInstanceOf[String] match {
          case "synchronous"     => EntityCallMode.Synchronous
          case "asynchronous"    => EntityCallMode.Asynchronous
          case "fire-and-forget" => EntityCallMode.FireAndForget
          case other             => throw new IllegalArgumentException(s"Unknown entity call mode: $other")
        },
        operation =
          if (js.isUndefined(operation) || operation == null) None
          else {
            val tool = operation.selectDynamic("val")
            Some(
              ToolInvocationOperation(
                commandPath = tool.commandPath.asInstanceOf[js.Array[String]].toList,
                hasStdin = tool.hasStdin.asInstanceOf[Boolean],
                hasStdout = tool.hasStdout.asInstanceOf[Boolean],
                declaresStdout = tool.declaresStdout.asInstanceOf[Boolean],
                hasStderr = tool.hasStderr.asInstanceOf[Boolean],
                declaresStderr = tool.declaresStderr.asInstanceOf[Boolean]
              )
            )
          }
      )
    }
  }

  /** An oplog entry with what executed it. */
  final case class AttributedOplogEntry(attribution: Attribution, entry: OplogEntry)

  object AttributedOplogEntry {
    private[host] def fromJs(raw: js.Any): AttributedOplogEntry = {
      val dyn = raw.asInstanceOf[js.Dynamic]
      AttributedOplogEntry(Attribution.fromJs(dyn.attribution), OplogEntry.fromJs(dyn.entry))
    }
  }

  // ---------------------------------------------------------------------------
  // GetOplog resource
  // ---------------------------------------------------------------------------

  final class GetOplog private (private val handle: JsGetOplog) {

    def getNext(): Future[Option[List[AttributedOplogEntry]]] =
      FutureInterop
        .fromPromise(handle.getNext())
        .map { batch =>
          if (js.isUndefined(batch) || batch == null) None
          else {
            val arr = batch.asInstanceOf[js.Array[js.Any]]
            Some(arr.toList.map(AttributedOplogEntry.fromJs))
          }
        }(golem.concurrent.Implicits.global)
  }

  object GetOplog {
    def apply(agentId: AgentId, start: OplogIndex): GetOplog = {
      val ctor   = OplogModule.asInstanceOf[js.Dynamic].selectDynamic("GetOplog")
      val handle = js.Dynamic.newInstance(ctor)(JsAgentId.fromAgentId(agentId), js.BigInt(start.toString))
      new GetOplog(handle.asInstanceOf[JsGetOplog])
    }
  }

  // ---------------------------------------------------------------------------
  // SearchOplog resource
  // ---------------------------------------------------------------------------

  final class SearchOplog private (private val handle: JsSearchOplog) {

    def getNext(): Future[Option[List[(OplogIndex, AttributedOplogEntry)]]] =
      FutureInterop
        .fromPromise(handle.getNext())
        .map { batch =>
          if (js.isUndefined(batch) || batch == null) None
          else {
            val arr = batch.asInstanceOf[js.Array[js.Tuple2[js.Any, js.Any]]]
            Some(arr.toList.map { t =>
              val idx   = BigInt(t._1.toString)
              val entry = AttributedOplogEntry.fromJs(t._2)
              (idx, entry)
            })
          }
        }(golem.concurrent.Implicits.global)
  }

  object SearchOplog {
    def apply(agentId: AgentId, text: String): SearchOplog = {
      val ctor   = OplogModule.asInstanceOf[js.Dynamic].selectDynamic("SearchOplog")
      val handle = js.Dynamic.newInstance(ctor)(JsAgentId.fromAgentId(agentId), text)
      new SearchOplog(handle.asInstanceOf[JsSearchOplog])
    }
  }

  // ---------------------------------------------------------------------------
  // Native bindings
  // ---------------------------------------------------------------------------

  @js.native
  private sealed trait JsGetOplog extends js.Object {
    def getNext(): js.Promise[js.Any] = js.native
  }

  @js.native
  private sealed trait JsSearchOplog extends js.Object {
    def getNext(): js.Promise[js.Any] = js.native
  }

  @js.native
  @JSImport("golem:api/oplog@1.5.0", JSImport.Namespace)
  private object OplogModule extends js.Object

  def raw: Any = OplogModule
}
