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

//! Snapshot-assisted and automatic updates that restore the files of their record.

use super::*;
use golem_test_framework::dsl::within;
use pretty_assertions::assert_eq;
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("initial_file_system")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("constructor_parameter_echo")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("snapshot_sqlite_effect")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

/// The time between two snapshots of a test whose retention deletes names.
const SNAPSHOT_SPACING: Duration = Duration::from_secs(10 * 60);

/// The overrides of `snapshotting` with a status checkpoint at each snapshot record.
fn snapshotting_with_checkpoints(store: &TestFilesystemSnapshotStore) -> TestExecutorOverrides {
    let mut overrides = snapshotting(store, CONFIRMATION_WAIT, None);
    let configure = overrides.configure.take();
    overrides.configure = Some(Arc::new(move |config| {
        if let Some(configure) = &configure {
            configure(config);
        }
        config.agent_status_checkpoint = AgentStatusCheckpointConfig {
            enabled: true,
            min_oplog_delta: 1,
        };
    }));
    overrides
}

/// Waits until `store` holds `kept` and `others` more periodic snapshots of the incarnation, and
/// gives the names it holds.
async fn store_keeps(
    store: &TestFilesystemSnapshotStore,
    incarnation: &(OwnedAgentId, AgentFingerprint),
    kept: &str,
    others: usize,
) -> anyhow::Result<Vec<String>> {
    match poll_some(
        UPDATE_TIMEOUT,
        "the store to keep only the expected snapshots",
        || async {
            let held = store.snapshot_names(&incarnation.0, incarnation.1).await;
            Ok((held.iter().any(|name| name == kept) && held.len() == others + 1).then_some(held))
        },
    )
    .await
    {
        Ok(held) => Ok(held),
        Err(error) => Err(error.context(format!(
            "the store holds {:?}, and {kept} is to be kept",
            store.snapshot_names(&incarnation.0, incarnation.1).await
        ))),
    }
}

#[test]
#[timeout("6m")]
async fn the_snapshot_of_an_assisted_update_stays_after_later_periodic_snapshots_and_a_restart_from_a_status_checkpoint(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor =
            start_with_overrides(deps, &context, snapshotting_with_checkpoints(&store)).await?;
        let agent = Agent::start(
            &executor,
            &context,
            initial_file_system,
            "assisted-retention",
            &[],
        )
        .await?;
        let (selected_index, selected) = agent
            .apply_and_confirm(
                &executor,
                Operation::Write {
                    path: "before.txt",
                    content: "before",
                },
            )
            .await?;
        let (updated, restored_from) = agent.automatic_update(&executor).await?;
        let incarnation = updated.incarnation(&executor, &context).await?;
        let later = [
            Operation::Write {
                path: "first.txt",
                content: "first",
            },
            Operation::Write {
                path: "second.txt",
                content: "second",
            },
            Operation::Write {
                path: "third.txt",
                content: "third",
            },
        ];
        futures::stream::iter(later)
            .then(|operation| {
                // Retention deletes only names older than its own by more than the clock skew
                // margin of the store.
                store.advance_clock(SNAPSHOT_SPACING);
                updated.apply_and_confirm(&executor, operation)
            })
            .try_collect::<Vec<_>>()
            .await?;
        let after_confirmations = store_keeps(&store, &incarnation, &selected, 3).await?;
        let checkpoint = executor
            .status_checkpoint(&updated.worker_id.agent_id)
            .await?
            .ok_or_else(|| anyhow!("the agent has no status checkpoint"))?;
        let tree = updated.describe(&executor).await?;
        executor.release().await?;

        let restarted =
            start_with_overrides(deps, &context, snapshotting_with_checkpoints(&store)).await?;
        restarted
            .remove_cached_status(&updated.worker_id.agent_id)
            .await?;
        let after_restart = [
            Operation::Write {
                path: "fourth.txt",
                content: "fourth",
            },
            Operation::Write {
                path: "fifth.txt",
                content: "fifth",
            },
            Operation::Write {
                path: "sixth.txt",
                content: "sixth",
            },
        ];
        futures::stream::iter(after_restart)
            .then(|operation| {
                // Retention deletes only names older than its own by more than the clock skew
                // margin of the store.
                store.advance_clock(SNAPSHOT_SPACING);
                updated.apply_and_confirm(&restarted, operation)
            })
            .try_collect::<Vec<_>>()
            .await?;
        let after_restart_confirmations = store_keeps(&store, &incarnation, &selected, 3).await?;

        assert_eq!(restored_from, Some(selected_index));
        assert!(after_confirmations.contains(&selected));
        assert!(
            checkpoint.authoritative_snapshot.as_ref().is_some_and(|baseline| {
                baseline.index == selected_index
                    && matches!(
                        &baseline.kind,
                        golem_common::model::AuthoritativeSnapshotKind::SnapshotAssistedAutomatic {
                            filesystem_snapshot: Some(name),
                        } if name.as_str() == selected
                    )
            }),
            "{:?}",
            checkpoint.authoritative_snapshot
        );
        assert!(after_restart_confirmations.contains(&selected));
        assert_eq!(
            tree,
            [
                r#"before.txt file links=1 writable=true content="before""#,
                r#"first.txt file links=1 writable=true content="first""#,
                r#"second.txt file links=1 writable=true content="second""#,
                r#"third.txt file links=1 writable=true content="third""#,
            ]
            .map(String::from)
        );
        Ok(())
    })
    .await
}

#[test]
#[timeout("4m")]
async fn a_fork_whose_prefix_ends_before_a_manual_update_is_paired_cancels_the_update(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_a_fork_before_a_manual_update_is_paired_cancels_the_update(
        last_unique_id,
        deps,
        initial_file_system,
        None,
    )
    .await
}

/// With a payload limit of zero every invocation payload that may go outside the oplog does.
#[test]
#[timeout("4m")]
async fn a_fork_whose_prefix_ends_before_a_manual_update_is_paired_cancels_the_update_with_a_payload_limit_of_zero(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_a_fork_before_a_manual_update_is_paired_cancels_the_update(
        last_unique_id,
        deps,
        initial_file_system,
        Some(0),
    )
    .await
}

/// A fork whose prefix ends at the invocation of a manual update writes one failed update for
/// it, with the invocation as its attempt, and the forked agent does not run the update.
/// `max_payload_size` overrides the payload limit of the oplog.
async fn assert_a_fork_before_a_manual_update_is_paired_cancels_the_update(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    initial_file_system: &PrecompiledComponent,
    max_payload_size: Option<usize>,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let mut overrides = snapshotting(&store, CONFIRMATION_WAIT, None);
        let configure = overrides.configure.take();
        overrides.configure = Some(Arc::new(move |config| {
            if let Some(configure) = &configure {
                configure(config);
            }
            if let Some(max_payload_size) = max_payload_size {
                config.oplog.max_payload_size = max_payload_size;
            }
        }));
        let executor = crate::fork::start_with_local_resume_and(deps, &context, overrides).await?;
        let source = Agent::start(
            &executor,
            &context,
            initial_file_system,
            "fork-manual-admission",
            &[],
        )
        .await?;
        source
            .apply_and_confirm(
                &executor,
                Operation::Write {
                    path: "kept.txt",
                    content: "kept",
                },
            )
            .await?;
        let source_revision = source.component.revision;
        store.set_save_delay(Duration::from_secs(60));
        let updated = executor
            .update_component_with_files(
                &source.component.id,
                AGENT_TYPE,
                "it_initial_file_system_release",
                vec![],
            )
            .await?;
        let before_update = executor
            .stored_oplog(&source.worker_id.agent_id)
            .await
            .len();
        executor
            .manual_update_worker(&source.worker_id, updated.revision, false)
            .await?;
        let admission = poll_some(
            SNAPSHOT_TIMEOUT,
            "the admission of the queued invocation",
            || async {
                Ok(executor
                    .stored_oplog(&source.worker_id.agent_id)
                    .await
                    .iter()
                    .enumerate()
                    .skip(before_update)
                    .find(|(_, entry)| matches!(entry, OplogEntry::PendingAgentInvocation { .. }))
                    .map(|(position, _)| OplogIndex::from_u64(position as u64 + 1)))
            },
        )
        .await?;
        let target = source.fork_target("fork-manual-admission")?;

        // The cut ends at the invocation, so the entries that the update writes later are not in
        // the prefix of the fork.
        store.set_save_delay(Duration::ZERO);
        source.fork_into(&executor, &target, admission).await?;
        let tree = target.describe(&executor).await?;
        let metadata = executor.get_worker_metadata(&target.worker_id).await?;
        let cancellations = executor
            .stored_oplog(&target.worker_id.agent_id)
            .await
            .into_iter()
            .filter_map(|entry| match entry {
                OplogEntry::FailedUpdate {
                    target_revision,
                    update_attempt_index,
                    details,
                    ..
                } => Some((target_revision, update_attempt_index, details)),
                OplogEntry::CancelPendingInvocation { .. } => {
                    Some((ComponentRevision::INITIAL, None, None))
                }
                _ => None,
            })
            .collect::<Vec<_>>();

        assert_eq!(
            tree,
            [r#"kept.txt file links=1 writable=true content="kept""#].map(String::from)
        );
        assert_eq!(
            cancellations,
            vec![(
                updated.revision,
                Some(admission),
                Some("cancelled by fork".to_string())
            )]
        );
        assert_eq!(metadata.component_revision, source_revision);
        assert_eq!(metadata.pending_invocation_count, 0);
        assert!(
            !metadata
                .updates
                .iter()
                .any(|record| matches!(record, UpdateRecord::PendingUpdate(_))),
            "{:?}",
            metadata.updates
        );
        Ok(())
    })
    .await
}

#[test]
#[timeout("4m")]
async fn a_fork_after_an_assisted_update_restores_its_snapshot_and_is_refused_without_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = crate::fork::start_with_local_resume_and(
            deps,
            &context,
            snapshotting(&store, CONFIRMATION_WAIT, None),
        )
        .await?;
        let source = Agent::start(
            &executor,
            &context,
            initial_file_system,
            "fork-assisted-source",
            &[],
        )
        .await?;
        let (selected_index, selected) = source
            .apply_and_confirm(
                &executor,
                Operation::Write {
                    path: "before.txt",
                    content: "before",
                },
            )
            .await?;
        let (updated, restored_from) = source.automatic_update(&executor).await?;
        let cut = OplogIndex::from_u64(
            executor
                .stored_oplog(&updated.worker_id.agent_id)
                .await
                .len() as u64,
        );
        let tree = updated.describe(&executor).await?;
        let source_incarnation = updated.incarnation(&executor, &context).await?;
        let target_of = || updated.fork_target("fork-assisted-source");
        let target = target_of()?;

        updated.fork_into(&executor, &target, cut).await?;
        let restores = store.restored_names().len();
        let (_, restored) = target.restart_and_describe(&executor, &context).await?;
        store
            .lose(&source_incarnation.0, source_incarnation.1, &selected)
            .await;
        let refused = target_of()?;
        let refusal = updated
            .fork_into(&executor, &refused, cut)
            .await
            .err()
            .map(|error| error.to_string());

        assert_eq!(restored_from, Some(selected_index));
        assert_eq!(restored, tree);
        // The target restores the snapshot of the assisted update at each start: at the
        // activation of the fork and at the restart.
        let restored_names = store.restored_names().split_off(restores);
        assert!(
            !restored_names.is_empty() && restored_names.iter().all(|name| *name == selected),
            "{restored_names:?}"
        );
        assert!(
            refusal
                .as_deref()
                .is_some_and(|refusal| refusal.contains(&selected)),
            "{refusal:?}"
        );
        Ok(())
    })
    .await
}

/// Deletes each periodic snapshot of the incarnation from `store` except `kept`.
async fn lose_periodic_snapshots_except(
    store: &TestFilesystemSnapshotStore,
    incarnation: &(OwnedAgentId, AgentFingerprint),
    kept: &str,
) {
    futures::stream::iter(store.snapshot_names(&incarnation.0, incarnation.1).await)
        .filter(|name| std::future::ready(name.starts_with("p-") && name != kept))
        .for_each(|name| async move { store.lose(&incarnation.0, incarnation.1, &name).await })
        .await;
}

#[test]
#[timeout("4m")]
async fn an_assisted_update_restores_the_files_before_its_record_and_replays_a_write_after_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor =
            start_snapshotting(deps, &context, &store, Duration::from_secs(2), None).await?;
        let agent = Agent::start(
            &executor,
            &context,
            initial_file_system,
            "assisted-files",
            &[],
        )
        .await?;
        let (selected_index, selected) = agent
            .apply_and_confirm(&executor, write("before.txt"))
            .await?;
        // The save of the record after the next write stays held, so that record is not usable
        // and the write is in the history after the selected record.
        let held = store.hold_next_save();
        agent.apply_all(&executor, &[write("after.txt")]).await?;
        poll_some(
            SNAPSHOT_TIMEOUT,
            "the held upload to get its name",
            || async { Ok(held.name()) },
        )
        .await?;
        let target = agent.new_revision(&executor).await?;

        agent.automatic_update_to(&executor, &target).await?;
        let updated = agent.on(&target);
        let selection = updated.assisted_selection(&executor).await?;
        let outcomes = updated.update_results(&executor).await?;
        let after_update = updated.describe(&executor).await?;
        held.release();
        let (_, after_restart) = updated.restart_and_describe(&executor, &context).await?;

        assert_eq!(selection, Some((selected_index, Some(selected.clone()))));
        assert_eq!(outcomes, [format!("updated to {:?}", target.revision)]);
        assert!(store.restored_names().contains(&selected));
        assert_eq!(after_update, [written("after.txt"), written("before.txt")]);
        assert_eq!(after_restart, after_update);
        Ok(())
    })
    .await
}

#[test]
#[timeout("4m")]
async fn a_start_after_an_assisted_update_whose_newer_records_are_lost_restores_the_record_of_the_update(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
        let agent = Agent::start(
            &executor,
            &context,
            initial_file_system,
            "assisted-baseline",
            &[],
        )
        .await?;
        let (selected_index, selected) = agent
            .apply_and_confirm(&executor, write("before.txt"))
            .await?;
        let target = agent.new_revision(&executor).await?;
        agent.automatic_update_to(&executor, &target).await?;
        let updated = agent.on(&target);
        let selection = updated.assisted_selection(&executor).await?;
        // More newer records than retention keeps, each older than the next by more than the
        // clock skew margin of the store.
        futures::stream::iter(["first.txt", "second.txt", "third.txt"])
            .then(|path| {
                store.advance_clock(SNAPSHOT_SPACING);
                updated.apply_and_confirm(&executor, write(path))
            })
            .try_collect::<Vec<_>>()
            .await?;
        let incarnation = updated.incarnation(&executor, &context).await?;
        let live = updated.describe(&executor).await?;
        lose_periodic_snapshots_except(&store, &incarnation, &selected).await;
        let restores = store.restored_names().len();

        let (_, restarted) = updated.restart_and_describe(&executor, &context).await?;
        let completed = store.completed_restore_names();
        let outcomes = updated.update_results(&executor).await?;

        assert_eq!(selection, Some((selected_index, Some(selected.clone()))));
        assert_eq!(restarted, live);
        assert_eq!(completed.last(), Some(&selected));
        assert!(
            store
                .restored_names()
                .get(restores..)
                .is_some_and(|names| names.contains(&selected)),
            "{:?}",
            store.restored_names()
        );
        assert_eq!(outcomes, [format!("updated to {:?}", target.revision)]);
        Ok(())
    })
    .await
}

#[test]
#[timeout("4m")]
async fn an_assisted_update_waits_for_the_upload_of_the_newest_record_and_selects_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
        let agent = Agent::start(
            &executor,
            &context,
            initial_file_system,
            "assisted-unconfirmed",
            &[],
        )
        .await?;
        agent
            .apply_and_confirm(&executor, write("before.txt"))
            .await?;
        let held = store.hold_next_save();
        agent.apply_all(&executor, &[write("after.txt")]).await?;
        let unconfirmed = poll_some(
            SNAPSHOT_TIMEOUT,
            "the held upload to get its name",
            || async { Ok(held.name()) },
        )
        .await?;
        let unconfirmed_index = poll_some(
            SNAPSHOT_TIMEOUT,
            "the snapshot record of the unconfirmed upload",
            || async {
                Ok(executor
                    .get_oplog(&agent.worker_id, OplogIndex::INITIAL)
                    .await?
                    .into_iter()
                    .find_map(|entry| match entry.entry {
                        PublicOplogEntry::Snapshot(snapshot)
                            if snapshot.filesystem_snapshot.as_deref()
                                == Some(unconfirmed.as_str()) =>
                        {
                            Some(entry.oplog_index)
                        }
                        _ => None,
                    }))
            },
        )
        .await?;
        let target = agent.new_revision(&executor).await?;
        // A stop does not wait for the upload; the next start of the agent does.
        agent.stop(&executor, &context).await?;

        executor
            .auto_update_worker(&agent.worker_id, target.revision, false)
            .await?;
        executor.resume(&agent.worker_id, false).await?;
        // While the upload of the newest record is held, the start waits for it before it
        // chooses the strategy: a start that did not wait would write a strategy of the
        // previous record now.
        let strategy_while_held = poll_some(
            Duration::from_secs(3),
            "a second pending update while the upload is held",
            || async {
                let strategies = executor
                    .get_oplog(&agent.worker_id, OplogIndex::INITIAL)
                    .await?
                    .into_iter()
                    .filter(|entry| matches!(entry.entry, PublicOplogEntry::PendingUpdate(_)))
                    .count();
                Ok((strategies > 1).then_some(()))
            },
        )
        .await;
        held.release();
        executor
            .wait_for_component_revision(&agent.worker_id, target.revision, Duration::from_secs(60))
            .await?;
        let updated = agent.on(&target);
        let selection = updated.assisted_selection(&executor).await?;
        let records = updated.records(&executor).await?;
        let tree = updated.describe(&executor).await?;

        let kinds = executor
            .get_oplog(&agent.worker_id, OplogIndex::INITIAL)
            .await?
            .iter()
            .map(|entry| format!("{} {}", entry.oplog_index, entry_kind(&entry.entry)))
            .collect::<Vec<_>>();
        assert!(
            strategy_while_held.is_err(),
            "the start chose a strategy while the upload of the newest record was held: {kinds:?}"
        );
        assert_eq!(
            selection,
            Some((unconfirmed_index, Some(unconfirmed.clone()))),
            "{kinds:?}"
        );
        assert!(records.is_confirmed(&unconfirmed), "{records:?}");
        assert_eq!(tree, [written("after.txt"), written("before.txt")]);
        Ok(())
    })
    .await
}

#[test]
#[timeout("4m")]
async fn a_lost_snapshot_of_an_assisted_update_fails_it_once_and_the_next_request_takes_the_previous_record(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
        let agent = Agent::start(
            &executor,
            &context,
            initial_file_system,
            "assisted-lost",
            &[],
        )
        .await?;
        let (previous_index, previous) = agent
            .apply_and_confirm(&executor, write("first.txt"))
            .await?;
        let (_, lost) = agent
            .apply_and_confirm(&executor, write("second.txt"))
            .await?;
        let incarnation = agent.incarnation(&executor, &context).await?;
        store.lose(&incarnation.0, incarnation.1, &lost).await;
        let target = agent.new_revision(&executor).await?;

        agent.automatic_update_to(&executor, &target).await?;
        let first = agent.update_results(&executor).await?;
        let source_revision = executor
            .get_worker_metadata(&agent.worker_id)
            .await?
            .component_revision;
        agent.automatic_update_to(&executor, &target).await?;
        let second = agent.update_results(&executor).await?;
        let updated = agent.on(&target);
        let selection = updated.assisted_selection(&executor).await?;
        let tree = updated.describe(&executor).await?;

        assert_eq!(first.len(), 1, "{first:?}");
        assert!(
            first[0].contains("UPDATE_SNAPSHOT_UNAVAILABLE: "),
            "{first:?}"
        );
        assert_eq!(source_revision, agent.component.revision);
        assert_eq!(
            second.get(1),
            Some(&format!("updated to {:?}", target.revision)),
            "{second:?}"
        );
        assert_eq!(selection, Some((previous_index, Some(previous))));
        assert_eq!(tree, [written("first.txt"), written("second.txt")]);
        Ok(())
    })
    .await
}

#[test]
#[timeout("6m")]
async fn a_revert_to_records_whose_snapshots_retention_deleted_fails_one_request_per_record_and_then_replays(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
        let agent = Agent::start(
            &executor,
            &context,
            initial_file_system,
            "assisted-revert-deleted",
            &[],
        )
        .await?;
        let confirmed = futures::stream::iter(["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"])
            .then(|path| {
                store.advance_clock(SNAPSHOT_SPACING);
                agent.apply_and_confirm(&executor, write(path))
            })
            .try_collect::<Vec<_>>()
            .await?;
        let incarnation = agent.incarnation(&executor, &context).await?;
        let (_, kept) = &confirmed[4];
        let held = store_keeps(&store, &incarnation, kept, 2).await?;
        // The cut keeps the records of the first two writes, whose snapshots retention deleted.
        let cut = executor
            .get_oplog(&agent.worker_id, OplogIndex::INITIAL)
            .await?
            .into_iter()
            .find_map(|entry| match entry.entry {
                PublicOplogEntry::SnapshotConfirmed(confirmed_record)
                    if confirmed_record.filesystem_snapshot == confirmed[1].1 =>
                {
                    Some(entry.oplog_index)
                }
                _ => None,
            })
            .ok_or_else(|| anyhow!("the second record has no confirmation"))?;
        executor
            .revert(
                &agent.worker_id,
                RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                    last_oplog_index: cut,
                }),
            )
            .await?;
        let target = agent.new_revision(&executor).await?;

        // The update reaches the first start after the revert, which selects the last record.
        executor
            .auto_update_worker(&agent.worker_id, target.revision, false)
            .await?;
        executor.resume(&agent.worker_id, false).await?;
        let first = poll_some(
            UPDATE_TIMEOUT,
            "the outcome of the first update",
            || async {
                let results = agent.update_results(&executor).await?;
                Ok((!results.is_empty()).then_some(results))
            },
        )
        .await;
        // The start on the source after the failure skips the previous record too, because its
        // snapshot is also gone, and only a start that prepares the agent ends that skip. The
        // agent waits for a command only after that start, so the next request selects the
        // previous record and fails on it. An invocation would add a newer record.
        let owned = agent.owned(&context);
        let prepared = match first {
            Ok(_) => {
                poll_some(UPDATE_TIMEOUT, "the agent to be evicted", || async {
                    Ok(executor.worker_eviction_class(&owned).await.map(|_| ()))
                })
                .await
            }
            Err(error) => Err(error),
        };
        let outcomes = match prepared {
            Ok(()) => {
                futures::stream::iter(0..2)
                    .then(|_| agent.automatic_update_to(&executor, &target))
                    .try_collect::<Vec<_>>()
                    .await
            }
            Err(error) => Err(error),
        };
        let results = agent.update_results(&executor).await?;
        let updated = agent.on(&target);
        let selection = updated.assisted_selection(&executor).await?;
        let tree = updated.describe(&executor).await?;

        assert!(!held.contains(&confirmed[0].1) && !held.contains(&confirmed[1].1));
        outcomes.with_context(|| format!("{results:?}"))?;
        // Each request fails on one record whose snapshot is gone, and excludes that record.
        assert_eq!(results.len(), 3, "{results:?}");
        assert!(
            results[..2]
                .iter()
                .all(|result| result.contains("UPDATE_SNAPSHOT_UNAVAILABLE: ")),
            "{results:?}"
        );
        assert_eq!(results[2], format!("updated to {:?}", target.revision));
        assert_eq!(selection, None);
        assert_eq!(tree, [written("a.txt"), written("b.txt")]);
        Ok(())
    })
    .await
}

#[test]
#[timeout("4m")]
async fn an_executor_shutdown_while_an_assisted_update_restores_its_record_writes_no_failed_update_and_a_start_from_a_status_checkpoint_completes_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor =
            start_with_overrides(deps, &context, snapshotting_with_checkpoints(&store)).await?;
        let agent = Agent::start(
            &executor,
            &context,
            initial_file_system,
            "assisted-shutdown",
            &[],
        )
        .await?;
        let (selected_index, selected) = agent
            .apply_and_confirm(&executor, write("before.txt"))
            .await?;
        let target = agent.new_revision(&executor).await?;
        let held = store.hold_next_restore();
        executor
            .auto_update_worker(&agent.worker_id, target.revision, false)
            .await?;
        let restoring = poll_some(
            SNAPSHOT_TIMEOUT,
            "the held upload to get its name",
            || async { Ok(held.name()) },
        )
        .await?;
        drop(executor);

        let restarted =
            start_with_overrides(deps, &context, snapshotting_with_checkpoints(&store)).await?;
        let checkpoint = restarted
            .status_checkpoint(&agent.worker_id.agent_id)
            .await?;
        restarted
            .remove_cached_status(&agent.worker_id.agent_id)
            .await?;
        restarted.resume(&agent.worker_id, false).await?;
        restarted
            .wait_for_component_revision(&agent.worker_id, target.revision, Duration::from_secs(60))
            .await?;
        let updated = agent.on(&target);
        let selection = updated.assisted_selection(&restarted).await?;
        let outcomes = updated.update_results(&restarted).await?;
        let tree = updated.describe(&restarted).await?;
        held.release();

        // The start folds the status from a checkpoint that covers the selected record, and the
        // entries after it, the strategy among them.
        assert!(
            checkpoint
                .as_ref()
                .is_some_and(|checkpoint| checkpoint.oplog_idx >= selected_index),
            "{:?}",
            checkpoint.map(|checkpoint| checkpoint.oplog_idx)
        );
        assert_eq!(restoring, selected);
        assert_eq!(selection, Some((selected_index, Some(selected))));
        assert_eq!(outcomes, [format!("updated to {:?}", target.revision)]);
        assert_eq!(tree, [written("before.txt")]);
        Ok(())
    })
    .await
}

#[test]
#[timeout("4m")]
async fn a_failed_store_call_while_a_start_restores_the_record_of_an_update_retries_the_start(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor =
            start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
        let assisted = Agent::start(
            &executor,
            &context,
            initial_file_system,
            "assisted-transient-restore",
            &[],
        )
        .await?;
        let (_, selected) = assisted
            .apply_and_confirm(&executor, write("before.txt"))
            .await?;
        let assisted_target = assisted.new_revision(&executor).await?;
        assisted
            .automatic_update_to(&executor, &assisted_target)
            .await?;
        let manual = Agent::start(
            &executor,
            &context,
            initial_file_system,
            "manual-transient-restore",
            &[],
        )
        .await?;
        manual
            .apply_and_confirm(&executor, write("before.txt"))
            .await?;
        let manual_target = manual.manual_update(&executor, vec![]).await?;
        let manual_incarnation = manual.incarnation(&executor, &context).await?;
        let manual_name = update_names(&store, &manual_incarnation)
            .await
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("the manual update has no snapshot"))?;

        let restarts = futures::stream::iter([
            (assisted.on(&assisted_target), selected),
            (manual.on(&manual_target), manual_name),
        ])
        .then(|(agent, baseline)| {
            let (store, executor, context) = (&store, &executor, &context);
            async move {
                let incarnation = agent.incarnation(executor, context).await?;
                lose_periodic_snapshots_except(store, &incarnation, &baseline).await;
                let restores = store.restored_names().len();
                store.fail_next_restores(1);
                agent.stop(executor, context).await?;
                let key = golem_common::model::IdempotencyKey::fresh();
                let invocation_id = executor
                    .external_invocation_key(&agent.worker_id.agent_id, &key, "apply")
                    .await?;
                let rename = || agent.invoke(
                    executor, Some(&key), "apply",
                    data_value!("rename".to_string(), "before.txt".to_string(), "after.txt".to_string()),
                );
                let result = within(UPDATE_TIMEOUT, "the rename after the update", rename())
                    .await
                    .and_then(|result| result);
                let result = match result {
                    Ok(result) => result,
                    Err(error) => {
                        let updates = agent.update_results(executor).await.ok();
                        return Err(error.context(format!(
                            "restores {:?}, updates {updates:?}",
                            store.restored_names()
                        )));
                    }
                };
                assert_eq!(result.into_typed::<String>()?, "ok");
                assert_eq!(rename().await?.into_typed::<String>()?, "ok");
                let oplog = executor.get_oplog(&agent.worker_id, OplogIndex::INITIAL).await?;
                assert_eq!(oplog.iter().filter(|entry| matches!(&entry.entry,
                    PublicOplogEntry::AgentInvocationStarted(start) if matches!(&start.invocation,
                        PublicAgentInvocation::AgentMethodInvocation(invoked) if invoked.invocation_id == invocation_id)
                )).count(), 1);
                agent.apply_all(executor, &[Operation::Rename { from: "after.txt", to: "continued.txt" }]).await?;
                let tree = agent.describe(executor).await?;
                let restored = store.restored_names().split_off(restores);
                let outcomes = agent.update_results(executor).await?;
                anyhow::Ok((baseline, tree, restored, outcomes))
            }
        })
        .try_collect::<Vec<_>>()
        .await?;

        restarts
            .into_iter()
            .for_each(|(baseline, tree, restored, outcomes)| {
                assert_eq!(tree, [r#"continued.txt file links=1 writable=true content="before.txt""#]);
                assert_eq!(restored, [baseline.clone(), baseline]);
                assert_eq!(outcomes.len(), 1, "{outcomes:?}");
                assert!(outcomes[0].starts_with("updated to"), "{outcomes:?}");
            });
        Ok(())
    })
    .await
}

/// Whether the oplog of `agent` holds a strategy entry after its last admission of an automatic
/// update within `limit`.
async fn strategy_within(
    agent: &Agent,
    executor: &TestWorkerExecutor,
    admissions: usize,
    limit: Duration,
) -> bool {
    poll_some(limit, "the pending update", || async {
        let pending = executor
            .get_oplog(&agent.worker_id, OplogIndex::INITIAL)
            .await?
            .into_iter()
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::PendingUpdate(_)))
            .count();
        Ok((pending > admissions).then_some(()))
    })
    .await
    .is_ok()
}

#[test]
#[timeout("4m")]
async fn an_automatic_update_of_a_loaded_agent_waits_for_the_upload_of_the_newest_record_and_selects_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
        let agent = Agent::start(
            &executor,
            &context,
            initial_file_system,
            "assisted-loaded",
            &[],
        )
        .await?;
        agent
            .apply_and_confirm(&executor, write("before.txt"))
            .await?;
        let held = store.hold_next_save();
        agent.apply_all(&executor, &[write("after.txt")]).await?;
        let uploading = poll_some(
            SNAPSHOT_TIMEOUT,
            "the held upload to get its name",
            || async { Ok(held.name()) },
        )
        .await?;
        let uploading_index = agent.newest_record(&executor).await?;
        let first = agent.new_revision(&executor).await?;

        // The agent stays loaded: the update restarts it in place.
        executor
            .auto_update_worker(&agent.worker_id, first.revision, false)
            .await?;
        let chosen_while_held = strategy_within(&agent, &executor, 1, Duration::from_secs(3)).await;
        held.release();
        executor
            .wait_for_component_revision(&agent.worker_id, first.revision, Duration::from_secs(60))
            .await?;
        let updated = agent.on(&first);
        let first_selection = updated.assisted_selection(&executor).await?;

        // Without an upload in flight, the next update does not wait.
        let (_, latest) = updated
            .apply_and_confirm(&executor, write("latest.txt"))
            .await?;
        let latest_index = updated.newest_record(&executor).await?;
        let second = updated.new_revision(&executor).await?;
        let (waited, took) = timed(async {
            executor
                .auto_update_worker(&updated.worker_id, second.revision, false)
                .await?;
            executor
                .wait_for_component_revision(
                    &updated.worker_id,
                    second.revision,
                    Duration::from_secs(60),
                )
                .await
        })
        .await;
        waited?;
        let second_selection = updated.on(&second).assisted_selection(&executor).await?;
        let tree = updated.on(&second).describe(&executor).await?;

        assert!(
            !chosen_while_held,
            "the update chose its strategy while the upload of the newest record was held"
        );
        assert_eq!(first_selection, Some((uploading_index, Some(uploading))));
        assert_eq!(second_selection, Some((latest_index, Some(latest))));
        assert!(
            took < Duration::from_secs(10),
            "the second update took {took:?}"
        );
        assert_eq!(
            tree,
            [
                written("after.txt"),
                written("before.txt"),
                written("latest.txt")
            ]
        );
        Ok(())
    })
    .await
}

/// Gives one agent an unload deadline of `budget` from the unload.
struct ShortUnloadDeadline {
    target: OwnedAgentId,
    budget: Duration,
}

#[async_trait::async_trait]
impl WorkerDeletionHook for ShortUnloadDeadline {
    fn unload_deadline(
        &self,
        owned_agent_id: &OwnedAgentId,
        deadline: std::time::Instant,
    ) -> std::time::Instant {
        if owned_agent_id == &self.target {
            std::time::Instant::now() + self.budget
        } else {
            deadline
        }
    }

    async fn before_stage(
        &self,
        _owned_agent_id: &OwnedAgentId,
        _stage: WorkerDeletionStage,
    ) -> Result<(), WorkerExecutorError> {
        Ok(())
    }
}

/// The wait of an automatic update of a loaded agent for an upload does not use up the unload
/// deadline of the restart: an upload held for longer than that deadline still lets the update
/// select its record and restart the agent in place.
#[test]
#[timeout("4m")]
async fn an_automatic_update_that_waits_for_an_upload_longer_than_the_unload_deadline_restarts_the_agent_in_place(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
        let agent = Agent::start(
            &executor,
            &context,
            initial_file_system,
            "assisted-slow-upload",
            &[],
        )
        .await?;
        executor.set_worker_deletion_hook(Arc::new(ShortUnloadDeadline {
            target: agent.owned(&context),
            budget: Duration::from_secs(1),
        }));
        agent
            .apply_and_confirm(&executor, write("before.txt"))
            .await?;
        let held = store.hold_next_save();
        agent.apply_all(&executor, &[write("after.txt")]).await?;
        let uploading = poll_some(
            SNAPSHOT_TIMEOUT,
            "the held upload to get its name",
            || async { Ok(held.name()) },
        )
        .await?;
        let uploading_index = agent.newest_record(&executor).await?;
        let first = agent.new_revision(&executor).await?;

        executor
            .auto_update_worker(&agent.worker_id, first.revision, false)
            .await?;
        // The upload stays held for longer than the unload deadline.
        let chosen_while_held = strategy_within(&agent, &executor, 1, Duration::from_secs(4)).await;
        held.release();
        executor
            .wait_for_component_revision(&agent.worker_id, first.revision, Duration::from_secs(60))
            .await?;
        let updated = agent.on(&first);
        let selection = updated.assisted_selection(&executor).await?;
        let tree = updated.describe(&executor).await?;

        assert!(
            !chosen_while_held,
            "the update chose its strategy while the upload of the newest record was held"
        );
        assert_eq!(selection, Some((uploading_index, Some(uploading))));
        assert_eq!(tree, [written("after.txt"), written("before.txt")]);
        Ok(())
    })
    .await
}

/// A revert or a delete of a loaded agent whose automatic update waits for an upload ends the
/// wait: neither waits for the upload or for `confirmation_wait`.
#[test]
#[timeout("4m")]
async fn a_revert_or_a_delete_during_the_wait_of_an_automatic_update_for_an_upload_does_not_wait_for_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
        let mut outcomes = Vec::new();
        for revert in [true, false] {
            let name = if revert {
                "revert-during-wait"
            } else {
                "delete-during-wait"
            };
            let agent = Agent::start(&executor, &context, initial_file_system, name, &[]).await?;
            agent
                .apply_and_confirm(&executor, write("before.txt"))
                .await?;
            let held = store.hold_next_save();
            agent.apply_all(&executor, &[write("after.txt")]).await?;
            poll_some(
                SNAPSHOT_TIMEOUT,
                "the held upload to get its name",
                || async { Ok(held.name()) },
            )
            .await?;
            let uploading_index = agent.newest_record(&executor).await?;
            let first = agent.new_revision(&executor).await?;
            executor
                .auto_update_worker(&agent.worker_id, first.revision, false)
                .await?;
            let chosen_while_held =
                strategy_within(&agent, &executor, 1, Duration::from_secs(3)).await;
            let (stopped, took) = timed(within(Duration::from_secs(20), name, async {
                if revert {
                    executor
                        .revert(
                            &agent.worker_id,
                            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                                last_oplog_index: uploading_index,
                            }),
                        )
                        .await
                } else {
                    executor.delete_worker(&agent.worker_id).await
                }
            }))
            .await;
            held.release();
            outcomes.push((name, chosen_while_held, stopped.is_ok(), took));
            stopped.context(name)??;
        }

        outcomes
            .iter()
            .for_each(|(name, chosen_while_held, stopped, took)| {
                assert!(!chosen_while_held, "{name}: the update did not wait");
                assert!(
                    *stopped && *took < Duration::from_secs(10),
                    "{name} took {took:?}"
                );
            });
        Ok(())
    })
    .await
}
