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

//! Manual updates of an agent with filesystem snapshots, also while an upload runs.

use super::*;
use golem_api_grpc::proto::golem::shardmanager::ShardId;
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    RevokeShardsRequest, revoke_shards_response,
};
use golem_worker_executor_test_utils::Teardown;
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

#[test]
#[timeout("4m")]
async fn a_manual_update_brings_the_files_into_the_target_revision(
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
            "manual-update",
            &[entry(
                "foo.txt",
                "/ro-old.txt",
                AgentFilePermissions::ReadOnly,
            )],
        )
        .await?;
        agent
            .apply_all(
                &executor,
                &[
                    Operation::Mkdir { path: "work" },
                    Operation::Write {
                        path: "work/state.db",
                        content: "rows",
                    },
                ],
            )
            .await?;
        // Let the periodic upload end first, so the manual update is admitted at once and does not
        // wait for the running upload.
        agent.confirmed(&executor).await?;
        let saves = store.save_count();

        let updated = executor
            .update_component_with_files(
                &agent.component.id,
                AGENT_TYPE,
                "it_initial_file_system_release",
                vec![entry(
                    "bar.txt",
                    "/ro-new.txt",
                    AgentFilePermissions::ReadOnly,
                )],
            )
            .await?;
        executor
            .manual_update_worker(&agent.worker_id, updated.revision, false)
            .await?;
        executor
            .wait_for_component_revision(
                &agent.worker_id,
                updated.revision,
                Duration::from_secs(60),
            )
            .await?;
        let updated_agent = Agent {
            component: updated,
            agent: agent.agent.clone(),
            worker_id: agent.worker_id.clone(),
        };
        let after_update = updated_agent.describe(&executor).await?;
        let restarted = executor.restart(Teardown::Release).await?;

        assert!(store.save_count() > saves);
        assert_eq!(
            after_update,
            [
                r#"ro-new.txt file links=1 writable=false content="bar\n""#,
                "work dir",
                r#"work/state.db file links=1 writable=true content="rows""#,
            ]
            .map(String::from)
        );
        assert_eq!(updated_agent.describe(&restarted).await?, after_update);
        Ok(())
    })
    .await
}

#[test]
#[timeout("6m")]
async fn a_changed_file_at_a_changed_declaration_fails_both_updates_the_same_way(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
        let files = [entry(
            "baz.txt",
            "/config.txt",
            AgentFilePermissions::ReadWrite,
        )];
        let manual =
            Agent::start(&executor, &context, initial_file_system, "manual", &files).await?;
        let automatic = Agent {
            worker_id: executor
                .start_agent(&manual.component.id, agent_key!(AGENT_TYPE, "automatic"))
                .await?,
            agent: Some(agent_key!(AGENT_TYPE, "automatic")),
            component: manual.component.clone(),
        };
        manual
            .apply_all(
                &executor,
                &[Operation::Write {
                    path: "config.txt",
                    content: "changed",
                }],
            )
            .await?;
        automatic
            .apply_all(
                &executor,
                &[Operation::Write {
                    path: "config.txt",
                    content: "changed",
                }],
            )
            .await?;
        let manual_before = manual.describe(&executor).await?;
        let automatic_before = automatic.describe(&executor).await?;
        let updated = executor
            .update_component_with_files(
                &manual.component.id,
                AGENT_TYPE,
                "it_initial_file_system_release",
                vec![entry(
                    "foo.txt",
                    "/config.txt",
                    AgentFilePermissions::ReadWrite,
                )],
            )
            .await?;

        executor
            .manual_update_worker(&manual.worker_id, updated.revision, false)
            .await?;
        executor
            .auto_update_worker(&automatic.worker_id, updated.revision, false)
            .await?;
        let manual_failures = manual.failed_updates(&executor).await?;
        let automatic_failures = automatic.failed_updates(&executor).await?;

        assert!(
            manual_failures
                .iter()
                .any(|failure| failure.contains("config.txt")),
            "{manual_failures:?}"
        );
        assert!(
            automatic_failures
                .iter()
                .any(|failure| failure.contains("config.txt")),
            "{automatic_failures:?}"
        );
        assert_eq!(manual.describe(&executor).await?, manual_before);
        // A failed automatic update writes its failed update once at the update point, and the
        // agent starts again at its current revision.
        let automatic_after = poll_some(
            UPDATE_TIMEOUT,
            "the automatic update after the manual one",
            || async { Ok(automatic.describe(&executor).await.ok()) },
        )
        .await?;
        assert_eq!(automatic_after, automatic_before);
        assert_eq!(
            (manual_failures.len(), automatic_failures.len()),
            (1, 1),
            "{manual_failures:?} {automatic_failures:?}"
        );

        // A restart neither writes a failed update again nor loses it.
        let restarted = executor.restart(Teardown::Release).await?;
        assert_eq!(manual.describe(&restarted).await?, manual_before);
        assert_eq!(automatic.describe(&restarted).await?, automatic_before);
        assert_eq!(
            (
                manual.records(&restarted).await?.failed_updates.len(),
                automatic.records(&restarted).await?.failed_updates.len(),
                restarted
                    .get_worker_metadata(&manual.worker_id)
                    .await?
                    .component_revision,
                restarted
                    .get_worker_metadata(&automatic.worker_id)
                    .await?
                    .component_revision,
            ),
            (1, 1, manual.component.revision, manual.component.revision)
        );
        Ok(())
    })
    .await
}

#[test]
#[timeout("4m")]
async fn a_manual_update_during_an_upload_waits_for_the_upload_and_succeeds(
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
            "update-waits",
            &[],
        )
        .await?;
        store.set_save_delay(Duration::from_secs(2));
        agent
            .apply_all(
                &executor,
                &[Operation::Write {
                    path: "state.db",
                    content: "rows",
                }],
            )
            .await?;
        poll_some(SNAPSHOT_TIMEOUT, "a named snapshot record", || async {
            let records = agent.records(&executor).await?;
            Ok(records.oldest_name())
        })
        .await?;
        let updated = executor
            .update_component_with_files(
                &agent.component.id,
                AGENT_TYPE,
                "it_initial_file_system_release",
                vec![],
            )
            .await?;

        executor
            .manual_update_worker(&agent.worker_id, updated.revision, false)
            .await?;
        executor
            .wait_for_component_revision(
                &agent.worker_id,
                updated.revision,
                Duration::from_secs(60),
            )
            .await?;
        store.set_save_delay(Duration::ZERO);
        let updated_agent = Agent {
            component: updated,
            agent: agent.agent.clone(),
            worker_id: agent.worker_id.clone(),
        };
        let tree = updated_agent.describe(&executor).await?;
        let records = updated_agent.records(&executor).await?;

        assert!(records.failed_updates.is_empty(), "{records:?}");
        assert_eq!(
            tree,
            [r#"state.db file links=1 writable=true content="rows""#].map(String::from)
        );
        Ok(())
    })
    .await
}

#[test]
#[timeout("4m")]
async fn a_named_manual_update_record_fails_a_start_without_filesystem_snapshots_visibly(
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
            "disabled-start",
            &[],
        )
        .await?;
        agent
            .apply_all(
                &executor,
                &[Operation::Write {
                    path: "state.db",
                    content: "rows",
                }],
            )
            .await?;
        agent.confirmed(&executor).await?;
        let updated = executor
            .update_component_with_files(
                &agent.component.id,
                AGENT_TYPE,
                "it_initial_file_system_release",
                vec![],
            )
            .await?;
        executor
            .manual_update_worker(&agent.worker_id, updated.revision, false)
            .await?;
        executor
            .wait_for_component_revision(
                &agent.worker_id,
                updated.revision,
                Duration::from_secs(60),
            )
            .await?;
        executor.release().await?;

        let root = tempfile::tempdir()?;
        let disabled = start_replaying(deps, &context, root.path()).await?;
        let started = agent.describe(&disabled).await;
        let metadata = disabled.get_worker_metadata(&agent.worker_id).await?;

        let error = format!("{:?}", started.err());
        assert!(
            error.contains("filesystem snapshots are disabled on this executor"),
            "{error}"
        );
        assert!(
            metadata
                .last_error
                .as_deref()
                .is_some_and(|error| error.contains("filesystem snapshots are disabled")),
            "{metadata:?}"
        );
        Ok(())
    })
    .await
}

/// A pending manual update whose filesystem snapshot the store lost fails the update with a
/// stable code, and the agent keeps running on its source revision with its files.
#[test]
#[timeout("4m")]
async fn a_pending_manual_update_whose_snapshot_is_lost_fails_and_the_agent_stays_on_its_source(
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
            "lost-manual-update",
            &[],
        )
        .await?;
        agent
            .apply_all(
                &executor,
                &[Operation::Write {
                    path: "state.db",
                    content: "rows",
                }],
            )
            .await?;
        agent.confirmed(&executor).await?;

        let held = store.hold_next_save();
        let updated = executor
            .update_component_with_files(
                &agent.component.id,
                AGENT_TYPE,
                "it_initial_file_system_release",
                vec![],
            )
            .await?;
        executor
            .manual_update_worker(&agent.worker_id, updated.revision, false)
            .await?;
        let name = poll_some(
            SNAPSHOT_TIMEOUT,
            "the held upload to get its name",
            || async { Ok(held.name()) },
        )
        .await?;
        store.fail_restores_of(&name);
        held.release();

        let failed = agent.failed_updates(&executor).await?;
        let files = agent.describe(&executor).await?;
        let metadata = executor.get_worker_metadata(&agent.worker_id).await?;

        assert!(name.starts_with("u-"), "{name}");
        assert_eq!(failed.len(), 1, "{failed:?}");
        assert!(
            failed[0].starts_with("UPDATE_SNAPSHOT_UNAVAILABLE: "),
            "{failed:?}"
        );
        assert_eq!(metadata.component_revision, agent.component.revision);
        assert_eq!(
            files,
            [r#"state.db file links=1 writable=true content="rows""#.to_string()]
        );
        Ok(())
    })
    .await
}

#[test]
#[timeout("4m")]
async fn failed_manual_updates_never_delete_the_snapshot_of_the_last_successful_one(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let spacing = Duration::from_secs(10 * 60);
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
        let declared = || entry("baz.txt", "/config.txt", AgentFilePermissions::ReadWrite);
        let agent = Agent::start(
            &executor,
            &context,
            initial_file_system,
            "update-baseline",
            &[declared()],
        )
        .await?;
        agent
            .apply_all(
                &executor,
                &[
                    Operation::Write {
                        path: "config.txt",
                        content: "changed",
                    },
                    Operation::Write {
                        path: "state.db",
                        content: "rows",
                    },
                ],
            )
            .await?;
        agent.confirmed(&executor).await?;
        let (owned, fingerprint) = agent.incarnation(&executor, &context).await?;
        let update_names = || async {
            store
                .snapshot_names(&owned, fingerprint)
                .await
                .into_iter()
                .filter(|name| name.starts_with("u-"))
                .collect::<Vec<_>>()
        };

        store.advance_clock(spacing);
        let successful = agent.manual_update(&executor, vec![declared()]).await?;
        let baseline = update_names().await;
        let failing = || entry("foo.txt", "/config.txt", AgentFilePermissions::ReadWrite);
        let failed = futures::stream::iter(0..3)
            .then(|_| {
                let store = &store;
                let agent = &agent;
                let executor = &executor;
                async move {
                    store.advance_clock(spacing);
                    agent.manual_update(executor, vec![failing()]).await
                }
            })
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<anyhow::Result<Vec<_>>>()?;
        let after_retention = poll_some(
            SNAPSHOT_TIMEOUT,
            "the retention of the older snapshots",
            || async {
                let names = update_names().await;
                Ok((names.len() == baseline.len() + 2).then_some(names))
            },
        )
        .await?;
        let records = agent.records(&executor).await?;
        futures::stream::iter(store.snapshot_names(&owned, fingerprint).await)
            .filter(|name| std::future::ready(name.starts_with("p-")))
            .for_each(|name| {
                let (store, owned) = (&store, &owned);
                async move { store.lose(owned, fingerprint, &name).await }
            })
            .await;
        agent.stop(&executor, &context).await?;
        let restores = store.restored_names().len();
        let current = Agent {
            component: successful,
            agent: agent.agent.clone(),
            worker_id: agent.worker_id.clone(),
        };
        let tree = current.describe(&executor).await;

        assert_eq!(baseline.len(), 1);
        assert_eq!(failed.len(), 3);
        assert_eq!(records.failed_updates.len(), 3, "{records:?}");
        assert!(
            after_retention.contains(&baseline[0]),
            "{after_retention:?}"
        );
        assert_eq!(store.restored_names()[restores..], baseline[..]);
        assert_eq!(
            tree?,
            [
                r#"config.txt file links=1 writable=true content="changed""#,
                r#"state.db file links=1 writable=true content="rows""#,
            ]
            .map(String::from)
        );
        Ok(())
    })
    .await
}

/// Asks for a manual update of `agent` while `store` holds each save for a minute, interrupts
/// the agent, and gives the details of the failed update with the time from the interrupt to it.
async fn interrupt_a_held_manual_update(
    executor: &TestWorkerExecutor,
    store: &TestFilesystemSnapshotStore,
    agent: &Agent,
) -> anyhow::Result<(Vec<String>, Duration)> {
    store.set_save_delay(Duration::from_secs(60));
    let updated = executor
        .update_component_with_files(
            &agent.component.id,
            AGENT_TYPE,
            "it_initial_file_system_release",
            vec![],
        )
        .await?;
    executor
        .manual_update_worker(&agent.worker_id, updated.revision, false)
        .await?;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (failed, took) = timed(async {
        executor
            .interrupt_loaded_worker(
                &agent.worker_id.agent_id,
                golem_common::model::InterruptKind::Interrupt(
                    golem_common::model::Timestamp::now_utc(),
                ),
            )
            .await?;
        agent.failed_updates(executor).await
    })
    .await;
    store.set_save_delay(Duration::ZERO);
    Ok((failed?, took))
}

#[test]
#[timeout("4m")]
async fn a_terminal_interrupt_ends_a_manual_update_that_waits_for_an_upload(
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
            "interrupted-wait",
            &[],
        )
        .await?;
        store.set_save_delay(Duration::from_secs(60));
        agent
            .apply_all(
                &executor,
                &[Operation::Write {
                    path: "state.db",
                    content: "rows",
                }],
            )
            .await?;
        poll_some(SNAPSHOT_TIMEOUT, "a named snapshot record", || async {
            let records = agent.records(&executor).await?;
            Ok(records.oldest_name())
        })
        .await?;

        let (failed, took) = interrupt_a_held_manual_update(&executor, &store, &agent).await?;

        assert!(
            failed
                .iter()
                .any(|failure| failure.contains("interrupted while it waited")),
            "{failed:?}"
        );
        assert!(
            took < Duration::from_secs(10),
            "the update ended after {took:?}"
        );
        Ok(())
    })
    .await
}

/// The target revision of a manual-update invocation entry.
fn manual_update_target(entry: &OplogEntry) -> Option<ComponentRevision> {
    let OplogEntry::PendingAgentInvocation { operation, .. } = entry else {
        return None;
    };
    operation.manual_update_target()
}

/// The incarnation of the shard manager that the test executors trust.
const TEST_SHARD_MANAGER: &str = "5eed0000-0000-4000-8000-000000000001";

/// Revokes shard 0, the only shard of a test executor. The executor retires its agents for a
/// lost shard.
async fn revoke_shard_zero(executor: &TestWorkerExecutor) -> anyhow::Result<()> {
    let revoked = executor
        .client
        .clone()
        .revoke_shards(RevokeShardsRequest {
            shard_ids: vec![ShardId { value: 0 }],
            revision: 1,
            incarnation_id: TEST_SHARD_MANAGER.to_string(),
            executor_count: 1,
        })
        .await?
        .into_inner();
    match revoked.result {
        Some(revoke_shards_response::Result::Success(_)) => Ok(()),
        other => Err(anyhow!("the executor refused the revoke: {other:?}")),
    }
}

#[test]
#[timeout("4m")]
async fn a_lost_shard_ends_a_manual_update_that_waits_for_an_upload_without_a_failed_update(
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
            "lost-shard-wait",
            &[],
        )
        .await?;
        store.set_save_delay(Duration::from_secs(60));
        agent
            .apply_all(
                &executor,
                &[Operation::Write {
                    path: "state.db",
                    content: "rows",
                }],
            )
            .await?;
        poll_some(SNAPSHOT_TIMEOUT, "a named snapshot record", || async {
            let records = agent.records(&executor).await?;
            Ok(records.oldest_name())
        })
        .await?;
        let updated = executor
            .update_component_with_files(
                &agent.component.id,
                AGENT_TYPE,
                "it_initial_file_system_release",
                vec![],
            )
            .await?;
        executor
            .manual_update_worker(&agent.worker_id, updated.revision, false)
            .await?;
        tokio::time::sleep(Duration::from_millis(500)).await;

        revoke_shard_zero(&executor).await?;
        let owned = agent.owned(&context);
        poll_some(SNAPSHOT_TIMEOUT, "the agent to unload", || async {
            Ok((!executor.worker_is_loaded(&owned).await).then_some(()))
        })
        .await?;
        store.set_save_delay(Duration::ZERO);
        let oplog = executor.stored_oplog(&agent.worker_id.agent_id).await;

        let target = updated.revision;
        let requested = oplog
            .iter()
            .filter(|entry| manual_update_target(entry) == Some(target))
            .count();
        let consumed = oplog
            .iter()
            .filter(|entry| match entry {
                OplogEntry::FailedUpdate {
                    target_revision, ..
                }
                | OplogEntry::SuccessfulUpdate {
                    target_revision, ..
                } => *target_revision == target,
                OplogEntry::PendingUpdate { description, .. } => {
                    description.target_revision() == &target
                }
                _ => false,
            })
            .count();
        assert_eq!(
            (requested, consumed),
            (1, 0),
            "the manual update must stay pending: {oplog:?}"
        );
        Ok(())
    })
    .await
}

#[test]
#[timeout("4m")]
async fn a_terminal_interrupt_ends_a_manual_update_during_its_upload(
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
            "interrupted-upload",
            &[],
        )
        .await?;
        agent
            .apply_all(
                &executor,
                &[Operation::Write {
                    path: "state.db",
                    content: "rows",
                }],
            )
            .await?;
        agent.confirmed(&executor).await?;

        let trees = store.saved_trees().len();
        let (failed, took) = interrupt_a_held_manual_update(&executor, &store, &agent).await?;
        let capture = store.saved_trees()[trees..].to_vec();

        assert!(
            failed
                .iter()
                .any(|failure| failure.contains("interrupted while it uploaded")),
            "{failed:?}"
        );
        assert_eq!(capture.len(), 1);
        assert!(
            took < Duration::from_secs(10),
            "the update ended after {took:?}"
        );
        // The save that the interrupt stopped runs to its end, and the capture goes after it
        // returned.
        poll_some(
            Duration::from_secs(90),
            "the capture directory to be removed",
            || async { Ok((!capture[0].exists()).then_some(())) },
        )
        .await?;
        Ok(())
    })
    .await
}
