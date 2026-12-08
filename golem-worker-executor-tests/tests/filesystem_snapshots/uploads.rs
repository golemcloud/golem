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

//! Uploads of filesystem snapshots: a restart restores the files of a confirmed upload, and a late,
//! failed or interrupted upload never reaches the wrong incarnation.

use super::*;
use golem_worker_executor_test_utils::Teardown;
use pretty_assertions::{assert_eq, assert_ne};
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
async fn a_periodic_snapshot_brings_the_files_back_after_a_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
        let agent = Agent::start(&executor, &context, initial_file_system, "periodic", &[]).await?;

        agent
            .apply_all(
                &executor,
                &[
                    Operation::Mkdir { path: "data" },
                    Operation::Write {
                        path: "data/one.txt",
                        content: "one",
                    },
                    Operation::Write {
                        path: "two.txt",
                        content: "two",
                    },
                ],
            )
            .await?;
        agent.confirmed(&executor).await?;
        let live = agent.describe(&executor).await?;
        let applied = agent.applied(&executor).await?;
        executor.release().await?;
        let restores = store.restored_names().len();

        let restarted = start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
        let restored = agent.describe(&restarted).await?;

        assert_eq!(restored, live);
        assert_eq!(agent.applied(&restarted).await?, applied);
        assert!(store.restored_names().len() > restores);
        Ok(())
    })
    .await
}

#[test]
#[timeout("4m")]
async fn a_restart_from_a_snapshot_gives_the_tree_of_a_full_replay(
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
            "replay-equal",
            &[
                entry("foo.txt", "/ro-kept.txt", AgentFilePermissions::ReadOnly),
                entry("foo.txt", "/ro-deleted.txt", AgentFilePermissions::ReadOnly),
                entry("foo.txt", "/ro-renamed.txt", AgentFilePermissions::ReadOnly),
                entry("bar.txt", "/ro-linked.txt", AgentFilePermissions::ReadOnly),
                entry(
                    "bar.txt",
                    "/dir/ro-in-dir.txt",
                    AgentFilePermissions::ReadOnly,
                ),
                entry(
                    "baz.txt",
                    "/rw-modified.txt",
                    AgentFilePermissions::ReadWrite,
                ),
                entry(
                    "baz.txt",
                    "/rw-deleted.txt",
                    AgentFilePermissions::ReadWrite,
                ),
            ],
        )
        .await?;

        agent
            .apply_all(
                &executor,
                &[
                    Operation::Remove {
                        path: "ro-deleted.txt",
                    },
                    Operation::Write {
                        path: "rw-modified.txt",
                        content: "modified by the agent",
                    },
                    Operation::Remove {
                        path: "rw-deleted.txt",
                    },
                    Operation::Rename {
                        from: "ro-renamed.txt",
                        to: "renamed.txt",
                    },
                    Operation::Link {
                        existing: "ro-linked.txt",
                        link: "second-name.txt",
                    },
                    Operation::Rename {
                        from: "dir",
                        to: "moved-dir",
                    },
                    Operation::Write {
                        path: "agent.txt",
                        content: "agent data",
                    },
                    Operation::Link {
                        existing: "agent.txt",
                        link: "agent-alias.txt",
                    },
                    Operation::Symlink {
                        link: "pointer",
                        target: "agent.txt",
                    },
                ],
            )
            .await?;
        agent.confirmed(&executor).await?;
        let live = agent.describe(&executor).await?;
        let from_snapshot = executor.restart(Teardown::Release).await?;
        let restored = agent.describe(&from_snapshot).await?;
        from_snapshot.release().await?;
        let replay_root = tempfile::tempdir()?;
        let replaying = start_replaying(deps, &context, replay_root.path()).await?;
        let replayed = agent.describe(&replaying).await?;

        assert!(!store.restored_names().is_empty());
        assert_eq!(restored, live);
        assert_eq!(replayed, live);
        Ok(())
    })
    .await
}

#[test]
#[timeout("4m")]
async fn a_late_snapshot_publication_cannot_reach_a_recreated_incarnation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor =
            start_snapshotting(deps, &context, &store, SHORT_CONFIRMATION_WAIT, None).await?;
        let agent = Agent::start(
            &executor,
            &context,
            initial_file_system,
            "late-publication-recreated",
            &[],
        )
        .await?;
        agent
            .apply_and_confirm(&executor, write("old-only.txt"))
            .await?;
        let old = agent.incarnation(&executor, &context).await?;
        let held = store.hold_next_publication();
        agent
            .apply_all(
                &executor,
                &[Operation::Write {
                    path: "state.txt",
                    content: "deleted incarnation",
                }],
            )
            .await?;
        let late = poll_some(
            SNAPSHOT_TIMEOUT,
            "the held upload to get its name",
            || async { Ok(held.name()) },
        )
        .await?;
        let records = agent.records(&executor).await?;
        assert_eq!(records.newest_name(), Some(late.clone()));
        assert!(!records.is_confirmed(&late));

        executor.delete_worker(&agent.worker_id).await?;
        let recreated = executor
            .start_agent(&agent.component.id, agent.agent.clone().unwrap())
            .await?;
        assert_eq!(recreated, agent.worker_id);
        let new = agent.incarnation(&executor, &context).await?;
        assert_ne!(old.1, new.1);
        let (_, newer) = agent
            .apply_and_confirm(
                &executor,
                Operation::Write {
                    path: "state.txt",
                    content: "new incarnation",
                },
            )
            .await?;
        assert_eq!(store.publication_result(&late), None);

        held.release();
        poll_some(
            SNAPSHOT_TIMEOUT,
            "the publication result of the late upload",
            || async { Ok(store.publication_result(&late)) },
        )
        .await?
        .map_err(anyhow::Error::msg)?;
        // On the submitting executor, cleanup waits for the outstanding store call to return.
        // The successful publication makes an empty namespace evidence of cleanup, not a missed write.
        poll_some(
            SNAPSHOT_TIMEOUT,
            "the delete of the old incarnation snapshots",
            || async {
                Ok(store
                    .snapshot_names(&old.0, old.1)
                    .await
                    .is_empty()
                    .then_some(()))
            },
        )
        .await?;
        let records = agent.records(&executor).await?;
        assert!(
            !records
                .snapshots
                .iter()
                .flatten()
                .any(|name| **name == late)
        );
        assert!(!records.is_confirmed(&late));
        assert!(records.is_confirmed(&newer));
        assert!(!store.snapshot_names(&new.0, new.1).await.contains(&late));
        let live = agent.describe(&executor).await?;
        assert_eq!(
            live,
            [r#"state.txt file links=1 writable=true content="new incarnation""#]
        );
        let cold = executor.restart(Teardown::Release).await?;
        let recovered = agent.describe(&cold).await?;
        assert!(store.completed_restore_names().contains(&newer));
        assert!(!store.restored_names().contains(&late));
        cold.release().await?;
        let root = tempfile::tempdir()?;
        let replay = start_replaying(deps, &context, root.path()).await?;
        let replayed = agent.describe(&replay).await?;
        assert_eq!(recovered, live);
        assert_eq!(recovered, replayed);
        replay.release().await?;
        Ok(())
    })
    .await
}

#[test]
#[timeout("4m")]
async fn a_late_snapshot_publication_after_cold_recovery_cannot_overwrite_newer_files(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor =
            start_snapshotting(deps, &context, &store, SHORT_CONFIRMATION_WAIT, None).await?;
        let agent = Agent::start(
            &executor,
            &context,
            initial_file_system,
            "late-publication-cold",
            &[],
        )
        .await?;
        let (_, baseline) = agent
            .apply_and_confirm(&executor, write("removed.txt"))
            .await?;
        let incarnation = agent.incarnation(&executor, &context).await?;
        let published_before = store.snapshot_names(&incarnation.0, incarnation.1).await;
        let held = store.hold_next_publication();
        agent
            .apply_all(
                &executor,
                &[Operation::Write {
                    path: "state.txt",
                    content: "held state",
                }],
            )
            .await?;
        let late = poll_some(
            SNAPSHOT_TIMEOUT,
            "the held upload to get its name",
            || async { Ok(held.name()) },
        )
        .await?;
        let records = agent.records(&executor).await?;
        assert_eq!(records.newest_name(), Some(late.clone()));
        assert!(!records.is_confirmed(&late));
        // The held run is not replaceable, so no subsequent save can supply a newer complete tree.
        // Cold recovery must replay the remove, rename and overwrite after the confirmed baseline.
        agent
            .apply_all(
                &executor,
                &[
                    Operation::Remove {
                        path: "removed.txt",
                    },
                    Operation::Mkdir { path: "dir" },
                    Operation::Rename {
                        from: "state.txt",
                        to: "dir/current.txt",
                    },
                    Operation::Write {
                        path: "dir/current.txt",
                        content: "before executor loss",
                    },
                ],
            )
            .await?;
        assert_eq!(
            store.snapshot_names(&incarnation.0, incarnation.1).await,
            published_before
        );
        // Discard the executor and its files, but keep the submitted storage write held.
        let cold = executor.restart(Teardown::Release).await?;
        assert_eq!(agent.incarnation(&cold, &context).await?, incarnation);
        let recovered = agent.describe(&cold).await?;
        assert_eq!(
            recovered,
            [
                "dir dir",
                r#"dir/current.txt file links=1 writable=true content="before executor loss""#,
            ]
        );
        assert!(store.completed_restore_names().contains(&baseline));
        let (_, newer) = agent
            .apply_and_confirm(
                &cold,
                Operation::Write {
                    path: "dir/current.txt",
                    content: "after cold recovery",
                },
            )
            .await?;
        assert_eq!(store.publication_result(&late), None);
        held.release();
        poll_some(
            SNAPSHOT_TIMEOUT,
            "the publication result of the late upload",
            || async { Ok(store.publication_result(&late)) },
        )
        .await?
        .map_err(anyhow::Error::msg)?;
        let records = agent.records(&cold).await?;
        assert!(!records.is_confirmed(&late));
        assert!(records.is_confirmed(&newer));
        let live = agent.describe(&cold).await?;
        assert_eq!(
            live,
            [
                "dir dir",
                r#"dir/current.txt file links=1 writable=true content="after cold recovery""#,
            ]
        );
        let restarted = cold.restart(Teardown::Release).await?;
        let restored = agent.describe(&restarted).await?;
        assert!(store.completed_restore_names().contains(&newer));
        assert!(!store.restored_names().contains(&late));
        restarted.release().await?;
        let root = tempfile::tempdir()?;
        let replay = start_replaying(deps, &context, root.path()).await?;
        let replayed = agent.describe(&replay).await?;
        assert_eq!(restored, live);
        assert_eq!(restored, replayed);
        replay.release().await?;
        Ok(())
    })
    .await
}

#[test]
#[timeout("4m")]
async fn a_late_snapshot_publication_after_a_cold_delete_cannot_reach_a_new_incarnation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor =
            start_snapshotting(deps, &context, &store, SHORT_CONFIRMATION_WAIT, None).await?;
        let agent = Agent::start(
            &executor,
            &context,
            initial_file_system,
            "late-publication-cold-delete",
            &[],
        )
        .await?;
        let (_, baseline) = agent
            .apply_and_confirm(&executor, write("old-only.txt"))
            .await?;
        let old = agent.incarnation(&executor, &context).await?;
        let held = store.hold_next_publication();
        agent
            .apply_all(
                &executor,
                &[Operation::Write {
                    path: "state.txt",
                    content: "deleted incarnation",
                }],
            )
            .await?;
        let late = poll_some(
            SNAPSHOT_TIMEOUT,
            "the held upload to get its name",
            || async { Ok(held.name()) },
        )
        .await?;
        let other = executor.restart(Teardown::Release).await?;
        assert_eq!(agent.incarnation(&other, &context).await?, old);
        let recovered = agent.describe(&other).await?;
        assert_eq!(
            recovered,
            [
                r#"old-only.txt file links=1 writable=true content="old-only.txt""#,
                r#"state.txt file links=1 writable=true content="deleted incarnation""#,
            ]
        );
        assert!(store.completed_restore_names().contains(&baseline));
        let deleting = store.hold_next_delete_all();
        other.delete_worker(&agent.worker_id).await?;
        poll_some(
            SNAPSHOT_TIMEOUT,
            "the held upload to get its name",
            || async { Ok(deleting.name()) },
        )
        .await?;
        assert_eq!(store.publication_result(&late), None);
        deleting.release();
        poll_some(
            SNAPSHOT_TIMEOUT,
            "the delete of the old incarnation snapshots",
            || async {
                Ok(store
                    .snapshot_names(&old.0, old.1)
                    .await
                    .is_empty()
                    .then_some(()))
            },
        )
        .await?;
        other
            .start_agent(&agent.component.id, agent.agent.clone().unwrap())
            .await?;
        let new = agent.incarnation(&other, &context).await?;
        assert_ne!(old.1, new.1);
        let (_, newer) = agent
            .apply_and_confirm(
                &other,
                Operation::Write {
                    path: "state.txt",
                    content: "new incarnation",
                },
            )
            .await?;
        assert_eq!(store.publication_result(&late), None);
        held.release();
        poll_some(
            SNAPSHOT_TIMEOUT,
            "the publication result of the late upload",
            || async { Ok(store.publication_result(&late)) },
        )
        .await?
        .map_err(anyhow::Error::msg)?;
        // A submitted write can land after its executor shuts down. Another executor cannot
        // drain that storage request: the orphan stays in the deleted incarnation's namespace.
        assert!(store.snapshot_names(&old.0, old.1).await.contains(&late));
        assert!(store.writes_after_delete_all().is_empty());
        assert!(!store.snapshot_names(&new.0, new.1).await.contains(&late));
        let records = agent.records(&other).await?;
        assert!(!records.is_confirmed(&late));
        assert!(records.is_confirmed(&newer));
        let live = agent.describe(&other).await?;
        assert_eq!(
            live,
            [r#"state.txt file links=1 writable=true content="new incarnation""#]
        );
        let cold = other.restart(Teardown::Release).await?;
        let restored = agent.describe(&cold).await?;
        assert!(store.completed_restore_names().contains(&newer));
        assert!(!store.restored_names().contains(&late));
        cold.release().await?;
        let root = tempfile::tempdir()?;
        let replay = start_replaying(deps, &context, root.path()).await?;
        assert_eq!(restored, live);
        assert_eq!(restored, agent.describe(&replay).await?);
        replay.release().await?;
        Ok(())
    })
    .await
}

#[test]
#[timeout("4m")]
async fn an_injected_upload_failure_falls_back_and_a_later_upload_recovers(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor =
            start_snapshotting(deps, &context, &store, SHORT_CONFIRMATION_WAIT, None).await?;
        let agent = Agent::start(&executor, &context, initial_file_system, "failure", &[]).await?;
        agent
            .apply_all(
                &executor,
                &[Operation::Write {
                    path: "first.txt",
                    content: "first",
                }],
            )
            .await?;
        let first = agent.confirmed(&executor).await?;

        store.fail_next_saves(usize::MAX);
        agent
            .apply_all(
                &executor,
                &[Operation::Write {
                    path: "second.txt",
                    content: "second",
                }],
            )
            .await?;
        let saves = store.save_count();
        poll_some(SNAPSHOT_TIMEOUT, "another save", || async {
            Ok((store.save_count() > saves).then_some(()))
        })
        .await?;
        let failed = agent.records(&executor).await?;
        let live = agent.describe(&executor).await?;
        let falling_back = executor.restart(Teardown::Release).await?;
        let after_failure = agent.describe(&falling_back).await?;
        store.fail_next_saves(0);
        agent
            .apply_all(
                &falling_back,
                &[Operation::Write {
                    path: "third.txt",
                    content: "third",
                }],
            )
            .await?;
        let recovered = agent.confirmed(&falling_back).await?;
        let recovered_live = agent.describe(&falling_back).await?;
        falling_back.release().await?;
        let restores = store.restored_names().len();
        let recovering =
            start_snapshotting(deps, &context, &store, SHORT_CONFIRMATION_WAIT, None).await?;
        let after_recovery = agent.describe(&recovering).await?;

        assert_eq!(
            failed.confirmations.last().map(|confirmed| &**confirmed),
            Some(first.as_str())
        );
        assert_ne!(
            failed.newest_name(),
            Some(first.clone()),
            "the failed upload wrote its own record"
        );
        assert_eq!(after_failure, live);
        assert_ne!(recovered, first);
        assert_eq!(after_recovery, recovered_live);
        assert!(store.restored_names().len() > restores);
        Ok(())
    })
    .await
}

#[test]
#[timeout("4m")]
async fn a_periodic_snapshot_whose_upload_failed_is_taken_again_while_the_agent_is_idle(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const PERIOD: Duration = Duration::from_millis(500);
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let mut overrides = snapshotting(&store, CONFIRMATION_WAIT, None);
        let configure = overrides.configure.take();
        overrides.configure = Some(Arc::new(move |config| {
            if let Some(configure) = &configure {
                configure(config);
            }
            config.oplog.default_snapshotting = SnapshotPolicy::Periodic { period: PERIOD };
        }));
        let executor = start_with_overrides(deps, &context, overrides).await?;
        let agent = Agent::start(&executor, &context, initial_file_system, "retry", &[]).await?;
        // The record after the constructor holds only initial files: it has no name and saves
        // nothing, so the injected failure meets the save of the write.
        poll_some(SNAPSHOT_TIMEOUT, "a snapshot record", || async {
            Ok((!agent.records(&executor).await?.snapshots.is_empty()).then_some(()))
        })
        .await?;
        store.fail_next_saves(1);
        agent
            .apply_all(
                &executor,
                &[Operation::Write {
                    path: "data.txt",
                    content: "kept",
                }],
            )
            .await?;

        let confirmed = agent.confirmed(&executor).await?;
        tokio::time::sleep(PERIOD * 6).await;
        let records = agent.records(&executor).await?;

        // The agent stays idle after the write. The record whose upload failed holds no state, so
        // the next period takes the snapshot again, and the confirmed record ends the snapshots.
        assert_eq!(store.save_count(), 2, "{records:?}");
        assert_eq!(records.snapshots.len(), 3, "{records:?}");
        assert_eq!(records.snapshots[0], None);
        assert!(
            records.snapshots[1]
                .as_deref()
                .is_some_and(|failed| failed != confirmed),
            "{records:?}"
        );
        assert_eq!(records.snapshots[2].as_deref(), Some(confirmed.as_str()));
        assert_eq!(
            records.confirmations.as_ref(),
            [confirmed.into_boxed_str()].as_slice()
        );
        Ok(())
    })
    .await
}

#[test]
#[timeout("4m")]
async fn invocations_during_an_upload_keep_their_results_after_a_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
        let agent = Agent::start(&executor, &context, initial_file_system, "during", &[]).await?;
        store.set_save_delay(Duration::from_secs(2));

        agent
            .apply_all(
                &executor,
                &[
                    Operation::Write {
                        path: "before.txt",
                        content: "before",
                    },
                    Operation::Write {
                        path: "during-1.txt",
                        content: "during",
                    },
                    Operation::Write {
                        path: "during-2.txt",
                        content: "during",
                    },
                ],
            )
            .await?;
        let live = agent.describe(&executor).await?;
        let applied = agent.applied(&executor).await?;
        agent.confirmed(&executor).await?;
        store.set_save_delay(Duration::ZERO);
        let restarted = executor.restart(Teardown::Release).await?;

        assert_eq!(agent.describe(&restarted).await?, live);
        assert_eq!(agent.applied(&restarted).await?, applied);
        Ok(())
    })
    .await
}

#[test]
#[timeout("4m")]
async fn the_next_start_confirms_the_snapshot_of_an_agent_that_stopped_during_its_upload(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
        let agent = Agent::start(&executor, &context, initial_file_system, "stopping", &[]).await?;
        let (live, named) = stop_during_an_upload(&executor, &context, &store, &agent).await?;
        let while_stopped = agent.records(&executor).await?;
        let restores = store.restored_names().len();

        executor.resume(&agent.worker_id, false).await?;
        let after_start = agent.describe(&executor).await?;
        let records = agent.records(&executor).await?;

        assert!(!while_stopped.is_confirmed(&named), "{while_stopped:?}");
        assert!(records.is_confirmed(&named), "{records:?}");
        assert_eq!(after_start, live);
        assert!(store.restored_names().len() > restores);
        Ok(())
    })
    .await
}

#[test]
#[timeout("4m")]
async fn a_start_on_another_executor_confirms_a_whole_snapshot_and_restores_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
        let agent = Agent::start(&executor, &context, initial_file_system, "moved", &[]).await?;
        let (live, named) = stop_during_an_upload(&executor, &context, &store, &agent).await?;
        executor.release().await?;
        let restores = store.restored_names().len();

        let restarted = start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
        restarted.resume(&agent.worker_id, false).await?;
        let after_start = agent.describe(&restarted).await?;
        let records = agent.records(&restarted).await?;

        assert!(records.is_confirmed(&named), "{records:?}");
        assert_eq!(after_start, live);
        assert!(store.restored_names().len() > restores);
        Ok(())
    })
    .await
}

/// Changes the tree of `agent` with a held upload, stops the agent while the
/// upload runs, and waits until the store holds the whole snapshot and the upload ended. Gives the
/// tree before the stop and the name of the snapshot.
async fn stop_during_an_upload(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    store: &TestFilesystemSnapshotStore,
    agent: &Agent,
) -> anyhow::Result<(Vec<String>, String)> {
    let held = store.hold_next_publication();
    agent
        .apply_all(
            executor,
            &[Operation::Write {
                path: "file.txt",
                content: "content",
            }],
        )
        .await?;
    let live = agent.describe(executor).await?;
    let named = poll_some(
        SNAPSHOT_TIMEOUT,
        "the held upload to get its name",
        || async { Ok(held.name()) },
    )
    .await?;
    let (owned, fingerprint) = agent.incarnation(executor, context).await?;
    agent.stop(executor, context).await?;
    held.release();
    poll_some(
        SNAPSHOT_TIMEOUT,
        "the publication result of the named upload",
        || async { Ok(store.publication_result(&named)) },
    )
    .await?
    .map_err(anyhow::Error::msg)?;
    poll_some(
        SNAPSHOT_TIMEOUT,
        "the store to hold the named snapshot",
        || async {
            Ok(store
                .snapshot_names(&owned, fingerprint)
                .await
                .contains(&named)
                .then_some(()))
        },
    )
    .await?;
    Ok((live, named))
}

#[test]
#[timeout("4m")]
async fn a_crash_during_an_upload_restarts_with_the_tree_of_a_run_without_a_crash(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let operations = [
        Operation::Mkdir { path: "logs" },
        Operation::Write {
            path: "logs/1.txt",
            content: "one",
        },
        Operation::Write {
            path: "logs/2.txt",
            content: "two",
        },
        Operation::Rename {
            from: "logs/1.txt",
            to: "logs/first.txt",
        },
        Operation::Link {
            existing: "logs/2.txt",
            link: "second.txt",
        },
        Operation::Remove { path: "logs/2.txt" },
    ];
    let reference_context = TestContext::new(last_unique_id);
    with_snapshot_store(|reference_store| async move {
        let reference_executor = start_snapshotting(
            deps,
            &reference_context,
            &reference_store,
            Duration::from_secs(30),
            None,
        )
        .await?;
        let reference = Agent::start(
            &reference_executor,
            &reference_context,
            initial_file_system,
            "reference",
            &[],
        )
        .await?;
        reference
            .apply_all(&reference_executor, &operations)
            .await?;
        let expected = reference.describe(&reference_executor).await?;
        reference_executor.release().await?;

        let context = TestContext::new(last_unique_id);
        with_snapshot_store(|store| async move {
            let executor =
                start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
            let agent =
                Agent::start(&executor, &context, initial_file_system, "crashing", &[]).await?;
            let (before, last) = operations.split_at(operations.len() - 1);
            agent.apply_all(&executor, before).await?;
            agent.confirmed(&executor).await?;
            let held = store.hold_next_save();
            agent.apply_all(&executor, last).await?;
            // The snapshot of the last operation can be skipped, when the job before it still deletes
            // older snapshots at that moment. A `describe` changes no file and takes the snapshot then.
            let blocked = poll_some(SNAPSHOT_TIMEOUT, "the blocked start", || async {
                match held.name() {
                    Some(name) => Ok(Some(name)),
                    None => agent.describe(&executor).await.map(|_| None),
                }
            })
            .await?;
            // An upload that was still running when the wait above returned can confirm a newer
            // snapshot before the held one starts, so the restart restores the newest snapshot
            // that is confirmed at the crash.
            let records = agent.records(&executor).await?;
            let newest = records.newest_name();
            let confirmed = records
                .snapshots
                .iter()
                .rev()
                .flatten()
                .find(|name| records.is_confirmed(name))
                .map(|name| name.to_string())
                .expect("a confirmed snapshot before the crash");
            // The crash: the executor goes away while the upload of the last snapshot is held.
            executor.release().await?;
            drop(held);
            let restores = store.restored_names().len();

            let restarted =
                start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
            let tree = agent.describe(&restarted).await?;
            let restored = store.restored_names()[restores..].to_vec();
            let records = agent.records(&restarted).await?;

            let shape = invocation_shape(&restarted.stored_oplog(&agent.worker_id.agent_id).await);

            assert_eq!(newest.as_ref(), Some(&blocked));
            assert!(
                !records.is_confirmed(&blocked),
                "the held snapshot {blocked} was confirmed: {records:?}"
            );
            assert_eq!(restored, [confirmed]);
            assert_eq!(tree, expected);
            assert_eq!(
                shape,
                InvocationShape {
                    not_finished_once: Box::default(),
                    starts_without_terminal: Box::default(),
                    durable_calls_between_invocations: Box::default(),
                    applied: operations.len(),
                }
            );
            Ok(())
        })
        .await
    })
    .await
}

#[test]
#[timeout("4m")]
async fn a_start_waits_for_a_running_upload_until_the_limit_and_then_falls_back(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let limit = Duration::from_secs(3);
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_snapshotting(deps, &context, &store, limit, None).await?;
        let agent = Agent::start(&executor, &context, initial_file_system, "waiting", &[]).await?;
        store.set_save_delay(Duration::from_secs(120));
        agent
            .apply_all(
                &executor,
                &[Operation::Write {
                    path: "file.txt",
                    content: "content",
                }],
            )
            .await?;
        let live = agent.describe(&executor).await?;
        let named = poll_some(SNAPSHOT_TIMEOUT, "a named snapshot", || async {
            let records = agent.records(&executor).await?;
            Ok(records.oldest_name())
        })
        .await?;
        agent.stop(&executor, &context).await?;
        let restores = store.restored_names().len();

        let started = std::time::Instant::now();
        executor.resume(&agent.worker_id, false).await?;
        let after_start = agent.describe(&executor).await?;
        let waited = started.elapsed();
        let records = agent.records(&executor).await?;

        assert_eq!(after_start, live);
        assert!(waited >= limit, "the start waited {waited:?}");
        assert!(waited < limit * 5, "the start waited {waited:?}");
        assert!(!records.is_confirmed(&named), "{records:?}");
        assert_eq!(store.restored_names().len(), restores);
        Ok(())
    })
    .await
}

#[test]
#[timeout("2m")]
async fn enabled_snapshots_on_storage_without_copy_on_write_fail_at_startup(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let key: Box<str> = "00".repeat(64).into_boxed_str();

    let started = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(move |config| {
                config.filesystem_snapshots = FilesystemSnapshotsConfig::Enabled(Box::new(
                    FilesystemSnapshotStoreConfig::new(&key, Duration::from_secs(60), 1, 1)
                        .expect("valid store settings"),
                ));
            })),
            ..TestExecutorOverrides::default()
        },
    )
    .await;

    match started {
        Ok(_) => Err(anyhow!(
            "the executor started with enabled snapshots on storage without copy-on-write"
        )),
        Err(error) => {
            let message = format!("{error:#}");
            assert!(
                message.contains(
                    "filesystem snapshots require storage with copy-on-write copies (XFS with reflink, or Apfs for local development)"
                ),
                "{message}"
            );
            Ok(())
        }
    }
}

#[test]
#[timeout("4m")]
async fn a_start_during_an_upload_waits_for_it_and_then_confirms_its_snapshot(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
        let agent =
            Agent::start(&executor, &context, initial_file_system, "start-waits", &[]).await?;
        let held = store.hold_next_save();
        agent
            .apply_all(
                &executor,
                &[Operation::Write {
                    path: "file.txt",
                    content: "content",
                }],
            )
            .await?;
        let live = agent.describe(&executor).await?;
        let named = poll_some(SNAPSHOT_TIMEOUT, "the held upload", || async {
            Ok(held.name())
        })
        .await?;
        let (owned, fingerprint) = agent.incarnation(&executor, &context).await?;
        agent.stop(&executor, &context).await?;
        let stored_at_start = store
            .snapshot_names(&owned, fingerprint)
            .await
            .contains(&named);
        let restores = store.restored_names().len();

        // The start begins while the upload is still held; the test then lets the upload go on.
        let started = std::time::Instant::now();
        let (resumed, ()) = futures::join!(executor.resume(&agent.worker_id, false), async {
            held.release()
        });
        resumed?;
        let after_start = agent.describe(&executor).await?;
        let waited = started.elapsed();
        let records = agent.records(&executor).await?;

        assert!(!stored_at_start);
        assert!(records.is_confirmed(&named), "{records:?}");
        assert_eq!(store.restored_names()[restores..], [named]);
        assert_eq!(after_start, live);
        assert!(
            waited < Duration::from_secs(20),
            "the start waited {waited:?}"
        );
        Ok(())
    })
    .await
}

/// An invocation that arrives during the stop is not held back by the stop path; its start waits
/// for the upload for at most `confirmation_wait`.
#[test]
#[timeout("4m")]
async fn an_invocation_during_a_stop_waits_for_the_upload_only_in_its_start_and_at_most_the_limit(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let upload = Duration::from_secs(60);
    let confirmation_wait = Duration::from_secs(2);
    let margin = Duration::from_secs(5);
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_snapshotting(deps, &context, &store, confirmation_wait, None).await?;
        let agent = Agent::start(
            &executor,
            &context,
            initial_file_system,
            "stop-no-wait",
            &[],
        )
        .await?;
        store.set_save_delay(upload);
        agent
            .apply_all(
                &executor,
                &[Operation::Write {
                    path: "file.txt",
                    content: "content",
                }],
            )
            .await?;
        let live = agent.describe(&executor).await?;
        poll_some(SNAPSHOT_TIMEOUT, "a named snapshot record", || async {
            let records = agent.records(&executor).await?;
            Ok(records.oldest_name())
        })
        .await?;

        let ((stopped, stop_took), (tree, invocation_took)) = futures::join!(
            timed(agent.stop(&executor, &context)),
            timed(async {
                tokio::time::sleep(Duration::from_millis(5)).await;
                agent.describe(&executor).await
            })
        );

        stopped?;
        assert_eq!(tree?, live);
        assert!(stop_took < confirmation_wait, "the stop took {stop_took:?}");
        assert!(
            invocation_took < confirmation_wait + margin,
            "the invocation took {invocation_took:?}"
        );
        Ok(())
    })
    .await
}
