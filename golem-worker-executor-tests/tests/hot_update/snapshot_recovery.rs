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
use pretty_assertions::{assert_eq, assert_ne};
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("agent_update_v1")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_update_v2")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_counters")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("http_update_effect")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("constructor_parameter_echo")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

#[test]
#[timeout("120s")]
async fn gol838_save_hook_mutations_publish_owner_wallet_before_snapshot(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::card::{
        Card, CardId, CardManagedByRuntimeDerived, PolymorphicPermissionPattern, StoredCard,
        parse_permission_fields, parse_polymorphic_permission,
    };
    use golem_schema::model::CardId as SchemaCardId;
    use golem_worker_executor::services::card::CardService;

    for revoke in [false, true] {
        let context = TestContext::new(last_unique_id);
        let service = Arc::new(SaveHookCardService::default());
        let worker_service = EmulatedWorkerService::start(
            WorkerServiceOptions::default().accept_card_transfers_without_delivery(),
        )
        .await?;
        let overrides = TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.oplog.default_snapshotting = SnapshotPolicy::EveryNInvocation { count: 1 };
            })),
            create_card_service: Some(Arc::new({
                let service = service.clone();
                move || service.clone()
            })),
            ..Default::default()
        }
        // This proves source-side transfer, not target-side delivery.
        .with_worker_service(&worker_service);
        let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
        let component = executor
            .component_dep(&context.default_environment_id, agent_update_v1)
            .update_agent_provision_config("WalletSnapshotProbe", |config| {
                let grants = &mut config.initial_permissions.lower_bound.positive;
                grants.retain(|grant| !matches!(grant, PolymorphicPermissionPattern::Config(_)));
                grants.push(
                    parse_polymorphic_permission("config(?agent) @ * : read : control").unwrap(),
                );
                // The save hook revokes the queued card, or installs it into the target.
                let card_verb = if revoke { "revoke" } else { "install" };
                grants.push(
                    parse_polymorphic_permission(&format!("card(*) @ * : {card_verb} : *"))
                        .unwrap(),
                );
            })
            .store()
            .await?;
        let agent = agent_key!("WalletSnapshotProbe", format!("save-hook-{revoke}"));
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        let card_id = CardId::new();
        let schema_id = SchemaCardId { uuid: card_id.0 };
        executor
            .invoke_and_await_agent(&component, &agent, "observe", data_value!(schema_id))
            .await?;
        executor
            .wait_for_snapshot_after(&worker, OplogIndex::INITIAL, SETTLE_TIMEOUT)
            .await?;
        let card = StoredCard::Concrete(Card {
            card_id,
            parent_ids: Vec::new(),
            lower_positive: vec![
                parse_permission_fields("config", "*/*/*/*/*", "*", "read", "probe").unwrap(),
            ],
            lower_negative: Vec::new(),
            upper_positive: Vec::new(),
            upper_negative: Vec::new(),
            created_at: jiff::Timestamp::now(),
            expires_at: None,
            system_card: false,
            managed_by: None,
        });
        service
            .create_runtime_card(
                card.clone(),
                CardManagedByRuntimeDerived {
                    environment_id: context.default_environment_id,
                    agent_id: worker.agent_id,
                    invocation_key: golem_common::model::InvocationId(uuid::Uuid::new_v4()),
                    oplog_index: OplogIndex::INITIAL,
                },
            )
            .await?;
        executor.queue_card_install(&worker.agent_id, card).await?;
        // A transfer reaches only an existing agent, so the target exists before the change.
        let target = if revoke {
            None
        } else {
            Some(
                executor
                    .start_agent(&component.id, agent_key!("WalletSnapshotProbe", "target"))
                    .await?
                    .agent_id,
            )
        };
        executor
            .invoke_and_await_agent(
                &component,
                &agent,
                "arm_snapshot_change",
                data_value!(schema_id, target),
            )
            .await?;
        let before = last_start_of(&executor, &worker, "arm_snapshot_change").await?;
        let snapshot_index = executor
            .wait_for_snapshot_after(&worker, before, SETTLE_TIMEOUT)
            .await?;
        let entries = executor.stored_oplog(&worker.agent_id).await;
        let OplogEntry::Snapshot {
            active_cards,
            wallet_generation,
            ..
        } = &entries[snapshot_index.as_u64() as usize - 1]
        else {
            panic!("expected snapshot")
        };
        assert!(!active_cards.iter().any(|card| card.card_id() == card_id));
        assert_eq!(*wallet_generation, 2);
        assert_eq!(
            entries
                .iter()
                .filter(|entry| match entry {
                    OplogEntry::CardRevokedCascade {
                        revoked_card_ids,
                        local_wallet_generation,
                        ..
                    } if revoke => {
                        assert_eq!(*local_wallet_generation, 2);
                        revoked_card_ids == &[card_id]
                    }
                    OplogEntry::CardTransferStarted {
                        card_id: transferred_card_id,
                        source_wallet_generation,
                        ..
                    } if !revoke => {
                        assert_eq!(*source_wallet_generation, 2);
                        *transferred_card_id == card_id
                    }
                    _ => false,
                })
                .count(),
            1
        );
        let observed = executor
            .invoke_and_await_agent(&component, &agent, "observe", data_value!(schema_id))
            .await?
            .into_typed::<(bool, u64, bool, bool)>()?;
        assert_eq!(observed, (false, 2, true, true));
        let observed_start = last_start_of(&executor, &worker, "observe").await?;
        executor
            .wait_for_snapshot_after(&worker, observed_start, SETTLE_TIMEOUT)
            .await?;
        executor.shutdown_and_wait_for_invocation_loops().await?;
        let executor = start_with_overrides(deps, &context, overrides).await?;
        let mut events = executor.capture_output(&worker).await?;
        let recovered = executor
            .invoke_and_await_agent(&component, &agent, "observe", data_value!(schema_id))
            .await?
            .into_typed::<(bool, u64, bool, bool)>()?;
        assert_eq!(recovered, (false, 2, true, true));
        assert_snapshot_recovery_loaded(&mut events).await;
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum AutomaticSnapshotLoadFailure {
    InvalidEntry,
    PayloadDownload,
}

async fn manual_update_with_periodic_snapshot(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    agent_update_v1: &PrecompiledComponent,
) -> anyhow::Result<(ComponentDto, OwnedAgentId, OplogIndex)> {
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let initial = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(initial.into_typed::<u32>()?, 0);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .manual_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    executor
        .wait_for_component_revision(
            &worker_id,
            updated_component.revision,
            Duration::from_secs(30),
        )
        .await?;

    // The manual snapshot contains v1's marker, even though the new component saves marker 2.
    let restored = executor
        .invoke_and_await_agent(
            &updated_component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(restored.into_typed::<u32>()?, 1);
    let result = executor
        .invoke_and_await_agent(
            &updated_component,
            &agent_id,
            "revision_two_only",
            data_value!(),
        )
        .await?;
    assert_eq!(result.into_typed::<u32>()?, 2);

    let snapshot_index = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
            let update_position = oplog
                .iter()
                .rposition(|entry| matches!(entry.entry, PublicOplogEntry::SuccessfulUpdate(_)))
                .unwrap();
            if let Some(snapshot) = oplog[update_position + 1..]
                .iter()
                .find(|entry| matches!(entry.entry, PublicOplogEntry::Snapshot(_)))
            {
                return anyhow::Ok(snapshot.oplog_index);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    Ok((updated_component, worker_id, snapshot_index))
}

#[test]
#[timeout("120s")]
async fn snapshot_only_recovery_reconciles_memory_before_subsequent_growth(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    with_snapshot_store(|store| async move {
        let files = AgentFiles::Snapshotted(store);
        let context = TestContext::new(last_unique_id);
        let executor = files
            .start(
                deps,
                &context,
                SnapshotPolicy::EveryNInvocation { count: 1 },
            )
            .await?;
        let component = executor
            .component_dep(&context.default_environment_id, agent_update_v1)
            .store()
            .await?;
        let agent_id = agent_key!("SnapshotUpdateTest");
        let worker_id = executor
            .start_agent(&component.id, agent_id.clone())
            .await?;

        // The file survives in the filesystem snapshot, but its transient input allocation does
        // not belong to the application snapshot. Recovery must replace this larger requirement.
        executor
            .invoke_and_await_agent(
                &component,
                &agent_id,
                "write_file",
                data_value!("/large-input".to_string(), "a".repeat(8 * 1024 * 1024)),
            )
            .await?;
        let write_start = last_start_of(&executor, &worker_id, "write_file").await?;
        let snapshot_index = executor
            .wait_for_snapshot_after(&worker_id, write_start, SETTLE_TIMEOUT)
            .await?;
        let before = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        assert!(
            before
                .iter()
                .all(|entry| entry.oplog_index <= snapshot_index
                    || !matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
        );
        let saved = executor
            .get_worker_metadata(&worker_id)
            .await?
            .total_linear_memory_size;
        assert!(saved >= 8 * 1024 * 1024);
        drop(executor);

        // Disable new snapshots so that the second restart exercises the ordinary replay suffix.
        let executor = files
            .start(deps, &context, SnapshotPolicy::Disabled)
            .await?;
        let mut events = executor.capture_output(&worker_id).await?;
        let restored = executor
            .invoke_and_await_agent(
                &component,
                &agent_id,
                "loaded_snapshot_revision",
                data_value!(),
            )
            .await?;
        assert_eq!(restored.into_typed::<u32>()?, 1);
        assert_snapshot_recovery_loaded(&mut events).await;
        let fresh_start = last_start_of(&executor, &worker_id, "loaded_snapshot_revision").await?;
        let recovered = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        let baseline = recovered
            .iter()
            .filter(|entry| entry.oplog_index > snapshot_index && entry.oplog_index < fresh_start)
            .rev()
            .find_map(|entry| match &entry.entry {
                PublicOplogEntry::MemorySizeReconciled(params) => Some(params.bytes),
                _ => None,
            })
            .expect("snapshot reconstruction must persist its allocation before fresh work starts");
        assert!(
            baseline > 0 && baseline < saved,
            "baseline={baseline}, saved={saved}"
        );
        assert_eq!(
            executor
                .get_worker_metadata(&worker_id)
                .await?
                .total_linear_memory_size,
            baseline
        );

        executor
            .invoke_and_await_agent(
                &component,
                &agent_id,
                "write_file",
                data_value!("/large-input".to_string(), "b".repeat(16 * 1024 * 1024)),
            )
            .await?;
        let grown = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        let growth: u64 = grown
            .iter()
            .filter(|entry| entry.oplog_index > fresh_start)
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::GrowMemory(params) => Some(params.delta),
                _ => None,
            })
            .sum();
        assert!(
            growth > 0,
            "fresh allocation must record growth after the snapshot baseline"
        );
        assert_eq!(
            executor
                .get_worker_metadata(&worker_id)
                .await?
                .total_linear_memory_size,
            baseline + growth
        );
        drop(executor);

        let executor = files
            .start(deps, &context, SnapshotPolicy::Disabled)
            .await?;
        let mut events = executor.capture_output(&worker_id).await?;
        let restored = executor
            .invoke_and_await_agent(
                &component,
                &agent_id,
                "loaded_snapshot_revision",
                data_value!(),
            )
            .await?;
        assert_eq!(restored.into_typed::<u32>()?, 1);
        assert_snapshot_recovery_loaded(&mut events).await;
        let replayed = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        let replayed_growth: u64 = replayed
            .iter()
            .filter(|entry| entry.oplog_index > fresh_start)
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::GrowMemory(params) => Some(params.delta),
                _ => None,
            })
            .sum();
        assert_eq!(
            replayed_growth, growth,
            "replay must not record additive growth for old work"
        );
        let file = executor
            .invoke_and_await_agent(
                &component,
                &agent_id,
                "read_file",
                data_value!("/large-input".to_string()),
            )
            .await?;
        assert_eq!(
            file.into_typed::<Option<String>>()?,
            Some("b".repeat(16 * 1024 * 1024))
        );
        Ok(())
    })
    .await
}

#[test]
#[timeout("120s")]
async fn manual_periodic_snapshot_valid_tail_recovers(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let policy = SnapshotPolicy::EveryNInvocation { count: 2 };
    let executor = start_with_snapshot_policy(deps, &context, policy.clone()).await?;
    let (component, worker_id, snapshot_index) =
        manual_update_with_periodic_snapshot(&executor, &context, agent_update_v1).await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let tail = executor
        .invoke_and_await_agent(&component, &agent_id, "revision_two_only", data_value!())
        .await?;
    assert_eq!(tail.into_typed::<u32>()?, 2);
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog
            .iter()
            .rfind(|entry| matches!(entry.entry, PublicOplogEntry::Snapshot(_)))
            .unwrap()
            .oplog_index,
        snapshot_index
    );
    assert!(oplog.iter().any(|entry| entry.oplog_index > snapshot_index
        && matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_))));
    drop(executor);

    let executor = start_with_snapshot_policy(deps, &context, policy).await?;
    let mut events = executor.capture_output(&worker_id).await?;
    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(result.into_typed::<u32>()?, 2);
    assert_snapshot_recovery_loaded(&mut events).await;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 1, 0));
    Ok(())
}

#[test]
#[timeout("120s")]
async fn manual_periodic_snapshot_result_divergence_uses_manual_baseline(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let policy = SnapshotPolicy::EveryNInvocation { count: 2 };
    let executor = start_with_snapshot_policy(deps, &context, policy.clone()).await?;
    let (component, worker_id, snapshot_index) =
        manual_update_with_periodic_snapshot(&executor, &context, agent_update_v1).await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let tail = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(tail.into_typed::<u32>()?, 1);
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog
            .iter()
            .rfind(|entry| matches!(entry.entry, PublicOplogEntry::Snapshot(_)))
            .unwrap()
            .oplog_index,
        snapshot_index
    );
    assert!(oplog.iter().any(|entry| entry.oplog_index > snapshot_index
        && matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_))));
    drop(executor);

    let executor = start_with_snapshot_policy(deps, &context, policy).await?;
    let mut events = executor.capture_output(&worker_id).await?;
    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await;
    let loaded_index = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = events.recv().await {
            match AgentEvent::try_from(event) {
                Ok(AgentEvent::SnapshotRecoverySucceeded { snapshot_index, .. }) => {
                    return snapshot_index;
                }
                Ok(AgentEvent::SnapshotRecoveryFailed { error, .. }) => {
                    panic!("The periodic snapshot must load before its result diverges: {error}");
                }
                _ => {}
            }
        }
        panic!("Missing snapshot load success before result divergence");
    })
    .await?;
    assert_eq!(loaded_index, snapshot_index);
    assert!(
        result.is_ok(),
        "Result divergence after snapshot {snapshot_index} must retry the valid manual baseline: {result:?}"
    );
    assert_eq!(result?.into_typed::<u32>()?, 1);
    let failed_index = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = events.recv().await {
            if let Ok(AgentEvent::SnapshotRecoveryFailed {
                snapshot_index,
                error,
                ..
            }) = AgentEvent::try_from(event)
            {
                assert!(error.contains("loaded_snapshot_revision"), "{error}");
                return snapshot_index;
            }
        }
        panic!("Missing periodic snapshot rejection");
    })
    .await?;
    assert_eq!(failed_index, snapshot_index);
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 1, 0));
    Ok(())
}

async fn assert_manual_periodic_snapshot_rejection(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_update_v1: &PrecompiledComponent,
    newer_snapshot: bool,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let config = OplogConfig {
        default_snapshotting: SnapshotPolicy::EveryNInvocation { count: 2 },
        ..Default::default()
    };
    let executor =
        start_customized(deps, &context, None, None, None, None, Some(config.clone())).await?;
    let (component, worker_id, rejected_index) =
        manual_update_with_periodic_snapshot(&executor, &context, agent_update_v1).await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    executor
        .return_empty_snapshot_payload(&worker_id.agent_id, rejected_index)
        .await?;
    let owned = OwnedAgentId::new(context.default_environment_id, &worker_id.agent_id);
    tokio::time::timeout(Duration::from_secs(10), async {
        while !executor.stop_worker_if_idle(&owned).await? {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        anyhow::Ok(())
    })
    .await??;
    let mut events = executor.capture_output(&worker_id).await?;
    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "revision_two_only", data_value!())
        .await?;
    assert_eq!(result.into_typed::<u32>()?, 2);
    assert_snapshot_recovery_failed(&mut events, "load-snapshot returned error").await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = events.recv().await {
            if let Ok(AgentEvent::InvocationFinished { function, .. }) = AgentEvent::try_from(event)
                && function == "revision_two_only"
            {
                return;
            }
        }
        panic!("Missing live invocation completion after fallback");
    })
    .await?;

    let expected_snapshot = if newer_snapshot {
        let result = executor
            .invoke_and_await_agent(&component, &agent_id, "revision_two_only", data_value!())
            .await?;
        assert_eq!(result.into_typed::<u32>()?, 2);
        let new_index = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
                if let Some(entry) = oplog.iter().find(|entry| {
                    entry.oplog_index > rejected_index
                        && matches!(entry.entry, PublicOplogEntry::Snapshot(_))
                }) {
                    return anyhow::Ok(entry.oplog_index);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await??;
        let owned = OwnedAgentId::new(context.default_environment_id, &worker_id.agent_id);
        tokio::time::timeout(Duration::from_secs(10), async {
            while !executor.stop_worker_if_idle(&owned).await? {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            anyhow::Ok(())
        })
        .await??;
        Some(new_index)
    } else {
        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        assert_eq!(
            oplog
                .iter()
                .rfind(|entry| matches!(entry.entry, PublicOplogEntry::Snapshot(_)))
                .unwrap()
                .oplog_index,
            rejected_index
        );
        None
    };
    let executor = if newer_snapshot {
        executor
    } else {
        drop(executor);
        start_customized(deps, &context, None, None, None, None, Some(config)).await?
    };
    let mut events = if newer_snapshot {
        events
    } else {
        drop(events);
        executor.capture_output(&worker_id).await?
    };
    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "revision_two_only", data_value!())
        .await?;
    assert_eq!(result.into_typed::<u32>()?, 2);
    let selected_index = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = events.recv().await {
            match AgentEvent::try_from(event) {
                Ok(AgentEvent::SnapshotRecoverySucceeded { snapshot_index, .. }) => {
                    return snapshot_index;
                }
                Ok(AgentEvent::SnapshotRecoveryFailed { error, .. }) => {
                    panic!("Unexpected recovery failure: {error}")
                }
                _ => {}
            }
        }
        panic!("Missing recovery event");
    })
    .await?;
    match expected_snapshot {
        Some(expected) => assert_eq!(
            selected_index, expected,
            "A newer snapshot must be eligible after successful live execution and unload"
        ),
        None => assert_ne!(
            selected_index, rejected_index,
            "Executor restart selected the rejected periodic snapshot again"
        ),
    }
    Ok(())
}

#[test]
#[timeout("120s")]
async fn manual_periodic_snapshot_rejection_survives_executor_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_manual_periodic_snapshot_rejection(last_unique_id, deps, agent_update_v1, false).await
}

#[test]
#[timeout("120s")]
async fn manual_periodic_snapshot_rejection_allows_newer_snapshot_after_unload(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_manual_periodic_snapshot_rejection(last_unique_id, deps, agent_update_v1, true).await
}

#[test]
#[timeout("120s")]
async fn manual_periodic_snapshot_failed_manual_baseline_returns_error_without_looping(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let config = OplogConfig {
        default_snapshotting: SnapshotPolicy::EveryNInvocation { count: 2 },
        ..Default::default()
    };
    let executor = start_customized(deps, &context, None, None, None, None, Some(config)).await?;
    let (component, worker_id, periodic_index) =
        manual_update_with_periodic_snapshot(&executor, &context, agent_update_v1).await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let manual_index = oplog
        .iter()
        .find(|entry| matches!(entry.entry, PublicOplogEntry::PendingUpdate(_)))
        .unwrap()
        .oplog_index;
    executor
        .return_empty_snapshot_payload(&worker_id.agent_id, periodic_index)
        .await?;
    executor
        .return_empty_snapshot_payload(&worker_id.agent_id, manual_index)
        .await?;
    let owned = OwnedAgentId::new(context.default_environment_id, &worker_id.agent_id);
    tokio::time::timeout(Duration::from_secs(10), async {
        while !executor.stop_worker_if_idle(&owned).await? {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        anyhow::Ok(())
    })
    .await??;

    let mut events = executor.capture_output(&worker_id).await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let invocation =
        executor.invoke_and_await_agent(&component, &agent_id, "revision_two_only", data_value!());
    tokio::pin!(invocation);
    let mut manual_failures = 0;
    let mut periodic_failures = 0;
    let outcome = tokio::time::timeout(Duration::from_secs(15), async {
        let mut outcome = None;
        loop {
            // Invocation responses and captured events use independent transports.
            if periodic_failures > 0 && manual_failures > 0
                && let Some(result) = outcome.take()
            {
                break result;
            }
            tokio::select! {
                biased;
                event = events.recv() => {
                    let event = event.expect("Recovery event stream ended before both failures arrived");
                    if let Ok(AgentEvent::SnapshotRecoveryFailed { snapshot_index, error, .. }) = AgentEvent::try_from(event) {
                        if snapshot_index == periodic_index {
                            periodic_failures += 1;
                        } else {
                            assert_eq!(snapshot_index, manual_index);
                            manual_failures += 1;
                            assert!(manual_failures <= 1, "Manual baseline {manual_index} was retried after its load failed: {error}");
                        }
                    }
                }
                result = &mut invocation, if outcome.is_none() => outcome = Some(result),
            }
        }
    }).await.expect("Recovery must return the manual snapshot load failure rather than retry forever");
    let error = outcome.expect_err("Both snapshot payloads are invalid");
    let details = format!("{error:#}");
    assert!(details.contains("Snapshot is empty"), "{details}");
    assert!(details.contains(&manual_index.to_string()), "{details}");
    assert!(!details.contains("PreviousInvocationFailed"), "{details}");
    assert_eq!(periodic_failures, 1);
    assert_eq!(manual_failures, 1);
    Ok(())
}

#[test]
#[timeout("120s")]
async fn manual_periodic_snapshot_temporary_download_failure_is_retryable_on_cached_worker(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let policy = SnapshotPolicy::EveryNInvocation { count: 2 };
    let executor = start_with_snapshot_policy(deps, &context, policy).await?;
    let (component, worker_id, periodic_index) =
        manual_update_with_periodic_snapshot(&executor, &context, agent_update_v1).await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let manual_index = oplog
        .iter()
        .find(|entry| matches!(entry.entry, PublicOplogEntry::PendingUpdate(_)))
        .unwrap()
        .oplog_index;
    executor
        .return_empty_snapshot_payload(&worker_id.agent_id, manual_index)
        .await?;
    executor.fail_snapshot_download_once(&worker_id.agent_id, periodic_index);

    let owned = OwnedAgentId::new(context.default_environment_id, &worker_id.agent_id);
    tokio::time::timeout(Duration::from_secs(10), async {
        while !executor.stop_worker_if_idle(&owned).await? {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        anyhow::Ok(())
    })
    .await??;

    let agent_id = agent_key!("SnapshotUpdateTest");
    let mut events = executor.capture_output(&worker_id).await?;
    let first = executor
        .invoke_and_await_agent(&component, &agent_id, "revision_two_only", data_value!())
        .await;
    let details = format!(
        "{:#}",
        first.expect_err("The periodic download and manual snapshot load must both fail")
    );
    assert!(details.contains("Snapshot is empty"), "{details}");
    assert!(details.contains(&manual_index.to_string()), "{details}");
    assert_snapshot_recovery_failed(&mut events, "Failed to download snapshot payload").await;
    assert_snapshot_recovery_failed(&mut events, "load-snapshot returned error").await;

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::Error(params)
                    if params.kind == OplogErrorKind::Recovery
            ))
            .count(),
        1,
        "The failed startup must append one durable recovery error"
    );
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::RecoverySucceeded(_)))
            .count(),
        0,
        "Recovery must remain unresolved until a startup succeeds"
    );
    assert!(
        executor.worker_is_cached(&owned).await,
        "The second logical startup must reuse the same cached Worker"
    );

    tokio::time::timeout(Duration::from_secs(10), async {
        while executor.worker_is_loaded(&owned).await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    // The unavailable periodic snapshot is retryable, but this startup ultimately failed on the
    // invalid manual baseline, so explicitly force the next attempt after fixing that baseline.
    executor.resume(&worker_id, true).await?;

    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(result.into_typed::<u32>()?, 2);
    let loaded_index = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = events.recv().await {
            match AgentEvent::try_from(event) {
                Ok(AgentEvent::SnapshotRecoverySucceeded { snapshot_index, .. }) => {
                    return snapshot_index;
                }
                Ok(AgentEvent::SnapshotRecoveryFailed { error, .. }) => {
                    panic!("The healthy periodic snapshot must be retried: {error}")
                }
                _ => {}
            }
        }
        panic!("Missing snapshot recovery success");
    })
    .await?;
    assert_eq!(loaded_index, periodic_index);

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::Error(params)
                    if params.kind == OplogErrorKind::Recovery
            ))
            .count(),
        1,
        "Successful recovery must retain the failure history"
    );
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::RecoverySucceeded(_)))
            .count(),
        1,
        "Successful startup must resolve the durable recovery error"
    );
    Ok(())
}

async fn assert_promoted_automatic_snapshot_load_failure_retries_required_baseline(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_update_v1: &PrecompiledComponent,
    failure: AutomaticSnapshotLoadFailure,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let oplog_config = OplogConfig {
        max_payload_size: 0,
        default_snapshotting: SnapshotPolicy::EveryNInvocation { count: 1 },
        ..Default::default()
    };
    let executor =
        start_customized(deps, &context, None, None, None, None, Some(oplog_config)).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    // Complete construction on the original revision before admitting the automatic update.
    let initial_revision = executor
        .invoke_and_await_agent(&component, &agent_id, "replay_revision", data_value!())
        .await?;
    assert_eq!(initial_revision.into_typed::<u32>()?, 0);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    executor
        .wait_for_component_revision(
            &worker_id,
            updated_component.revision,
            Duration::from_secs(30),
        )
        .await?;

    executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    let snapshot_index = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
            let last_finished = oplog
                .iter()
                .rev()
                .find(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
                .expect("The invocation completed")
                .oplog_index;
            if let Some(snapshot) = oplog.iter().find(|entry| {
                entry.oplog_index > last_finished
                    && matches!(entry.entry, PublicOplogEntry::Snapshot(_))
            }) {
                break anyhow::Ok(snapshot.oplog_index);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;

    let owned = OwnedAgentId::new(context.default_environment_id, &worker_id.agent_id);
    tokio::time::timeout(Duration::from_secs(10), async {
        while !executor.stop_worker_if_idle(&owned).await? {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        anyhow::Ok(())
    })
    .await??;

    let expected_error = match failure {
        AutomaticSnapshotLoadFailure::InvalidEntry => {
            // Context initialization reads the snapshot boundary once before recovery loads it.
            executor.return_non_snapshot_after_oplog_reads(&worker_id.agent_id, snapshot_index, 1);
            "Expected Snapshot entry"
        }
        AutomaticSnapshotLoadFailure::PayloadDownload => {
            executor.fail_snapshot_download_once(&worker_id.agent_id, snapshot_index);
            "Failed to download snapshot payload"
        }
    };
    let mut events = executor.capture_output(&worker_id).await?;

    let replay_revision = executor
        .invoke_and_await_agent(&component, &agent_id, "replay_revision", data_value!())
        .await?;
    assert_snapshot_recovery_failed(&mut events, expected_error).await;
    let revision_two_only = executor
        .invoke_and_await_agent(&component, &agent_id, "revision_two_only", data_value!())
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;

    // The start from the promoted record replays its tail with the source revision, as the
    // update attempt did, and moves to the target at the replayed update.
    assert_eq!(replay_revision.into_typed::<u32>()?, 0);
    assert_eq!(revision_two_only.into_typed::<u32>()?, 2);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 1, 0));
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn automatic_snapshot_invalid_entry_retries_promoted_baseline(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_promoted_automatic_snapshot_load_failure_retries_required_baseline(
        last_unique_id,
        deps,
        agent_update_v1,
        AutomaticSnapshotLoadFailure::InvalidEntry,
    )
    .await
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn automatic_snapshot_download_failure_retries_promoted_baseline(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_promoted_automatic_snapshot_load_failure_retries_required_baseline(
        last_unique_id,
        deps,
        agent_update_v1,
        AutomaticSnapshotLoadFailure::PayloadDownload,
    )
    .await
}

/// How the manual-update snapshot is made unreadable on restart.
enum ManualSnapshotLoadFailure {
    /// The oplog entry at the snapshot index is not the update that wrote it.
    InvalidEntry,
    /// The snapshot payload's download fails. `ExternalSnapshotUpdateTest` writes a snapshot
    /// larger than the default `max_payload_size`, so it is stored outside the oplog.
    PayloadDownload,
}

/// A manual-update snapshot that cannot be read on restart. The oplog before
/// that update was recorded against a build the current one is incompatible
/// with, so there is no full replay to fall back to: the start attempt has to
/// fail and leave the baseline in place for the next one.
async fn assert_manual_snapshot_load_failure_fails_the_start_and_keeps_the_baseline(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_update_v1: &PrecompiledComponent,
    failure: ManualSnapshotLoadFailure,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("ExternalSnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let initial = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(initial.into_typed::<u32>()?, 0);

    let updated_component = executor
        .update_component(&component.id, "it_agent_update_v2_release")
        .await?;
    executor
        .manual_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    executor
        .wait_for_component_revision(
            &worker_id,
            updated_component.revision,
            Duration::from_secs(30),
        )
        .await?;

    // Committed before the restart, so the update is complete and not re-run on recovery.
    let after_update = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(after_update.into_typed::<u32>()?, 1);
    let snapshot_index = executor
        .get_oplog(&worker_id, OplogIndex::INITIAL)
        .await?
        .iter()
        .find_map(|entry| {
            matches!(&entry.entry, PublicOplogEntry::PendingUpdate(_)).then_some(entry.oplog_index)
        })
        .expect("Expected the manual update's pending-update entry");

    drop(executor);
    let executor = start(deps, &context).await?;

    let expected_error = match failure {
        ManualSnapshotLoadFailure::InvalidEntry => {
            // The start reads the update entry for its filesystem baseline, and context
            // initialization reads the snapshot boundary, before recovery loads it.
            executor.return_non_snapshot_after_oplog_reads(&worker_id.agent_id, snapshot_index, 2);
            "Expected Snapshot entry"
        }
        ManualSnapshotLoadFailure::PayloadDownload => {
            executor.fail_next_oplog_download(&worker_id.agent_id);
            "Failed to download snapshot payload"
        }
    };
    let mut events = executor.capture_output(&worker_id).await?;

    let failed_start = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await;
    assert!(
        failed_start.is_err(),
        "the start whose snapshot could not be read must not succeed: {failed_start:?}"
    );
    assert_snapshot_recovery_failed(&mut events, expected_error).await;

    let failed_metadata = executor.get_worker_metadata(&worker_id).await?;
    assert_eq!(failed_metadata.status, AgentStatus::Failed);
    assert_eq!(
        failed_metadata.last_error_kind,
        Some(OplogErrorKind::Recovery)
    );
    assert!(
        failed_metadata
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains(expected_error)),
        "recovery failure metadata must retain the actionable cause: {failed_metadata:?}"
    );

    let (_, listed) = executor
        .get_workers_metadata(
            &component.environment_id,
            failed_metadata
                .agent_type_name
                .as_ref()
                .expect("a component agent has an agent type"),
            None,
            ScanCursor::default(),
            100,
            true,
        )
        .await?;
    let listed = listed
        .iter()
        .find(|metadata| metadata.agent_id == failed_metadata.agent_id)
        .expect("failed agent must be present in list metadata");
    assert_eq!(listed.status, AgentStatus::Failed);
    assert_eq!(listed.last_error_kind, failed_metadata.last_error_kind);
    assert_eq!(listed.last_error, failed_metadata.last_error);

    let repeated_failure = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await
        .expect_err("an unresolved recovery failure must reject invocation");
    let repeated_failure = repeated_failure.to_string();
    assert!(repeated_failure.contains("Failed to resume"));
    assert!(repeated_failure.contains(expected_error));

    // A failed start stays on the worker until it is resumed or unloaded, like any other
    // instance-creation failure; the resume is the next start attempt.
    executor.resume(&worker_id, true).await?;
    // Loading can still expose the cached idle status before recovery completes.
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
            if oplog
                .iter()
                .any(|entry| matches!(entry.entry, PublicOplogEntry::RecoverySucceeded(_)))
            {
                break anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    let recovered_metadata = executor
        .wait_for_status(&worker_id, AgentStatus::Idle, Duration::from_secs(30))
        .await?;
    assert_eq!(recovered_metadata.status, AgentStatus::Idle);
    assert_eq!(recovered_metadata.last_error_kind, None);
    assert_eq!(recovered_metadata.last_error, None);

    let after_retry = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    assert_eq!(after_retry.into_typed::<u32>()?, 1);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 1, 0));
    assert_eq!(metadata.last_error_kind, None);
    assert_eq!(metadata.last_error, None);
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::RecoverySucceeded(_)))
            .count(),
        1,
        "successful recovery must append exactly one clearing marker"
    );

    Ok(())
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn manual_snapshot_invalid_entry_fails_the_start_and_keeps_the_baseline(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_manual_snapshot_load_failure_fails_the_start_and_keeps_the_baseline(
        last_unique_id,
        deps,
        agent_update_v1,
        ManualSnapshotLoadFailure::InvalidEntry,
    )
    .await
}

#[test]
#[timeout("120s")]
#[tracing::instrument]
async fn manual_snapshot_download_failure_fails_the_start_and_keeps_the_baseline(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_manual_snapshot_load_failure_fails_the_start_and_keeps_the_baseline(
        last_unique_id,
        deps,
        agent_update_v1,
        ManualSnapshotLoadFailure::PayloadDownload,
    )
    .await
}
