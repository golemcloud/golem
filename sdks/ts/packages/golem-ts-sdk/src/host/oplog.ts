// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

import {
  GetOplog as RawGetOplog,
  SearchOplog as RawSearchOplog,
  enrichOplogEntries as rawEnrichOplogEntries,
  PublicOplogEntry as RawPublicOplogEntry,
  AttributedPublicOplogEntry as RawAttributedPublicOplogEntry,
  AgentId as RawAgentId,
  EnvironmentId as RawEnvironmentId,
} from 'golem:api/oplog@1.5.0';
import type * as OplogTypes from 'golem:api/oplog@1.5.0';

import { Uuid } from '../uuid';
import { AccountId, EnvironmentId } from '../ids';
import { AgentId } from '../agentId';

// Re-export enriched types for convenience
export { Uuid } from '../uuid';
export { ComponentId, AccountId, EnvironmentId } from '../ids';
export { AgentId } from '../agentId';

// Re-export types that don't contain UUID-based types
export type Datetime = OplogTypes.Datetime;
export type SchemaValueTree = OplogTypes.SchemaValueTree;
export type ComponentRevision = OplogTypes.ComponentRevision;
export type OplogIndex = OplogTypes.OplogIndex;
export type SecretStandInCreatedParameters = OplogTypes.SecretStandInCreatedParameters;
export type WebhookKind = OplogTypes.WebhookKind;
export type WebhookOptions = OplogTypes.WebhookOptions;
export type WebhookHeader = OplogTypes.WebhookHeader;
export type WebhookRequest = OplogTypes.WebhookRequest;
export type WebhookDeliveryParameters = OplogTypes.WebhookDeliveryParameters;
export type PendingInvocationRemovalReason = OplogTypes.PendingInvocationRemovalReason;
export type WebhookCreatedParameters = OplogTypes.WebhookCreatedParameters;
export type PromiseCreatedParameters = OplogTypes.PromiseCreatedParameters;
export type WebhookClosedParameters = OplogTypes.WebhookClosedParameters;
export type PromiseCompletedParameters = OplogTypes.PromiseCompletedParameters;
export type WebhookGateParameters = OplogTypes.WebhookGateParameters;
export type SnapshotBasedUpdateParameters = OplogTypes.SnapshotBasedUpdateParameters;
export type Attribute = OplogTypes.Attribute;
export type AttributeValue = OplogTypes.AttributeValue;
export type SpanId = OplogTypes.SpanId;
export type TraceId = OplogTypes.TraceId;
export type WrappedFunctionType = OplogTypes.WrappedFunctionType;
export type PluginInstallationDescription = OplogTypes.PluginInstallationDescription;
export type RawLocalAgentConfigEntry = OplogTypes.RawLocalAgentConfigEntry;
export type LocalAgentConfigEntry = OplogTypes.LocalAgentConfigEntry;
export type StartParameters = OplogTypes.StartParameters;
export type EndParameters = OplogTypes.EndParameters;
export type CancelledParameters = OplogTypes.CancelledParameters;
export type SpanData = OplogTypes.SpanData;
export type LocalSpanData = OplogTypes.LocalSpanData;
export type ExternalSpanData = OplogTypes.ExternalSpanData;
export type OplogErrorKind = OplogTypes.OplogErrorKind;
export type ErrorParameters = OplogTypes.ErrorParameters;
export type OplogRegion = OplogTypes.OplogRegion;
export type SetRetryPolicyParameters = OplogTypes.SetRetryPolicyParameters;
export type TypedSchemaValue = OplogTypes.TypedSchemaValue;
export type AgentInitializationParameters = OplogTypes.AgentInitializationParameters;
export type AgentMethodInvocationParameters = OplogTypes.AgentMethodInvocationParameters;
export type LoadSnapshotParameters = OplogTypes.LoadSnapshotParameters;
export type ProcessOplogEntriesParameters = OplogTypes.ProcessOplogEntriesParameters;
export type SaveSnapshotParameters = OplogTypes.SaveSnapshotParameters;
export type PublicCaller = OplogTypes.PublicCaller;
export type PublicPrincipal = OplogTypes.PublicPrincipal;
export type PublicPrincipalRef = OplogTypes.PublicPrincipalRef;
export type PublicUserPrincipal = OplogTypes.PublicUserPrincipal;
export type PublicAccountPrincipal = OplogTypes.PublicAccountPrincipal;
export type PublicAccountAuthentication = OplogTypes.PublicAccountAuthentication;
export type PublicAgentPrincipal = OplogTypes.PublicAgentPrincipal;
export type PublicToolPrincipal = OplogTypes.PublicToolPrincipal;
export type PublicTokenProvenance = OplogTypes.PublicTokenProvenance;
export type ManualUpdateParameters = OplogTypes.ManualUpdateParameters;
export type AgentInvocation = OplogTypes.AgentInvocation;
export type AgentInvocationStartedParameters = OplogTypes.AgentInvocationStartedParameters;
export type AgentInvocationOutputParameters = OplogTypes.AgentInvocationOutputParameters;
export type FallibleResultParameters = OplogTypes.FallibleResultParameters;
export type SaveSnapshotResultParameters = OplogTypes.SaveSnapshotResultParameters;
export type AgentInvocationResult = OplogTypes.AgentInvocationResult;
export type AgentInvocationFinishedParameters = OplogTypes.AgentInvocationFinishedParameters;
export type AgentInvocationFailedParameters = OplogTypes.AgentInvocationFailedParameters;
export type AgentInvocationSettledParameters = OplogTypes.AgentInvocationSettledParameters;
export type PendingAgentInvocationParameters = OplogTypes.PendingAgentInvocationParameters;
export type UpdateDescription = OplogTypes.UpdateDescription;
export type PendingUpdateParameters = OplogTypes.PendingUpdateParameters;
export type SuccessfulUpdateParameters = OplogTypes.SuccessfulUpdateParameters;
export type FailedUpdateParameters = OplogTypes.FailedUpdateParameters;
export type GrowMemoryParameters = OplogTypes.GrowMemoryParameters;
export type MemorySizeReconciledParameters = OplogTypes.MemorySizeReconciledParameters;
export type AgentResourceId = OplogTypes.AgentResourceId;
export { AgentId as ActorId } from '../agentId';
export type {
  RawLocalAgentConfigEntry as RawLocalActorConfigEntry,
  LocalAgentConfigEntry as LocalActorConfigEntry,
  AgentInitializationParameters as ActorInitializationParameters,
  AgentMethodInvocationParameters as ActorMethodInvocationParameters,
  AgentInvocation as ActorInvocation,
  AgentInvocationStartedParameters as ActorInvocationStartedParameters,
  AgentInvocationOutputParameters as ActorInvocationOutputParameters,
  AgentInvocationResult as ActorInvocationResult,
  AgentInvocationFinishedParameters as ActorInvocationFinishedParameters,
  AgentInvocationFailedParameters as ActorInvocationFailedParameters,
  AgentInvocationSettledParameters as ActorInvocationSettledParameters,
  PendingAgentInvocationParameters as PendingActorInvocationParameters,
  AgentResourceId as ActorResourceId,
};
export type CreateResourceParameters = OplogTypes.CreateResourceParameters;
export type DropResourceParameters = OplogTypes.DropResourceParameters;
export type LogLevel = OplogTypes.LogLevel;
export type LogTraceContext = OplogTypes.LogTraceContext;
export type LogParameters = OplogTypes.LogParameters;
export type ActivatePluginParameters = OplogTypes.ActivatePluginParameters;
export type DeactivatePluginParameters = OplogTypes.DeactivatePluginParameters;
export type RevertParameters = OplogTypes.RevertParameters;
export type ResumedParameters = OplogTypes.ResumedParameters;
export type SimulatedCrashParameters = OplogTypes.SimulatedCrashParameters;
export type ResumeRequestedParameters = OplogTypes.ResumeRequestedParameters;
export type CancelPendingInvocationParameters = OplogTypes.CancelPendingInvocationParameters;
export type SpanKind = OplogTypes.SpanKind;
export type SpanOutcome = OplogTypes.SpanOutcome;
export type SpanLink = OplogTypes.SpanLink;
export type SpanStarted = OplogTypes.SpanStarted;
export type SpanFinished = OplogTypes.SpanFinished;
export type SpanAttributes = OplogTypes.SpanAttributes;
export type BeginRemoteTransactionParameters = OplogTypes.BeginRemoteTransactionParameters;
export type RemoteTransactionParameters = OplogTypes.RemoteTransactionParameters;
export type SnapshotParameters = OplogTypes.SnapshotParameters;
export type SnapshotState = OplogTypes.SnapshotState;
export type RuntimeImageDescription = OplogTypes.RuntimeImageDescription;
export type RuntimeImageBinding = OplogTypes.RuntimeImageBinding;
export type RuntimeImageBase = OplogTypes.RuntimeImageBase;
export type RuntimeImageOpenEntries = OplogTypes.RuntimeImageOpenEntries;
export type SnapshotConfirmedParameters = OplogTypes.SnapshotConfirmedParameters;
export type PeriodicSnapshotRejectionsParameters = OplogTypes.PeriodicSnapshotRejectionsParameters;
export type SpanClosedParameters = OplogTypes.SpanClosedParameters;
export type FilesystemOrderingPointParameters = OplogTypes.FilesystemOrderingPointParameters;
export type RpcWaitersWokenParameters = OplogTypes.RpcWaitersWokenParameters;
export type InvocationCancelRequestedParameters = OplogTypes.InvocationCancelRequestedParameters;
export type InvocationCancelDeliveredParameters = OplogTypes.InvocationCancelDeliveredParameters;
export type AwaitedRpcParameters = OplogTypes.AwaitedRpcParameters;
export type Timestamp = OplogTypes.Timestamp;
export type PublicAgentEntityKind = OplogTypes.PublicAgentEntityKind;
export type PublicAgentEntity = OplogTypes.PublicAgentEntity;
export type PublicEntityCallMode = OplogTypes.PublicEntityCallMode;
export type PublicToolInvocationOperation = OplogTypes.PublicToolInvocationOperation;
export type PublicEntityInvocationOperation = OplogTypes.PublicEntityInvocationOperation;
export type PublicEntityInvocation = OplogTypes.PublicEntityInvocation;
export type PublicEntityInvocationContext = OplogTypes.PublicEntityInvocationContext;
export type PublicOplogEntryAttribution = OplogTypes.PublicOplogEntryAttribution;

// Re-export raw/internal types
export type OplogPayload = OplogTypes.OplogPayload;
export type OplogExternalPayload = OplogTypes.OplogExternalPayload;
export type WorkerError = OplogTypes.WorkerError;
export type RawCreateParameters = OplogTypes.RawCreateParameters;
export type RawStartParameters = OplogTypes.RawStartParameters;
export type RawEndParameters = OplogTypes.RawEndParameters;
export type RawCancelledParameters = OplogTypes.RawCancelledParameters;
export type RawCompletionDiscardedParameters = OplogTypes.RawCompletionDiscardedParameters;
export type RawCompletionDeliveredParameters = OplogTypes.RawCompletionDeliveredParameters;
export type RawHostStreamFrameParameters = OplogTypes.RawHostStreamFrameParameters;
export type DurableStreamOutcome = OplogTypes.DurableStreamOutcome;
export type DurableStreamEventSummary = OplogTypes.DurableStreamEventSummary;
export type RawDurableStreamRecordParameters = OplogTypes.RawDurableStreamRecordParameters;
export type RawAgentInvocationStartedParameters = OplogTypes.RawAgentInvocationStartedParameters;
export type RawAgentInvocationFinishedParameters = OplogTypes.RawAgentInvocationFinishedParameters;
export type RawErrorParameters = OplogTypes.RawErrorParameters;
export type RawPendingAgentInvocationParameters = OplogTypes.RawPendingAgentInvocationParameters;
export type RawSnapshotBasedUpdate = OplogTypes.RawSnapshotBasedUpdate;
export type RawUpdateDescription = OplogTypes.RawUpdateDescription;
export type RawPendingUpdateParameters = OplogTypes.RawPendingUpdateParameters;
export type RawSuccessfulUpdateParameters = OplogTypes.RawSuccessfulUpdateParameters;
export type ResourceTypeId = OplogTypes.ResourceTypeId;
export type RawCreateResourceParameters = OplogTypes.RawCreateResourceParameters;
export type RawDropResourceParameters = OplogTypes.RawDropResourceParameters;
export type RawActivatePluginParameters = OplogTypes.RawActivatePluginParameters;
export type RawDeactivatePluginParameters = OplogTypes.RawDeactivatePluginParameters;
export type RawRevertParameters = OplogTypes.RawRevertParameters;
export type RawResumedParameters = OplogTypes.RawResumedParameters;
export type RawSimulatedCrashParameters = OplogTypes.RawSimulatedCrashParameters;
export type RawResumeRequestedParameters = OplogTypes.RawResumeRequestedParameters;
export type RawCancelPendingInvocationParameters = OplogTypes.RawCancelPendingInvocationParameters;
export type RawBeginRemoteTransactionParameters = OplogTypes.RawBeginRemoteTransactionParameters;
export type RawSnapshotParameters = OplogTypes.RawSnapshotParameters;
export type RawSnapshotState = OplogTypes.RawSnapshotState;
export type RawApplicationSnapshot = OplogTypes.RawApplicationSnapshot;
export type RawRuntimeImage = OplogTypes.RawRuntimeImage;
export type RawOplogProcessorCheckpointParameters =
  OplogTypes.RawOplogProcessorCheckpointParameters;
export type OplogEntry = OplogTypes.OplogEntry;

// Enriched types containing UUID-based fields

export type PluginInstallationId = {
  uuid: Uuid;
};

export type CreateParameters = {
  timestamp: Datetime;
  agentId: AgentId;
  /** The name of the agent's type. Owners without an agent type have none. */
  agentTypeName?: string;
  componentRevision: ComponentRevision;
  env: [string, string][];
  createdBy: AccountId;
  environmentId: EnvironmentId;
  parent?: AgentId;
  componentSize: bigint;
  initialTotalLinearMemorySize: bigint;
  initialActivePlugins: PluginInstallationDescription[];
  localAgentConfig: LocalAgentConfigEntry[];
  /** Whether the agent is a never-live sandbox. A marked agent reports the `sandboxed` status. */
  neverLive: boolean;
};

export type OplogProcessorCheckpointParameters = {
  timestamp: Datetime;
  plugin: PluginInstallationDescription;
  sourceComponentRevision: ComponentRevision;
  targetAgentId: AgentId;
  confirmedUpTo: OplogIndex;
  sendingUpTo: OplogIndex;
  lastBatchStart: OplogIndex;
};

export type RpcWaiterRegisteredParameters = {
  timestamp: Datetime;
  invocationId: Uuid;
  waiterAgentId: AgentId;
  waiterEnvironmentId: EnvironmentId;
  waiterFingerprint: Uuid;
};

export type PublicOplogEntry =
  | { tag: 'create'; val: CreateParameters }
  | { tag: 'start'; val: StartParameters }
  | { tag: 'end'; val: EndParameters }
  | { tag: 'cancelled'; val: CancelledParameters }
  | { tag: 'agent-invocation-started'; val: AgentInvocationStartedParameters }
  | { tag: 'agent-invocation-finished'; val: AgentInvocationFinishedParameters }
  | { tag: 'agent-invocation-failed'; val: AgentInvocationFailedParameters }
  | { tag: 'agent-invocation-settled'; val: AgentInvocationSettledParameters }
  | { tag: 'suspend'; val: Timestamp }
  | { tag: 'error'; val: ErrorParameters }
  | { tag: 'recovery-succeeded'; val: Timestamp }
  | { tag: 'interrupted'; val: Timestamp }
  | { tag: 'exited'; val: Timestamp }
  | { tag: 'set-retry-policy'; val: SetRetryPolicyParameters }
  | { tag: 'pending-agent-invocation'; val: PendingAgentInvocationParameters }
  | { tag: 'pending-update'; val: PendingUpdateParameters }
  | { tag: 'successful-update'; val: SuccessfulUpdateParameters }
  | { tag: 'failed-update'; val: FailedUpdateParameters }
  | { tag: 'grow-memory'; val: GrowMemoryParameters }
  | { tag: 'memory-size-reconciled'; val: MemorySizeReconciledParameters }
  | { tag: 'create-resource'; val: CreateResourceParameters }
  | { tag: 'drop-resource'; val: DropResourceParameters }
  | { tag: 'log'; val: LogParameters }
  | { tag: 'restart'; val: Timestamp }
  | { tag: 'resumed'; val: ResumedParameters }
  | { tag: 'activate-plugin'; val: ActivatePluginParameters }
  | { tag: 'deactivate-plugin'; val: DeactivatePluginParameters }
  | { tag: 'revert'; val: RevertParameters }
  | { tag: 'cancel-pending-invocation'; val: CancelPendingInvocationParameters }
  | { tag: 'begin-remote-transaction'; val: BeginRemoteTransactionParameters }
  | { tag: 'pre-commit-remote-transaction'; val: RemoteTransactionParameters }
  | { tag: 'pre-rollback-remote-transaction'; val: RemoteTransactionParameters }
  | { tag: 'committed-remote-transaction'; val: RemoteTransactionParameters }
  | { tag: 'rolled-back-remote-transaction'; val: RemoteTransactionParameters }
  | { tag: 'snapshot'; val: SnapshotParameters }
  | { tag: 'snapshot-confirmed'; val: SnapshotConfirmedParameters }
  | { tag: 'periodic-snapshot-rejections'; val: PeriodicSnapshotRejectionsParameters }
  | { tag: 'span-closed'; val: SpanClosedParameters }
  | { tag: 'filesystem-ordering-point'; val: FilesystemOrderingPointParameters }
  | { tag: 'secret-stand-in-created'; val: SecretStandInCreatedParameters }
  | { tag: 'rpc-waiter-registered'; val: RpcWaiterRegisteredParameters }
  | { tag: 'rpc-waiters-woken'; val: RpcWaitersWokenParameters }
  | { tag: 'webhook-created'; val: WebhookCreatedParameters }
  | { tag: 'promise-created'; val: PromiseCreatedParameters }
  | { tag: 'webhook-closed'; val: WebhookClosedParameters }
  | { tag: 'promise-completed'; val: PromiseCompletedParameters }
  | { tag: 'webhook-gate'; val: WebhookGateParameters }
  | { tag: 'oplog-processor-checkpoint'; val: OplogProcessorCheckpointParameters }
  | { tag: 'simulated-crash'; val: SimulatedCrashParameters }
  | { tag: 'resume-requested'; val: ResumeRequestedParameters }
  | { tag: 'invocation-cancel-requested'; val: InvocationCancelRequestedParameters }
  | { tag: 'invocation-cancel-delivered'; val: InvocationCancelDeliveredParameters }
  | { tag: 'awaited-rpc'; val: AwaitedRpcParameters };

/** A public oplog entry with what executed it: the agent itself, or an entity inside it. */
export type AttributedPublicOplogEntry = {
  attribution: PublicOplogEntryAttribution;
  entry: PublicOplogEntry;
};

// Wrapping helpers

function wrapAgentId(raw: RawAgentId): AgentId {
  return AgentId.fromWit(raw);
}

function wrapPublicOplogEntry(raw: RawPublicOplogEntry): PublicOplogEntry {
  switch (raw.tag) {
    case 'create':
      return {
        tag: 'create',
        val: {
          ...raw.val,
          agentId: wrapAgentId(raw.val.agentId),
          createdBy: AccountId.from(raw.val.createdBy),
          environmentId: EnvironmentId.from(raw.val.environmentId),
          parent: raw.val.parent ? wrapAgentId(raw.val.parent) : undefined,
        },
      };
    case 'oplog-processor-checkpoint':
      return {
        tag: 'oplog-processor-checkpoint',
        val: {
          ...raw.val,
          targetAgentId: wrapAgentId(raw.val.targetAgentId),
        },
      };
    case 'rpc-waiter-registered':
      return {
        tag: 'rpc-waiter-registered',
        val: {
          ...raw.val,
          waiterAgentId: wrapAgentId(raw.val.waiterAgentId),
          waiterEnvironmentId: EnvironmentId.from(raw.val.waiterEnvironmentId),
        },
      };
    default:
      return raw as PublicOplogEntry;
  }
}

function wrapAttributedPublicOplogEntry(
  raw: RawAttributedPublicOplogEntry,
): AttributedPublicOplogEntry {
  return { attribution: raw.attribution, entry: wrapPublicOplogEntry(raw.entry) };
}

// Wrapped classes and functions

export class GetOplog {
  private readonly inner: RawGetOplog;

  constructor(agentId: AgentId, start: OplogIndex) {
    this.inner = new RawGetOplog(AgentId.toWit(agentId), start);
  }

  async getNext(): Promise<AttributedPublicOplogEntry[] | undefined> {
    const raw = await this.inner.getNext();
    return raw ? raw.map(wrapAttributedPublicOplogEntry) : undefined;
  }
}

export class SearchOplog {
  private readonly inner: RawSearchOplog;

  constructor(agentId: AgentId, text: string) {
    this.inner = new RawSearchOplog(AgentId.toWit(agentId), text);
  }

  async getNext(): Promise<[OplogIndex, AttributedPublicOplogEntry][] | undefined> {
    const raw = await this.inner.getNext();
    return raw
      ? raw.map(
          ([idx, entry]) =>
            [idx, wrapAttributedPublicOplogEntry(entry)] as [
              OplogIndex,
              AttributedPublicOplogEntry,
            ],
        )
      : undefined;
  }
}

export async function enrichOplogEntries(
  environmentId: RawEnvironmentId,
  agentId: AgentId,
  entries: [OplogIndex, import('golem:api/oplog@1.5.0').OplogEntry][],
  componentRevision: ComponentRevision,
): Promise<AttributedPublicOplogEntry[]> {
  const raw = await rawEnrichOplogEntries(
    environmentId,
    AgentId.toWit(agentId),
    entries,
    componentRevision,
  );
  return raw.map(wrapAttributedPublicOplogEntry);
}
