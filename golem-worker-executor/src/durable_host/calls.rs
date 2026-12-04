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

use super::*;

/// The scope `End` that records `outcome` as the terminal of the transaction begun at
/// `begin_index`.
async fn transaction_terminal_end(
    oplog: &dyn Oplog,
    begin_index: OplogIndex,
    outcome: golem_common::model::oplog::payload::types::SerializableRdbmsTransactionTerminal,
) -> anyhow::Result<OplogEntry> {
    let response = golem_common::model::oplog::HostResponse::GolemRdbmsTransactionTerminal(
        golem_common::model::oplog::HostResponseGolemRdbmsTransactionTerminal { outcome },
    );
    let bytes = golem_common::serialization::serialize(&response).map_err(anyhow::Error::msg)?;
    let response = oplog
        .upload_raw_payload(bytes)
        .await
        .map_err(anyhow::Error::msg)?
        .into_payload()
        .map_err(anyhow::Error::msg)?;
    Ok(OplogEntry::End {
        timestamp: Timestamp::now_utc(),
        start_index: begin_index,
        response: Some(response),
        forced_commit: true,
        span_finished: None,
        span_attributes: None,
    })
}

pub(super) async fn persist_transaction_terminal<Ctx: WorkerCtx>(
    oplog: &dyn Oplog,
    worker: &Worker<Ctx>,
    begin_index: OplogIndex,
    outcome: golem_common::model::oplog::payload::types::SerializableRdbmsTransactionTerminal,
    marker: Option<OplogEntry>,
) -> anyhow::Result<()> {
    let end = transaction_terminal_end(oplog, begin_index, outcome).await?;
    if let Some(marker) = marker {
        oplog.add(marker).await?;
    }
    oplog.add(end).await?;
    worker
        .commit_oplog_and_update_state(CommitLevel::Always)
        .await?;
    Ok(())
}

impl<Ctx: WorkerCtx> DurableWorkerCtx<Ctx> {
    pub async fn begin_function(
        &mut self,
        function_type: &DurableFunctionType,
    ) -> Result<(), WorkerExecutorError> {
        self.begin_function_impl(function_type).await
    }

    /// Checks the effect fence and selects the retry fallback without writing protocol entries.
    async fn begin_function_impl(
        &mut self,
        function_type: &DurableFunctionType,
    ) -> Result<(), WorkerExecutorError> {
        if self.state.durability_is_suppressed() {
            let retry_point = self.state.current_oplog_index().await;
            self.state.invocation_state_mut().retry_point = retry_point;
            return Ok(());
        }

        // Refuse a known lost shard before preparing the call. The durable-call start path
        // also commits before a remote effect, detecting a takeover not yet latched here.
        if self.state.is_live()
            && matches!(function_type, DurableFunctionType::WriteRemote)
            && let Some(fence) = self.state.oplog.fence()
        {
            return Err(WorkerExecutorError::from(OplogError::Fenced(fence)));
        }

        // Hints are nondeterministic and cannot serve as retry points.
        let new_retry_point = self
            .state
            .oplog
            .last_added_non_hint_entry()
            .await
            .unwrap_or(self.state.replay_state.last_replayed_non_hint_index());
        self.state.invocation_state_mut().retry_point = new_retry_point;
        Ok(())
    }
}

/// Claims a transaction protocol Start, or continues live at the replay tail.
async fn claim_transaction_start<Ctx: WorkerCtx>(
    access: &mut impl concurrent::DurableContext<Ctx>,
    scope_name: &HostFunctionName,
    owner: TransactionScopeOwner,
) -> Result<Option<(OplogIndex, concurrent::ReplayCallHandle)>, WorkerExecutorError> {
    loop {
        let (claim, replay_state, store_continued_live, tool_operation) = access.with_ctx(|ctx| {
            let claim = StartClaim::scope(
                scope_name,
                &DurableFunctionType::WriteRemote,
                ctx.entity_parent_start_index(),
            )
            .with_invocation_id(owner.invocation_id)
            .with_observational_owner(owner.observational_owner);
            (
                claim,
                ctx.state.replay_state.clone(),
                ctx.state.store_continued_live(),
                ctx.entity_tool_operation(),
            )
        });
        let expected = claim.expected_description();
        match replay_state
            .claim_start_for_store_with_admission(
                claim.clone(),
                store_continued_live,
                |_, _| {},
                tool_operation
                    .clone()
                    .map(|operation| (operation, scope_name.to_string())),
            )
            .await?
        {
            ReplayStartClaimOutcome::Claimed { handle, .. } => {
                concurrent::reproduce_incomplete_start_refusal(
                    tool_operation.as_ref(),
                    &replay_state,
                    handle.start_idx(),
                )
                .await?;
                return Ok(Some((handle.start_idx(), handle)));
            }
            ReplayStartClaimOutcome::DeletedRegion { start_index } => {
                return Err(WorkerExecutorError::replay_divergence(
                    claim.divergence_in_deleted_region(start_index),
                ));
            }
            outcome @ (ReplayStartClaimOutcome::ReplayEnded
            | ReplayStartClaimOutcome::StoreAlreadyLive) => {
                let boundary = Some(concurrent::admission_refusal_before_start(
                    &claim,
                    &scope_name.to_string(),
                )?);
                let begin = access.with_ctx(|ctx| {
                    ctx.prepare_live_continuation_at_replay_tail(
                        matches!(outcome, ReplayStartClaimOutcome::ReplayEnded),
                        expected,
                    )
                });
                let pending = match begin.await? {
                    BeginReplayToLive::ReplayResumed => continue,
                    BeginReplayToLive::Pending(pending) => pending,
                };
                let role = pending.role();
                let finished = pending.finish_at(boundary).await?;
                if finished == FinishReplayToLive::Live && role == ReplayToLiveRole::PrimaryAgent {
                    access.process_replay_events().await?;
                }
                finished.require_live()?;
                return Ok(None);
            }
        }
    }
}

/// Reconstructs the recorded transaction without creating a replacement transaction.
/// Historical statements remain replayable even when the resident transaction was lost.
/// `owner` holds the owner fields of the guest import that begins the transaction, taken before
/// its first await.
pub(crate) async fn begin_transaction_function<Ctx: WorkerCtx, Tx>(
    access: &mut impl concurrent::DurableContext<Ctx>,
    owner: TransactionScopeOwner,
    handler: impl RemoteTransactionHandler<Tx, crate::services::rdbms::RdbmsError>,
) -> anyhow::Result<(OplogIndex, Tx)> {
    let scope_name = HostFunctionName::Custom("<scope:transaction>".to_string());
    // Snapshot hooks also must refuse a never-live owner before opening a native transaction.
    access.with_ctx(|ctx| {
        ctx.state
            .check_never_live_execution(&scope_name.to_string())
    })?;
    let (suppressed, oplog, worker) = access.with_ctx(|ctx| {
        (
            ctx.state.durability_is_suppressed(),
            ctx.state.oplog.clone(),
            ctx.public_state.worker(),
        )
    });
    if suppressed {
        let (_, tx) = handler.create_new().await.map_err(|error| anyhow!(error))?;
        let (live, replay_state) =
            access.with_ctx(|ctx| (ctx.state.is_live(), ctx.state.replay_state.clone()));
        let begin_index = if live {
            oplog.current_oplog_index().await
        } else {
            replay_state.last_replayed_index()
        };
        return Ok((begin_index, tx));
    }

    let durable_call_is_live = access.with_ctx(|ctx| {
        ctx.state
            .refuse_on_bootstrap_cursor(&scope_name)
            .map(|()| ctx.state.durable_call_is_live())
    })?;
    let invocation_id = owner.invocation_id;
    // A transaction begun after the live transition claims first while unclaimed retained
    // `Start`s exist (see `WorkerState::durable_call_is_live`) and begins a fresh live
    // transaction only once replay reports that no scope `Start` remains.
    let claimed_scope = if durable_call_is_live {
        None
    } else {
        claim_transaction_start(access, &scope_name, owner).await?
    };

    let Some((scope_start_index, scope_handle)) = claimed_scope else {
        // Commit the scope before opening the external transaction. No statements can
        // execute until the Begin marker is committed and the handle reaches the guest.
        let scope_start = access.with_ctx(|ctx| OplogEntry::Start {
            timestamp: Timestamp::now_utc(),
            parent_start_index: ctx.entity_parent_start_index(),
            function_name: scope_name,
            invocation_id,
            observational_owner: owner.observational_owner,
            request: None,
            durable_function_type: DurableFunctionType::WriteRemote,
            span_started: None,
            denial: None,
        });
        let begin_index = worker
            .oplog()
            .add(scope_start)
            .await
            .map_err(WorkerExecutorError::from)?;
        worker
            .commit_oplog_and_update_state(CommitLevel::Always)
            .await
            .map_err(WorkerExecutorError::from)?;

        // The transaction scope is now open until commit/rollback; block checkpoints. Opened
        // live, so there is no recorded scope `End` to await on close.
        access.with_ctx(|ctx| {
            ctx.state
                .open_transaction_protocol(begin_index, invocation_id, None);
            ctx.state.invocation_state_mut().retry_point = begin_index;
        });

        let (tx_id, tx) = match handler.create_new().await {
            Ok(tx) => tx,
            Err(error) => {
                finish_transaction_terminal(
                    access,
                    begin_index,
                    golem_common::model::oplog::payload::types::SerializableRdbmsTransactionTerminal::BeginFailed(Err(error.clone().into())),
                    None,
                    false,
                )
                .await?;
                return Err(anyhow!(error));
            }
        };
        oplog
            .add(OplogEntry::begin_remote_transaction(tx_id, begin_index))
            .await?;
        worker
            .commit_oplog_and_update_state(CommitLevel::Always)
            .await?;

        return Ok((begin_index, tx));
    };

    // The transaction scope `Start` is preserved across restarts, so its index is the
    // stable original begin index that keys every transaction marker. Its `End` is folded
    // into the resolver: `claim_scope_start` consumes the `Start`, validates the exact
    // `<scope:transaction>` shape `begin_transaction_function` writes (so a corrupt or
    // interleaved oplog fails here instead of silently driving the recovery logic with the
    // wrong scope), and registers an awaiter the transaction terminal awaits instead of
    // reading the scope `End` positionally.
    let begin_entry = access.with_ctx(|ctx| {
        ctx.state
            .replay_state
            .transaction_marker(scope_start_index, |entry| {
                matches!(entry, OplogEntry::BeginRemoteTransaction { .. })
            })
    });
    let Some(begin_entry) = begin_entry else {
        access.with_ctx(|ctx| {
            ctx.state.open_transaction_protocol(
                scope_start_index,
                invocation_id,
                Some(scope_handle),
            )
        });
        if let Some(terminal) = replay_transaction_terminal(access, scope_start_index).await? {
            if let golem_common::model::oplog::payload::types::SerializableRdbmsTransactionTerminal::BeginFailed(Err(error)) = terminal.outcome {
                return Err(anyhow!(crate::services::rdbms::RdbmsError::from(error)));
            }
            return Err(anyhow!("Invalid begin transaction outcome"));
        }
        access.publish_direct_replay_tail(scope_start_index).await?;
        // The previous handle never reached the guest, so it cannot contain statements.
        // Repair only the begin, retaining its scope Start and every sibling call.
        let (tx_id, tx) = match handler.create_new().await {
            Ok(tx) => tx,
            Err(error) => {
                finish_transaction_terminal(
                    access,
                    scope_start_index,
                    golem_common::model::oplog::payload::types::SerializableRdbmsTransactionTerminal::BeginFailed(Err(error.clone().into())),
                    None,
                    false,
                )
                .await?;
                return Err(anyhow!(error));
            }
        };
        oplog
            .add(OplogEntry::begin_remote_transaction(
                tx_id,
                scope_start_index,
            ))
            .await?;
        worker
            .commit_oplog_and_update_state(CommitLevel::Always)
            .await?;
        access.with_ctx(|ctx| ctx.state.invocation_state_mut().retry_point = scope_start_index);
        return Ok((scope_start_index, tx));
    };

    let tx_id = try_match!(
        begin_entry,
        OplogEntry::BeginRemoteTransaction { transaction_id, .. } => transaction_id
    )
    .map_err(|_| WorkerExecutorError::runtime("Unexpected oplog entry"))?;

    let (_, tx) = handler
        .create_replay(&tx_id)
        .await
        .map_err(|error| anyhow!(error))?;

    // Historical statements replay before the terminal resolves external transaction status.
    access.with_ctx(|ctx| {
        ctx.state
            .open_transaction_protocol(scope_start_index, invocation_id, Some(scope_handle));
        ctx.state.invocation_state_mut().retry_point = scope_start_index;
    });

    Ok((scope_start_index, tx))
}

/// The recorded terminal of a transaction, and how its result reached the guest.
#[derive(Clone)]
pub(crate) struct ReplayedTerminal {
    pub outcome: golem_common::model::oplog::payload::types::SerializableRdbmsTransactionTerminal,
    /// `None` when the guest discarded the result of the terminal.
    pub delivery: Option<concurrent::ReplayDeliveryDisposition>,
}

pub(crate) async fn replay_transaction_terminal<Ctx: WorkerCtx>(
    access: &mut impl concurrent::DurableContext<Ctx>,
    begin_index: OplogIndex,
) -> anyhow::Result<Option<ReplayedTerminal>> {
    replay_transaction_terminal_retained(access, begin_index, &Default::default()).await
}

#[derive(Clone, Debug)]
pub(super) struct SharedTransactionError(Arc<anyhow::Error>);

impl std::fmt::Display for SharedTransactionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for SharedTransactionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref().as_ref())
    }
}

pub(super) type TransactionFuture<T> =
    futures::future::Shared<futures::future::BoxFuture<'static, Result<T, SharedTransactionError>>>;

pub(super) fn retain_transaction_future<T: Clone + Send + 'static>(
    begin: OplogIndex,
    future: impl Future<Output = anyhow::Result<T>> + Send + 'static,
) -> TransactionFuture<T> {
    use futures::FutureExt;
    future
        .map(move |result| {
            result.map_err(|error| {
                SharedTransactionError(Arc::new(durability::mark_durable_call_trap_context(
                    error,
                    durability::DurableCallTrapContext { retry_from: begin },
                )))
            })
        })
        .boxed()
        .shared()
}

/// Owned waits survive disposal of the accessor task in the retained resource table.
#[derive(Default)]
pub(super) struct TransactionTerminalProgress {
    resolution: std::sync::Mutex<Option<TransactionFuture<Option<ReplayedTerminal>>>>,
    recording: std::sync::Mutex<Option<TransactionFuture<()>>>,
    delivery: Arc<std::sync::Mutex<Option<concurrent::CompletionDelivery>>>,
}

pub(super) async fn replay_transaction_terminal_retained<Ctx: WorkerCtx>(
    access: &mut impl concurrent::DurableContext<Ctx>,
    begin_index: OplogIndex,
    progress: &TransactionTerminalProgress,
) -> anyhow::Result<Option<ReplayedTerminal>> {
    let retained = progress.resolution.lock().unwrap().clone();
    let resolution = if let Some(retained) = retained {
        retained
    } else {
        let Some((handle, replay_state, oplog)) = access.with_ctx(|ctx| {
            ctx.state
                .take_transaction_replay_handle(begin_index)
                .map(|handle| {
                    (
                        handle,
                        ctx.state.replay_state.clone(),
                        ctx.state.oplog.clone(),
                    )
                })
        }) else {
            return Ok(None);
        };
        let resolution = retain_transaction_future(begin_index, async move {
            let (response, delivery) = match replay_state.await_resolution_outcome(handle).await? {
                concurrent::ResolutionOutcome::Resolved(concurrent::Resolution::Completed {
                    response: Some(response),
                    delivery_marker,
                    ..
                }) => (
                    response,
                    Some(delivery_marker.map_or(
                        concurrent::ReplayDeliveryDisposition::AtReplayTail,
                        concurrent::ReplayDeliveryDisposition::AtMarker,
                    )),
                ),
                concurrent::ResolutionOutcome::Resolved(
                    concurrent::Resolution::CompletedButDiscarded {
                        response: Some(response),
                        ..
                    },
                ) => (response, None),
                concurrent::ResolutionOutcome::Incomplete => return Ok(None),
                _ => return Err(anyhow!("Invalid transaction scope terminal")),
            };
            let response = oplog
                .download_payload(response)
                .await
                .map_err(anyhow::Error::msg)?;
            let golem_common::model::oplog::HostResponse::GolemRdbmsTransactionTerminal(response) =
                response
            else {
                return Err(anyhow!("Invalid transaction terminal response"));
            };
            Ok(Some(ReplayedTerminal {
                outcome: response.outcome,
                delivery,
            }))
        });
        *progress.resolution.lock().unwrap() = Some(resolution.clone());
        resolution
    };
    let replayed = resolution.await?;
    if replayed.is_some() {
        access.with_ctx(|ctx| ctx.state.close_transaction_protocol(begin_index))?;
    }
    Ok(replayed)
}

/// Records the terminal of the transaction begun at `begin_index`. With `deliver`, the guest
/// receives its result through the returned token, at the recorded delivery point on replay.
pub(crate) async fn finish_transaction_terminal<Ctx: WorkerCtx>(
    access: &mut impl concurrent::DurableContext<Ctx>,
    begin_index: OplogIndex,
    outcome: golem_common::model::oplog::payload::types::SerializableRdbmsTransactionTerminal,
    marker: Option<OplogEntry>,
    deliver: bool,
) -> anyhow::Result<Option<concurrent::CompletionDelivery>> {
    finish_transaction_terminal_retained(
        access,
        begin_index,
        outcome,
        marker,
        deliver,
        &Default::default(),
    )
    .await
}

pub(super) async fn finish_transaction_terminal_retained<Ctx: WorkerCtx>(
    access: &mut impl concurrent::DurableContext<Ctx>,
    begin_index: OplogIndex,
    outcome: golem_common::model::oplog::payload::types::SerializableRdbmsTransactionTerminal,
    marker: Option<OplogEntry>,
    deliver: bool,
    progress: &TransactionTerminalProgress,
) -> anyhow::Result<Option<concurrent::CompletionDelivery>> {
    let (suppressed, live, oplog, worker) = access.with_ctx(|ctx| {
        (
            ctx.state.durability_is_suppressed(),
            ctx.is_live(),
            ctx.state.oplog.clone(),
            ctx.public_state.worker(),
        )
    });
    if suppressed {
        return Ok(None);
    }
    if !live {
        access.publish_direct_replay_tail(begin_index).await?;
    }
    let retained = progress.recording.lock().unwrap().clone();
    let recording = if let Some(retained) = retained {
        retained
    } else {
        let delivery = deliver.then(|| {
            access.with_ctx(|ctx| durability::custom_completion_delivery(ctx, begin_index, None))
        });
        let retained_delivery = progress.delivery.clone();
        let commit_owner = worker.clone();
        let recording = retain_transaction_future(begin_index, async move {
            let worker = commit_owner;
            if let Some(mut delivery) = delivery {
                let accepted = async {
                    let end =
                        transaction_terminal_end(oplog.as_ref(), begin_index, outcome).await?;
                    if let Some(marker) = marker {
                        oplog.add(marker).await?;
                    }
                    let recording = worker.runtime_append_tasks().register().ok_or(
                        WorkerExecutorError::Interrupted {
                            kind: InterruptKind::Restart,
                        },
                    )?;
                    let commit_worker = worker.clone();
                    let (handoff, terminal) = concurrent::prepare_access_terminal_effect(
                        &worker.tasks,
                        recording,
                        async move {
                            commit_worker
                                .commit_oplog_and_update_state(CommitLevel::Always)
                                .await?;
                            Ok(())
                        },
                        |(), _| {},
                        |_| async {},
                    )?;
                    let append = oplog.enqueue_add(end);
                    assert!(handoff.send(((), append)).is_ok());
                    Ok::<_, anyhow::Error>(terminal)
                }
                .await;
                let terminal = match accepted {
                    Ok(terminal) => terminal,
                    Err(error) => {
                        delivery.suppress();
                        return Err(error);
                    }
                };
                delivery.wait_terminal(terminal).await?;
                *retained_delivery.lock().unwrap() = Some(delivery);
            } else {
                persist_transaction_terminal(
                    oplog.as_ref(),
                    worker.as_ref(),
                    begin_index,
                    outcome,
                    marker,
                )
                .await?;
            }
            Ok(())
        });
        *progress.recording.lock().unwrap() = Some(recording.clone());
        recording
    };
    recording.await?;
    let checkpoint = access.with_ctx(|ctx| {
        ctx.state
            .close_transaction_protocol(begin_index)
            .map(|()| ctx.state.at_clean_checkpoint_boundary())
    })?;
    if checkpoint {
        worker.checkpoint_status_mid_invocation().await;
    }
    Ok(progress.delivery.lock().unwrap().take())
}

/// Records, or checks in replay, the protocol marker that precedes a commit (`commit`) or a
/// rollback of the transaction begun at `begin_index`.
pub(crate) fn prepare_transaction_terminal<Ctx: WorkerCtx>(
    access: &mut impl concurrent::DurableContext<Ctx>,
    begin_index: OplogIndex,
    commit: bool,
) -> futures::future::BoxFuture<'static, Result<(), WorkerExecutorError>> {
    let (suppressed, live, oplog, worker, recorded) = access.with_ctx(|ctx| {
        (
            ctx.state.durability_is_suppressed(),
            ctx.is_live(),
            ctx.state.oplog.clone(),
            ctx.public_state.worker(),
            ctx.state
                .replay_state
                .transaction_marker(begin_index, |entry| {
                    if commit {
                        entry.is_pre_commit_remote_transaction(begin_index)
                    } else {
                        entry.is_pre_rollback_remote_transaction(begin_index)
                    }
                })
                .is_some(),
        )
    });
    Box::pin(async move {
        if suppressed {
            Ok(())
        } else if live {
            // There is some logic in the test code that intercepts oplogs adds for _just_ the oplog the is provided to the worker.
            // make sure to write to the local oplog handle, but still commit to the parent for status consistency.
            oplog
                .add(if commit {
                    OplogEntry::pre_commit_remote_transaction(begin_index)
                } else {
                    OplogEntry::pre_rollback_remote_transaction(begin_index)
                })
                .await?;
            worker
                .commit_oplog_and_update_state(CommitLevel::Always)
                .await?;
            Ok(())
        } else if recorded {
            Ok(())
        } else if commit {
            Err(WorkerExecutorError::runtime(
                "Missing transaction pre-commit marker",
            ))
        } else {
            Err(WorkerExecutorError::runtime(
                "Missing transaction pre-rollback marker",
            ))
        }
    })
}

/// The owner fields a `<scope:transaction>` `Start` records and its replay claim requires.
#[derive(Clone, Copy)]
pub(crate) struct TransactionScopeOwner {
    invocation_id: Option<DurableInvocationId>,
    observational_owner: Option<OplogIndex>,
}

impl TransactionScopeOwner {
    /// The owner fields taken as a direct call takes them: `invocation_id` of the guest import,
    /// unless `observational_owner`, the custom durable invocation that observes the guest task,
    /// records the call.
    pub(crate) fn new(
        invocation_id: Option<DurableInvocationId>,
        observational_owner: Option<OplogIndex>,
    ) -> Self {
        Self {
            invocation_id: observational_owner
                .is_none()
                .then_some(invocation_id)
                .flatten(),
            observational_owner,
        }
    }
}

impl PrivateDurableWorkerState {
    fn open_transaction_protocol(
        &mut self,
        start_index: OplogIndex,
        invocation_id: Option<DurableInvocationId>,
        replay_end: Option<concurrent::ReplayCallHandle>,
    ) {
        let protocol = TransactionProtocol {
            _invocation_id: invocation_id,
            replay_end,
            _live_call_permit: concurrent::LiveCallPermit::new(self.live_host_calls.clone()),
        };
        assert!(
            self.transaction_protocols
                .insert(start_index, protocol)
                .is_none()
        );
    }

    fn take_transaction_replay_handle(
        &mut self,
        start_index: OplogIndex,
    ) -> Option<concurrent::ReplayCallHandle> {
        self.transaction_protocols
            .get_mut(&start_index)
            .and_then(|protocol| protocol.replay_end.take())
    }

    fn close_transaction_protocol(
        &mut self,
        start_index: OplogIndex,
    ) -> Result<(), WorkerExecutorError> {
        self.transaction_protocols
            .remove(&start_index)
            .ok_or_else(|| {
                WorkerExecutorError::runtime(format!(
                    "Transaction protocol {start_index} is not open"
                ))
            })?;
        Ok(())
    }
}
