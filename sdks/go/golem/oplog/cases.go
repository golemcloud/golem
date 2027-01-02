// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

package oplog

import oplogwit "github.com/golemcloud/golem/sdks/go/golem/internal/wit/golem_api_oplog"

// The cases of an [Entry], for a switch on Entry.Tag(). Each has an accessor of
// the same name on Entry that returns its parameters.
const (
	// The initial agent oplog entry
	Create = oplogwit.PublicOplogEntryCreate
	// Marks the start of a durable host call (or scope such as a batched-write).
	Start = oplogwit.PublicOplogEntryStart
	// Binds an awaited RPC to its exact target before dispatch.
	AwaitedRpc = oplogwit.PublicOplogEntryAwaitedRpc
	// Marks the successful completion of a durable host call (or scope) started by a matching `Start`.
	End = oplogwit.PublicOplogEntryEnd
	// Marks that a durable host call started by a matching `Start` was cancelled
	// (e.g. dropped from a `select!`) before producing a final response.
	Cancelled = oplogwit.PublicOplogEntryCancelled
	// The agent has been invoked
	AgentInvocationStarted = oplogwit.PublicOplogEntryAgentInvocationStarted
	// The export returned a value before its returned streams ended.
	AgentInvocationReturned = oplogwit.PublicOplogEntryAgentInvocationReturned
	// The agent has completed an invocation
	AgentInvocationFinished = oplogwit.PublicOplogEntryAgentInvocationFinished
	// A method failed without failing the agent.
	AgentInvocationFailed = oplogwit.PublicOplogEntryAgentInvocationFailed
	// The background work of an agent invocation ended after its result was recorded
	AgentInvocationSettled = oplogwit.PublicOplogEntryAgentInvocationSettled
	// Agent suspended
	Suspend = oplogwit.PublicOplogEntrySuspend
	// Agent failed
	Error = oplogwit.PublicOplogEntryError
	// A previously failed startup or replay completed successfully.
	RecoverySucceeded = oplogwit.PublicOplogEntryRecoverySucceeded
	// Indicates that the agent has been interrupted at this point.
	// Only used to recompute the agent's (cached) status, has no effect on execution.
	Interrupted = oplogwit.PublicOplogEntryInterrupted
	// Indicates that the agent has been exited using WASI's exit function.
	Exited = oplogwit.PublicOplogEntryExited
	// An invocation request arrived while the agent was busy
	PendingAgentInvocation = oplogwit.PublicOplogEntryPendingAgentInvocation
	// An update request arrived and will be applied as soon the agent restarts
	PendingUpdate = oplogwit.PublicOplogEntryPendingUpdate
	// An update was successfully applied
	SuccessfulUpdate = oplogwit.PublicOplogEntrySuccessfulUpdate
	// An update failed to be applied
	FailedUpdate = oplogwit.PublicOplogEntryFailedUpdate
	// Increased allocated linear memory and GC heap capacity
	GrowMemory = oplogwit.PublicOplogEntryGrowMemory
	// Replaced the reload requirement with the reconstructed allocation
	MemorySizeReconciled = oplogwit.PublicOplogEntryMemorySizeReconciled
	// Created a resource instance
	CreateResource = oplogwit.PublicOplogEntryCreateResource
	// Dropped a resource instance
	DropResource = oplogwit.PublicOplogEntryDropResource
	// The agent emitted a log message
	Log = oplogwit.PublicOplogEntryLog
	// The agent's has been restarted, forgetting all its history
	Restart = oplogwit.PublicOplogEntryRestart
	// An unfinished durable invocation was admitted to resume
	Resumed = oplogwit.PublicOplogEntryResumed
	// Activates a plugin
	ActivatePlugin = oplogwit.PublicOplogEntryActivatePlugin
	// Deactivates a plugin
	DeactivatePlugin = oplogwit.PublicOplogEntryDeactivatePlugin
	// Revert an agent to a previous state
	Revert = oplogwit.PublicOplogEntryRevert
	// Cancel a pending invocation
	CancelPendingInvocation = oplogwit.PublicOplogEntryCancelPendingInvocation
	// Begins a transaction operation
	BeginRemoteTransaction = oplogwit.PublicOplogEntryBeginRemoteTransaction
	// Pre-Commit of the transaction, indicating that the transaction will be committed
	PreCommitRemoteTransaction = oplogwit.PublicOplogEntryPreCommitRemoteTransaction
	// Pre-Rollback of the transaction, indicating that the transaction will be rolled back
	PreRollbackRemoteTransaction = oplogwit.PublicOplogEntryPreRollbackRemoteTransaction
	// Committed transaction operation, indicating that the transaction was committed
	CommittedRemoteTransaction = oplogwit.PublicOplogEntryCommittedRemoteTransaction
	// Rolled back transaction operation, indicating that the transaction was rolled back
	RolledBackRemoteTransaction = oplogwit.PublicOplogEntryRolledBackRemoteTransaction
	// A snapshot of the worker's state
	Snapshot = oplogwit.PublicOplogEntrySnapshot
	// Checkpoint for oplog processor plugin delivery tracking
	OplogProcessorCheckpoint = oplogwit.PublicOplogEntryOplogProcessorCheckpoint
	// A committed secret stand-in, with its token redacted by the host.
	SecretStandInCreated = oplogwit.PublicOplogEntrySecretStandInCreated
	// The owner created a webhook
	WebhookCreated = oplogwit.PublicOplogEntryWebhookCreated
	// The owner created a promise
	PromiseCreated = oplogwit.PublicOplogEntryPromiseCreated
	// The declared result schema of a tool
	ToolResultContract = oplogwit.PublicOplogEntryToolResultContract
	// The owner closed a webhook
	WebhookClosed = oplogwit.PublicOplogEntryWebhookClosed
	// A sender completed a promise of the owner
	PromiseCompleted = oplogwit.PublicOplogEntryPromiseCompleted
	// The owner opened or closed the gate of a webhook
	WebhookGate = oplogwit.PublicOplogEntryWebhookGate
	// The drain of a manual update that was requested without waking the agent started
	UpdateDrainStarted = oplogwit.PublicOplogEntryUpdateDrainStarted
	// Sets or overwrites a named retry policy
	SetRetryPolicy = oplogwit.PublicOplogEntrySetRetryPolicy
	// Removes a named retry policy by name
	RemoveRetryPolicy = oplogwit.PublicOplogEntryRemoveRetryPolicy
	// Durable queue entry for pending permission-card work
	CardEventQueued = oplogwit.PublicOplogEntryCardEventQueued
	// Records successful installation of a permission card into the agent wallet
	CardInstalled = oplogwit.PublicOplogEntryCardInstalled
	// Records failed installation of a permission card into the agent wallet
	CardInstallFailed = oplogwit.PublicOplogEntryCardInstallFailed
	// Records that a permission card used by the agent has been revoked
	CardRevoked = oplogwit.PublicOplogEntryCardRevoked
	// Records that a permission card used by the agent has expired
	CardExpired = oplogwit.PublicOplogEntryCardExpired
	// A durably recorded frame of a host-owned stream (e.g. an outgoing HTTP request body),
	// attached to the durable host call identified by its start entry's index
	HostStreamFrame = oplogwit.PublicOplogEntryHostStreamFrame
	// A consumed attachment read with inline observation metadata.
	ToolAttachmentRead = oplogwit.PublicOplogEntryToolAttachmentRead
	// An effective attachment control transition without a byte payload.
	ToolAttachmentControl = oplogwit.PublicOplogEntryToolAttachmentControl
	// Registers a durable stream before exposing its handle
	StreamRegistered = oplogwit.PublicOplogEntryStreamRegistered
	// Records committed durable stream values or a packed-u8 batch
	StreamItems = oplogwit.PublicOplogEntryStreamItems
	// Records the selected durable stream terminal
	StreamTerminal = oplogwit.PublicOplogEntryStreamTerminal
	// Records durable Stream Session state and consumer-journal facts
	StreamSession = oplogwit.PublicOplogEntryStreamSession
	// The successful completion of the durable host call started by the matching `start`
	// was persisted, but its response was never delivered to the agent (the agent dropped
	// the completion future after the `end` was recorded)
	CompletionDiscarded = oplogwit.PublicOplogEntryCompletionDiscarded
	// The successful completion of the durable host call started by the matching `start`
	// was delivered to the agent at this point in the recorded execution
	CompletionDelivered = oplogwit.PublicOplogEntryCompletionDelivered
	// The store holds the named filesystem snapshot; the snapshot entry with the
	// same name is usable
	SnapshotConfirmed = oplogwit.PublicOplogEntrySnapshotConfirmed
	// The replacement list of rejected periodic snapshot indexes.
	PeriodicSnapshotRejections = oplogwit.PublicOplogEntryPeriodicSnapshotRejections
	// The agent released a host resource and its span closed; the release is not a
	// durable call
	SpanClosed = oplogwit.PublicOplogEntrySpanClosed
	// An ordering point of a filesystem operation took place at this point in the
	// recorded execution
	FilesystemOrderingPoint = oplogwit.PublicOplogEntryFilesystemOrderingPoint
	// An agent waiting on one of this agent's invocations asked to be woken when its
	// result is committed
	RpcWaiterRegistered = oplogwit.PublicOplogEntryRpcWaiterRegistered
	// The waiters of an invocation are no longer registered: they were woken, or a fork
	// dropped them
	RpcWaitersWoken = oplogwit.PublicOplogEntryRpcWaitersWoken
	// An accepted simulated crash and who requested it
	SimulatedCrash = oplogwit.PublicOplogEntrySimulatedCrash
	// An accepted management resume that continues no interrupted invocation, and who
	// requested it
	ResumeRequested = oplogwit.PublicOplogEntryResumeRequested
	// A request to cancel a running invocation was recorded
	InvocationCancelRequested = oplogwit.PublicOplogEntryInvocationCancelRequested
	// The cancel request of an invocation was delivered to the agent at this point
	// in the recorded execution
	InvocationCancelDelivered = oplogwit.PublicOplogEntryInvocationCancelDelivered
)
