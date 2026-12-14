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

//! Which snapshot record a start selects, and how it falls back when a record does not load.

use super::*;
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
async fn a_tree_of_initial_files_writes_records_without_a_name_and_uses_no_store(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
        let files = [
            entry("foo.txt", "/ro-top.txt", AgentFilePermissions::ReadOnly),
            entry(
                "bar.txt",
                "/nested/ro-deep.txt",
                AgentFilePermissions::ReadOnly,
            ),
        ];
        let agent = Agent::start(
            &executor,
            &context,
            initial_file_system,
            "initial-files",
            &files,
        )
        .await?;

        let live = agent.describe(&executor).await?;
        agent.applied(&executor).await?;
        poll_some(SNAPSHOT_TIMEOUT, "two snapshot records", || async {
            let records = agent.records(&executor).await?;
            Ok((records.snapshots.len() >= 2).then_some(()))
        })
        .await?;
        let records = agent.records(&executor).await?;
        let unchanged = executor.filesystem_captures("unchanged");
        let executor = executor.restart(Teardown::Release).await?;
        let restarted = agent.describe(&executor).await?;
        let updated = executor
            .update_component_with_files(
                &agent.component.id,
                AGENT_TYPE,
                "it_initial_file_system_release",
                vec![entry(
                    "foo.txt",
                    "/ro-top.txt",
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
        executor.release().await?;
        let replay_root = tempfile::tempdir()?;
        let replaying = start_replaying(deps, &context, replay_root.path()).await?;
        let replayed = updated_agent.describe(&replaying).await?;

        assert!(records.snapshots.iter().all(Option::is_none), "{records:?}");
        assert!(records.confirmations.is_empty());
        assert_eq!(store.save_count(), 0);
        // The executor runs only this agent, so its count is the count of this agent. The boundary
        // after the first record without a name finds the tree unchanged against the mark of that
        // record, and checks no declaration and no directory.
        assert!(unchanged >= 1, "{unchanged} unchanged captures");
        assert_eq!(
            live,
            [
                "nested dir",
                r#"nested/ro-deep.txt file links=1 writable=false content="bar\n""#,
                r#"ro-top.txt file links=1 writable=false content="foo\n""#,
            ]
            .map(String::from)
        );
        // A restart from a record without a name seeds the initial files, as a full replay does.
        assert_eq!(restarted, live);
        // The update keeps the directory that held the file that it removed, as a replay of the
        // update does.
        assert_eq!(
            after_update,
            [
                "nested dir",
                r#"ro-top.txt file links=1 writable=false content="foo\n""#,
            ]
            .map(String::from)
        );
        assert_eq!(replayed, after_update);
        Ok(())
    })
    .await
}

#[test]
#[timeout("4m")]
async fn an_unchanged_tree_reuses_the_confirmed_name_and_saves_nothing(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
        let agent =
            Agent::start(&executor, &context, initial_file_system, "unchanged", &[]).await?;
        agent
            .apply_all(
                &executor,
                &[Operation::Write {
                    path: "file.txt",
                    content: "content",
                }],
            )
            .await?;
        let name = agent.confirmed(&executor).await?;
        let saves = store.save_count();
        let snapshots_before = agent.records(&executor).await?.snapshots.len();

        let live = agent.describe(&executor).await?;
        agent.applied(&executor).await?;
        poll_some(SNAPSHOT_TIMEOUT, "two more snapshot records", || async {
            let records = agent.records(&executor).await?;
            Ok((records.snapshots.len() >= snapshots_before + 2).then_some(records))
        })
        .await?;
        let records = agent.records(&executor).await?;
        let restarted = executor.restart(Teardown::Release).await?;

        assert_eq!(store.save_count(), saves);
        assert!(
            records.snapshots[snapshots_before..]
                .iter()
                .all(|snapshot| snapshot.as_deref() == Some(name.as_str())),
            "{records:?}"
        );
        assert_eq!(
            records
                .confirmations
                .iter()
                .filter(|confirmed| ***confirmed == *name)
                .count(),
            records.snapshots.len() - snapshots_before + 1
        );
        assert_eq!(agent.describe(&restarted).await?, live);
        Ok(())
    })
    .await
}

/// The tree and the operation count that a run of `operations` gives on an executor without
/// snapshots.
async fn tree_without_snapshots(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    component: &PrecompiledComponent,
    operations: &[Operation],
) -> anyhow::Result<(Vec<String>, u32)> {
    let context = TestContext::new(last_unique_id);
    let root = tempfile::tempdir()?;
    let executor = start_replaying(deps, &context, root.path()).await?;
    let agent = Agent::start(&executor, &context, component, "no-snapshots", &[]).await?;
    agent.apply_all(&executor, operations).await?;
    let tree = agent.describe(&executor).await?;
    let applied = agent.applied(&executor).await?;
    executor.release().await?;
    Ok((tree, applied))
}

#[test]
#[timeout("4m")]
async fn a_newer_and_an_older_record_that_both_fail_to_load_end_in_a_full_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let operations = [
        Operation::Write {
            path: "a.txt",
            content: "a",
        },
        Operation::Write {
            path: "b.txt",
            content: "b",
        },
    ];
    let expected =
        tree_without_snapshots(deps, last_unique_id, initial_file_system, &operations).await?;
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
        let agent =
            Agent::start(&executor, &context, initial_file_system, "both-fail", &[]).await?;
        let (older, older_name) = agent.apply_and_confirm(&executor, operations[0]).await?;
        let (newer, newer_name) = agent.apply_and_confirm(&executor, operations[1]).await?;
        executor
            .return_empty_snapshot_payload(&agent.worker_id.agent_id, newer)
            .await?;
        executor
            .return_empty_snapshot_payload(&agent.worker_id.agent_id, older)
            .await?;
        let restores = store.restored_names().len();

        let (_, tree) = agent.restart_and_describe(&executor, &context).await?;
        let applied = agent.applied(&executor).await?;

        assert_eq!(store.restored_names()[restores..], [newer_name, older_name]);
        assert_eq!((tree, applied), expected);
        Ok(())
    })
    .await
}

#[test]
#[timeout("4m")]
async fn a_record_that_reuses_a_name_and_fails_to_load_falls_back_to_the_record_before_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let operations = [Operation::Write {
        path: "a.txt",
        content: "a",
    }];
    let expected =
        tree_without_snapshots(deps, last_unique_id, initial_file_system, &operations).await?;
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
        let agent = Agent::start(
            &executor,
            &context,
            initial_file_system,
            "reused-fails",
            &[],
        )
        .await?;
        let (first, name) = agent.apply_and_confirm(&executor, operations[0]).await?;
        // The next invocation changes no file, so its record reuses the name of the first one.
        agent.applied(&executor).await?;
        let reused = poll_some(SNAPSHOT_TIMEOUT, "a record that reuses a name", || async {
            Ok(executor
                .get_oplog(&agent.worker_id, OplogIndex::INITIAL)
                .await?
                .iter()
                .rev()
                .find_map(|entry| match &entry.entry {
                    PublicOplogEntry::Snapshot(snapshot)
                        if snapshot.filesystem_snapshot.as_deref() == Some(name.as_str())
                            && entry.oplog_index != first =>
                    {
                        Some(entry.oplog_index)
                    }
                    _ => None,
                }))
        })
        .await?;
        executor
            .return_empty_snapshot_payload(&agent.worker_id.agent_id, reused)
            .await?;
        let restores = store.restored_names().len();

        let (_, tree) = agent.restart_and_describe(&executor, &context).await?;
        let applied = agent.applied(&executor).await?;

        // The start restores the name for the reused record, fails to load its payload, and restores
        // the same name again for the record before it.
        assert_eq!(store.restored_names()[restores..], [name.clone(), name]);
        assert_eq!((tree, applied), expected);
        Ok(())
    })
    .await
}

#[test]
#[timeout("4m")]
async fn a_failed_snapshot_load_preserves_the_recovered_calls_and_tree(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
        let failing =
            Agent::start(&executor, &context, initial_file_system, "failing", &[]).await?;
        let clean = Agent {
            worker_id: executor
                .start_agent(&failing.component.id, agent_key!(AGENT_TYPE, "clean"))
                .await?,
            agent: Some(agent_key!(AGENT_TYPE, "clean")),
            component: failing.component.clone(),
        };
        let operations = [
            Operation::Write {
                path: "a.txt",
                content: "a",
            },
            Operation::Write {
                path: "b.txt",
                content: "b",
            },
        ];
        failing.apply_and_confirm(&executor, operations[0]).await?;
        let (newer, _) = failing.apply_and_confirm(&executor, operations[1]).await?;
        clean.apply_and_confirm(&executor, operations[0]).await?;
        clean.apply_and_confirm(&executor, operations[1]).await?;
        executor
            .return_empty_snapshot_payload(&failing.worker_id.agent_id, newer)
            .await?;

        let (mut failing_kinds, failing_tree) =
            failing.restart_and_describe(&executor, &context).await?;
        let (mut clean_kinds, clean_tree) = clean.restart_and_describe(&executor, &context).await?;

        let rejections = executor
            .get_oplog(&failing.worker_id, OplogIndex::INITIAL)
            .await?
            .into_iter()
            .filter_map(|entry| match entry.entry {
                PublicOplogEntry::PeriodicSnapshotRejections(params) => Some(params.indexes),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(rejections, vec![vec![newer]]);
        assert!(
            !clean_kinds
                .iter()
                .any(|kind| kind == "PeriodicSnapshotRejections")
        );

        // The rejected record adds a recovery hint, not a recovered guest call.
        failing_kinds.retain(|kind| kind != "PeriodicSnapshotRejections");
        // Loading the newest record can reset a live memory baseline, while replaying the
        // suffix of an older record can reach the saved total without another baseline.
        failing_kinds.retain(|kind| kind != "MemorySizeReconciled");
        clean_kinds.retain(|kind| kind != "MemorySizeReconciled");
        assert_eq!(failing_kinds, clean_kinds);
        assert_eq!(failing_tree, clean_tree);
        Ok(())
    })
    .await
}

#[test]
#[timeout("4m")]
async fn a_rejected_record_stays_rejected_after_a_restart_and_the_older_record_stays_selectable(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let operations = [
        Operation::Write {
            path: "a.txt",
            content: "a",
        },
        Operation::Write {
            path: "b.txt",
            content: "b",
        },
    ];
    let expected =
        tree_without_snapshots(deps, last_unique_id, initial_file_system, &operations).await?;
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
        let agent = Agent::start(&executor, &context, initial_file_system, "rejected", &[]).await?;
        let (_, older_name) = agent.apply_and_confirm(&executor, operations[0]).await?;
        let (newer, newer_name) = agent.apply_and_confirm(&executor, operations[1]).await?;
        executor
            .return_empty_snapshot_payload(&agent.worker_id.agent_id, newer)
            .await?;
        agent.stop(&executor, &context).await?;
        let restores = store.restored_names().len();

        // The start runs no invocation, so it writes no newer snapshot record.
        executor.resume(&agent.worker_id, false).await?;
        let first_start = poll_some(
            SNAPSHOT_TIMEOUT,
            "the first start to restore a record",
            || async {
                let restored = store.restored_names()[restores..].to_vec();
                Ok((restored.len() >= 2).then_some(restored))
            },
        )
        .await?;
        agent.stop(&executor, &context).await?;
        let restarted = executor.restart(Teardown::Release).await?;
        let restores = store.restored_names().len();
        let tree = agent.describe(&restarted).await?;
        let applied = agent.applied(&restarted).await?;
        let second_start = store.restored_names()[restores..].to_vec();

        assert_eq!(first_start, [newer_name, older_name.clone()]);
        assert_eq!(second_start, [older_name]);
        assert_eq!((tree, applied), expected);
        Ok(())
    })
    .await
}

#[test]
#[timeout("4m")]
async fn a_newest_record_whose_filesystem_does_not_restore_falls_back_to_the_older_record(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let operations = [
        Operation::Write {
            path: "a.txt",
            content: "a",
        },
        Operation::Write {
            path: "b.txt",
            content: "b",
        },
    ];
    let expected =
        tree_without_snapshots(deps, last_unique_id, initial_file_system, &operations).await?;
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
        let agent = Agent::start(
            &executor,
            &context,
            initial_file_system,
            "restore-fails",
            &[],
        )
        .await?;
        let (_, older_name) = agent.apply_and_confirm(&executor, operations[0]).await?;
        let (_, newer_name) = agent.apply_and_confirm(&executor, operations[1]).await?;
        store.fail_restores_of(&newer_name);
        agent.stop(&executor, &context).await?;
        let restores = store.restored_names().len();

        let tree = agent.describe(&executor).await?;
        let applied = agent.applied(&executor).await?;

        assert_eq!(store.restored_names()[restores..], [newer_name, older_name]);
        assert_eq!((tree, applied), expected);
        Ok(())
    })
    .await
}
