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
use golem_api_grpc::proto::golem::worker::LogEvent;
use golem_common::model::InvocationId;
use golem_common::model::card::{
    Card, CardId, CardManagedByRuntimeDerived, PolymorphicPermissionPattern, StoredCard,
    parse_permission_fields, parse_polymorphic_permission,
};
use golem_common::model::oplog::{AgentError, PublicOplogEntryWithIndex};
use golem_schema::model::CardId as SchemaCardId;
use golem_test_framework::dsl::within;
use golem_test_framework::oplog::{Count, OplogRules};
use golem_worker_executor::services::card::CardService;
use golem_worker_executor_test_utils::recovered_snapshot;
use golem_worker_executor_test_utils::{Teardown, assert_worker_error};
use pretty_assertions::{assert_eq, assert_ne};
use test_r::{inherit_test_dep, test, timeout};
use tokio::sync::mpsc::UnboundedReceiver;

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

const ONE_SUCCEEDED: UpdateCounts = UpdateCounts::new(0, 1, 0);

/// How long a test waits for captured agent events after the invocation that caused them.
const EVENT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a test waits for a periodic snapshot record after an invocation.
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a test waits for an idle agent to stop or unload.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a start whose two snapshot loads fail may take to report both failures and return.
const BOTH_LOAD_FAILURES_TIMEOUT: Duration = Duration::from_secs(15);

/// The size of the input that the first write of the memory test allocates.
const LARGE_INPUT_BYTES: usize = 8 * 1024 * 1024;
/// The size of the input that the write after the snapshot recovery allocates.
const LARGER_INPUT_BYTES: usize = 16 * 1024 * 1024;

/// Context initialization reads the snapshot boundary once before recovery loads it.
const AUTOMATIC_SNAPSHOT_READS_BEFORE_LOAD: usize = 1;
/// The start reads the update entry for its filesystem baseline, and context initialization
/// reads the snapshot boundary, before recovery loads it.
const MANUAL_SNAPSHOT_READS_BEFORE_LOAD: usize = 2;

#[test]
#[timeout("120s")]
async fn gol838_save_hook_mutations_publish_owner_wallet_before_snapshot_when_it_installs_the_card(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    save_hook_mutation_publishes_owner_wallet_before_snapshot(
        last_unique_id,
        deps,
        agent_update_v1,
        false,
    )
    .await
}

#[test]
#[timeout("120s")]
async fn gol838_save_hook_mutations_publish_owner_wallet_before_snapshot_when_it_revokes_the_card(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    save_hook_mutation_publishes_owner_wallet_before_snapshot(
        last_unique_id,
        deps,
        agent_update_v1,
        true,
    )
    .await
}

/// The save hook revokes a queued card when `revoke` is set, and otherwise transfers it to a
/// target agent; the snapshot written after the hook carries the owner wallet that the change
/// published, and a recovery from that snapshot observes it.
async fn save_hook_mutation_publishes_owner_wallet_before_snapshot(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_update_v1: &PrecompiledComponent,
    revoke: bool,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let service = Arc::new(SaveHookCardService::default());
    let worker_service = EmulatedWorkerService::start(
        WorkerServiceOptions::default().accept_card_transfers_without_delivery(),
    )
    .await?;
    let overrides = TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.oplog.default_snapshotting = EVERY_INVOCATION;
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
            grants
                .push(parse_polymorphic_permission("config(?agent) @ * : read : control").unwrap());
            // The save hook revokes the queued card, or installs it into the target.
            let card_verb = if revoke { "revoke" } else { "install" };
            grants.push(
                parse_polymorphic_permission(&format!("card(*) @ * : {card_verb} : *")).unwrap(),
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
                invocation_key: InvocationId(uuid::Uuid::new_v4()),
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

    // The snapshot after the change carries the published wallet without the card.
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

    // The agent observes the change, live and after a recovery from the next snapshot.
    let observed = executor
        .invoke_and_await_typed::<(bool, u64, bool, bool)>(
            &component,
            &agent,
            "observe",
            data_value!(schema_id),
        )
        .await?;
    assert_eq!(observed, (false, 2, true, true));
    let observed_start = last_start_of(&executor, &worker, "observe").await?;
    executor
        .wait_for_snapshot_after(&worker, observed_start, SETTLE_TIMEOUT)
        .await?;
    executor.shutdown_and_wait_for_invocation_loops().await?;
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let mut events = executor.capture_output(&worker).await?;
    let recovered = executor
        .invoke_and_await_typed::<(bool, u64, bool, bool)>(
            &component,
            &agent,
            "observe",
            data_value!(schema_id),
        )
        .await?;
    assert_eq!(recovered, (false, 2, true, true));
    assert_snapshot_recovery_loaded(&mut events).await;
    Ok(())
}

#[derive(Clone, Copy)]
enum AutomaticSnapshotLoadFailure {
    InvalidEntry,
    PayloadDownload,
}

/// A `SnapshotUpdateTest` agent that a manual update moved to the next revision on an executor
/// with periodic snapshots, and the first periodic snapshot after that update.
struct PeriodicSnapshotAfterUpdate {
    /// The target revision of the update.
    component: ComponentDto,
    agent_id: ParsedAgentKey,
    worker_id: OwnedAgentId,
    snapshot_index: OplogIndex,
}

async fn manual_update_with_periodic_snapshot(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    agent_update_v1: &PrecompiledComponent,
) -> anyhow::Result<PeriodicSnapshotAfterUpdate> {
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .store()
        .await?;
    let agent_id = agent_key!("SnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let initial = executor
        .invoke_and_await_typed::<u32>(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(initial, 0);

    let updated_component = executor.update_component(&component.id, V2).await?;
    executor
        .manual_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, updated_component.revision, SETTLE_TIMEOUT)
        .await?;

    // The manual snapshot contains v1's marker, even though the new component saves marker 2.
    let restored = executor
        .invoke_and_await_typed::<u32>(
            &updated_component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(restored, 1);
    let result = executor
        .invoke_and_await_typed::<u32>(
            &updated_component,
            &agent_id,
            "revision_two_only",
            data_value!(),
        )
        .await?;
    assert_eq!(result, 2);

    let snapshot_index = within(
        SNAPSHOT_TIMEOUT,
        "a periodic snapshot after the update",
        async {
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
        },
    )
    .await??;
    Ok(PeriodicSnapshotAfterUpdate {
        component: updated_component,
        agent_id,
        worker_id,
        snapshot_index,
    })
}

/// The large input that the first phase of the memory test wrote, and its snapshot.
struct SnapshottedInput {
    snapshot_index: OplogIndex,
    /// The linear memory size of the agent when the snapshot was written.
    saved: u64,
}

/// The growth that the agent recorded after its snapshot recovery.
struct FreshGrowth {
    /// The first invocation after the recovery.
    fresh_start: OplogIndex,
    /// The sum of the `GrowMemory` deltas after `fresh_start`.
    growth: u64,
}

/// The sum of the `GrowMemory` deltas after `after` in `oplog`.
fn growth_after(oplog: &[PublicOplogEntryWithIndex], after: OplogIndex) -> u64 {
    oplog
        .iter()
        .filter(|entry| entry.oplog_index > after)
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::GrowMemory(params) => Some(params.delta),
            _ => None,
        })
        .sum()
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
        let executor = files.start(deps, &context, EVERY_INVOCATION).await?;
        let component = executor
            .component_dep(&context.default_environment_id, agent_update_v1)
            .store()
            .await?;
        let agent_id = agent_key!("SnapshotUpdateTest");
        let worker_id = executor
            .start_agent(&component.id, agent_id.clone())
            .await?;

        let snapshot = snapshot_a_large_input(&executor, &component, &agent_id, &worker_id).await?;

        // Disable new snapshots so that the second restart exercises the ordinary replay suffix.
        let executor = executor
            .restart_with(Teardown::Drop, files.overrides(SnapshotPolicy::Disabled))
            .await?;
        let growth = recover_from_the_snapshot_and_grow(
            &executor, &component, &agent_id, &worker_id, &snapshot,
        )
        .await?;

        let executor = executor
            .restart_with(Teardown::Drop, files.overrides(SnapshotPolicy::Disabled))
            .await?;
        replay_without_additive_growth(&executor, &component, &agent_id, &worker_id, &growth).await
    })
    .await
}

/// Writes a large file, whose transient input allocation grows the linear memory, and waits for
/// the snapshot after it.
async fn snapshot_a_large_input(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &ParsedAgentKey,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<SnapshottedInput> {
    // The file survives in the filesystem snapshot, but its transient input allocation does
    // not belong to the application snapshot. Recovery must replace this larger requirement.
    executor
        .invoke_and_await_agent(
            component,
            agent_id,
            "write_file",
            data_value!("/large-input".to_string(), "a".repeat(LARGE_INPUT_BYTES)),
        )
        .await?;
    let write_start = last_start_of(executor, worker_id, "write_file").await?;
    let snapshot_index = executor
        .wait_for_snapshot_after(worker_id, write_start, SETTLE_TIMEOUT)
        .await?;
    let before = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    OplogRules::of(&before)
        .count_indexed(
            "AgentInvocationStarted after the snapshot",
            Count::exactly(0),
            move |entry| {
                entry.oplog_index > snapshot_index
                    && matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_))
            },
        )
        .check();
    let saved = executor
        .get_worker_metadata(worker_id)
        .await?
        .total_linear_memory_size;
    assert!(saved >= LARGE_INPUT_BYTES as u64);
    Ok(SnapshottedInput {
        snapshot_index,
        saved,
    })
}

/// Recovers from the snapshot, checks that the recovery reconciled the memory size to the
/// snapshot's baseline, then writes a larger file and checks that the new allocation is
/// recorded as growth over that baseline.
async fn recover_from_the_snapshot_and_grow(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &ParsedAgentKey,
    worker_id: &OwnedAgentId,
    snapshot: &SnapshottedInput,
) -> anyhow::Result<FreshGrowth> {
    let SnapshottedInput {
        snapshot_index,
        saved,
    } = *snapshot;
    let mut events = executor.capture_output(worker_id).await?;
    let restored = executor
        .invoke_and_await_typed::<u32>(
            component,
            agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(restored, 1);
    assert_snapshot_recovery_loaded(&mut events).await;

    // The recovery persists the snapshot's allocation before fresh work starts.
    let fresh_start = last_start_of(executor, worker_id, "loaded_snapshot_revision").await?;
    let recovered = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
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
            .get_worker_metadata(worker_id)
            .await?
            .total_linear_memory_size,
        baseline
    );

    // A fresh allocation is recorded as growth over the baseline.
    executor
        .invoke_and_await_agent(
            component,
            agent_id,
            "write_file",
            data_value!("/large-input".to_string(), "b".repeat(LARGER_INPUT_BYTES)),
        )
        .await?;
    let grown = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    let growth = growth_after(&grown, fresh_start);
    assert!(
        growth > 0,
        "fresh allocation must record growth after the snapshot baseline"
    );
    assert_eq!(
        executor
            .get_worker_metadata(worker_id)
            .await?
            .total_linear_memory_size,
        baseline + growth
    );
    Ok(FreshGrowth {
        fresh_start,
        growth,
    })
}

/// Recovers again with snapshots disabled, and checks that the replay of the fresh work records
/// no additive growth and restores the larger file.
async fn replay_without_additive_growth(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &ParsedAgentKey,
    worker_id: &OwnedAgentId,
    growth: &FreshGrowth,
) -> anyhow::Result<()> {
    let mut events = executor.capture_output(worker_id).await?;
    let restored = executor
        .invoke_and_await_typed::<u32>(
            component,
            agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(restored, 1);
    assert_snapshot_recovery_loaded(&mut events).await;
    let replayed = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        growth_after(&replayed, growth.fresh_start),
        growth.growth,
        "replay must not record additive growth for old work"
    );
    let file = executor
        .invoke_and_await_typed::<Option<String>>(
            component,
            agent_id,
            "read_file",
            data_value!("/large-input".to_string()),
        )
        .await?;
    assert_eq!(file, Some("b".repeat(LARGER_INPUT_BYTES)));
    Ok(())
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
    let executor = start_with_snapshot_policy(deps, &context, EVERY_SECOND_INVOCATION).await?;
    let PeriodicSnapshotAfterUpdate {
        component,
        agent_id,
        worker_id,
        snapshot_index,
    } = manual_update_with_periodic_snapshot(&executor, &context, agent_update_v1).await?;
    let tail = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "revision_two_only", data_value!())
        .await?;
    assert_eq!(tail, 2);

    // The tail after the periodic snapshot finished, and wrote no newer snapshot.
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog
            .last_index_of(|entry| matches!(entry, PublicOplogEntry::Snapshot(_)))
            .unwrap(),
        snapshot_index
    );
    assert!(oplog.iter().any(|entry| entry.oplog_index > snapshot_index
        && matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_))));
    let executor = executor.restart(Teardown::Drop).await?;

    // The recovery loads the periodic snapshot and keeps the updated revision.
    let mut events = executor.capture_output(&worker_id).await?;
    let result = executor
        .invoke_and_await_typed::<u32>(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(result, 2);
    assert_snapshot_recovery_loaded(&mut events).await;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(UpdateCounts::of(&metadata), ONE_SUCCEEDED);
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
    let executor = start_with_snapshot_policy(deps, &context, EVERY_SECOND_INVOCATION).await?;
    let PeriodicSnapshotAfterUpdate {
        component,
        agent_id,
        worker_id,
        snapshot_index,
    } = manual_update_with_periodic_snapshot(&executor, &context, agent_update_v1).await?;
    let tail = executor
        .invoke_and_await_typed::<u32>(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(tail, 1);

    // The tail after the periodic snapshot finished, and wrote no newer snapshot.
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog
            .last_index_of(|entry| matches!(entry, PublicOplogEntry::Snapshot(_)))
            .unwrap(),
        snapshot_index
    );
    assert!(oplog.iter().any(|entry| entry.oplog_index > snapshot_index
        && matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_))));
    let executor = executor.restart(Teardown::Drop).await?;

    // The periodic snapshot loads, its replayed result diverges, and the recovery retries from
    // the manual baseline.
    let mut events = executor.capture_output(&worker_id).await?;
    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await;
    assert_eq!(
        recovered_snapshot(&mut events).await?,
        Ok(snapshot_index),
        "The periodic snapshot must load before its result diverges"
    );
    assert!(
        result.is_ok(),
        "Result divergence after snapshot {snapshot_index} must retry the valid manual baseline: {result:?}"
    );
    assert_eq!(result?.into_typed::<u32>()?, 1);
    let failed_index = within(EVENT_TIMEOUT, "the periodic snapshot rejection", async {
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
    assert_eq!(UpdateCounts::of(&metadata), ONE_SUCCEEDED);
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
        default_snapshotting: EVERY_SECOND_INVOCATION,
        ..Default::default()
    };
    let executor = start_customized(deps, &context, None, None, None, None, Some(config)).await?;
    let PeriodicSnapshotAfterUpdate {
        component,
        agent_id,
        worker_id,
        snapshot_index: rejected_index,
    } = manual_update_with_periodic_snapshot(&executor, &context, agent_update_v1).await?;
    executor
        .return_empty_snapshot_payload(&worker_id.agent_id, rejected_index)
        .await?;
    executor.stop_when_idle(&worker_id, STOP_TIMEOUT).await?;

    // The next start rejects the periodic snapshot and falls back to live execution.
    let mut events = executor.capture_output(&worker_id).await?;
    let result = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "revision_two_only", data_value!())
        .await?;
    assert_eq!(result, 2);
    assert_snapshot_recovery_failed(&mut events, "load-snapshot returned error").await;
    within(
        EVENT_TIMEOUT,
        "the live invocation after the fallback",
        async {
            while let Some(event) = events.recv().await {
                if let Ok(AgentEvent::InvocationFinished { function, .. }) =
                    AgentEvent::try_from(event)
                    && function == "revision_two_only"
                {
                    return;
                }
            }
            panic!("Missing live invocation completion after fallback");
        },
    )
    .await?;

    let expected_snapshot = if newer_snapshot {
        let result = executor
            .invoke_and_await_typed::<u32>(
                &component,
                &agent_id,
                "revision_two_only",
                data_value!(),
            )
            .await?;
        assert_eq!(result, 2);
        let new_index = executor
            .wait_for_snapshot_after(&worker_id, rejected_index, SNAPSHOT_TIMEOUT)
            .await?;
        executor.stop_when_idle(&worker_id, STOP_TIMEOUT).await?;
        Some(new_index)
    } else {
        let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
        assert_eq!(
            oplog
                .last_index_of(|entry| matches!(entry, PublicOplogEntry::Snapshot(_)))
                .unwrap(),
            rejected_index
        );
        None
    };
    let executor = if newer_snapshot {
        executor
    } else {
        executor.restart(Teardown::Drop).await?
    };
    let mut events = if newer_snapshot {
        events
    } else {
        drop(events);
        executor.capture_output(&worker_id).await?
    };
    let result = executor
        .invoke_and_await_typed::<u32>(&component, &agent_id, "revision_two_only", data_value!())
        .await?;
    assert_eq!(result, 2);

    // The next start selects the newer snapshot, or any snapshot but the rejected one.
    let selected = recovered_snapshot(&mut events).await?;
    match expected_snapshot {
        Some(expected) => assert_eq!(
            selected,
            Ok(expected),
            "A newer snapshot must be eligible after successful live execution and unload"
        ),
        None => assert_ne!(
            selected.expect("Unexpected recovery failure"),
            rejected_index,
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

/// The index of the manual update's `PendingUpdate` entry, which holds its snapshot.
fn manual_snapshot_index(oplog: &[PublicOplogEntryWithIndex]) -> Option<OplogIndex> {
    oplog.first_index_of(|entry| matches!(entry, PublicOplogEntry::PendingUpdate(_)))
}

/// Asserts that the start failed to resume because the manual snapshot at `manual_index`
/// loaded an empty payload.
fn assert_manual_snapshot_load_failed(error: &anyhow::Error, manual_index: OplogIndex) {
    assert_worker_error!(
        *error,
        WorkerExecutorError::FailedToResumeAgent { reason, .. }
            if matches!(
                reason.as_ref(),
                WorkerExecutorError::InvocationFailed {
                    error: AgentError::InternalError(message),
                    ..
                } if message.contains("Snapshot is empty")
                    && message.contains(&manual_index.to_string())
            ),
        "the start fails with the load failure of the manual snapshot at {manual_index}"
    );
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
        default_snapshotting: EVERY_SECOND_INVOCATION,
        ..Default::default()
    };
    let executor = start_customized(deps, &context, None, None, None, None, Some(config)).await?;
    let PeriodicSnapshotAfterUpdate {
        component,
        agent_id,
        worker_id,
        snapshot_index: periodic_index,
    } = manual_update_with_periodic_snapshot(&executor, &context, agent_update_v1).await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let manual_index = manual_snapshot_index(&oplog).unwrap();
    executor
        .return_empty_snapshot_payload(&worker_id.agent_id, periodic_index)
        .await?;
    executor
        .return_empty_snapshot_payload(&worker_id.agent_id, manual_index)
        .await?;
    executor.stop_when_idle(&worker_id, STOP_TIMEOUT).await?;

    let mut events = executor.capture_output(&worker_id).await?;
    let invocation =
        executor.invoke_and_await_agent(&component, &agent_id, "revision_two_only", data_value!());
    tokio::pin!(invocation);
    let mut manual_failures = 0;
    let mut periodic_failures = 0;
    let outcome = tokio::time::timeout(BOTH_LOAD_FAILURES_TIMEOUT, async {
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

    // The invocation fails with the manual snapshot's load failure, after one attempt of each
    // snapshot.
    let error = outcome.expect_err("Both snapshot payloads are invalid");
    assert_manual_snapshot_load_failed(&error, manual_index);
    let details = format!("{error:#}");
    assert!(
        !details.contains("PreviousInvocationFailed"),
        "the first start must not report an earlier failure: {details}"
    );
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
    let executor = start_with_snapshot_policy(deps, &context, EVERY_SECOND_INVOCATION).await?;
    let agent = manual_update_with_periodic_snapshot(&executor, &context, agent_update_v1).await?;
    let oplog = executor
        .get_oplog(&agent.worker_id, OplogIndex::INITIAL)
        .await?;
    let manual_index = manual_snapshot_index(&oplog).unwrap();
    executor
        .return_empty_snapshot_payload(&agent.worker_id.agent_id, manual_index)
        .await?;
    executor.fail_snapshot_download_once(&agent.worker_id.agent_id, agent.snapshot_index);
    executor
        .stop_when_idle(&agent.worker_id, STOP_TIMEOUT)
        .await?;

    let mut events = executor.capture_output(&agent.worker_id).await?;
    first_start_fails_on_both_snapshots(&executor, &agent, manual_index, &mut events).await?;
    forced_retry_loads_the_periodic_snapshot(&executor, &agent, &mut events).await
}

/// The periodic snapshot's download fails once and the manual baseline is invalid, so the first
/// start fails with one durable recovery error and keeps the worker cached.
async fn first_start_fails_on_both_snapshots(
    executor: &TestWorkerExecutor,
    agent: &PeriodicSnapshotAfterUpdate,
    manual_index: OplogIndex,
    events: &mut UnboundedReceiver<LogEvent>,
) -> anyhow::Result<()> {
    let first = executor
        .invoke_and_await_agent(
            &agent.component,
            &agent.agent_id,
            "revision_two_only",
            data_value!(),
        )
        .await;
    let error = first.expect_err("The periodic download and manual snapshot load must both fail");
    assert_manual_snapshot_load_failed(&error, manual_index);
    assert_snapshot_recovery_failed(events, "Failed to download snapshot payload").await;
    assert_snapshot_recovery_failed(events, "load-snapshot returned error").await;

    let oplog = executor
        .get_oplog(&agent.worker_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        oplog.count_of(|entry| matches!(
            entry,
            PublicOplogEntry::Error(params) if params.kind == OplogErrorKind::Recovery
        )),
        1,
        "The failed startup must append one durable recovery error"
    );
    assert_eq!(
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::RecoverySucceeded(_))),
        0,
        "Recovery must remain unresolved until a startup succeeds"
    );
    assert!(
        executor.worker_is_cached(&agent.worker_id).await,
        "The second logical startup must reuse the same cached Worker"
    );
    Ok(())
}

/// After the failed start unloads, a forced resume retries the periodic snapshot, which now
/// loads, and resolves the durable recovery error.
async fn forced_retry_loads_the_periodic_snapshot(
    executor: &TestWorkerExecutor,
    agent: &PeriodicSnapshotAfterUpdate,
    events: &mut UnboundedReceiver<LogEvent>,
) -> anyhow::Result<()> {
    within(STOP_TIMEOUT, "the failed worker to unload", async {
        while executor.worker_is_loaded(&agent.worker_id).await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    // The unavailable periodic snapshot is retryable, but this startup ultimately failed on the
    // invalid manual baseline, so explicitly force the next attempt after fixing that baseline.
    executor.resume(&agent.worker_id, true).await?;

    let result = executor
        .invoke_and_await_typed::<u32>(
            &agent.component,
            &agent.agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(result, 2);
    assert_eq!(
        recovered_snapshot(events).await?,
        Ok(agent.snapshot_index),
        "The healthy periodic snapshot must be retried"
    );

    let oplog = executor
        .get_oplog(&agent.worker_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        oplog.count_of(|entry| matches!(
            entry,
            PublicOplogEntry::Error(params) if params.kind == OplogErrorKind::Recovery
        )),
        1,
        "Successful recovery must retain the failure history"
    );
    assert_eq!(
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::RecoverySucceeded(_))),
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
        default_snapshotting: EVERY_INVOCATION,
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
        .invoke_and_await_typed::<u32>(&component, &agent_id, "replay_revision", data_value!())
        .await?;
    assert_eq!(initial_revision, 0);

    let updated_component = executor.update_component(&component.id, V2).await?;
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, updated_component.revision, SETTLE_TIMEOUT)
        .await?;

    executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    let snapshot_index = within(
        SNAPSHOT_TIMEOUT,
        "a snapshot after the last invocation",
        async {
            loop {
                let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
                let last_finished = oplog
                    .iter()
                    .rev()
                    .find(|entry| {
                        matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_))
                    })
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
        },
    )
    .await??;
    executor.stop_when_idle(&worker_id, STOP_TIMEOUT).await?;

    let expected_error = match failure {
        AutomaticSnapshotLoadFailure::InvalidEntry => {
            executor.return_non_snapshot_after_oplog_reads(
                &worker_id.agent_id,
                snapshot_index,
                AUTOMATIC_SNAPSHOT_READS_BEFORE_LOAD,
            );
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
    assert_eq!(UpdateCounts::of(&metadata), ONE_SUCCEEDED);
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_update_v1).await?;
    let agent_id = agent_key!("ExternalSnapshotUpdateTest");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let initial = executor
        .invoke_and_await_typed::<u32>(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(initial, 0);

    let updated_component = executor.update_component(&component.id, V2).await?;
    executor
        .manual_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&worker_id, updated_component.revision, SETTLE_TIMEOUT)
        .await?;

    // Committed before the restart, so the update is complete and not re-run on recovery.
    let after_update = executor
        .invoke_and_await_typed::<u32>(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await?;
    assert_eq!(after_update, 1);
    let snapshot_index =
        manual_snapshot_index(&executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?)
            .expect("Expected the manual update's pending-update entry");

    let executor = executor.restart(Teardown::Drop).await?;

    let expected_error = match failure {
        ManualSnapshotLoadFailure::InvalidEntry => {
            executor.return_non_snapshot_after_oplog_reads(
                &worker_id.agent_id,
                snapshot_index,
                MANUAL_SNAPSHOT_READS_BEFORE_LOAD,
            );
            "Expected Snapshot entry"
        }
        ManualSnapshotLoadFailure::PayloadDownload => {
            executor.fail_next_oplog_download(&worker_id.agent_id);
            "Failed to download snapshot payload"
        }
    };
    let mut events = executor.capture_output(&worker_id).await?;

    // The start whose snapshot cannot be read fails, and the agent records the recovery error.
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

    // The listed metadata agrees with the agent's own metadata.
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

    // An unresolved recovery failure rejects the next invocation.
    let repeated_failure = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "loaded_snapshot_revision",
            data_value!(),
        )
        .await
        .expect_err("an unresolved recovery failure must reject invocation");
    assert_worker_error!(
        repeated_failure,
        WorkerExecutorError::FailedToResumeAgent { reason, .. }
            if matches!(
                reason.as_ref(),
                WorkerExecutorError::Runtime { details } if details.contains(expected_error)
            ),
        "the next invocation fails to resume the agent with the same recovery error"
    );

    // A failed start stays on the worker until it is resumed or unloaded, like any other
    // instance-creation failure; the resume is the next start attempt.
    executor.resume(&worker_id, true).await?;
    // Loading can still expose the cached idle status before recovery completes.
    executor
        .wait_for_oplog(&worker_id, SETTLE_TIMEOUT, "a recovery success", |oplog| {
            oplog
                .iter()
                .any(|entry| matches!(entry.entry, PublicOplogEntry::RecoverySucceeded(_)))
        })
        .await?;
    let recovered_metadata = executor
        .wait_for_status(&worker_id, AgentStatus::Idle, SETTLE_TIMEOUT)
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

    // The retried start keeps the manual baseline and the updated revision, and clears the
    // recovery error once.
    assert_eq!(after_retry.into_typed::<u32>()?, 1);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(UpdateCounts::of(&metadata), ONE_SUCCEEDED);
    assert_eq!(metadata.last_error_kind, None);
    assert_eq!(metadata.last_error, None);
    assert_eq!(
        oplog.count_of(|entry| matches!(entry, PublicOplogEntry::RecoverySucceeded(_))),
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
