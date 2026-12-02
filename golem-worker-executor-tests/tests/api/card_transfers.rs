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
use pretty_assertions::assert_eq;
use test_r::{test, timeout};

async fn deliver_card_transfer(
    executor: &TestWorkerExecutor,
    request: golem_api_grpc::proto::golem::workerexecutor::v1::DeliverCardTransferRequest,
) -> anyhow::Result<Result<(), WorkerExecutorError>> {
    use golem_api_grpc::proto::golem::workerexecutor::v1::deliver_card_transfer_response;

    let response = executor
        .client
        .clone()
        .deliver_card_transfer(request)
        .await?
        .into_inner();
    match response.result {
        Some(deliver_card_transfer_response::Result::Success(_)) => Ok(Ok(())),
        Some(deliver_card_transfer_response::Result::Failure(error)) => Ok(Err(
            WorkerExecutorError::try_from(error).map_err(|error| anyhow!(error))?,
        )),
        None => Err(anyhow!("permission card delivery returned no result")),
    }
}

#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn card_transfer_to_an_unknown_agent_does_not_create_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::workerexecutor::v1::DeliverCardTransferRequest;
    use golem_common::model::card::{Card, CardId, StoredCard, parse_permission_fields};
    use golem_service_base::model::auth::AuthCtx;

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let target_agent_id = crate::agent::keyed_agent_id(
        component.environment_id,
        &agent_key!("Counter", "recipient-mismatch-new-target"),
    );
    assert_eq!(
        executor.get_worker_metadata_opt(&target_agent_id).await?,
        None
    );

    let card = StoredCard::Concrete(Card {
        card_id: CardId::new(),
        parent_ids: vec![],
        lower_positive: vec![parse_permission_fields(
            "card",
            "*",
            "nobody@example.com/*/*/*/*",
            "inspect",
            "*",
        )?],
        lower_negative: vec![],
        upper_positive: vec![],
        upper_negative: vec![],
        created_at: jiff::Timestamp::now(),
        expires_at: None,
        system_card: false,
        managed_by: None,
    });

    assert_eq!(
        deliver_card_transfer(
            &executor,
            DeliverCardTransferRequest {
                target_agent_id: Some(target_agent_id.agent_id.into()),
                environment_id: Some(context.default_environment_id.into()),
                transfer_id: Some(uuid::Uuid::new_v4().into()),
                card: desert_rust::serialize_to_byte_vec(&card)?,
                auth_ctx: Some(AuthCtx::System.into()),
                source_card_id: Some(CardId::new().0.into()),
            },
        )
        .await?
        .map_err(|error| matches!(error, WorkerExecutorError::AgentNotFound { .. })),
        Err(true),
        "a transfer reaches only an existing agent"
    );
    assert_eq!(
        executor.get_worker_metadata_opt(&target_agent_id).await?,
        None,
        "a transfer must not create its target"
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn card_transfer_delivery_is_durable_idempotent_and_rejects_payload_conflicts(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use futures::future::join_all;
    use golem_api_grpc::proto::golem::workerexecutor::v1::DeliverCardTransferRequest;
    use golem_common::base_model::oplog::{PublicQueuedCardEvent, QueuedCardEvent};
    use golem_common::model::card::{
        CardId, EffectiveSurface, StoredCard, parse_permission_fields,
    };
    use golem_common::model::oplog::{PublicOplogEntry, PublicOplogEntryWithIndex};
    use golem_service_base::model::auth::{AuthCtx, UserAuthCtx};
    use golem_worker_executor::grpc::{
        PERMISSION_CARD_INSTALL_RECIPIENT_MISMATCH, PERMISSION_CARD_TRANSFER_PAYLOAD_CONFLICT,
    };

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let target_agent_id = executor
        .start_agent(
            &component.id,
            agent_key!("Counter", "permission-transfer-target"),
        )
        .await?;
    let mut wallet_before = get_agent_wallet_cards(&executor, &target_agent_id.agent_id).await?;
    wallet_before.sort();
    let oplog_before = executor.oplog_max_index(&target_agent_id).await?;

    let transfer_id = uuid::Uuid::new_v4();
    let source_card_id = CardId::new();
    let card = registry_test_card();
    let request = DeliverCardTransferRequest {
        target_agent_id: Some(target_agent_id.agent_id.into()),
        environment_id: Some(context.default_environment_id.into()),
        transfer_id: Some(transfer_id.into()),
        card: desert_rust::serialize_to_byte_vec(&card)?,
        auth_ctx: Some(AuthCtx::System.into()),
        source_card_id: Some(source_card_id.0.into()),
    };

    assert_eq!(
        deliver_card_transfer(&executor, request.clone()).await?,
        Ok(())
    );
    assert_eq!(
        deliver_card_transfer(&executor, request.clone()).await?,
        Ok(())
    );

    let count_receipts = |entries: &[PublicOplogEntryWithIndex],
                          expected_transfer_id: uuid::Uuid| {
        entries
            .iter()
            .filter(|entry| {
                matches!(
                    &entry.entry,
                    PublicOplogEntry::CardEventQueued(params)
                        if matches!(
                            &params.event,
                            PublicQueuedCardEvent::TransferReceived(receipt)
                                if receipt.transfer_id == expected_transfer_id
                        )
                )
            })
            .count()
    };
    let entries = executor
        .get_oplog(&target_agent_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(count_receipts(&entries, transfer_id), 1);

    let detached_status_transfer_id = uuid::Uuid::new_v4();
    executor
        .commit_oplog_entry_bypassing_worker_status(
            &target_agent_id.agent_id,
            golem_common::model::oplog::OplogEntry::card_event_queued(
                None,
                Box::new(QueuedCardEvent::transfer_received(
                    detached_status_transfer_id,
                    source_card_id,
                    card.clone(),
                )),
            ),
        )
        .await?;
    drop(executor);
    let executor = start(deps, &context).await?;

    assert_eq!(
        deliver_card_transfer(
            &executor,
            DeliverCardTransferRequest {
                transfer_id: Some(detached_status_transfer_id.into()),
                ..request.clone()
            },
        )
        .await?,
        Ok(()),
        "the durable receipt must deduplicate a retry after status is reconstructed from the oplog"
    );
    let entries = executor
        .get_oplog(&target_agent_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(count_receipts(&entries, detached_status_transfer_id), 1);

    let mismatching_transfer_id = uuid::Uuid::new_v4();
    let mut mismatching_card = card.clone();
    match &mut mismatching_card {
        StoredCard::Concrete(card) => {
            card.lower_positive = vec![parse_permission_fields(
                "card",
                "*",
                "nobody@example.com/*/*/*/*",
                "inspect",
                "*",
            )?];
        }
        StoredCard::Polymorphic(_) => unreachable!(),
    }
    assert_eq!(
        deliver_card_transfer(
            &executor,
            DeliverCardTransferRequest {
                transfer_id: Some(mismatching_transfer_id.into()),
                card: desert_rust::serialize_to_byte_vec(&mismatching_card)?,
                ..request.clone()
            },
        )
        .await?,
        Err(WorkerExecutorError::invalid_request(
            PERMISSION_CARD_INSTALL_RECIPIENT_MISMATCH
        ))
    );

    let mut conflicting_card = card.clone();
    match &mut conflicting_card {
        StoredCard::Concrete(card) => card.system_card = true,
        StoredCard::Polymorphic(_) => unreachable!(),
    }
    let conflicting_request = DeliverCardTransferRequest {
        card: desert_rust::serialize_to_byte_vec(&conflicting_card)?,
        ..request.clone()
    };
    assert_eq!(
        deliver_card_transfer(&executor, conflicting_request.clone()).await?,
        Err(WorkerExecutorError::invalid_request(
            PERMISSION_CARD_TRANSFER_PAYLOAD_CONFLICT
        ))
    );

    let non_system_auth = AuthCtx::User(UserAuthCtx {
        account_id: context.account_id,
        account_email: golem_common::model::account::AccountEmail::new("caller@golem"),
        account_plan_id: context.account_plan_id,
        account_roles: context.account_roles.clone(),
        effective_surface: EffectiveSurface::default(),
        delegation_surface: None,
    });
    let non_system_transfer_id = uuid::Uuid::new_v4();
    assert!(matches!(
        deliver_card_transfer(
            &executor,
            DeliverCardTransferRequest {
                transfer_id: Some(non_system_transfer_id.into()),
                auth_ctx: Some(non_system_auth.into()),
                ..request.clone()
            },
        )
        .await?,
        Err(WorkerExecutorError::InvalidRequest { .. })
    ));
    let malformed_transfer_id = uuid::Uuid::new_v4();
    assert!(matches!(
        deliver_card_transfer(
            &executor,
            DeliverCardTransferRequest {
                transfer_id: Some(malformed_transfer_id.into()),
                card: b"not-a-card".to_vec(),
                ..request.clone()
            },
        )
        .await?,
        Err(WorkerExecutorError::InvalidRequest { .. })
    ));
    let panicking_payload_transfer_id = uuid::Uuid::new_v4();
    let mut panicking_payload = vec![0, 0, 0];
    panicking_payload.extend_from_slice(&[0; 16]);
    panicking_payload.push(0x03);
    assert!(matches!(
        deliver_card_transfer(
            &executor,
            DeliverCardTransferRequest {
                transfer_id: Some(panicking_payload_transfer_id.into()),
                card: panicking_payload,
                ..request.clone()
            },
        )
        .await?,
        Err(WorkerExecutorError::InvalidRequest { .. })
    ));

    drop(executor);
    let executor = start(deps, &context).await?;

    assert_eq!(
        deliver_card_transfer(&executor, request.clone()).await?,
        Ok(())
    );
    assert_eq!(
        deliver_card_transfer(&executor, conflicting_request.clone()).await?,
        Err(WorkerExecutorError::invalid_request(
            PERMISSION_CARD_TRANSFER_PAYLOAD_CONFLICT
        ))
    );

    let concurrent_transfer_id = uuid::Uuid::new_v4();
    let concurrent_request = DeliverCardTransferRequest {
        transfer_id: Some(concurrent_transfer_id.into()),
        ..request.clone()
    };
    let identical_results = join_all((0..8).map(|_| {
        let executor = executor.clone();
        let request = concurrent_request.clone();
        async move { deliver_card_transfer(&executor, request).await }
    }))
    .await;
    for result in identical_results {
        assert_eq!(result?, Ok(()));
    }

    let conflicting_transfer_id = uuid::Uuid::new_v4();
    let conflicting_source_card_id = CardId::new();
    let concurrent_conflict_requests = [
        DeliverCardTransferRequest {
            transfer_id: Some(conflicting_transfer_id.into()),
            ..request.clone()
        },
        DeliverCardTransferRequest {
            transfer_id: Some(conflicting_transfer_id.into()),
            source_card_id: Some(conflicting_source_card_id.0.into()),
            ..request.clone()
        },
    ];
    let conflict_results = join_all(concurrent_conflict_requests.map(|request| {
        let executor = executor.clone();
        async move { deliver_card_transfer(&executor, request).await }
    }))
    .await;
    let mut accepted = 0;
    let mut conflicted = 0;
    for result in conflict_results {
        match result? {
            Ok(()) => accepted += 1,
            Err(error)
                if error
                    == WorkerExecutorError::invalid_request(
                        PERMISSION_CARD_TRANSFER_PAYLOAD_CONFLICT,
                    ) =>
            {
                conflicted += 1
            }
            Err(error) => return Err(anyhow!("unexpected concurrent delivery error: {error}")),
        }
    }
    assert_eq!((accepted, conflicted), (1, 1));

    let entries = executor
        .get_oplog(&target_agent_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(count_receipts(&entries, transfer_id), 1);
    assert_eq!(count_receipts(&entries, detached_status_transfer_id), 1);
    assert_eq!(count_receipts(&entries, concurrent_transfer_id), 1);
    assert_eq!(count_receipts(&entries, conflicting_transfer_id), 1);
    assert_eq!(count_receipts(&entries, mismatching_transfer_id), 0);
    assert_eq!(count_receipts(&entries, non_system_transfer_id), 0);
    assert_eq!(count_receipts(&entries, malformed_transfer_id), 0);
    assert_eq!(count_receipts(&entries, panicking_payload_transfer_id), 0);
    assert!(
        entries
            .iter()
            .filter(|entry| entry.oplog_index > oplog_before)
            .all(|entry| !matches!(
                entry.entry,
                PublicOplogEntry::CardInstalled(_)
                    | PublicOplogEntry::CardDerived(_)
                    | PublicOplogEntry::CardTransferred(_)
            ))
    );

    let mut wallet_after = get_agent_wallet_cards(&executor, &target_agent_id.agent_id).await?;
    wallet_after.sort();
    wallet_before
        .push(golem_common::serialization::serialize(&card).map_err(|error| anyhow!(error))?);
    wallet_before.sort();
    assert_eq!(wallet_after, wallet_before);

    let entries = executor
        .get_oplog(&target_agent_id, OplogIndex::INITIAL)
        .await?;
    let transferred = |expected_transfer_id| {
        entries
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::CardTransferred(params)
                    if params.transfer_id == expected_transfer_id =>
                {
                    Some(params)
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let original_transfer = transferred(transfer_id);
    let detached_status_transfer = transferred(detached_status_transfer_id);
    let concurrent_transfer = transferred(concurrent_transfer_id);
    let conflict_winner = transferred(conflicting_transfer_id);
    assert_eq!(original_transfer.len(), 1);
    assert_eq!(detached_status_transfer.len(), 1);
    assert_eq!(concurrent_transfer.len(), 1);
    assert_eq!(conflict_winner.len(), 1);
    assert_eq!(original_transfer[0].source_card_id, source_card_id);
    assert_eq!(original_transfer[0].installed_card_id, card.card_id());
    assert_eq!(concurrent_transfer[0].installed_card_id, card.card_id());
    assert_eq!(conflict_winner[0].installed_card_id, card.card_id());
    let target_generation = original_transfer[0].target_wallet_generation;
    assert!(
        [
            detached_status_transfer[0],
            concurrent_transfer[0],
            conflict_winner[0],
        ]
        .into_iter()
        .all(|transfer| transfer.target_wallet_generation == target_generation),
        "reinstalling the same card through another transfer must not bump the target generation"
    );

    let read_exact_before =
        executor.oplog_service_call_count(&target_agent_id.agent_id, "read_exact");
    let commit_before = executor.oplog_service_call_count(&target_agent_id.agent_id, "commit");
    assert_eq!(
        deliver_card_transfer(&executor, request.clone()).await?,
        Ok(()),
        "an exact retry after target admission must reuse the terminal receipt"
    );
    assert_eq!(
        executor.oplog_service_call_count(&target_agent_id.agent_id, "read_exact"),
        read_exact_before,
        "an indexed terminal duplicate lookup must not scan the worker oplog"
    );
    assert_eq!(
        executor.oplog_service_call_count(&target_agent_id.agent_id, "commit"),
        commit_before,
        "an indexed terminal duplicate lookup must not force an empty oplog commit"
    );
    assert_eq!(
        deliver_card_transfer(&executor, conflicting_request).await?,
        Err(WorkerExecutorError::invalid_request(
            PERMISSION_CARD_TRANSFER_PAYLOAD_CONFLICT
        ))
    );
    let entries_after_terminal_retry = executor
        .get_oplog(&target_agent_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        count_receipts(&entries_after_terminal_retry, transfer_id),
        1
    );
    assert_eq!(
        entries_after_terminal_retry
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::CardTransferred(params) if params.transfer_id == transfer_id
            ))
            .count(),
        1
    );

    let failed_transfer_id = uuid::Uuid::new_v4();
    let mut unregistered_card = card.clone();
    match &mut unregistered_card {
        StoredCard::Concrete(card) => card.card_id = CardId::new(),
        StoredCard::Polymorphic(_) => unreachable!(),
    }
    let failed_request = DeliverCardTransferRequest {
        transfer_id: Some(failed_transfer_id.into()),
        card: desert_rust::serialize_to_byte_vec(&unregistered_card)?,
        ..request.clone()
    };
    assert_eq!(
        deliver_card_transfer(&executor, failed_request.clone()).await?,
        Ok(())
    );
    let _ = get_agent_wallet_cards(&executor, &target_agent_id.agent_id).await?;
    assert_eq!(
        deliver_card_transfer(&executor, failed_request.clone()).await?,
        Ok(()),
        "an exact retry after terminal admission failure must reuse the failed receipt"
    );
    let mut conflicting_failed_card = unregistered_card;
    match &mut conflicting_failed_card {
        StoredCard::Concrete(card) => card.system_card = !card.system_card,
        StoredCard::Polymorphic(_) => unreachable!(),
    }
    assert_eq!(
        deliver_card_transfer(
            &executor,
            DeliverCardTransferRequest {
                card: desert_rust::serialize_to_byte_vec(&conflicting_failed_card)?,
                ..failed_request
            },
        )
        .await?,
        Err(WorkerExecutorError::invalid_request(
            PERMISSION_CARD_TRANSFER_PAYLOAD_CONFLICT
        ))
    );
    let entries_after_failed_retry = executor
        .get_oplog(&target_agent_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        count_receipts(&entries_after_failed_retry, failed_transfer_id),
        1
    );
    let failed_receipt_index = entries_after_failed_retry
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::CardEventQueued(params)
                if matches!(
                    &params.event,
                    PublicQueuedCardEvent::TransferReceived(receipt)
                        if receipt.transfer_id == failed_transfer_id
                ) =>
            {
                Some(entry.oplog_index)
            }
            _ => None,
        })
        .expect("failed transfer must retain its durable receipt in the oplog");
    assert_eq!(
        entries_after_failed_retry
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::CardInstallFailed(params)
                    if params.queued_event_index == failed_receipt_index
            ))
            .count(),
        1,
        "retrying a terminally failed transfer must not repeat target admission"
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn pending_source_card_transfers_resume_only_after_replay_reaches_live_mode(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::base_model::oplog::{PublicQueuedCardEvent, QueuedCardEvent};
    use golem_common::model::card::{AgentCardHolder, CardHolder};
    use golem_common::model::oplog::{OplogEntry, PublicOplogEntry};

    let worker_service = EmulatedWorkerService::start(
        WorkerServiceOptions::default().accept_card_transfers_without_delivery(),
    )
    .await?;
    let overrides = TestExecutorOverrides::default().with_worker_service(&worker_service);
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let run_id = uuid::Uuid::new_v4();
    let source_agent_id = executor
        .start_agent(
            &component.id,
            agent_key!("Counter", format!("pending-transfer-source-{run_id}")),
        )
        .await?;
    let _ = get_agent_wallet_cards(&executor, &source_agent_id.agent_id).await?;
    let target_agent_id = crate::agent::keyed_agent_id(
        component.environment_id,
        &agent_key!("Counter", format!("pending-transfer-target-{run_id}")),
    );
    let source_holder = CardHolder::Agent(AgentCardHolder {
        environment_id: source_agent_id.environment_id,
        agent_id: source_agent_id.agent_id,
    });
    let target_holder = CardHolder::Agent(AgentCardHolder {
        environment_id: target_agent_id.environment_id,
        agent_id: target_agent_id.agent_id,
    });
    let card = registry_test_card();
    let pending_transfer_id = uuid::Uuid::new_v4();
    let started_transfer_id = uuid::Uuid::new_v4();
    let completed_transfer_id = uuid::Uuid::new_v4();

    let commit_count_before =
        executor.oplog_service_call_count(&source_agent_id.agent_id, "commit");
    executor
        .commit_oplog_entry_bypassing_worker_status(
            &source_agent_id.agent_id,
            OplogEntry::card_event_queued(
                None,
                Box::new(QueuedCardEvent::transfer_started_with_source(
                    pending_transfer_id,
                    card.card_id(),
                    card.clone(),
                    target_holder.clone(),
                )),
            ),
        )
        .await?;
    assert_eq!(
        executor.oplog_service_call_count(&source_agent_id.agent_id, "commit"),
        commit_count_before + 1,
        "an oplog call counter used to enforce no-commit invariants must observe commits through the Worker's oplog"
    );
    executor
        .commit_oplog_entry_bypassing_worker_status(
            &source_agent_id.agent_id,
            OplogEntry::card_event_queued(
                None,
                Box::new(QueuedCardEvent::transfer_started_with_source(
                    completed_transfer_id,
                    card.card_id(),
                    card.clone(),
                    target_holder.clone(),
                )),
            ),
        )
        .await?;
    executor
        .commit_oplog_entry_bypassing_worker_status(
            &source_agent_id.agent_id,
            OplogEntry::card_event_queued(
                None,
                Box::new(QueuedCardEvent::transfer_started_with_source(
                    started_transfer_id,
                    card.card_id(),
                    card.clone(),
                    target_holder.clone(),
                )),
            ),
        )
        .await?;
    executor
        .commit_oplog_entry_bypassing_worker_status(
            &source_agent_id.agent_id,
            OplogEntry::card_transfer_started(
                None,
                started_transfer_id,
                card.card_id(),
                source_holder.clone(),
                target_holder.clone(),
                0,
            ),
        )
        .await?;
    executor
        .commit_oplog_entry_bypassing_worker_status(
            &source_agent_id.agent_id,
            OplogEntry::card_transfer_started(
                None,
                completed_transfer_id,
                card.card_id(),
                source_holder,
                target_holder.clone(),
                0,
            ),
        )
        .await?;
    let pre_recovery_index = executor
        .commit_oplog_entry_bypassing_worker_status(
            &source_agent_id.agent_id,
            OplogEntry::card_transfer_confirmed(
                None,
                completed_transfer_id,
                card.card_id(),
                card.card_id(),
                target_holder,
            ),
        )
        .await?;
    assert!(worker_service.card_transfers().is_empty());

    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let _ = get_agent_wallet_cards(&executor, &source_agent_id.agent_id).await?;

    assert_eq!(
        worker_service.card_transfers(),
        [pending_transfer_id, started_transfer_id].map(|transfer_id| RecordedCardTransfer {
            target_agent_id: target_agent_id.agent_id,
            environment_id: context.default_environment_id,
            transfer_id,
            source_card_id: card.card_id(),
            card: card.clone(),
        }),
        "only unconfirmed source transfers should be delivered after replay"
    );

    let entries = executor
        .get_oplog(&source_agent_id, OplogIndex::INITIAL)
        .await?;
    for transfer_id in [
        pending_transfer_id,
        started_transfer_id,
        completed_transfer_id,
    ] {
        assert_eq!(
            entries
                .iter()
                .filter(|entry| matches!(
                    &entry.entry,
                    PublicOplogEntry::CardEventQueued(params)
                        if matches!(
                            &params.event,
                            PublicQueuedCardEvent::TransferStarted(transfer)
                                if transfer.transfer_id == transfer_id
                        )
                ))
                .count(),
            1,
            "recovery must not duplicate the queued source retry payload"
        );
        assert_eq!(
            entries
                .iter()
                .filter(|entry| matches!(
                    &entry.entry,
                    PublicOplogEntry::CardTransferStarted(transfer)
                        if transfer.transfer_id == transfer_id
                ))
                .count(),
            1,
            "recovery must append at most one source intent"
        );
        assert_eq!(
            entries
                .iter()
                .filter(|entry| matches!(
                    &entry.entry,
                    PublicOplogEntry::CardTransferConfirmed(transfer)
                        if transfer.transfer_id == transfer_id
                ))
                .count(),
            1,
            "recovery must append at most one source confirmation"
        );
    }

    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let _ = get_agent_wallet_cards(&executor, &source_agent_id.agent_id).await?;
    assert_eq!(
        worker_service.card_transfers().len(),
        2,
        "a confirmed source transfer must not be delivered on a later replay"
    );

    executor
        .revert(
            &source_agent_id,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: pre_recovery_index,
            }),
        )
        .await?;
    let _ = get_agent_wallet_cards(&executor, &source_agent_id.agent_id).await?;
    assert_eq!(
        worker_service.card_transfers().len(),
        2,
        "reverting source terminal entries must preserve the externally completed transfer"
    );

    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let _ = get_agent_wallet_cards(&executor, &source_agent_id.agent_id).await?;
    assert_eq!(
        worker_service.card_transfers().len(),
        2,
        "a source revert followed by replay must not redeliver completed transfers"
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn pending_source_card_transfer_boundary_reads_no_oplog_entry(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::base_model::oplog::QueuedCardEvent;
    use golem_common::model::Timestamp;
    use golem_common::model::card::{AgentCardHolder, CardHolder};
    use golem_common::model::oplog::{LogLevel, OplogEntry, PublicOplogEntry};

    // The old boundary read every entry from the queued transfer to the end of the oplog, so its
    // cost grew with these entries.
    const ENTRIES_AFTER_QUEUED_TRANSFER: u64 = 50;

    let worker_service = EmulatedWorkerService::start(
        WorkerServiceOptions::default().accept_card_transfers_without_delivery(),
    )
    .await?;
    let overrides = TestExecutorOverrides::default().with_worker_service(&worker_service);
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let run_id = uuid::Uuid::new_v4();
    let source_agent_id = executor
        .start_agent(
            &component.id,
            agent_key!("Counter", format!("boundary-transfer-source-{run_id}")),
        )
        .await?;
    let _ = get_agent_wallet_cards(&executor, &source_agent_id.agent_id).await?;
    let target_agent_id = crate::agent::keyed_agent_id(
        component.environment_id,
        &agent_key!("Counter", format!("boundary-transfer-target-{run_id}")),
    );
    let target_holder = CardHolder::Agent(AgentCardHolder {
        environment_id: target_agent_id.environment_id,
        agent_id: target_agent_id.agent_id,
    });
    let card = registry_test_card();
    let transfer_id = uuid::Uuid::new_v4();

    executor
        .add_and_commit_oplog_entry(
            &source_agent_id.agent_id,
            OplogEntry::card_event_queued(
                None,
                Box::new(QueuedCardEvent::transfer_started_with_source(
                    transfer_id,
                    card.card_id(),
                    card.clone(),
                    target_holder,
                )),
            ),
        )
        .await?;
    for index in 0..ENTRIES_AFTER_QUEUED_TRANSFER {
        executor
            .add_and_commit_oplog_entry(
                &source_agent_id.agent_id,
                OplogEntry::Log {
                    timestamp: Timestamp::now_utc(),
                    parent_start_index: None,
                    level: LogLevel::Info,
                    context: String::new(),
                    message: format!("after queued transfer {index}"),
                    trace_context: None,
                },
            )
            .await?;
    }
    assert!(worker_service.card_transfers().is_empty());

    // The next boundary starts, delivers and confirms the pending transfer. It must take the
    // progress of the transfer from the status, not from the entries after the queued event.
    let entries_read_before = executor.oplog_entries_read(&source_agent_id.agent_id);
    let _ = get_agent_wallet_cards(&executor, &source_agent_id.agent_id).await?;
    let entries_read = executor.oplog_entries_read(&source_agent_id.agent_id) - entries_read_before;

    assert_eq!(worker_service.card_transfers().len(), 1);
    let entries = executor
        .get_oplog(&source_agent_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::CardTransferConfirmed(transfer)
                    if transfer.transfer_id == transfer_id
            ))
            .count(),
        1
    );
    assert_eq!(
        entries_read, 0,
        "the wallet read, whose card event boundary prepares and confirms the pending source \
         transfer, read {entries_read} oplog entries"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("4m")]
async fn pending_self_card_transfer_recovery_does_not_deadlock(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::base_model::oplog::{PublicQueuedCardEvent, QueuedCardEvent};
    use golem_common::model::card::{AgentCardHolder, CardHolder};
    use golem_common::model::oplog::{OplogEntry, PublicOplogEntry};

    let worker_service = EmulatedWorkerService::start(
        WorkerServiceOptions::default().record_card_transfer_attempts(),
    )
    .await?;
    let overrides = TestExecutorOverrides::default().with_worker_service(&worker_service);
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let source_agent_id = executor
        .start_agent(
            &component.id,
            agent_key!(
                "Counter",
                format!("pending-self-transfer-{}", uuid::Uuid::new_v4())
            ),
        )
        .await?;
    let _ = get_agent_wallet_cards(&executor, &source_agent_id.agent_id).await?;

    let transfer_id = uuid::Uuid::new_v4();
    let card = registry_test_card();
    let self_holder = CardHolder::Agent(AgentCardHolder {
        environment_id: source_agent_id.environment_id,
        agent_id: source_agent_id.agent_id,
    });
    executor
        .commit_oplog_entry_bypassing_worker_status(
            &source_agent_id.agent_id,
            OplogEntry::card_event_queued(
                None,
                Box::new(QueuedCardEvent::transfer_started_with_source(
                    transfer_id,
                    card.card_id(),
                    card.clone(),
                    self_holder,
                )),
            ),
        )
        .await?;

    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    tokio::time::timeout(
        Duration::from_secs(30),
        get_agent_wallet_cards(&executor, &source_agent_id.agent_id),
    )
    .await
    .map_err(|_| anyhow!("pending self-transfer recovery deadlocked"))??;

    assert_eq!(worker_service.card_transfers().len(), 1);
    let entries = executor
        .get_oplog(&source_agent_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::CardEventQueued(params)
                    if matches!(
                        &params.event,
                        PublicQueuedCardEvent::TransferReceived(receipt)
                            if receipt.transfer_id == transfer_id
                    )
            ))
            .count(),
        1
    );
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::CardTransferred(transfer)
                    if transfer.transfer_id == transfer_id
            ))
            .count(),
        1
    );
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::CardTransferConfirmed(transfer)
                    if transfer.transfer_id == transfer_id
            ))
            .count(),
        1
    );

    Ok(())
}

#[test]
#[tracing::instrument]
#[timeout("8m")]
async fn lost_card_transfer_response_converges_after_source_and_target_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::base_model::oplog::{PublicQueuedCardEvent, QueuedCardEvent};
    use golem_common::model::card::{AgentCardHolder, CardHolder};
    use golem_common::model::oplog::{OplogEntry, PublicOplogEntry};

    let transfer_id = uuid::Uuid::new_v4();
    let worker_service = EmulatedWorkerService::start(
        WorkerServiceOptions::default().record_card_transfer_attempts(),
    )
    .await?;
    worker_service.lose_response_of_card_transfer(transfer_id);
    let overrides = TestExecutorOverrides::default().with_worker_service(&worker_service);
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let run_id = uuid::Uuid::new_v4();
    let source_agent_id = executor
        .start_agent(
            &component.id,
            agent_key!("Counter", format!("lost-response-source-{run_id}")),
        )
        .await?;
    let target_agent_id = executor
        .start_agent(
            &component.id,
            agent_key!("Counter", format!("lost-response-target-{run_id}")),
        )
        .await?;
    let _ = get_agent_wallet_cards(&executor, &source_agent_id.agent_id).await?;
    let _ = get_agent_wallet_cards(&executor, &target_agent_id.agent_id).await?;

    let card = registry_test_card();
    let target_holder = CardHolder::Agent(AgentCardHolder {
        environment_id: target_agent_id.environment_id,
        agent_id: target_agent_id.agent_id,
    });
    let source_holder = CardHolder::Agent(AgentCardHolder {
        environment_id: source_agent_id.environment_id,
        agent_id: source_agent_id.agent_id,
    });
    executor
        .commit_oplog_entry_bypassing_worker_status(
            &source_agent_id.agent_id,
            OplogEntry::card_event_queued(
                None,
                Box::new(QueuedCardEvent::transfer_started_with_source(
                    transfer_id,
                    card.card_id(),
                    card.clone(),
                    target_holder.clone(),
                )),
            ),
        )
        .await?;
    executor
        .commit_oplog_entry_bypassing_worker_status(
            &source_agent_id.agent_id,
            OplogEntry::card_transfer_started(
                None,
                transfer_id,
                card.card_id(),
                source_holder,
                target_holder,
                0,
            ),
        )
        .await?;

    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let first_recovery_error = get_agent_wallet_cards(&executor, &source_agent_id.agent_id)
        .await
        .expect_err("losing the target response must leave source recovery pending");
    assert!(
        format!("{first_recovery_error:#}").contains("simulated lost card-transfer response"),
        "unexpected source recovery failure: {first_recovery_error:#}"
    );
    let _ = get_agent_wallet_cards(&executor, &target_agent_id.agent_id).await?;

    let expected_transfer = RecordedCardTransfer {
        target_agent_id: target_agent_id.agent_id,
        environment_id: context.default_environment_id,
        transfer_id,
        source_card_id: card.card_id(),
        card: card.clone(),
    };
    assert_eq!(
        worker_service.card_transfers(),
        vec![expected_transfer.clone()],
        "the first replay retry must reach the target before its response is lost"
    );
    let source_entries = executor
        .get_oplog(&source_agent_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        source_entries
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::CardTransferConfirmed(transfer)
                    if transfer.transfer_id == transfer_id
            ))
            .count(),
        0,
        "the source must not confirm a transfer whose success response was lost"
    );
    let target_entries = executor
        .get_oplog(&target_agent_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        target_entries
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::CardEventQueued(params)
                    if matches!(
                        &params.event,
                        PublicQueuedCardEvent::TransferReceived(receipt)
                            if receipt.transfer_id == transfer_id
                    )
            ))
            .count(),
        1,
        "the target must durably retain the delivery whose response was lost"
    );
    assert_eq!(
        target_entries
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::CardTransferred(transfer)
                    if transfer.transfer_id == transfer_id
            ))
            .count(),
        1,
        "target admission must complete exactly once before both sides restart"
    );

    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let _ = get_agent_wallet_cards(&executor, &source_agent_id.agent_id).await?;
    let _ = get_agent_wallet_cards(&executor, &target_agent_id.agent_id).await?;
    assert_eq!(
        worker_service.card_transfers(),
        vec![expected_transfer.clone(), expected_transfer],
        "source recovery must retry the exact durable transfer payload"
    );

    let source_entries = executor
        .get_oplog(&source_agent_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        source_entries
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::CardEventQueued(params)
                    if matches!(
                        &params.event,
                        PublicQueuedCardEvent::TransferStarted(transfer)
                            if transfer.transfer_id == transfer_id
                    )
            ))
            .count(),
        1
    );
    assert_eq!(
        source_entries
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::CardTransferStarted(transfer)
                    if transfer.transfer_id == transfer_id
            ))
            .count(),
        1
    );
    assert_eq!(
        source_entries
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::CardTransferConfirmed(transfer)
                    if transfer.transfer_id == transfer_id
            ))
            .count(),
        1
    );
    let target_entries = executor
        .get_oplog(&target_agent_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        target_entries
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::CardEventQueued(params)
                    if matches!(
                        &params.event,
                        PublicQueuedCardEvent::TransferReceived(receipt)
                            if receipt.transfer_id == transfer_id
                    )
            ))
            .count(),
        1
    );
    assert_eq!(
        target_entries
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::CardTransferred(transfer)
                    if transfer.transfer_id == transfer_id
            ))
            .count(),
        1
    );

    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let _ = get_agent_wallet_cards(&executor, &source_agent_id.agent_id).await?;
    let _ = get_agent_wallet_cards(&executor, &target_agent_id.agent_id).await?;
    assert_eq!(
        worker_service.card_transfers().len(),
        2,
        "the confirmed source transfer must remain terminal on later replay"
    );

    Ok(())
}
