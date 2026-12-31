// Copyright 2024-2025 Golem Cloud
//
// Licensed under the Golem Source License v1.0 (the "License");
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

use super::{
    AcceptedToolCall, AgentEntity, Arc, AttachmentController, ByteStreamFailure, EntityBodyOutcome,
    EntityInvocationDescriptor, EntityInvocationDurability, FailedRetainedEntityResources,
    HasActiveAgents, HostResponseEntityInvocation, IncompleteLiveRepairBeforeBody, InterruptKind,
    InvocationExecutionMode, Mutex, OwnedToolEndpoints, RecordedEntityTerminal,
    SerializableEntityBodyExecution, SerializableToolOperationTerminal, SerializableToolRpcError,
    SessionError, ToolBodyStdin, ToolCaller, ToolExecution, ToolInvokeResponse,
    ToolOutputWriterEntry, ToolResultLookup, ToolSidecarBody, ToolSidecarInvocation, WorkerCtx,
    WorkerExecutorError, anyhow, attachment, decode_tool_terminal, encode_tool_terminal,
    invoke_native_tool, oneshot, operation, publish_output_completions,
    resource_exhausted_after_body, resource_exhausted_terminal, streams, terminal_from_response,
};
#[cfg(test)]
use super::{SkippedToolAttachmentEndpoints, ToolStdinEntry};
use crate::durable_host::concurrent::HistoricalReconstruction;
use crate::durable_host::filesystem::{EffectHistory, FilesystemOrder};
use crate::services::agent_filesystem;
use crate::worker::tool_result_cache::ToolResultCacheEntry;
use operation::TerminalResolution;

pub(super) fn recorded_tool_body_is_skipped(
    recorded: &RecordedEntityTerminal,
) -> Result<bool, WorkerExecutorError> {
    terminal_from_response(match recorded {
        RecordedEntityTerminal::Completed(response)
        | RecordedEntityTerminal::Cancelled(response) => response,
    })
    .map(|terminal| terminal.body_execution == SerializableEntityBodyExecution::Skipped)
}

pub(super) fn skipped_attachment_failure(
    terminal: &SerializableToolOperationTerminal,
) -> ByteStreamFailure {
    match &terminal.result {
        golem_common::model::oplog::payload::types::RecordedToolResult::Inline(Err(
            SerializableToolRpcError::ResourceExhausted(_),
        )) => ByteStreamFailure::ResourceExhausted,
        golem_common::model::oplog::payload::types::RecordedToolResult::Inline(Err(
            SerializableToolRpcError::Cancelled,
        )) => ByteStreamFailure::Cancelled,
        golem_common::model::oplog::payload::types::RecordedToolResult::Inline(Err(
            SerializableToolRpcError::RemoteInternalError(details),
        )) if terminal.body_execution == SerializableEntityBodyExecution::Trapped => {
            ByteStreamFailure::Failed(details.clone())
        }
        _ => ByteStreamFailure::Failed("tool body was skipped during replay".to_string()),
    }
}

#[cfg(test)]
impl SkippedToolAttachmentEndpoints {
    pub(super) fn controllers(
        &self,
    ) -> (
        Option<AttachmentController>,
        Option<AttachmentController>,
        Option<AttachmentController>,
    ) {
        (
            self.stdin.as_ref().map(ToolStdinEntry::controller),
            self.stdout.as_ref().map(ToolOutputWriterEntry::controller),
            self.stderr.as_ref().map(ToolOutputWriterEntry::controller),
        )
    }
}

/// Completes the attachment effects of an already recorded operation terminal. A retained
/// skipped-body End is authoritative even when a crash or cut removed its following controls.
pub(super) async fn complete_owner_attachment_terminals<Ctx: WorkerCtx>(
    accessor: &ToolCaller<Ctx>,
    operation: &operation::OwnerToolOperation,
    start: golem_common::model::OplogIndex,
    controllers: [Option<&AttachmentController>; 3],
    failure: ByteStreamFailure,
) -> anyhow::Result<()> {
    use crate::durable_host::concurrent::{LiveCallPermit, prepare_access_terminal_effect};
    use crate::services::oplog::CommitLevel;
    use golem_common::model::oplog::OplogEntry;
    use golem_common::model::oplog::attachment::ToolAttachmentControl;

    for controller in controllers.into_iter().flatten() {
        let worker = accessor.primary.clone();
        let oplog = accessor.settlement.oplog.clone();
        let replay = accessor.settlement.replay.clone();
        let live = accessor.is_live();
        let suppressed = accessor.suppressed;
        let failure_context = accessor.publication_failure.clone();
        let activity = accessor.tracker.activity();
        let permit = LiveCallPermit::new(accessor.counter.clone());
        let Some(identity) = controller.observer().identity().filter(|_| !suppressed) else {
            let _ = controller.host_fail(failure.clone());
            continue;
        };
        if !live && let Some(index) = replay.await_tool_attachment_terminal(identity).await? {
            controller.await_terminal_publication(Some(index)).await?;
            continue;
        }
        let setup_failure = failure_context.clone();
        let commit_worker = worker.clone();
        let failed_controller = controller.clone();
        let failed_operation = operation.clone();
        let setup = (|| {
            let recording = worker.runtime_append_tasks().register().ok_or(
                WorkerExecutorError::Interrupted {
                    kind: InterruptKind::Restart,
                },
            )?;
            prepare_access_terminal_effect(
                &worker.tasks,
                recording,
                async move {
                    commit_worker
                        .commit_oplog_and_update_state(CommitLevel::DurableOnly)
                        .await
                        .map(|_| ())
                        .map_err(WorkerExecutorError::from)
                },
                move |publication: attachment::AttachmentTerminalPublication, index| {
                    let (_activity, _permit) = (activity, permit);
                    publication.publish(index);
                },
                move |error| {
                    failure_context.fail(
                        error,
                        Some(failed_operation),
                        failed_controller,
                        "tool owner attachment terminal",
                    )
                },
            )
        })();
        let (handoff, receipt) = match setup {
            Ok(prepared) => prepared,
            Err(error) => {
                let cleanup = setup_failure.fail(
                    error.clone(),
                    Some(operation.clone()),
                    controller.clone(),
                    "tool owner attachment terminal",
                );
                tokio::spawn(cleanup);
                return Err(error.into());
            }
        };
        let accepted =
            controller.accept_owner_terminal(failure.clone(), |terminal, publication| {
                (
                    publication,
                    oplog.enqueue_add(OplogEntry::ToolAttachmentControl {
                        timestamp: golem_common::model::Timestamp::now_utc(),
                        entity_parent_start_index: Some(start),
                        attachment: identity,
                        transition: ToolAttachmentControl::TerminalSelected(terminal),
                    }),
                )
            });
        if let Some(accepted) = accepted {
            assert!(handoff.send(accepted).is_ok());
            receipt
                .await
                .map_err(|error| anyhow!("owner terminal recorder stopped: {error}"))??;
        } else {
            drop(handoff);
        }
        controller.await_terminal_publication(None).await?;
    }
    Ok(())
}

pub(super) async fn rollback_live_attachment_admission_rejection(
    operation: &operation::OwnerToolOperation,
) -> Result<(), WorkerExecutorError> {
    if operation
        .take_live_attachment_admission_rejection()
        .await
        .is_some_and(|rejection| rejection.ordinary_reserved())
    {
        operation
            .resolve_ordinary(
                Arc::new(resource_exhausted_terminal(
                    SerializableEntityBodyExecution::Executed,
                )),
                TerminalResolution::RolledBack,
            )
            .await?;
    }
    Ok(())
}

pub(super) fn publish_no_body_terminals(
    stdin: Option<&AttachmentController>,
    stdout: Option<&AttachmentController>,
    stderr: Option<&AttachmentController>,
) {
    for controller in stdin.into_iter().chain(stdout).chain(stderr) {
        controller.publish_no_body_terminal();
    }
}

pub(super) fn settle_resource_exhausted_admission(
    operation: &operation::OwnerToolOperation,
) -> anyhow::Result<()> {
    if !operation.settle_without_body() {
        return Err(anyhow!(
            "tool invocation was fenced before resource-exhausted no-body admission"
        ));
    }
    Ok(())
}

pub(super) async fn complete_resource_exhausted_without_body<Ctx>(
    accessor: &ToolCaller<Ctx>,
    durability: EntityInvocationDurability,
    operation: operation::OwnerToolOperation,
    stdin: Option<&AttachmentController>,
    stdout: Option<&AttachmentController>,
    stderr: Option<&AttachmentController>,
) -> anyhow::Result<ToolInvokeResponse>
where
    Ctx: WorkerCtx,
{
    let admission_rejection_preselected = operation
        .take_live_attachment_admission_rejection()
        .await
        .is_some_and(|rejection| rejection.ordinary_reserved());
    if !admission_rejection_preselected && !operation.begin_ordinary() {
        return Err(anyhow!(
            "tool invocation was fenced before no-body completion"
        ));
    }
    complete_reserved_without_body(
        accessor,
        durability,
        operation,
        resource_exhausted_terminal(SerializableEntityBodyExecution::Skipped),
        stdin,
        stdout,
        stderr,
    )
    .await
}

/// Records `terminal` as the result of an operation whose body does not start. The operation has
/// reserved its ordinary terminal.
async fn complete_reserved_without_body<Ctx>(
    accessor: &ToolCaller<Ctx>,
    durability: EntityInvocationDurability,
    operation: operation::OwnerToolOperation,
    terminal: SerializableToolOperationTerminal,
    stdin: Option<&AttachmentController>,
    stdout: Option<&AttachmentController>,
    stderr: Option<&AttachmentController>,
) -> anyhow::Result<ToolInvokeResponse>
where
    Ctx: WorkerCtx,
{
    let start = durability.scope().invocation_id().start_index();
    let _reconstruction = durability.historical_reconstruction_hold();
    let fallback_terminal = Arc::new(terminal.clone());
    let response = match encode_tool_terminal(terminal, "failed to encode a tool terminal").await {
        Ok(response) => response,
        Err(error) => {
            operation
                .resolve_ordinary(fallback_terminal, TerminalResolution::RolledBack)
                .await?;
            let _ = operation.select_infrastructure(error.clone()).await;
            return Err(error.into());
        }
    };
    let terminal = match terminal_from_response(&response) {
        Ok(terminal) => terminal,
        Err(error) => {
            operation
                .resolve_ordinary(fallback_terminal, TerminalResolution::RolledBack)
                .await?;
            let _ = operation.select_infrastructure(error.clone()).await;
            return Err(error.into());
        }
    };
    let outcome = durability
        .complete_without_body_owned(&accessor.settlement, response)
        .await;
    match outcome {
        Ok(crate::durable_host::entity::EntityInvocationDurabilityOutcome::Completed(
            response,
            _,
        )) => {
            operation
                .resolve_ordinary(terminal, TerminalResolution::Committed)
                .await?;
            let terminal = terminal_from_response(&response)?;
            let failure = skipped_attachment_failure(&terminal);
            complete_owner_attachment_terminals(
                accessor,
                &operation,
                start,
                [stdin, stdout, stderr],
                failure.clone(),
            )
            .await?;
            for controller in stdin.into_iter().chain(stdout).chain(stderr) {
                if matches!(failure, ByteStreamFailure::ResourceExhausted) {
                    controller.complete_rejected_live_memory_accounting();
                }
            }
            publish_no_body_terminals(stdin, stdout, stderr);
            let response = decode_tool_terminal(*response)?;
            operation.settle().await?;
            Ok(response)
        }
        Ok(crate::durable_host::entity::EntityInvocationDurabilityOutcome::Cancelled(
            response,
            _,
        )) => {
            operation
                .resolve_ordinary(terminal, TerminalResolution::RolledBack)
                .await?;
            let _ = operation.begin_cancel();
            operation
                .resolve_cancel(TerminalResolution::Committed)
                .await?;
            let terminal = terminal_from_response(&response)?;
            let failure = skipped_attachment_failure(&terminal);
            complete_owner_attachment_terminals(
                accessor,
                &operation,
                start,
                [stdin, stdout, stderr],
                failure,
            )
            .await?;
            publish_no_body_terminals(stdin, stdout, stderr);
            let response = decode_tool_terminal(*response)?;
            operation.settle().await?;
            Ok(response)
        }
        Err(error) => {
            operation
                .resolve_ordinary(terminal, TerminalResolution::RolledBack)
                .await?;
            let _ = operation.select_infrastructure(error.clone()).await;
            Err(error.into())
        }
    }
}

pub(super) async fn execute_recorded_skipped_tool_call<Ctx>(
    accessor: &ToolCaller<Ctx>,
    durability: EntityInvocationDurability,
    operation: operation::OwnerToolOperation,
    endpoints: OwnedToolEndpoints,
    recorded: RecordedEntityTerminal,
) -> anyhow::Result<ToolInvokeResponse>
where
    Ctx: WorkerCtx,
{
    let start = durability.scope().invocation_id().start_index();
    let _reconstruction = durability.historical_reconstruction_hold();
    let response = match &recorded {
        RecordedEntityTerminal::Completed(response)
        | RecordedEntityTerminal::Cancelled(response) => response,
    };
    let terminal = terminal_from_response(response)?;
    if terminal.body_execution != SerializableEntityBodyExecution::Skipped {
        return Err(anyhow!(
            "recorded no-body tool replay selected an executed terminal"
        ));
    }
    let failure = skipped_attachment_failure(&terminal);
    let controllers = (
        endpoints.stdin.as_ref().and_then(ToolBodyStdin::controller),
        endpoints
            .stdout
            .as_ref()
            .map(ToolOutputWriterEntry::controller),
        endpoints
            .stderr
            .as_ref()
            .map(ToolOutputWriterEntry::controller),
    );
    if !operation.settle_without_body() {
        return Err(anyhow!(
            "tool invocation was fenced before recorded no-body replay"
        ));
    }
    let outcome = match recorded {
        RecordedEntityTerminal::Completed(response) => {
            if !operation.begin_ordinary() {
                return Err(anyhow!(
                    "tool invocation lost ordinary no-body replay arbitration"
                ));
            }
            let outcome = durability
                .complete_without_body_owned(&accessor.settlement, response)
                .await;
            match &outcome {
                Ok(crate::durable_host::entity::EntityInvocationDurabilityOutcome::Completed(
                    _,
                    _,
                )) => {
                    operation
                        .resolve_ordinary(terminal, TerminalResolution::Committed)
                        .await?;
                }
                _ => {
                    operation
                        .resolve_ordinary(terminal, TerminalResolution::RolledBack)
                        .await?
                }
            }
            outcome
        }
        RecordedEntityTerminal::Cancelled(_) => {
            if !operation.begin_cancel() {
                return Err(anyhow!(
                    "tool invocation lost cancelled no-body replay arbitration"
                ));
            }
            let outcome = durability
                .cancel_without_body_owned(&accessor.settlement)
                .await;
            operation
                .resolve_cancel(
                    if matches!(
                    &outcome,
                    Ok(
                        crate::durable_host::entity::EntityInvocationDurabilityOutcome::Cancelled(
                            _,
                            _
                        )
                    )
                ) {
                        TerminalResolution::Committed
                    } else {
                        TerminalResolution::RolledBack
                    },
                )
                .await?;
            outcome
        }
    }?;
    complete_owner_attachment_terminals(
        accessor,
        &operation,
        start,
        [
            controllers.0.as_ref(),
            controllers.1.as_ref(),
            controllers.2.as_ref(),
        ],
        failure,
    )
    .await?;
    publish_no_body_terminals(
        controllers.0.as_ref(),
        controllers.1.as_ref(),
        controllers.2.as_ref(),
    );
    drop(endpoints);
    let response = match outcome {
        crate::durable_host::entity::EntityInvocationDurabilityOutcome::Completed(response, _)
        | crate::durable_host::entity::EntityInvocationDurabilityOutcome::Cancelled(response, _) => {
            decode_tool_terminal(*response)?
        }
    };
    operation.settle().await?;
    Ok(response)
}

/// Settles a tool call whose body has not started with the reused result of an earlier call.
async fn complete_with_reused_result<Ctx>(
    accessor: &ToolCaller<Ctx>,
    durability: EntityInvocationDurability,
    operation: operation::OwnerToolOperation,
    entry: &ToolResultCacheEntry,
) -> anyhow::Result<ToolInvokeResponse>
where
    Ctx: WorkerCtx,
{
    if !operation.begin_ordinary() {
        return cancel_tool_before_body(accessor, durability, operation, None, None, None).await;
    }
    let caching = operation.context().caching.clone();
    let terminal = SerializableToolOperationTerminal {
        body_execution: SerializableEntityBodyExecution::Skipped,
        admission_refusal: None,
        result: Ok(entry.result.clone()).into(),
    };
    if !operation.settle_without_body() {
        operation
            .resolve_ordinary(Arc::new(terminal), TerminalResolution::RolledBack)
            .await?;
        return Err(anyhow!(
            "tool invocation was fenced before its result was reused"
        ));
    }
    let response =
        complete_reserved_without_body(accessor, durability, operation, terminal, None, None, None)
            .await?;
    if response.is_ok() {
        caching.report_reusable(entry.expires_at);
    }
    Ok(response)
}

/// Settles a tool operation whose body has not started as cancelled.
pub(super) async fn cancel_tool_before_body<Ctx>(
    accessor: &ToolCaller<Ctx>,
    durability: EntityInvocationDurability,
    operation: operation::OwnerToolOperation,
    stdin: Option<&AttachmentController>,
    stdout: Option<&AttachmentController>,
    stderr: Option<&AttachmentController>,
) -> anyhow::Result<ToolInvokeResponse>
where
    Ctx: WorkerCtx,
{
    let start = durability.scope().invocation_id().start_index();
    let _reconstruction = durability.historical_reconstruction_hold();
    if !operation.settle_without_body() {
        return Err(anyhow!(
            "tool invocation was fenced before pre-dispatch cancellation"
        ));
    }
    if !operation.begin_cancel() {
        return Err(anyhow!(
            "tool invocation lost cancellation terminal arbitration"
        ));
    }
    let outcome = durability
        .cancel_without_body_owned(&accessor.settlement)
        .await;
    operation
        .resolve_cancel(
            if matches!(
                &outcome,
                Ok(crate::durable_host::entity::EntityInvocationDurabilityOutcome::Cancelled(_, _))
            ) {
                TerminalResolution::Committed
            } else {
                TerminalResolution::RolledBack
            },
        )
        .await?;
    let outcome = outcome?;
    complete_owner_attachment_terminals(
        accessor,
        &operation,
        start,
        [stdin, stdout, stderr],
        ByteStreamFailure::Cancelled,
    )
    .await?;
    publish_no_body_terminals(stdin, stdout, stderr);
    let response = match outcome {
        crate::durable_host::entity::EntityInvocationDurabilityOutcome::Completed(response, _)
        | crate::durable_host::entity::EntityInvocationDurabilityOutcome::Cancelled(response, _) => {
            decode_tool_terminal(*response)?
        }
    };
    operation.settle().await?;
    Ok(response)
}

pub(super) async fn execute_accepted_tool_call<Ctx>(
    accessor: &ToolCaller<Ctx>,
    accepted: AcceptedToolCall,
    endpoints: OwnedToolEndpoints,
    input_recordings: Vec<tokio_util::task::task_tracker::TaskTrackerToken>,
    execution: Option<&ToolExecution>,
    mut completed_supervisor_started: Option<oneshot::Sender<()>>,
) -> anyhow::Result<ToolInvokeResponse>
where
    Ctx: WorkerCtx,
{
    let replaying_completed = accepted.durability.scope().mode()
        == golem_common::model::entity::InvocationExecutionMode::ReplayingCompleted;
    let replaying_reconstruction = matches!(
        accepted.durability.scope().mode(),
        golem_common::model::entity::InvocationExecutionMode::ReplayingCompleted
            | golem_common::model::entity::InvocationExecutionMode::ReplayingIncomplete
    );
    let mut reconstruction_hold = replaying_completed
        .then(|| accepted.durability.historical_reconstruction_hold())
        .flatten();
    let reconstruction_supervisor = replaying_reconstruction.then(oneshot::channel);
    let (inner_supervisor_started, mut inner_supervisor_ready) = match reconstruction_supervisor {
        Some((started, ready)) => (Some(started), Some(ready)),
        None => (None, None),
    };
    let cleanup_operation = accepted.operation.clone();
    let cleanup_start = accepted.durability.scope().invocation_id().start_index();
    let primary = accessor.primary.clone();
    let active_agents = primary.active_agents();
    let owner_id = primary.owned_agent_id().clone();
    let owner_execution = accessor.execution.clone();
    let owner_operations = owner_execution.tool_operations();
    let failed_resources = Arc::new(Mutex::new(None));
    let discard_hold = Arc::new(Mutex::new(None));
    let execution_future = Box::pin(execute_accepted_tool_call_inner(
        accessor,
        accepted,
        endpoints,
        input_recordings,
        execution,
        failed_resources.clone(),
        discard_hold.clone(),
        inner_supervisor_started,
    ));
    let execution_future = async {
        if execution.is_some_and(|execution| !execution.cancellable) {
            crate::durable_host::without_entity_cancellation(execution_future).await
        } else {
            execution_future.await
        }
    };
    tokio::pin!(execution_future);
    let mut result = if let Some(ready) = inner_supervisor_ready.as_mut() {
        tokio::select! {
            biased;
            started = ready => {
                if started.is_ok() {
                    if let Some(started) = completed_supervisor_started.take() {
                        let _ = started.send(());
                    }
                    drop(reconstruction_hold.take());
                }
                execution_future.await
            }
            result = &mut execution_future => result,
        }
    } else {
        execution_future.await
    };
    if let Err(error) = &mut result {
        let settlement_hook =
            Ctx::worker_deletion_hook(&crate::services::HasExtraDeps::extra_deps(primary.as_ref()));
        if let Err(rollback_error) =
            rollback_live_attachment_admission_rejection(&cleanup_operation).await
        {
            *error = rollback_error.into();
        }
        let mut failed_resources = failed_resources.lock().unwrap().take();
        if let Some(failed_resources) = failed_resources.as_mut() {
            if !failed_resources.parent_end_attempted {
                if let Err(preparation_error) =
                    failed_resources.resources.prepare_parent_end().await
                    && owner_operations.selected_owner_failure().is_none()
                {
                    *error = preparation_error.into();
                }
                failed_resources.parent_end_attempted = true;
            }
            if let Err(disposal_error) =
                failed_resources.resources.release_for_owner_failure().await
                && owner_operations.selected_owner_failure().is_none()
            {
                *error = disposal_error.into();
            }
        }
        if matches!(
            cleanup_operation.winner_if_active(),
            Some(operation::ToolOperationWinner::SelectingCancelled)
        ) && let Err(rollback_error) = cleanup_operation
            .resolve_cancel(TerminalResolution::RolledBack)
            .await
        {
            *error = rollback_error.into();
        }
        let active_agent = active_agents
            .try_get_active_agent(&owner_id)
            .await
            .filter(|active_agent| Arc::ptr_eq(&active_agent.execution(), &owner_execution));
        let requested_winner = match &active_agent {
            Some(_) => {
                let infrastructure = error
                    .downcast_ref::<WorkerExecutorError>()
                    .cloned()
                    .unwrap_or_else(|| WorkerExecutorError::runtime(error.to_string()));
                operation::OwnerFailureWinner::Infrastructure(infrastructure)
            }
            None => operation::OwnerFailureWinner::Lifecycle(InterruptKind::Interrupt(
                golem_common::model::Timestamp::now_utc(),
            )),
        };
        tracing::debug!(
            owner_id = %owner_id,
            owner_generation_active = active_agent.is_some(),
            requested_failure_kind = requested_winner.kind_label(),
            "Classifying accepted tool operation failure"
        );
        cleanup_operation.select_failure(requested_winner).await;
        let winner = owner_operations.selected_owner_failure().ok_or_else(|| {
            WorkerExecutorError::runtime(
                "failed accepted tool operation did not select an owner winner",
            )
        })?;
        let preserve_exact_trap = matches!(&winner, operation::OwnerFailureWinner::Trap(_));
        let owner_failure_cleanup = cleanup_operation.claim_owner_failure_cleanup();
        if let Some(owner_failure_cleanup) = owner_failure_cleanup {
            let winner = owner_failure_cleanup.winner().clone();
            let interrupt_signal = primary.current_execution_interrupt_signal();
            let operations = owner_operations.clone();
            let cleanup = owner_failure_cleanup.start(
                async move {
                    if let Some(active_agent) = active_agent {
                        active_agent.fence_entity_bodies(winner).await;
                    } else {
                        operations.close_failed_attachments();
                        operations.remove_owner_failure_operations();
                    }
                    let settlement = match failed_resources {
                        Some(resources) => resources.resources.settle_after_parent_end().await,
                        None => Ok(()),
                    };
                    if let Some(hook) = settlement_hook {
                        hook.before_failed_tool_settlement(&owner_id, cleanup_start)
                            .await;
                    }
                    cleanup_operation.settle().await?;
                    settlement
                },
                move || {
                    if let Some(signal) = interrupt_signal {
                        let _ = signal.send(InterruptKind::Interrupt(
                            golem_common::model::Timestamp::now_utc(),
                        ));
                    }
                },
            );
            if let Err(cleanup_error) = cleanup.await {
                *error = cleanup_error.into();
            }
        } else {
            if let Some(failed_resources) = failed_resources
                && let Err(settlement_error) =
                    failed_resources.resources.settle_after_parent_end().await
                && !preserve_exact_trap
            {
                *error = settlement_error.into();
            }
            if let Some(hook) = settlement_hook {
                hook.before_failed_tool_settlement(&owner_id, cleanup_start)
                    .await;
            }
            if let Err(settlement_error) = cleanup_operation.settle().await {
                *error = settlement_error.into();
            }
        }
    }
    drop(reconstruction_hold);
    drop(discard_hold);
    result
}

/// The ordering point of the removal of a tool's private directories, anchored at the entity
/// `Start`.
const DISCARD_POINT: u64 = 0;

/// Removes the private directories of the tool body `invocation`, after its terminal is recorded
/// and before the caller has the result.
///
/// The removal frees space that the effects of other bodies then use, so it takes a place in the
/// order of the file effects. Without a file effect of the body there is nothing to remove, and
/// the removal takes no place. `effects_can_follow` tells that a replay of the body can run file
/// effects that this run did not reach; the removal then takes its place in any case.
///
/// A failed removal does not change the terminal. It invalidates the filesystem before the next
/// effect in the order, and the agent recovers on a new one.
async fn discard_private_directories<Ctx: WorkerCtx>(
    accessor: &ToolCaller<Ctx>,
    invocation: &golem_common::model::entity::EntityInvocationId,
    body: SerializableEntityBodyExecution,
    effects_can_follow: bool,
    history: EffectHistory,
) -> Result<(), WorkerExecutorError> {
    let replay = &accessor.settlement.replay;
    let start = invocation.start_index();
    let filesystem = accessor
        .primary
        .owner_runtime_resources()
        .filesystem_generation_handle()?;
    let view = filesystem.take_tool_view(invocation);
    let ran_effect = view.as_ref().is_some_and(|view| view.ran_effect());
    let handle = filesystem.clone();
    let removal = async move {
        let Some(view) = view.filter(|view| view.ran_effect()) else {
            return;
        };
        if let Err(error) = handle
            .call_when_ready(|handle| {
                agent_filesystem::remove_private_directories(handle, view.clone())
            })
            .await
        {
            tracing::warn!(%start, %error, "Failed to remove the private directories of a tool");
        }
    };
    if body == SerializableEntityBodyExecution::Skipped {
        // Replay runs no body for this terminal, so it has nothing to remove at a recorded place.
        removal.await;
        return Ok(());
    }
    let recorded = matches!(history, EffectHistory::Recorded)
        && replay.has_filesystem_ordering_point(start, DISCARD_POINT);
    if !(ran_effect || effects_can_follow || recorded) {
        return Ok(());
    }
    let order = FilesystemOrder::outside_stores(
        accessor.settlement.oplog.clone(),
        replay.clone(),
        filesystem,
    );
    replay
        .unless_owner_ended(order.run(start, DISCARD_POINT, history, removal))
        .await
}

pub(super) async fn execute_accepted_tool_call_inner<Ctx>(
    accessor: &ToolCaller<Ctx>,
    accepted: AcceptedToolCall,
    endpoints: OwnedToolEndpoints,
    input_recordings: Vec<tokio_util::task::task_tracker::TaskTrackerToken>,
    execution: Option<&ToolExecution>,
    failed_resources: Arc<Mutex<Option<FailedRetainedEntityResources>>>,
    discard_hold: Arc<Mutex<Option<HistoricalReconstruction>>>,
    mut completed_supervisor_started: Option<oneshot::Sender<()>>,
) -> anyhow::Result<ToolInvokeResponse>
where
    Ctx: WorkerCtx,
{
    let AcceptedToolCall {
        mut durability,
        operation,
        stdin: _,
        mut graph_registration,
    } = accepted;
    let invocation_id = durability.scope().invocation_id().clone();
    let start = invocation_id.start_index();
    let call_mode = durability.call_mode();
    if let Some(recorded) = durability
        .recorded_terminal_owned(&accessor.settlement)
        .await?
    {
        if recorded_tool_body_is_skipped(&recorded)? {
            // Keep the reconstruction fence until the owner has failed, so that a failed replay
            // cannot publish live.
            let _reconstruction = durability.historical_reconstruction_hold();
            // No body starts. The caller must go on, because the recorded `End` can come after
            // later calls of that caller.
            if let Some(started) = completed_supervisor_started.take() {
                let _ = started.send(());
            }
            let failed_operation = operation.clone();
            let result = execute_recorded_skipped_tool_call(
                accessor, durability, operation, endpoints, recorded,
            )
            .await;
            if let Err(error) = &result {
                let error = error
                    .downcast_ref::<WorkerExecutorError>()
                    .cloned()
                    .unwrap_or_else(|| WorkerExecutorError::runtime(error.to_string()));
                let _ = failed_operation.select_infrastructure(error).await;
            }
            return result;
        }
        if let RecordedEntityTerminal::Completed(response) = &recorded
            && let Some(refusal) = terminal_from_response(response)?.admission_refusal.clone()
        {
            let replay = &accessor.settlement.replay;
            let (terminal_index, _) = replay
                .visible_terminal_record(start)
                .await?
                .ok_or_else(|| anyhow!("recorded tool terminal has no visible End"))?;
            operation.install_recorded_admission_refusal(refusal, terminal_index);
        }
    }
    // Accepted live input must record independently of the child's body:
    // the parent may finish while the body still waits for parent preparation.
    let staged_input = if input_recordings.is_empty() {
        None
    } else {
        let session = streams::session(&accessor.primary, durability.scope()).await?;
        let context = operation.context();
        let input = streams::materialize_input(&session, accessor.revision, &context.input).await?;
        Some((session, input))
    };
    drop(input_recordings);
    let replaying_incomplete = durability.scope().mode()
        == golem_common::model::entity::InvocationExecutionMode::ReplayingIncomplete;
    let pre_body_live_admission_cancelled = match durability
        .enter_incomplete_live_repair_before_body_owned(&accessor.settlement, || {
            if let Some(started) = completed_supervisor_started.take() {
                let _ = started.send(());
            }
        })
        .await?
    {
        IncompleteLiveRepairBeforeBody::Ready(ready) => {
            durability = ready;
            false
        }
        IncompleteLiveRepairBeforeBody::Cancelled(cancelled) => {
            durability = cancelled;
            true
        }
    };
    let execution_mode = durability.scope().mode();
    let OwnedToolEndpoints {
        stdin,
        stdout,
        stderr,
    } = endpoints;
    let active_agents = accessor.primary.active_agents();
    let owner_id = accessor.primary.owned_agent_id().clone();
    let owner_component_metadata = accessor.metadata.clone();
    let owner_execution = accessor.execution.clone();
    let stdin_controller = stdin.as_ref().and_then(ToolBodyStdin::controller);
    let stdout_controller = stdout.as_ref().map(ToolOutputWriterEntry::controller);
    let stderr_controller = stderr.as_ref().map(ToolOutputWriterEntry::controller);
    let stdout_completion_only = stdout
        .as_ref()
        .is_some_and(ToolOutputWriterEntry::completion_only);
    let stderr_completion_only = stderr
        .as_ref()
        .is_some_and(ToolOutputWriterEntry::completion_only);

    if pre_body_live_admission_cancelled || execution.is_some_and(ToolExecution::is_cancelled) {
        return Box::pin(cancel_tool_before_body(
            accessor,
            durability,
            operation,
            stdin_controller.as_ref(),
            stdout_controller.as_ref(),
            stderr_controller.as_ref(),
        ))
        .await;
    }

    if execution_mode == InvocationExecutionMode::Live {
        match operation.activate_live_attachment_memory_accounting().await {
            operation::ToolLiveAdmissionOutcome::Admitted => {}
            operation::ToolLiveAdmissionOutcome::ResourceExhausted => {
                settle_resource_exhausted_admission(&operation)?;
                return complete_resource_exhausted_without_body(
                    accessor,
                    durability,
                    operation,
                    stdin_controller.as_ref(),
                    stdout_controller.as_ref(),
                    stderr_controller.as_ref(),
                )
                .await;
            }
            operation::ToolLiveAdmissionOutcome::Cancelled => {
                return Box::pin(cancel_tool_before_body(
                    accessor,
                    durability,
                    operation,
                    stdin_controller.as_ref(),
                    stdout_controller.as_ref(),
                    stderr_controller.as_ref(),
                ))
                .await;
            }
            operation::ToolLiveAdmissionOutcome::Fenced => {
                return Err(anyhow!(
                    "tool invocation was fenced during live-memory admission"
                ));
            }
        }
    }

    let caching = operation.context().caching.clone();
    let missing_result = match caching.look_up(&accessor.primary, &accessor.wallet).await {
        ToolResultLookup::Reused(entry) => {
            return Box::pin(complete_with_reused_result(
                accessor, durability, operation, &entry,
            ))
            .await;
        }
        ToolResultLookup::Missing(freshness) => Some(freshness),
        ToolResultLookup::NotCached => None,
    };

    if let Some(stdin) = &stdin_controller {
        stdin.configure_live();
    }
    if let Some(stdout) = &stdout_controller {
        if stdout_completion_only {
            stdout.configure_completion();
        } else {
            stdout.configure_live();
        }
    }
    if let Some(stderr) = &stderr_controller {
        if stderr_completion_only {
            stderr.configure_completion();
        } else {
            stderr.configure_live();
        }
    }
    if !operation.start_body() {
        return Err(anyhow!("tool invocation was fenced before dispatch"));
    }

    let active_agent = active_agents
        .try_get_active_agent(&owner_id)
        .await
        .filter(|active_agent| Arc::ptr_eq(&active_agent.execution(), &owner_execution))
        .ok_or_else(|| anyhow!("active owner disappeared before tool sidecar dispatch"))?;
    let context = operation.context();
    let position = durability.resolved_position().clone();
    let leaf_position = (position.plan().len() - 1) as u32;
    let AgentEntity::Tool(tool_name) = position
        .plan()
        .layer(leaf_position)
        .map_err(anyhow::Error::msg)?
        .activation()
        .entity()
    else {
        return Err(anyhow!("tool invocation plan has no terminal tool"));
    };
    let EntityInvocationDescriptor::Tool(descriptor) = &context.descriptor;
    let scope = durability.scope().clone();
    let caller_revision = accessor.revision;
    let has_input_streams =
        crate::durable_host::schema_value_stream::contains_stream(context.input.value());
    let (result_streams, input) = match staged_input {
        Some(staged) => staged,
        None => {
            let session = streams::session(&active_agent.primary(), &scope).await?;
            let input =
                streams::materialize_input(&session, caller_revision, &context.input).await?;
            (session, input)
        }
    };
    let sidecar = ToolSidecarInvocation {
        tool_name,
        position,
        command_path: descriptor.command_path.clone(),
        input,
        stdin,
        stdout,
        stderr,
        caller: context.caller.clone(),
        output_contract: descriptor.output_contract.clone(),
        result_streams: result_streams.clone(),
    };
    let operation_for_body = operation.clone();
    let terminal = Arc::new(std::sync::Mutex::new(None));
    let terminal_for_finalize = terminal.clone();
    let operation_for_finalize = operation.clone();
    let terminal_for_completed_failure = terminal.clone();
    let operation_for_completed_failure = operation.clone();
    let cancellation = execution
        .filter(|execution| execution.cancellable)
        .map(|execution| execution.cancel.clone());
    let scope_interest = durability.scope_interest();
    let replay_for_finalize = accessor.settlement.replay.clone();
    let finalize = move |result: Result<
        EntityBodyOutcome<HostResponseEntityInvocation>,
        WorkerExecutorError,
    >| {
        let operation = operation_for_finalize;
        async move {
            let _scope_interest = scope_interest;
            let result = match result {
                Ok(EntityBodyOutcome::Completed(response)) => Ok(response),
                Ok(EntityBodyOutcome::Cancelled) => return Ok(EntityBodyOutcome::Cancelled),
                Err(error) => Err(error),
            };
            let result = if result.is_ok() {
                match replay_for_finalize
                    .disposal_admission_refusal(&operation)
                    .await
                {
                    Ok(Some(refusal)) => Err(operation.reproduce_admission_refusal(refusal).await),
                    Ok(None) => result,
                    Err(error) => Err(error),
                }
            } else {
                result
            };
            let (result, admission_rejection_preselected) = match result {
                Err(error)
                    if crate::durable_host::is_tool_attachment_live_admission_rejection(&error) =>
                {
                    let rejection = operation
                        .take_live_attachment_admission_rejection()
                        .await
                        .ok_or_else(|| {
                            WorkerExecutorError::runtime(
                                "tool attachment admission rejection lost its operation marker",
                            )
                        })?;
                    (
                        resource_exhausted_after_body().await,
                        rejection.ordinary_reserved(),
                    )
                }
                Err(error) => {
                    rollback_live_attachment_admission_rejection(&operation).await?;
                    (Err(error), false)
                }
                result => (result, false),
            };
            let result = match (result, operation.observed_admission_refusal()) {
                (Ok(response), Some(refusal)) => match terminal_from_response(&response) {
                    Ok(selected) => {
                        let mut selected = (*selected).clone();
                        selected.admission_refusal = Some(refusal);
                        encode_tool_terminal(
                            selected,
                            "failed to encode observed admission refusal",
                        )
                        .await
                    }
                    Err(error) => Err(error),
                },
                (result, _) => result,
            };
            if result.is_err() && admission_rejection_preselected {
                operation
                    .resolve_ordinary(
                        Arc::new(resource_exhausted_terminal(
                            SerializableEntityBodyExecution::Executed,
                        )),
                        TerminalResolution::RolledBack,
                    )
                    .await?;
            }
            match &result {
                Ok(response) => {
                    let selected = match terminal_from_response(response) {
                        Ok(selected) => selected,
                        Err(error) => {
                            if admission_rejection_preselected {
                                operation
                                    .resolve_ordinary(
                                        Arc::new(resource_exhausted_terminal(
                                            SerializableEntityBodyExecution::Executed,
                                        )),
                                        TerminalResolution::RolledBack,
                                    )
                                    .await?;
                            }
                            return Err(error);
                        }
                    };
                    if !admission_rejection_preselected && !operation.begin_ordinary() {
                        if operation.cancellation_selected_if_active() {
                            return Ok(EntityBodyOutcome::Cancelled);
                        }
                        return Err(WorkerExecutorError::runtime(
                            "tool operation terminal lost owner arbitration",
                        ));
                    }
                    *terminal_for_finalize.lock().unwrap() = Some(selected);
                }
                Err(error) => {
                    let _ = operation.select_infrastructure(error.clone()).await;
                }
            }
            result.map(EntityBodyOutcome::Completed)
        }
    };
    let Some(graph_registration) = graph_registration.take() else {
        return Err(anyhow!("tool body has no place in the owner's call graph"));
    };
    let body = match scope.activation().source() {
        golem_common::model::entity::EntityActivationSource::Component { .. } => active_agent
            .start_registered_entity_invocation(
                scope,
                owner_component_metadata,
                call_mode,
                graph_registration,
                ToolSidecarBody {
                    invocation: sidecar,
                    operation: operation_for_body,
                    cancellation,
                },
                finalize,
            ),
        golem_common::model::entity::EntityActivationSource::Host { .. } => {
            let worker = active_agent.primary();
            active_agent.start_registered_native_entity_invocation(
                scope,
                call_mode,
                graph_registration,
                move |scope, registration, runner_abort| {
                    Box::pin(invoke_native_tool(
                        worker,
                        owner_component_metadata,
                        scope,
                        registration,
                        sidecar,
                        operation_for_body,
                        cancellation,
                        runner_abort,
                    ))
                },
                finalize,
            )
        }
    };
    let body = match body {
        Ok(body) => body,
        Err(error) => {
            rollback_live_attachment_admission_rejection(&operation).await?;
            let _ = operation.select_infrastructure(error.clone()).await;
            return Err(error.into());
        }
    };
    if replaying_incomplete && let Some(started) = completed_supervisor_started.take() {
        let _ = started.send(());
    }
    let replaying_completed = execution_mode == InvocationExecutionMode::ReplayingCompleted;
    let discard_history = if accessor.suppressed {
        EffectHistory::Unpersisted
    } else if replaying_completed {
        EffectHistory::Recorded
    } else {
        EffectHistory::Live
    };
    // The recorded ordering point of the discard follows the terminal that ends the
    // reconstruction. The hold keeps the point consumable until the discard ends. Without a
    // recorded point the discard waits for the replay tail, which a hold would never let end.
    // After an error the caller of this function drops the hold, once the owner failure is
    // selected, so that no reader reports the unconsumed point as a divergence first.
    if replaying_completed
        && accessor
            .settlement
            .replay
            .has_filesystem_ordering_point(start, DISCARD_POINT)
    {
        *discard_hold.lock().unwrap() = durability.historical_reconstruction_hold();
    }
    let outcome = durability
        .drive_owned(
            &accessor.settlement,
            body,
            execution
                .filter(|execution| execution.cancellable)
                .map(|execution| execution.cancel.clone()),
            move || {
                if let Some(started) = completed_supervisor_started {
                    let _ = started.send(());
                }
            },
            {
                let operation = operation.clone();
                move || {
                    operation.begin_cancel();
                }
            },
            move |error| async move {
                let terminal = terminal_for_completed_failure.lock().unwrap().take();
                let rollback = if let Some(terminal) = terminal {
                    operation_for_completed_failure
                        .resolve_ordinary(terminal, TerminalResolution::RolledBack)
                        .await
                } else {
                    rollback_live_attachment_admission_rejection(&operation_for_completed_failure)
                        .await
                };
                let error = rollback.err().unwrap_or(error);
                let _ = operation_for_completed_failure
                    .select_infrastructure(error)
                    .await;
            },
        )
        .await;
    match outcome {
        Ok(crate::durable_host::entity::EntityInvocationDurabilityOutcome::Completed(
            response,
            resources,
        )) => {
            let live_admission_rejected = operation.live_attachment_admission_was_rejected().await;
            let terminal = terminal.lock().unwrap().take().ok_or_else(|| {
                anyhow!("completed tool body did not select an operation terminal")
            })?;
            let recorded_terminal = terminal.clone();
            let body_execution = terminal.body_execution;
            let trapped = body_execution == SerializableEntityBodyExecution::Trapped;
            let failure = skipped_attachment_failure(&terminal);
            let resources = match resources {
                Some(mut retained) => {
                    if let Err(error) = operation
                        .resolve_ordinary_with_cleanup(terminal, retained.prepare_parent_end())
                        .await
                    {
                        *failed_resources.lock().unwrap() = Some(FailedRetainedEntityResources {
                            resources: retained,
                            parent_end_attempted: true,
                        });
                        return Err(error.into());
                    }
                    Some(retained)
                }
                None => {
                    operation
                        .resolve_ordinary(terminal, TerminalResolution::Committed)
                        .await?;
                    None
                }
            };
            if live_admission_rejected || trapped {
                if let Err(error) = complete_owner_attachment_terminals(
                    accessor,
                    &operation,
                    start,
                    [
                        stdin_controller.as_ref(),
                        stdout_controller.as_ref(),
                        stderr_controller.as_ref(),
                    ],
                    failure,
                )
                .await
                {
                    if let Some(retained) = resources {
                        *failed_resources.lock().unwrap() = Some(FailedRetainedEntityResources {
                            resources: retained,
                            parent_end_attempted: true,
                        });
                    }
                    return Err(error);
                }
                if live_admission_rejected {
                    operation.complete_rejected_live_attachment_memory_accounting();
                }
            }
            if let Some(resources) = resources {
                resources.settle_after_parent_end().await?;
            }
            discard_private_directories(
                accessor,
                &invocation_id,
                body_execution,
                false,
                discard_history,
            )
            .await?;
            drop(discard_hold.lock().unwrap().take());
            if has_input_streams
                || result_streams
                    .persisted_result()
                    .await
                    .map_err(SessionError::into_trap)?
                    .is_some()
            {
                result_streams
                    .complete()
                    .await
                    .map_err(SessionError::into_trap)?;
            }
            publish_output_completions(
                stdout_completion_only,
                stderr_completion_only,
                stdout_controller.as_ref(),
                stderr_controller.as_ref(),
            );
            if let Some(freshness) = missing_result {
                caching
                    .store(
                        &accessor.primary,
                        &accessor.wallet,
                        freshness,
                        &recorded_terminal,
                    )
                    .await;
            }
            let response = streams::restore_response(
                &result_streams,
                terminal_from_response(&response)?.result.clone(),
            )
            .await?;
            operation.settle().await?;
            Ok(response)
        }
        Ok(crate::durable_host::entity::EntityInvocationDurabilityOutcome::Cancelled(
            response,
            resources,
        )) => {
            let live_admission_rejected = operation.live_attachment_admission_was_rejected().await;
            let response_terminal = terminal_from_response(&response)?;
            let no_body =
                response_terminal.body_execution == SerializableEntityBodyExecution::Skipped;
            let selected_terminal = terminal.lock().unwrap().take();
            if let Some(terminal) = selected_terminal {
                operation
                    .resolve_ordinary(terminal, TerminalResolution::RolledBack)
                    .await?;
            }
            let _ = operation.begin_cancel();
            let resources = match resources {
                Some(mut retained) => {
                    if let Err(error) = operation
                        .resolve_cancel_with_cleanup(retained.prepare_parent_end())
                        .await
                    {
                        *failed_resources.lock().unwrap() = Some(FailedRetainedEntityResources {
                            resources: retained,
                            parent_end_attempted: true,
                        });
                        return Err(error.into());
                    }
                    Some(retained)
                }
                None => {
                    operation
                        .resolve_cancel(TerminalResolution::Committed)
                        .await?;
                    None
                }
            };
            if let Some(resources) = resources {
                resources.settle_after_parent_end().await?;
            }
            discard_private_directories(
                accessor,
                &invocation_id,
                response_terminal.body_execution,
                replaying_incomplete,
                discard_history,
            )
            .await?;
            drop(discard_hold.lock().unwrap().take());
            if live_admission_rejected {
                let failure = skipped_attachment_failure(&response_terminal);
                complete_owner_attachment_terminals(
                    accessor,
                    &operation,
                    start,
                    [
                        stdin_controller.as_ref(),
                        stdout_controller.as_ref(),
                        stderr_controller.as_ref(),
                    ],
                    failure,
                )
                .await?;
            }
            if has_input_streams
                || result_streams
                    .persisted_result()
                    .await
                    .map_err(SessionError::into_trap)?
                    .is_some()
            {
                result_streams
                    .fail(
                        golem_common::model::durable_stream::SessionFailure::Interrupted(
                            InterruptKind::EntityCancellation,
                        ),
                        "tool invocation was cancelled".to_string(),
                    )
                    .await
                    .map_err(SessionError::into_trap)?;
            }
            let response = decode_tool_terminal(*response)?;
            operation.settle().await?;
            if no_body {
                publish_no_body_terminals(
                    stdin_controller.as_ref(),
                    stdout_controller.as_ref(),
                    stderr_controller.as_ref(),
                );
            } else {
                publish_output_completions(
                    stdout_completion_only,
                    stderr_completion_only,
                    stdout_controller.as_ref(),
                    stderr_controller.as_ref(),
                );
            }
            Ok(response)
        }
        Err(failure) => {
            let selected_terminal = terminal.lock().unwrap().take();
            if let Some(terminal) = selected_terminal {
                operation
                    .resolve_ordinary(terminal, TerminalResolution::RolledBack)
                    .await?;
            } else {
                rollback_live_attachment_admission_rejection(&operation).await?;
            }
            if let Some(resources) = failure.resources {
                *failed_resources.lock().unwrap() = Some(FailedRetainedEntityResources {
                    resources,
                    parent_end_attempted: false,
                });
            }
            Err(failure.error.into())
        }
    }
}
