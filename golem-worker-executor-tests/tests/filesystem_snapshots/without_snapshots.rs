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

//! Executors without filesystem snapshots: snapshots and updates of agents with initial files only.

use super::*;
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

/// Starts an executor without filesystem snapshots that takes snapshots as `policy` says.
async fn start_without_filesystem_snapshots(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    policy: SnapshotPolicy,
) -> anyhow::Result<TestWorkerExecutor> {
    start_with_overrides(
        deps,
        context,
        TestExecutorOverrides {
            configure: Some(Arc::new(move |config| {
                config.oplog.default_snapshotting = policy.clone();
            })),
            ..TestExecutorOverrides::default()
        },
    )
    .await
}

/// Waits until the executor counted at least `count` checks or captures with the outcome
/// `outcome`.
async fn captures_reach(
    executor: &TestWorkerExecutor,
    outcome: &str,
    count: u64,
) -> anyhow::Result<()> {
    poll_some(SNAPSHOT_TIMEOUT, "the filesystem captures", || async {
        Ok((executor.filesystem_captures(outcome) >= count).then_some(()))
    })
    .await
}

#[test]
#[timeout("4m")]
async fn without_filesystem_snapshots_a_tree_of_initial_files_takes_snapshots_and_updates(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let every_invocation = SnapshotPolicy::EveryNInvocation { count: 1 };
    let executor =
        start_without_filesystem_snapshots(deps, &context, every_invocation.clone()).await?;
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
        "initial-files-without-snapshots",
        &files,
    )
    .await?;

    let live = agent.describe(&executor).await?;
    agent.applied(&executor).await?;
    poll_some(SNAPSHOT_TIMEOUT, "two snapshot records", || async {
        Ok((agent.records(&executor).await?.snapshots.len() >= 2).then_some(()))
    })
    .await?;
    let records = agent.records(&executor).await?;
    executor.release().await?;

    let executor =
        start_without_filesystem_snapshots(deps, &context, every_invocation.clone()).await?;
    let mut events = executor.capture_output(&agent.worker_id).await?;
    let restarted = agent.describe(&executor).await?;
    assert_snapshot_recovery_loaded(&mut events).await;
    let updated = executor
        .update_component_with_files(
            &agent.component.id,
            AGENT_TYPE,
            "it_initial_file_system_release",
            files.to_vec(),
        )
        .await?;
    executor
        .manual_update_worker(&agent.worker_id, updated.revision, false)
        .await?;
    executor
        .wait_for_component_revision(&agent.worker_id, updated.revision, Duration::from_secs(60))
        .await?;
    let updated_agent = Agent {
        component: updated,
        agent: agent.agent.clone(),
        worker_id: agent.worker_id.clone(),
    };
    let before_update = updated_agent.records(&executor).await?.snapshots.len();
    let after_update = updated_agent.describe(&executor).await?;
    updated_agent.applied(&executor).await?;
    poll_some(
        SNAPSHOT_TIMEOUT,
        "a snapshot record after the update",
        || async {
            Ok(
                (updated_agent.records(&executor).await?.snapshots.len() > before_update)
                    .then_some(()),
            )
        },
    )
    .await?;
    let updated_records = updated_agent.records(&executor).await?;
    let outcomes = updated_agent.update_results(&executor).await?;
    executor.release().await?;
    let replay_root = tempfile::tempdir()?;
    let replaying = start_replaying(deps, &context, replay_root.path()).await?;
    let replayed = updated_agent.describe(&replaying).await?;

    assert!(records.snapshots.iter().all(Option::is_none), "{records:?}");
    assert!(records.confirmations.is_empty());
    // A restart from a record without a name seeds the initial files, as a full replay does.
    assert_eq!(restarted, live);
    assert_eq!(
        outcomes,
        [format!("updated to {:?}", updated_agent.component.revision)]
    );
    // The start of the update seeds the initial files of the source revision, as an install does,
    // so the snapshots after it still find a tree of initial files.
    assert!(
        updated_records.snapshots.iter().all(Option::is_none),
        "{updated_records:?}"
    );
    assert_eq!(replayed, after_update);
    Ok(())
}

#[test]
#[timeout("4m")]
async fn without_filesystem_snapshots_changed_files_take_no_snapshot_and_fail_a_manual_update(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let every_invocation = SnapshotPolicy::EveryNInvocation { count: 1 };
    let executor =
        start_without_filesystem_snapshots(deps, &context, every_invocation.clone()).await?;
    let agent = Agent::start(
        &executor,
        &context,
        initial_file_system,
        "changed-without-snapshots",
        &[],
    )
    .await?;

    agent.applied(&executor).await?;
    // The initialization and `applied` each take a snapshot after they returned, so both records
    // exist before the write.
    poll_some(SNAPSHOT_TIMEOUT, "two snapshot records", || async {
        Ok((agent.records(&executor).await?.snapshots.len() >= 2).then_some(()))
    })
    .await?;
    let before_write = agent.records(&executor).await?.snapshots.len();
    agent
        .apply_all(
            &executor,
            &[Operation::Write {
                path: "data.txt",
                content: "kept",
            }],
        )
        .await?;
    agent.applied(&executor).await?;
    captures_reach(&executor, "changed", 2).await?;
    let after_write = agent.records(&executor).await?.snapshots.len();
    let revision = agent.component.revision;
    let updated = agent.manual_update(&executor, vec![]).await?;
    let outcomes = agent.update_results(&executor).await?;
    let live = agent.describe(&executor).await?;
    let applied = agent.applied(&executor).await?;
    let metadata = executor.get_worker_metadata(&agent.worker_id).await?;
    executor.release().await?;

    let executor = start_without_filesystem_snapshots(deps, &context, every_invocation).await?;
    let restarted = agent.describe(&executor).await?;

    assert_eq!(after_write, before_write);
    assert_eq!(
        outcomes,
        [format!(
            "failed to update to {:?}: UPDATE_NEEDS_FILESYSTEM_SNAPSHOTS: cannot take a snapshot \
             for the update: the files of the agent differ from its initial files, and filesystem \
             snapshots are disabled on this executor",
            updated.revision
        )]
    );
    assert_eq!(metadata.component_revision, revision);
    assert!(
        live.iter()
            .any(|line| line == r#"data.txt file links=1 writable=true content="kept""#),
        "{live:?}"
    );
    // The start uses the record from before the write and replays the write after it.
    assert_eq!(restarted, live);
    assert_eq!(agent.applied(&executor).await?, applied);
    Ok(())
}

#[test]
#[timeout("4m")]
async fn without_filesystem_snapshots_a_skipped_periodic_snapshot_waits_a_period(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_without_filesystem_snapshots(
        deps,
        &context,
        SnapshotPolicy::Periodic {
            period: Duration::from_secs(1),
        },
    )
    .await?;
    let agent = Agent::start(
        &executor,
        &context,
        initial_file_system,
        "periodic-changed-without-snapshots",
        &[],
    )
    .await?;

    agent
        .apply_all(
            &executor,
            &[Operation::Write {
                path: "data.txt",
                content: "kept",
            }],
        )
        .await?;
    captures_reach(&executor, "changed", 1).await?;
    // A record without a name from a period before the write is correct. After the first check
    // that found the change, the tree stays changed, so no record may follow.
    let after_change = agent.records(&executor).await?.snapshots.len();
    let first = executor.filesystem_captures("changed");
    tokio::time::sleep(Duration::from_secs(3)).await;
    let later = executor.filesystem_captures("changed");
    executor
        .wait_for_status(
            &agent.worker_id,
            golem_common::model::AgentStatus::Idle,
            Duration::from_secs(10),
        )
        .await?;
    let records = agent.records(&executor).await?;

    // One check each period: three periods give about three checks, and a loop that checks again
    // at once gives thousands.
    assert!(later - first <= 5, "{first} then {later} checks");
    assert_eq!(records.snapshots.len(), after_change, "{records:?}");
    assert!(records.snapshots.iter().all(Option::is_none), "{records:?}");
    Ok(())
}

#[test]
#[timeout("4m")]
async fn without_filesystem_snapshots_a_skipped_invocation_snapshot_retries_after_the_next_call(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_without_filesystem_snapshots(
        deps,
        &context,
        SnapshotPolicy::EveryNInvocation { count: 2 },
    )
    .await?;
    let agent = Agent::start(
        &executor,
        &context,
        initial_file_system,
        "retry-skipped-invocation-snapshot",
        &[],
    )
    .await?;
    agent
        .apply_all(
            &executor,
            &[Operation::Write {
                path: "data.txt",
                content: "kept",
            }],
        )
        .await?;
    // Construction and the write reach N, but the changed tree cannot be saved.
    captures_reach(&executor, "changed", 1).await?;
    assert!(agent.records(&executor).await?.snapshots.is_empty());

    let updated = agent.new_revision(&executor).await?;
    executor
        .manual_update_worker(&agent.worker_id, updated.revision, false)
        .await?;
    let failed = agent.failed_updates(&executor).await?;
    assert_eq!(failed.len(), 1, "{failed:?}");

    agent
        .apply_all(&executor, &[Operation::Remove { path: "data.txt" }])
        .await?;
    // The third completion restores the initial tree and retries, before another full N.
    poll_some(SNAPSHOT_TIMEOUT, "the retried snapshot", || async {
        let records = agent.records(&executor).await?;
        Ok((!records.snapshots.is_empty()).then_some(records))
    })
    .await?;
    assert_eq!(&*agent.records(&executor).await?.snapshots, &[None]);
    // The failed update checks the changed tree once, but is not a completion that retries
    // the automatic save. The removal runs after any wrongly queued save and makes its
    // extra check observable without a timing-based assertion that no save happened.
    assert_eq!(executor.filesystem_captures("changed"), 2);
    Ok(())
}

#[test]
#[timeout("4m")]
async fn without_filesystem_snapshots_an_agent_with_only_initial_files_gets_an_assisted_update_from_a_record_without_a_name(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_without_filesystem_snapshots(
        deps,
        &context,
        SnapshotPolicy::EveryNInvocation { count: 1 },
    )
    .await?;
    let files = [entry(
        "foo.txt",
        "/ro-top.txt",
        AgentFilePermissions::ReadOnly,
    )];
    let agent = Agent::start(
        &executor,
        &context,
        initial_file_system,
        "assisted-initial-files",
        &files,
    )
    .await?;
    agent.applied(&executor).await?;
    poll_some(SNAPSHOT_TIMEOUT, "a snapshot record", || async {
        Ok((!agent.records(&executor).await?.snapshots.is_empty()).then_some(()))
    })
    .await?;
    let record = agent.newest_record(&executor).await?;
    let target = executor
        .update_component_with_files(
            &agent.component.id,
            AGENT_TYPE,
            "it_initial_file_system_release",
            files.to_vec(),
        )
        .await?;

    agent.automatic_update_to(&executor, &target).await?;
    let updated = agent.on(&target);
    let selection = updated.assisted_selection(&executor).await?;
    let tree = updated.describe(&executor).await?;

    assert_eq!(selection, Some((record, None)));
    assert_eq!(
        tree,
        [r#"ro-top.txt file links=1 writable=false content="foo\n""#.to_string()]
    );
    Ok(())
}

#[test]
#[timeout("4m")]
async fn without_filesystem_snapshots_a_pending_assisted_update_of_a_named_record_fails_and_the_agent_stays_on_its_source(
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
            "assisted-named-disabled",
            &[],
        )
        .await?;
        let (selected_index, selected) = agent
            .apply_and_confirm(&executor, write("before.txt"))
            .await?;
        let target = agent.new_revision(&executor).await?;
        // The restore of the attempt stays held, so the strategy is written and the update stays
        // pending when the executor goes.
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

        let root = tempfile::tempdir()?;
        let disabled = start_replaying(deps, &context, root.path()).await?;
        let tree = agent.describe(&disabled).await?;
        let failed = agent.failed_updates(&disabled).await?;
        let metadata = disabled.get_worker_metadata(&agent.worker_id).await?;
        held.release();

        assert_eq!(restoring, selected);
        assert_eq!(failed.len(), 1, "{failed:?}");
        assert!(
            failed[0].starts_with("UPDATE_RESTORE_NEEDS_FILESYSTEM_SNAPSHOTS: "),
            "{failed:?}"
        );
        assert_eq!(metadata.component_revision, agent.component.revision);
        assert!(failed_updates(&metadata).any(|update| {
            update
                .snapshot_assisted_details
                .as_ref()
                .is_some_and(|details| details.snapshot_index == selected_index)
        }));
        assert_eq!(tree, [written("before.txt")]);
        Ok(())
    })
    .await
}

#[test]
#[timeout("4m")]
async fn without_filesystem_snapshots_a_pending_manual_update_of_a_named_record_fails_and_the_agent_stays_on_its_source(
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
            "manual-named-disabled",
            &[],
        )
        .await?;
        agent
            .apply_and_confirm(&executor, write("before.txt"))
            .await?;
        let target = agent.new_revision(&executor).await?;
        // The restore of the start of the update stays held, so the update stays pending when
        // the executor goes.
        let held = store.hold_next_restore();
        executor
            .manual_update_worker(&agent.worker_id, target.revision, false)
            .await?;
        let restoring = poll_some(
            SNAPSHOT_TIMEOUT,
            "the held upload to get its name",
            || async { Ok(held.name()) },
        )
        .await?;
        drop(executor);

        let root = tempfile::tempdir()?;
        let disabled = start_replaying(deps, &context, root.path()).await?;
        let tree = agent.describe(&disabled).await?;
        let failed = agent.failed_updates(&disabled).await?;
        let metadata = disabled.get_worker_metadata(&agent.worker_id).await?;
        held.release();

        assert!(restoring.starts_with("u-"), "{restoring}");
        assert_eq!(failed.len(), 1, "{failed:?}");
        assert!(
            failed[0].starts_with("UPDATE_RESTORE_NEEDS_FILESYSTEM_SNAPSHOTS: "),
            "{failed:?}"
        );
        assert_eq!(metadata.component_revision, agent.component.revision);
        assert_eq!(tree, [written("before.txt")]);
        Ok(())
    })
    .await
}
