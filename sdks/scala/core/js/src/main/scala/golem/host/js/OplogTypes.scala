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

package golem.host.js

import golem.host.js.schema.{JsSchemaGraph, JsTypedSchemaValue}

import scala.scalajs.js
import scala.scalajs.js.annotation.JSName
import scala.scalajs.js.typedarray.Uint8Array

// ---------------------------------------------------------------------------
// golem:api/oplog@1.5.0  –  JS facade traits
// ---------------------------------------------------------------------------

// --- PluginInstallationId ---

@js.native
sealed trait JsPluginInstallationId extends js.Object {
  def uuid: JsUuid = js.native
}

// --- LocalAgentConfigEntry ---

@js.native
sealed trait JsLocalAgentConfigEntry extends js.Object {
  def path: js.Array[String]    = js.native
  def value: JsTypedSchemaValue = js.native
}

// --- PluginInstallationDescription ---

@js.native
sealed trait JsPluginInstallationDescription extends js.Object {
  def installationId: JsPluginInstallationId          = js.native
  def installationName: String                        = js.native
  def pluginPriority: Int                             = js.native
  def pluginName: String                              = js.native
  def pluginVersion: String                           = js.native
  def parameters: js.Array[js.Tuple2[String, String]] = js.native
}

// --- CreateParameters ---

@js.native
sealed trait JsCreateParameters extends js.Object {
  def timestamp: JsDatetime                                           = js.native
  def agentId: JsAgentId                                              = js.native
  def agentTypeName: js.UndefOr[String]                               = js.native
  def ownerKind: String                                               = js.native
  def componentRevision: js.BigInt                                    = js.native
  def env: js.Array[js.Tuple2[String, String]]                        = js.native
  def createdBy: JsAccountId                                          = js.native
  def environmentId: JsEnvironmentId                                  = js.native
  def parent: js.UndefOr[JsAgentId]                                   = js.native
  def componentSize: js.BigInt                                        = js.native
  def initialTotalLinearMemorySize: js.BigInt                         = js.native
  def initialActivePlugins: js.Array[JsPluginInstallationDescription] = js.native
  def localAgentConfig: js.Array[JsLocalAgentConfigEntry]             = js.native
  def neverLive: Boolean                                              = js.native
}

// --- HostCallParameters ---

@js.native
sealed trait JsHostCallParameters extends js.Object {
  def timestamp: JsDatetime                      = js.native
  def functionName: String                       = js.native
  def request: JsTypedSchemaValue                = js.native
  def response: JsTypedSchemaValue               = js.native
  def durableFunctionType: JsWrappedFunctionType = js.native
}

// --- Durable host-call markers ---

@js.native
sealed trait JsDurableInvocationId extends js.Object {
  def anchor: js.BigInt  = js.native
  def ordinal: js.BigInt = js.native
}

@js.native
sealed trait JsStartParameters extends js.Object {
  def timestamp: JsDatetime                           = js.native
  def parentStartIndex: js.UndefOr[js.BigInt]         = js.native
  def functionName: String                            = js.native
  def invocationId: js.UndefOr[JsDurableInvocationId] = js.native
  def observationalOwner: js.UndefOr[js.BigInt]       = js.native
  def request: js.UndefOr[JsTypedSchemaValue]         = js.native
  def durableFunctionType: JsWrappedFunctionType      = js.native
  def spanStarted: js.UndefOr[JsSpanStarted]          = js.native
  def denial: js.UndefOr[String]                      = js.native
}

@js.native
sealed trait JsEndParameters extends js.Object {
  def timestamp: JsDatetime                        = js.native
  def startIndex: js.BigInt                        = js.native
  def response: js.UndefOr[JsTypedSchemaValue]     = js.native
  def forcedCommit: Boolean                        = js.native
  def spanFinished: js.UndefOr[JsSpanFinished]     = js.native
  def spanAttributes: js.UndefOr[JsSpanAttributes] = js.native
}

@js.native
sealed trait JsCancelledParameters extends js.Object {
  def timestamp: JsDatetime                    = js.native
  def startIndex: js.BigInt                    = js.native
  def partial: js.UndefOr[JsTypedSchemaValue]  = js.native
  def spanFinished: js.UndefOr[JsSpanFinished] = js.native
}

@js.native
sealed trait JsSpanLink extends js.Object {
  def traceId: String               = js.native
  def spanId: String                = js.native
  def traceStates: js.Array[String] = js.native
}
@js.native
sealed trait JsSpanStarted extends js.Object {
  def spanId: String                    = js.native
  def traceId: String                   = js.native
  def traceStates: js.Array[String]     = js.native
  def parentSpanId: js.UndefOr[String]  = js.native
  def links: js.Array[JsSpanLink]       = js.native
  def startedAt: JsDatetime             = js.native
  def attributes: js.Array[JsAttribute] = js.native
  def kind: String                      = js.native
}
@js.native
sealed trait JsSpanFinished extends js.Object {
  def spanId: String         = js.native
  def finishedAt: JsDatetime = js.native
  def outcome: String        = js.native
}
@js.native
sealed trait JsSpanAttributes extends js.Object {
  def spanId: String                    = js.native
  def attributes: js.Array[JsAttribute] = js.native
}

@js.native
sealed trait JsCompletionDiscardedParameters extends js.Object {
  def timestamp: JsDatetime = js.native
  def startIndex: js.BigInt = js.native
}

@js.native
sealed trait JsCompletionDeliveredParameters extends js.Object {
  def timestamp: JsDatetime = js.native
  def startIndex: js.BigInt = js.native
}

// --- SpanData  –  tagged union ---

@js.native
sealed trait JsSpanData extends js.Object {
  def tag: String = js.native
}

@js.native
sealed trait JsSpanDataLocalSpan extends JsSpanData {
  @JSName("val") def value: JsLocalSpanData = js.native
}

@js.native
sealed trait JsSpanDataExternalSpan extends JsSpanData {
  @JSName("val") def value: JsExternalSpanData = js.native
}

object JsSpanData {
  def localSpan(data: JsLocalSpanData): JsSpanData =
    JsShape.tagged[JsSpanData]("local-span", data)

  def externalSpan(data: JsExternalSpanData): JsSpanData =
    JsShape.tagged[JsSpanData]("external-span", data)
}

// --- LocalSpanData ---

@js.native
sealed trait JsLocalSpanData extends js.Object {
  def spanId: String                       = js.native
  def start: JsDatetime                    = js.native
  def parent: js.UndefOr[String]           = js.native
  def linkedContext: js.UndefOr[js.BigInt] = js.native
  def attributes: js.Array[JsAttribute]    = js.native
  def inherited: Boolean                   = js.native
}

// --- ExternalSpanData ---

@js.native
sealed trait JsExternalSpanData extends js.Object {
  def spanId: String = js.native
}

// --- ErrorParameters ---

@js.native
sealed trait JsErrorParameters extends js.Object {
  def timestamp: JsDatetime            = js.native
  def kind: String                     = js.native
  def invocationId: js.UndefOr[JsUuid] = js.native
  def error: String                    = js.native
  def retryFrom: js.BigInt             = js.native
}

// --- OplogRegion ---

@js.native
sealed trait JsOplogRegion extends js.Object {
  def start: js.BigInt = js.native
  def end: js.BigInt   = js.native
}

// --- SetRetryPolicyParameters ---

@js.native
sealed trait JsSetRetryPolicyParameters extends js.Object {
  def timestamp: JsDatetime                           = js.native
  def invocationId: js.UndefOr[JsDurableInvocationId] = js.native
  def policy: JsNamedRetryPolicy                      = js.native
}

// --- RemoveRetryPolicyParameters ---

@js.native
sealed trait JsRemoveRetryPolicyParameters extends js.Object {
  def timestamp: JsDatetime                           = js.native
  def invocationId: js.UndefOr[JsDurableInvocationId] = js.native
  def name: String                                    = js.native
}

// --- EndRemoteWriteParameters ---

@js.native
sealed trait JsEndRemoteWriteParameters extends js.Object {
  def timestamp: JsDatetime = js.native
  def beginIndex: js.BigInt = js.native
}

// --- PublicCaller ---

@js.native
sealed trait JsPublicPrincipalRef extends js.Object {
  def issuer: String  = js.native
  def subject: String = js.native
}

@js.native
sealed trait JsPublicUserPrincipal extends js.Object {
  def pair: JsPublicPrincipalRef  = js.native
  def authenticatedAt: JsDatetime = js.native
}

@js.native
sealed trait JsPublicAccountPrincipal extends js.Object {
  def pair: JsPublicPrincipalRef = js.native
  def accountId: JsAccountId     = js.native
  def authentication: String     = js.native
}

@js.native
sealed trait JsPublicAgentPrincipal extends js.Object {
  def pair: JsPublicPrincipalRef     = js.native
  def agentId: JsAgentId             = js.native
  def agentType: String              = js.native
  def environmentId: JsEnvironmentId = js.native
}

@js.native
sealed trait JsPublicToolPrincipal extends js.Object {
  def pair: JsPublicPrincipalRef     = js.native
  def environmentId: JsEnvironmentId = js.native
  def toolName: String               = js.native
}

@js.native
sealed trait JsPublicPrincipal extends js.Object {
  def tag: String = js.native
}

@js.native
sealed trait JsPublicPrincipalWithValue extends JsPublicPrincipal {
  @JSName("val") def value: js.Any = js.native
}

@js.native
sealed trait JsPublicTokenProvenance extends js.Object {
  def id: JsUuid                              = js.native
  def maker: js.UndefOr[JsPublicPrincipalRef] = js.native
}

@js.native
sealed trait JsPublicCaller extends js.Object {
  def original: JsPublicPrincipal               = js.native
  def immediate: JsPublicPrincipal              = js.native
  def tokens: js.Array[JsPublicTokenProvenance] = js.native
}

// --- AgentInitializationParameters ---

@js.native
sealed trait JsAgentInitializationParameters extends js.Object {
  def invocationId: JsUuid                              = js.native
  def constructorParameters: JsTypedSchemaValue         = js.native
  def traceId: String                                   = js.native
  def traceStates: js.Array[String]                     = js.native
  def invocationContext: js.Array[js.Array[JsSpanData]] = js.native
  def caller: JsPublicCaller                            = js.native
}

// --- AgentMethodInvocationParameters ---

@js.native
sealed trait JsAgentMethodInvocationParameters extends js.Object {
  def invocationId: JsUuid                              = js.native
  def methodName: String                                = js.native
  def functionInput: JsTypedSchemaValue                 = js.native
  def traceId: String                                   = js.native
  def traceStates: js.Array[String]                     = js.native
  def invocationContext: js.Array[js.Array[JsSpanData]] = js.native
  def caller: JsPublicCaller                            = js.native
}

@js.native
sealed trait JsExternalToolInvocationParameters extends js.Object {
  def invocationId: JsUuid                              = js.native
  def toolName: String                                  = js.native
  def input: JsTypedSchemaValue                         = js.native
  def traceId: String                                   = js.native
  def traceStates: js.Array[String]                     = js.native
  def invocationContext: js.Array[js.Array[JsSpanData]] = js.native
  def caller: JsPublicCaller                            = js.native
}

// --- SaveSnapshotParameters ---

@js.native
sealed trait JsSaveSnapshotParameters extends js.Object {
  def caller: JsPublicCaller = js.native
}

// --- LoadSnapshotParameters ---

@js.native
sealed trait JsLoadSnapshotParameters extends js.Object {
  def snapshot: JsSnapshot   = js.native
  def caller: JsPublicCaller = js.native
}

// --- ProcessOplogEntriesParameters ---

@js.native
sealed trait JsProcessOplogEntriesParameters extends js.Object {
  def invocationId: JsUuid   = js.native
  def caller: JsPublicCaller = js.native
}

// --- ManualUpdateParameters ---

@js.native
sealed trait JsManualUpdateParameters extends js.Object {
  def targetRevision: js.BigInt = js.native
  def requester: JsPublicCaller = js.native
}

// --- AgentInvocation  –  tagged union ---

@js.native
sealed trait JsAgentInvocation extends js.Object {
  def tag: String = js.native
}

@js.native
sealed trait JsAgentInvocationWithValue extends JsAgentInvocation {
  @JSName("val") def value: js.Any = js.native
}

object JsAgentInvocation {
  def agentInitialization(params: JsAgentInitializationParameters): JsAgentInvocation =
    JsShape.tagged[JsAgentInvocation]("agent-initialization", params)

  def agentMethodInvocation(params: JsAgentMethodInvocationParameters): JsAgentInvocation =
    JsShape.tagged[JsAgentInvocation]("agent-method-invocation", params)

  def saveSnapshot(params: JsSaveSnapshotParameters): JsAgentInvocation =
    JsShape.tagged[JsAgentInvocation]("save-snapshot", params)

  def loadSnapshot(params: JsLoadSnapshotParameters): JsAgentInvocation =
    JsShape.tagged[JsAgentInvocation]("load-snapshot", params)

  def processOplogEntries(params: JsProcessOplogEntriesParameters): JsAgentInvocation =
    JsShape.tagged[JsAgentInvocation]("process-oplog-entries", params)

  def manualUpdate(params: JsManualUpdateParameters): JsAgentInvocation =
    JsShape.tagged[JsAgentInvocation]("manual-update", params)
}

// --- AgentInvocationOutputParameters ---

@js.native
sealed trait JsAgentInvocationOutputParameters extends js.Object {
  def output: JsTypedSchemaValue = js.native
}

// --- FallibleResultParameters ---

@js.native
sealed trait JsFallibleResultParameters extends js.Object {
  def error: js.UndefOr[String] = js.native
}

// --- SaveSnapshotResultParameters ---

@js.native
sealed trait JsSaveSnapshotResultParameters extends js.Object {
  def snapshot: JsSnapshot = js.native
}

// --- AgentInvocationResult  –  tagged union ---

@js.native
sealed trait JsAgentInvocationResult extends js.Object {
  def tag: String = js.native
}

@js.native
sealed trait JsAgentInvocationResultWithValue extends JsAgentInvocationResult {
  @JSName("val") def value: js.Any = js.native
}

@js.native
sealed trait JsCardId extends js.Object {
  def uuid: JsUuid = js.native
}

@js.native
sealed trait JsWalletVersionToken extends js.Object {
  def walletIdHash: Uint8Array = js.native
  def generation: js.BigInt    = js.native
}

@js.native
sealed trait JsPublicInvocationWalletPin extends js.Object {
  def walletToken: JsWalletVersionToken = js.native
  def scopeCardId: js.UndefOr[JsCardId] = js.native
}

// --- AgentInvocationStartedParameters ---

@js.native
sealed trait JsAgentInvocationStartedParameters extends js.Object {
  def timestamp: JsDatetime                  = js.native
  def invocationId: JsUuid                   = js.native
  def invocation: JsAgentInvocation          = js.native
  def walletPin: JsPublicInvocationWalletPin = js.native
}

// --- AgentInvocationReturnedParameters ---

@js.native
sealed trait JsAgentInvocationReturnedParameters extends js.Object {
  def timestamp: JsDatetime          = js.native
  def invocationId: JsUuid           = js.native
  def result: JsTypedSchemaValue     = js.native
  def methodName: js.UndefOr[String] = js.native
  def componentRevision: js.BigInt   = js.native
}

// --- AgentInvocationFinishedParameters ---

@js.native
sealed trait JsAgentInvocationFinishedParameters extends js.Object {
  def timestamp: JsDatetime           = js.native
  def invocationId: JsUuid            = js.native
  def result: JsAgentInvocationResult = js.native
  def consumedFuel: js.BigInt         = js.native
  def componentRevision: js.BigInt    = js.native
  def awaitsSettlement: Boolean       = js.native
}

@js.native
sealed trait JsAgentInvocationFailedParameters extends js.Object {
  def timestamp: JsDatetime     = js.native
  def invocationId: JsUuid      = js.native
  def error: String             = js.native
  def startIndex: js.BigInt     = js.native
  def awaitsSettlement: Boolean = js.native
}

@js.native
sealed trait JsAgentInvocationSettledParameters extends js.Object {
  def timestamp: JsDatetime   = js.native
  def invocationId: JsUuid    = js.native
  def consumedFuel: js.BigInt = js.native
}

// --- PendingAgentInvocationParameters ---

@js.native
sealed trait JsPendingAgentInvocationParameters extends js.Object {
  def timestamp: JsDatetime             = js.native
  def invocation: JsAgentInvocation     = js.native
  def notBefore: js.UndefOr[JsDatetime] = js.native
}

// --- UpdateDescription  –  tagged union ---

@js.native
sealed trait JsUpdateDescription extends js.Object {
  def tag: String = js.native
}

@js.native
sealed trait JsUpdateDescriptionSnapshotBased extends JsUpdateDescription {
  @JSName("val") def value: JsSnapshotBasedUpdateParameters = js.native
}

@js.native
sealed trait JsSnapshotBasedUpdateParameters extends js.Object {
  def payload: Uint8Array                    = js.native
  def mimeType: String                       = js.native
  def filesystemSnapshot: js.UndefOr[String] = js.native
}

object JsSnapshotBasedUpdateParameters {
  def apply(
    payload: Uint8Array,
    mimeType: String,
    filesystemSnapshot: js.UndefOr[String] = js.undefined
  ): JsSnapshotBasedUpdateParameters = {
    val obj = js.Dynamic.literal("payload" -> payload, "mimeType" -> mimeType)
    filesystemSnapshot.foreach(name => obj.updateDynamic("filesystemSnapshot")(name))
    obj.asInstanceOf[JsSnapshotBasedUpdateParameters]
  }
}

object JsUpdateDescription {
  def autoUpdate: JsUpdateDescription =
    JsShape.tagOnly[JsUpdateDescription]("auto-update")

  def snapshotBased(snapshot: JsSnapshotBasedUpdateParameters): JsUpdateDescription =
    JsShape.tagged[JsUpdateDescription]("snapshot-based", snapshot)
}

// --- PendingUpdateParameters ---

@js.native
sealed trait JsPendingUpdateParameters extends js.Object {
  def timestamp: JsDatetime            = js.native
  def targetRevision: js.BigInt        = js.native
  def description: JsUpdateDescription = js.native
  def requester: JsPublicCaller        = js.native
}

// --- SuccessfulUpdateParameters ---

@js.native
sealed trait JsSuccessfulUpdateParameters extends js.Object {
  def timestamp: JsDatetime                                       = js.native
  def targetRevision: js.BigInt                                   = js.native
  def newComponentSize: js.BigInt                                 = js.native
  def newActivePlugins: js.Array[JsPluginInstallationDescription] = js.native
}

// --- FailedUpdateParameters ---

@js.native
sealed trait JsFailedUpdateParameters extends js.Object {
  def timestamp: JsDatetime       = js.native
  def targetRevision: js.BigInt   = js.native
  def details: js.UndefOr[String] = js.native
}

// --- GrowMemoryParameters ---

@js.native
sealed trait JsGrowMemoryParameters extends js.Object {
  def timestamp: JsDatetime = js.native
  def delta: js.BigInt      = js.native
}

@js.native
sealed trait JsMemorySizeReconciledParameters extends js.Object {
  def timestamp: JsDatetime = js.native
  def bytes: js.BigInt      = js.native
}

// --- CreateResourceParameters ---

@js.native
sealed trait JsCreateResourceParameters extends js.Object {
  def timestamp: JsDatetime = js.native
  def id: js.BigInt         = js.native
  def name: String          = js.native
  def owner: String         = js.native
}

// --- DropResourceParameters ---

@js.native
sealed trait JsDropResourceParameters extends js.Object {
  def timestamp: JsDatetime = js.native
  def id: js.BigInt         = js.native
  def name: String          = js.native
  def owner: String         = js.native
}

// --- LogParameters ---

@js.native
sealed trait JsLogTraceContext extends js.Object {
  def traceId: String = js.native
  def spanId: String  = js.native
}

@js.native
sealed trait JsLogParameters extends js.Object {
  def timestamp: JsDatetime                       = js.native
  def invocationId: js.UndefOr[JsUuid]            = js.native
  def level: String                               = js.native
  def context: String                             = js.native
  def message: String                             = js.native
  def traceContext: js.UndefOr[JsLogTraceContext] = js.native
}

// --- ActivatePluginParameters ---

@js.native
sealed trait JsActivatePluginParameters extends js.Object {
  def timestamp: JsDatetime                   = js.native
  def plugin: JsPluginInstallationDescription = js.native
  def requester: JsPublicCaller               = js.native
}

// --- DeactivatePluginParameters ---

@js.native
sealed trait JsDeactivatePluginParameters extends js.Object {
  def timestamp: JsDatetime                   = js.native
  def plugin: JsPluginInstallationDescription = js.native
  def requester: JsPublicCaller               = js.native
}

// --- RevertParameters ---

@js.native
sealed trait JsRevertParameters extends js.Object {
  def timestamp: JsDatetime        = js.native
  def droppedRegion: JsOplogRegion = js.native
  def restoredRevision: js.BigInt  = js.native
  def requester: JsPublicCaller    = js.native
}

// --- ResumedParameters ---

@js.native
sealed trait JsResumedParameters extends js.Object {
  def timestamp: JsDatetime                 = js.native
  def requester: js.UndefOr[JsPublicCaller] = js.native
}

// --- SimulatedCrashParameters ---

@js.native
sealed trait JsSimulatedCrashParameters extends js.Object {
  def timestamp: JsDatetime     = js.native
  def requester: JsPublicCaller = js.native
}

// --- ResumeRequestedParameters ---

@js.native
sealed trait JsResumeRequestedParameters extends js.Object {
  def timestamp: JsDatetime     = js.native
  def requester: JsPublicCaller = js.native
}

// --- CancelPendingInvocationParameters ---

@js.native
sealed trait JsCancelPendingInvocationParameters extends js.Object {
  def timestamp: JsDatetime                 = js.native
  def invocationId: JsUuid                  = js.native
  def requester: js.UndefOr[JsPublicCaller] = js.native
  def removalReason: js.UndefOr[String]     = js.native
}

// --- BeginRemoteTransactionParameters ---

@js.native
sealed trait JsBeginRemoteTransactionParameters extends js.Object {
  def timestamp: JsDatetime = js.native
  def transactionId: String = js.native
}

// --- RemoteTransactionParameters ---

@js.native
sealed trait JsRemoteTransactionParameters extends js.Object {
  def timestamp: JsDatetime = js.native
  def beginIndex: js.BigInt = js.native
}

// --- SnapshotData ---

@js.native
sealed trait JsSnapshotData extends js.Object {
  def data: Uint8Array = js.native
  def mimeType: String = js.native
}

// --- SnapshotParameters ---

@js.native
sealed trait JsSnapshotParameters extends js.Object {
  def timestamp: JsDatetime                  = js.native
  def state: JsSnapshotState                 = js.native
  def filesystemSnapshot: js.UndefOr[String] = js.native
}

// --- SnapshotState ---

@js.native
sealed trait JsSnapshotState extends js.Object {
  def tag: String = js.native
}

@js.native
sealed trait JsSnapshotStateApplication extends JsSnapshotState {
  @JSName("val") def value: JsSnapshotData = js.native
}

@js.native
sealed trait JsSnapshotStateRuntimeImage extends JsSnapshotState {
  @JSName("val") def value: JsRuntimeImageDescription = js.native
}

@js.native
sealed trait JsRuntimeImageDescription extends js.Object {
  def binding: JsRuntimeImageBinding         = js.native
  def base: JsRuntimeImageBase               = js.native
  def size: js.BigInt                        = js.native
  def digest: Uint8Array                     = js.native
  def openEntries: JsRuntimeImageOpenEntries = js.native
}

@js.native
sealed trait JsRuntimeImageOpenEntries extends js.Object {
  def invocations: js.Array[js.BigInt] = js.native
  def calls: js.Array[js.BigInt]       = js.native
}

@js.native
sealed trait JsRuntimeImageBinding extends js.Object {
  def componentRevision: js.BigInt = js.native
  def wasmHash: Uint8Array         = js.native
  def formatVersion: Int           = js.native
}

@js.native
sealed trait JsRuntimeImageBase extends js.Object {
  def tag: String = js.native
}

@js.native
sealed trait JsRuntimeImageBaseLink extends JsRuntimeImageBase {
  @JSName("val") def value: js.BigInt = js.native
}

// --- SnapshotConfirmedParameters ---

@js.native
sealed trait JsSnapshotConfirmedParameters extends js.Object {
  def timestamp: JsDatetime      = js.native
  def filesystemSnapshot: String = js.native
}

@js.native
sealed trait JsPeriodicSnapshotRejectionsParameters extends js.Object {
  def timestamp: JsDatetime        = js.native
  def indexes: js.Array[js.BigInt] = js.native
}

// --- Webhooks and promises ---

@js.native
sealed trait JsWebhookOptions extends js.Object {
  def methods: js.Array[String] = js.native
  def maxBodyBytes: js.BigInt   = js.native
  def bufferedCount: js.BigInt  = js.native
}

@js.native
sealed trait JsWebhookHeader extends js.Object {
  def name: String      = js.native
  def value: Uint8Array = js.native
}

@js.native
sealed trait JsWebhookRequest extends js.Object {
  def method: String                     = js.native
  def headers: js.Array[JsWebhookHeader] = js.native
  def body: Uint8Array                   = js.native
}

@js.native
sealed trait JsWebhookDeliveryParameters extends js.Object {
  def invocationId: JsUuid      = js.native
  def webhookNumber: js.BigInt  = js.native
  def acceptedAt: JsDatetime    = js.native
  def request: JsWebhookRequest = js.native
  def caller: JsPublicCaller    = js.native
}

@js.native
sealed trait JsWebhookCreatedParameters extends js.Object {
  def timestamp: JsDatetime                = js.native
  def number: js.BigInt                    = js.native
  def kind: String                         = js.native
  def options: JsWebhookOptions            = js.native
  def creationCardId: js.UndefOr[JsCardId] = js.native
}

@js.native
sealed trait JsPromiseCreatedParameters extends js.Object {
  def timestamp: JsDatetime                = js.native
  def number: js.BigInt                    = js.native
  def schema: JsSchemaGraph                = js.native
  def creatingInvocationId: JsUuid         = js.native
  def creationCardId: js.UndefOr[JsCardId] = js.native
}

@js.native
sealed trait JsWebhookClosedParameters extends js.Object {
  def timestamp: JsDatetime = js.native
  def number: js.BigInt     = js.native
}

@js.native
sealed trait JsPromiseCompletedParameters extends js.Object {
  def timestamp: JsDatetime     = js.native
  def number: js.BigInt         = js.native
  def value: JsTypedSchemaValue = js.native
}

@js.native
sealed trait JsWebhookGateParameters extends js.Object {
  def timestamp: JsDatetime = js.native
  def number: js.BigInt     = js.native
  def open: Boolean         = js.native
}

// --- SecretStandInCreatedParameters ---

@js.native
sealed trait JsSecretStandInCreatedParameters extends js.Object {
  def timestamp: JsDatetime = js.native
  def secret: String        = js.native
}

// --- SpanClosedParameters ---

@js.native
sealed trait JsSpanClosedParameters extends js.Object {
  def timestamp: JsDatetime                     = js.native
  def resourceStartIndex: js.UndefOr[js.BigInt] = js.native
  def spanFinished: JsSpanFinished              = js.native
}

// --- FilesystemOrderingPointParameters ---

@js.native
sealed trait JsFilesystemOrderingPointParameters extends js.Object {
  def timestamp: JsDatetime = js.native
  def anchor: js.BigInt     = js.native
  def point: js.BigInt      = js.native
}

// --- RpcWaiterRegisteredParameters ---

@js.native
sealed trait JsRpcWaiterRegisteredParameters extends js.Object {
  def timestamp: JsDatetime                = js.native
  def invocationId: JsUuid                 = js.native
  def waiterAgentId: JsAgentId             = js.native
  def waiterEnvironmentId: JsEnvironmentId = js.native
  def waiterFingerprint: JsUuid            = js.native
}

// --- RpcWaitersWokenParameters ---

@js.native
sealed trait JsRpcWaitersWokenParameters extends js.Object {
  def timestamp: JsDatetime = js.native
  def invocationId: JsUuid  = js.native
}

// --- InvocationCancelRequestedParameters ---

@js.native
sealed trait JsInvocationCancelRequestedParameters extends js.Object {
  def timestamp: JsDatetime                         = js.native
  def invocationId: JsUuid                          = js.native
  def entityParentStartIndex: js.UndefOr[js.BigInt] = js.native
}

// --- InvocationCancelDeliveredParameters ---

@js.native
sealed trait JsInvocationCancelDeliveredParameters extends js.Object {
  def timestamp: JsDatetime = js.native
  def invocationId: JsUuid  = js.native
}

// --- AwaitedRpcParameters ---

@js.native
sealed trait JsAwaitedRpcParameters extends js.Object {
  def timestamp: JsDatetime = js.native
  def invocationId: JsUuid  = js.native
  def recordKind: String    = js.native
}

// --- OplogProcessorCheckpointParameters ---

@js.native
sealed trait JsOplogProcessorCheckpointParameters extends js.Object {
  def timestamp: JsDatetime                   = js.native
  def plugin: JsPluginInstallationDescription = js.native
  def sourceComponentRevision: js.BigInt      = js.native
  def targetAgentId: JsAgentId                = js.native
  def confirmedUpTo: js.BigInt                = js.native
  def sendingUpTo: js.BigInt                  = js.native
  def lastBatchStart: js.BigInt               = js.native
}

// --- OplogTimestamp ---

@js.native
sealed trait JsOplogTimestamp extends js.Object {
  def timestamp: JsDatetime = js.native
}

// ---------------------------------------------------------------------------
// PublicOplogEntry  –  tagged union (37+ variants)
// ---------------------------------------------------------------------------

@js.native
sealed trait JsPublicOplogEntry extends js.Object {
  def tag: String = js.native
}

@js.native
sealed trait JsPublicOplogEntryWithValue extends JsPublicOplogEntry {
  @JSName("val") def value: js.Any = js.native
}
