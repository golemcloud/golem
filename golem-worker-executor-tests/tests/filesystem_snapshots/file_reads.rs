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

//! Management reads of the files of unloaded, failed and never-live agents: a read without
//! `latest` gives the file of the newest filesystem snapshot without a start, an agent that cannot
//! run reads its snapshot in either mode, and without a snapshot it has no readable files. No read
//! starts a never-live agent.

use super::*;
use golem_api_grpc::proto::golem::worker::{
    AgentTarget as ProtoAgentTarget, FileReadMode as ProtoFileReadMode, agent_target,
};
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    GetAgentWalletRequest, GetFileContentsRequest, get_agent_wallet_response,
    get_file_contents_response,
};
use golem_common::model::AgentStatus;
use golem_common::model::RetryConfig;
use golem_common::model::agent::{AgentFileSystemNode, AgentFileSystemNodeKind};
use golem_common::model::caller::Caller;
use golem_common::model::filesystem::{
    FileByteSelection, FileReadError, FileReadHead, FileReadMode, FileReadSource,
};
use golem_schema::model::CardId as SchemaCardId;
use golem_test_framework::dsl::{CALL_TIMEOUT, within};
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
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

/// How long a test waits for an agent to fail.
const FAILURE_TIMEOUT: Duration = Duration::from_secs(30);

/// `overrides`, with an executor that fails an agent at its first failed invocation.
fn failing_without_retries(overrides: TestExecutorOverrides) -> TestExecutorOverrides {
    let configure = overrides.configure.clone();
    TestExecutorOverrides {
        configure: Some(Arc::new(move |config| {
            if let Some(configure) = &configure {
                configure(config);
            }
            config.retry = RetryConfig {
                max_attempts: 0,
                min_delay: Duration::from_millis(10),
                max_delay: Duration::from_millis(10),
                multiplier: 1.0,
                max_jitter_factor: None,
            };
        })),
        ..overrides
    }
}

/// The overrides of an executor that keeps filesystem snapshots in `store` but takes no
/// snapshots, and fails an agent at its first failed invocation.
fn without_snapshot_records(store: &TestFilesystemSnapshotStore) -> TestExecutorOverrides {
    failing_without_retries(TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.oplog.default_snapshotting = SnapshotPolicy::Disabled;
        })),
        filesystem_snapshot_store: Some((store.clone(), uploads(CONFIRMATION_WAIT))),
        ..TestExecutorOverrides::default()
    })
}

impl Agent {
    /// Writes `content` to `path` in an invocation that then fails, and waits until the agent is
    /// failed.
    async fn fail_after_write(
        &self,
        executor: &TestWorkerExecutor,
        path: &'static str,
        content: &'static str,
    ) -> anyhow::Result<()> {
        let failed = self
            .invoke(
                executor,
                None,
                "apply",
                data_value!("fail".to_string(), path.to_string(), content.to_string()),
            )
            .await;
        anyhow::ensure!(failed.is_err(), "the failing invocation gave {failed:?}");
        executor
            .wait_for_status(&self.worker_id, AgentStatus::Failed, FAILURE_TIMEOUT)
            .await?;
        Ok(())
    }
}

#[test]
#[timeout("4m")]
async fn a_failed_agent_gives_the_file_of_its_newest_snapshot_without_a_start(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_with_overrides(
            deps,
            &context,
            failing_without_retries(snapshotting(&store, CONFIRMATION_WAIT, None)),
        )
        .await?;
        let agent = Agent::start(&executor, &context, initial_file_system, "failed", &[]).await?;
        agent
            .apply_all(&executor, &[Operation::Mkdir { path: "logs" }])
            .await?;
        let (index, name) = agent
            .apply_and_confirm(
                &executor,
                Operation::Write {
                    path: "logs/a.txt",
                    content: "saved",
                },
            )
            .await?;
        agent
            .fail_after_write(&executor, "logs/a.txt", "after the snapshot")
            .await?;

        for latest in [false, true] {
            let (source, bytes) = executor
                .read_file(&agent.worker_id, "/logs/a.txt", latest)
                .await?;
            assert_eq!(
                (source, bytes.as_ref()),
                (FileReadSource::Snapshot { index }, b"saved".as_slice()),
                "latest: {latest}"
            );
        }
        // Each read restores the record of the capture and the file, and no read starts the
        // agent, which restores the whole tree.
        assert_eq!(store.file_read_names(), vec![name; 4]);
        assert_eq!(store.restored_names(), Vec::<String>::new());
        assert_eq!(
            executor.get_worker_metadata(&agent.worker_id).await?.status,
            AgentStatus::Failed
        );
        Ok(())
    })
    .await
}

#[test]
#[timeout("4m")]
async fn a_failed_agent_without_a_snapshot_has_no_readable_files(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor =
            start_with_overrides(deps, &context, without_snapshot_records(&store)).await?;
        let agent = Agent::start(
            &executor,
            &context,
            initial_file_system,
            "failed-without-snapshot",
            &[],
        )
        .await?;
        agent.apply_all(&executor, &[write("a.txt")]).await?;
        agent
            .fail_after_write(&executor, "a.txt", "after the write")
            .await?;

        for latest in [false, true] {
            let error = executor
                .read_file(&agent.worker_id, "/a.txt", latest)
                .await
                .expect_err("a failed agent without a snapshot has no readable files");
            assert!(
                error
                    .to_string()
                    .contains("FILE_READ_ERROR_FILES_NOT_RECONSTRUCTIBLE"),
                "latest: {latest}: {error:#}"
            );
        }
        assert_eq!(
            executor.get_worker_metadata(&agent.worker_id).await?.status,
            AgentStatus::Failed
        );
        Ok(())
    })
    .await
}

#[test]
#[timeout("4m")]
async fn an_unloaded_agent_without_a_snapshot_is_loaded_and_read_live(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor =
            start_with_overrides(deps, &context, without_snapshot_records(&store)).await?;
        let agent = Agent::start(
            &executor,
            &context,
            initial_file_system,
            "unloaded-without-snapshot",
            &[],
        )
        .await?;
        agent.apply_all(&executor, &[write("a.txt")]).await?;
        agent.stop(&executor, &context).await?;

        let (source, bytes) = executor
            .read_file(&agent.worker_id, "/a.txt", false)
            .await?;
        assert_eq!(
            (source, bytes.as_ref()),
            (FileReadSource::Live, b"a.txt".as_slice())
        );
        assert_eq!(store.file_read_names(), Vec::<String>::new());
        Ok(())
    })
    .await
}

#[test]
#[timeout("4m")]
async fn latest_loads_an_unloaded_agent_that_has_a_snapshot(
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
            "unloaded-with-snapshot",
            &[],
        )
        .await?;
        let (index, name) = agent.apply_and_confirm(&executor, write("a.txt")).await?;
        agent.stop(&executor, &context).await?;

        let (source, bytes) = executor
            .read_file(&agent.worker_id, "/a.txt", false)
            .await?;
        assert_eq!(
            (source, bytes.as_ref()),
            (FileReadSource::Snapshot { index }, b"a.txt".as_slice())
        );
        assert_eq!(store.restored_names(), Vec::<String>::new());

        let (source, bytes) = executor.read_file(&agent.worker_id, "/a.txt", true).await?;
        assert_eq!(
            (source, bytes.as_ref()),
            (FileReadSource::Live, b"a.txt".as_slice())
        );
        // The start of the read with `latest` restores the snapshot.
        assert_eq!(store.restored_names(), vec![name]);
        Ok(())
    })
    .await
}

impl Agent {
    /// Writes `content` to `path` in an invocation that then exits the agent, and waits until the
    /// agent is exited.
    async fn exit_after_write(
        &self,
        executor: &TestWorkerExecutor,
        path: &'static str,
        content: &'static str,
    ) -> anyhow::Result<()> {
        let _ = self
            .invoke(
                executor,
                None,
                "apply",
                data_value!("exit".to_string(), path.to_string(), content.to_string()),
            )
            .await;
        executor
            .wait_for_status(&self.worker_id, AgentStatus::Exited, FAILURE_TIMEOUT)
            .await?;
        Ok(())
    }
}

#[test]
#[timeout("4m")]
async fn an_exited_agent_gives_the_file_of_its_newest_snapshot_without_a_start(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_snapshotting(deps, &context, &store, CONFIRMATION_WAIT, None).await?;
        let agent = Agent::start(&executor, &context, initial_file_system, "exited", &[]).await?;
        let (index, name) = agent.apply_and_confirm(&executor, write("a.txt")).await?;
        agent
            .exit_after_write(&executor, "a.txt", "after the snapshot")
            .await?;

        for latest in [false, true] {
            let (source, bytes) = executor
                .read_file(&agent.worker_id, "/a.txt", latest)
                .await?;
            assert_eq!(
                (source, bytes.as_ref()),
                (FileReadSource::Snapshot { index }, b"a.txt".as_slice()),
                "latest: {latest}"
            );
        }
        assert_eq!(store.file_read_names(), vec![name; 4]);
        assert_eq!(store.restored_names(), Vec::<String>::new());
        assert_eq!(
            executor.get_worker_metadata(&agent.worker_id).await?.status,
            AgentStatus::Exited
        );
        Ok(())
    })
    .await
}

#[test]
#[timeout("4m")]
async fn an_exited_agent_without_a_snapshot_has_no_readable_files(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor =
            start_with_overrides(deps, &context, without_snapshot_records(&store)).await?;
        let agent = Agent::start(
            &executor,
            &context,
            initial_file_system,
            "exited-without-snapshot",
            &[],
        )
        .await?;
        agent.apply_all(&executor, &[write("a.txt")]).await?;
        agent
            .exit_after_write(&executor, "a.txt", "after the write")
            .await?;

        for latest in [false, true] {
            let error = executor
                .read_file(&agent.worker_id, "/a.txt", latest)
                .await
                .expect_err("an exited agent without a snapshot has no readable files");
            assert!(
                error
                    .to_string()
                    .contains("FILE_READ_ERROR_FILES_NOT_RECONSTRUCTIBLE"),
                "latest: {latest}: {error:#}"
            );
        }
        assert_eq!(
            executor.get_worker_metadata(&agent.worker_id).await?.status,
            AgentStatus::Exited
        );
        Ok(())
    })
    .await
}

#[test]
#[timeout("4m")]
async fn a_read_skips_a_periodic_snapshot_that_does_not_restore_for_this_read_only(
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
            "skips-unrestorable",
            &[],
        )
        .await?;
        let (older_index, older_name) = agent
            .apply_and_confirm(
                &executor,
                Operation::Write {
                    path: "a.txt",
                    content: "older",
                },
            )
            .await?;
        let (_, newer_name) = agent
            .apply_and_confirm(
                &executor,
                Operation::Write {
                    path: "a.txt",
                    content: "newer",
                },
            )
            .await?;
        store.fail_restores_of(&newer_name);
        agent.stop(&executor, &context).await?;

        let (source, bytes) = executor
            .read_file(&agent.worker_id, "/a.txt", false)
            .await?;
        assert_eq!(
            (source, bytes.as_ref()),
            (
                FileReadSource::Snapshot { index: older_index },
                b"older".as_slice()
            )
        );
        // The read restores the record of the newer snapshot, which fails, then the record and
        // the file of the older one.
        assert_eq!(
            store.file_read_names(),
            vec![newer_name.clone(), older_name.clone(), older_name.clone()]
        );
        // A start after the read still tries the newer snapshot first.
        executor.read_file(&agent.worker_id, "/a.txt", true).await?;
        assert_eq!(store.restored_names(), vec![newer_name, older_name]);
        Ok(())
    })
    .await
}

/// A never-live fork of `agent` at the tip of its oplog.
async fn never_live_fork(
    executor: &TestWorkerExecutor,
    agent: &Agent,
) -> anyhow::Result<OwnedAgentId> {
    let tip = crate::never_live::tip(executor, &agent.worker_id).await?;
    executor.fork_worker_never_live(&agent.worker_id, tip).await
}

/// Asserts that the reads of `fork` started nothing: this executor ran no instance of it, it is
/// not loaded, and its oplog still ends at `tip`.
async fn assert_not_started(
    executor: &TestWorkerExecutor,
    fork: &OwnedAgentId,
    tip: OplogIndex,
) -> anyhow::Result<()> {
    assert_eq!(
        executor.instance_load_count(&fork.agent_id),
        0,
        "a read started {fork}"
    );
    assert!(
        !executor.worker_is_loaded(fork).await,
        "a read loaded {fork}"
    );
    assert_eq!(
        crate::never_live::tip(executor, fork).await?,
        tip,
        "a read wrote to the oplog of {fork}"
    );
    Ok(())
}

/// Whether the metadata of `agent` holds a pending update.
async fn has_pending_update(
    executor: &TestWorkerExecutor,
    agent: &OwnedAgentId,
) -> anyhow::Result<bool> {
    Ok(executor
        .get_worker_metadata(agent)
        .await?
        .updates
        .iter()
        .any(|update| matches!(update, UpdateRecord::PendingUpdate(_))))
}

/// Whether `error` is the `AgentNeverLive` refusal of `fork`.
fn is_never_live_refusal(error: &anyhow::Error, fork: &OwnedAgentId) -> bool {
    matches!(
        error.downcast_ref::<WorkerExecutorError>(),
        Some(WorkerExecutorError::AgentNeverLive { agent_id }) if *agent_id == fork.agent_id
    )
}

/// The wallet cards of `agent`. A failed read gives the worker error as a typed error.
async fn read_wallet(
    executor: &TestWorkerExecutor,
    agent: &OwnedAgentId,
) -> anyhow::Result<Vec<Vec<u8>>> {
    let response = executor
        .client
        .clone()
        .get_agent_wallet(GetAgentWalletRequest {
            agent_id: Some(agent.agent_id.into()),
            component_owner_account_id: Some(executor.context.account_id.into()),
            environment_id: Some(agent.environment_id.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            caller: Some(Caller::anonymous().into()),
        })
        .await?
        .into_inner();
    match response.result {
        Some(get_agent_wallet_response::Result::Success(success)) => Ok(success.wallet_cards),
        Some(get_agent_wallet_response::Result::Failure(error)) => Err(anyhow::Error::new(
            WorkerExecutorError::try_from(error).map_err(anyhow::Error::msg)?,
        )),
        None => Err(anyhow!("the wallet read gave no result")),
    }
}

/// Reads the file at `path` of `agent` in `Live` mode, as a file route of an HTTP API reads it,
/// and gives the head of the response. A failed read gives the worker error as a typed error.
async fn read_live_file(
    executor: &TestWorkerExecutor,
    agent: &OwnedAgentId,
    path: &str,
) -> anyhow::Result<get_file_contents_response::Result> {
    let mut stream = executor
        .client
        .clone()
        .get_file_contents(GetFileContentsRequest {
            target: Some(ProtoAgentTarget {
                target: Some(agent_target::Target::Id(agent.agent_id.into())),
            }),
            component_id: None,
            file_path: path.to_string(),
            environment_id: Some(agent.environment_id.into()),
            component_owner_account_id: Some(executor.context.account_id.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            caller: Some(Caller::anonymous().into()),
            selection: Some(FileByteSelection::Full.into()),
            mode: ProtoFileReadMode::Live as i32,
        })
        .await?
        .into_inner();
    match stream.message().await?.and_then(|message| message.result) {
        Some(get_file_contents_response::Result::Failure(error)) => Err(anyhow::Error::new(
            WorkerExecutorError::try_from(error).map_err(anyhow::Error::msg)?,
        )),
        Some(head) => Ok(head),
        None => Err(anyhow!("the live read gave no result")),
    }
}

/// Asserts that a listing, a `Live` mode file read and a wallet read of `fork` are refused with
/// `AgentNeverLive`.
async fn assert_inspections_refused(
    executor: &TestWorkerExecutor,
    fork: &OwnedAgentId,
) -> anyhow::Result<()> {
    let listing = executor
        .get_file_system_node(fork, "/")
        .await
        .expect_err("a never-live fork gives no listing");
    assert!(is_never_live_refusal(&listing, fork), "{listing:#}");
    let live = read_live_file(executor, fork, "/a.txt")
        .await
        .expect_err("a never-live fork has no live files");
    assert!(is_never_live_refusal(&live, fork), "{live:#}");
    let wallet = read_wallet(executor, fork)
        .await
        .expect_err("a never-live fork gives no wallet");
    assert!(is_never_live_refusal(&wallet, fork), "{wallet:#}");
    Ok(())
}

/// Reads `/logs/a.txt` of each of `forks` in both modes, and asserts that each read gives the
/// file of the snapshot record at `index` and starts nothing.
async fn assert_snapshot_reads_without_a_start(
    executor: &TestWorkerExecutor,
    forks: &[OwnedAgentId],
    index: OplogIndex,
) -> anyhow::Result<()> {
    for fork in forks {
        let tip = crate::never_live::tip(executor, fork).await?;
        for latest in [false, true] {
            let (source, bytes) = executor.read_file(fork, "/logs/a.txt", latest).await?;
            assert_eq!(
                (source, bytes.as_ref()),
                (FileReadSource::Snapshot { index }, b"saved".as_slice()),
                "{fork}, latest: {latest}"
            );
        }
        assert_not_started(executor, fork, tip).await?;
    }
    Ok(())
}

/// A never-live fork reads like an agent that cannot run. A file read in either mode gives the
/// file of the snapshot that a start would restore and the index of its record, and does not
/// start the fork, also after a real executor restart. This holds for an unloaded fork and for a
/// fork of a failed agent.
#[test]
#[timeout("4m")]
async fn a_never_live_fork_gives_the_file_of_its_snapshot_without_a_start(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_with_overrides(
            deps,
            &context,
            failing_without_retries(snapshotting(&store, CONFIRMATION_WAIT, None)),
        )
        .await?;
        let agent =
            Agent::start(&executor, &context, initial_file_system, "never-live", &[]).await?;
        agent
            .apply_all(&executor, &[Operation::Mkdir { path: "logs" }])
            .await?;
        let (index, _) = agent
            .apply_and_confirm(
                &executor,
                Operation::Write {
                    path: "logs/a.txt",
                    content: "saved",
                },
            )
            .await?;
        let unloaded = never_live_fork(&executor, &agent).await?;
        agent
            .fail_after_write(&executor, "logs/a.txt", "after the snapshot")
            .await?;
        let failed = never_live_fork(&executor, &agent).await?;
        let forks = [unloaded, failed];

        assert_snapshot_reads_without_a_start(&executor, &forks, index).await?;
        let executor = executor.restart(Teardown::Release).await?;
        assert_snapshot_reads_without_a_start(&executor, &forks, index).await?;
        Ok(())
    })
    .await
}

/// A never-live fork without a filesystem snapshot has no readable files: a file read in either
/// mode gives `FilesNotReconstructible` and does not start the fork.
#[test]
#[timeout("4m")]
async fn a_never_live_fork_without_a_snapshot_has_no_readable_files(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor =
            start_with_overrides(deps, &context, without_snapshot_records(&store)).await?;
        let agent = Agent::start(
            &executor,
            &context,
            initial_file_system,
            "never-live-without-snapshot",
            &[],
        )
        .await?;
        agent.apply_all(&executor, &[write("a.txt")]).await?;
        let fork = never_live_fork(&executor, &agent).await?;
        let tip = crate::never_live::tip(&executor, &fork).await?;

        for latest in [false, true] {
            let error = executor
                .read_file(&fork, "/a.txt", latest)
                .await
                .expect_err("a never-live fork without a snapshot has no readable files");
            assert!(
                error
                    .to_string()
                    .contains("FILE_READ_ERROR_FILES_NOT_RECONSTRUCTIBLE"),
                "latest: {latest}: {error:#}"
            );
        }
        assert_not_started(&executor, &fork, tip).await?;
        Ok(())
    })
    .await
}

/// A start of an agent that failed after a manual update restores the snapshot of the update,
/// which holds the files of the source revision, and then installs the initial files of the target
/// revision. A read gives the files of the snapshot as the agent saved them, with the index of the
/// update record: the initial file of the source revision, and no file that only the target
/// revision declares.
#[test]
#[timeout("4m")]
async fn a_read_after_a_manual_update_gives_the_saved_files_and_not_the_target_revision(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_with_overrides(
            deps,
            &context,
            failing_without_retries(snapshotting(&store, CONFIRMATION_WAIT, None)),
        )
        .await?;
        let agent = Agent::start(
            &executor,
            &context,
            initial_file_system,
            "after-manual-update",
            &[entry(
                "foo.txt",
                "/replaced.txt",
                AgentFilePermissions::ReadOnly,
            )],
        )
        .await?;
        agent.apply_all(&executor, &[write("a.txt")]).await?;
        agent.confirmed(&executor).await?;
        let updated = executor
            .update_component_with_files(
                &agent.component.id,
                AGENT_TYPE,
                "it_initial_file_system_release",
                vec![
                    entry("bar.txt", "/replaced.txt", AgentFilePermissions::ReadOnly),
                    entry("baz.txt", "/added.txt", AgentFilePermissions::ReadOnly),
                ],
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
        // The failed invocation takes no snapshot, so the snapshot of the update stays the newest.
        agent
            .fail_after_write(&executor, "a.txt", "after the update")
            .await?;
        let update_index = executor
            .get_oplog(&agent.worker_id, OplogIndex::INITIAL)
            .await?
            .into_iter()
            .find_map(|entry| {
                matches!(entry.entry, PublicOplogEntry::PendingUpdate(_))
                    .then_some(entry.oplog_index)
            })
            .ok_or_else(|| anyhow!("the oplog holds no pending update"))?;

        for (latest, mode) in [
            (false, FileReadMode::NewestSnapshot),
            (true, FileReadMode::Latest),
        ] {
            let (source, bytes) = executor
                .read_file(&agent.worker_id, "/replaced.txt", latest)
                .await?;
            assert_eq!(
                (source, bytes.as_ref()),
                (
                    FileReadSource::Snapshot {
                        index: update_index
                    },
                    b"foo\n".as_slice()
                ),
                "latest: {latest}"
            );
            assert_eq!(
                crate::filesystem_inspection::read_head(
                    &executor,
                    &agent.worker_id,
                    "/added.txt",
                    mode
                )
                .await?,
                FileReadHead::Absent,
                "latest: {latest}"
            );
        }
        assert_eq!(
            executor.get_worker_metadata(&agent.worker_id).await?.status,
            AgentStatus::Failed
        );
        Ok(())
    })
    .await
}

/// An unloaded agent that did not fail, with a manual update that waits in its queue without a
/// wakeup, gives the files of its newest snapshot as the agent saved them, with the index of the
/// snapshot record: the initial file of the source revision, and no file that only the target
/// revision declares. The read does not start the agent, and the update stays queued.
#[test]
#[timeout("4m")]
async fn an_unloaded_agent_with_a_queued_manual_update_gives_the_saved_files(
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
            "queued-manual-update",
            &[entry(
                "foo.txt",
                "/replaced.txt",
                AgentFilePermissions::ReadOnly,
            )],
        )
        .await?;
        let (index, _) = agent.apply_and_confirm(&executor, write("a.txt")).await?;
        let updated = executor
            .update_component_with_files(
                &agent.component.id,
                AGENT_TYPE,
                "it_initial_file_system_release",
                vec![
                    entry("bar.txt", "/replaced.txt", AgentFilePermissions::ReadOnly),
                    entry("baz.txt", "/added.txt", AgentFilePermissions::ReadOnly),
                ],
            )
            .await?;
        agent.stop(&executor, &context).await?;
        executor
            .manual_update_worker(&agent.worker_id, updated.revision, true)
            .await?;
        let pending_update = || async {
            anyhow::Ok(
                executor
                    .get_worker_metadata(&agent.worker_id)
                    .await?
                    .updates
                    .iter()
                    .any(|update| matches!(update, UpdateRecord::PendingUpdate(_))),
            )
        };
        assert!(pending_update().await?, "the manual update is not queued");
        let loads = executor.instance_load_count(&agent.worker_id.agent_id);

        let (source, bytes) = executor
            .read_file(&agent.worker_id, "/replaced.txt", false)
            .await?;
        let added = crate::filesystem_inspection::read_head(
            &executor,
            &agent.worker_id,
            "/added.txt",
            FileReadMode::NewestSnapshot,
        )
        .await?;

        assert_eq!(
            (source, bytes.as_ref()),
            (FileReadSource::Snapshot { index }, b"foo\n".as_slice())
        );
        assert_eq!(added, FileReadHead::Absent);
        assert_eq!(store.restored_names(), Vec::<String>::new());
        assert_eq!(
            executor.instance_load_count(&agent.worker_id.agent_id),
            loads
        );
        assert!(!executor.worker_is_loaded(&agent.worker_id).await);
        assert!(pending_update().await?, "a read ran the manual update");
        assert_eq!(
            executor
                .get_worker_metadata(&agent.worker_id)
                .await?
                .component_revision,
            agent.component.revision
        );
        Ok(())
    })
    .await
}

/// A failed ephemeral agent takes no snapshots, so it has no readable files in either mode: while
/// its failed instance stays resident, and after a restart of the executor reconstructs it.
#[test]
#[timeout("4m")]
async fn a_failed_ephemeral_agent_has_no_readable_files(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        failing_without_retries(TestExecutorOverrides::default()),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let key = agent_key!("EphemeralScopeCardAgent", "failed-ephemeral");
    let idempotency_key = IdempotencyKey::fresh();
    let agent = crate::agent::ephemeral_agent_id(
        &executor,
        component.environment_id,
        &key,
        &idempotency_key,
        "revoke_card_by_id",
    );
    // The agent holds no such card, so the method panics.
    let failed = executor
        .invoke_and_await_agent_with_key(
            &component,
            &key,
            &idempotency_key,
            "revoke_card_by_id",
            data_value!(SchemaCardId::from(uuid::Uuid::new_v4())),
        )
        .await;
    anyhow::ensure!(failed.is_err(), "the failing invocation gave {failed:?}");
    executor
        .wait_for_status(&agent, AgentStatus::Failed, FAILURE_TIMEOUT)
        .await?;

    let assert_not_reconstructible = |executor: &TestWorkerExecutor, phase: &'static str| {
        let executor = executor.clone();
        let agent = agent.clone();
        async move {
            for latest in [false, true] {
                let error = executor
                    .read_file(&agent, "/a.txt", latest)
                    .await
                    .expect_err("a failed ephemeral agent has no readable files");
                assert!(
                    error
                        .to_string()
                        .contains("FILE_READ_ERROR_FILES_NOT_RECONSTRUCTIBLE"),
                    "{phase}, latest: {latest}: {error:#}"
                );
            }
            anyhow::Ok(())
        }
    };
    assert_not_reconstructible(&executor, "resident").await?;
    let executor = executor.restart(Teardown::Release).await?;
    assert_not_reconstructible(&executor, "after a restart").await?;
    assert_eq!(
        executor.get_worker_metadata(&agent).await?.status,
        AgentStatus::Failed
    );
    Ok(())
}

/// The names, kinds and sizes of the nodes of a listing, in the order of the names.
fn listed(nodes: &[AgentFileSystemNode]) -> Vec<(String, AgentFileSystemNodeKind, Option<u64>)> {
    let mut listed = nodes
        .iter()
        .map(|node| (node.name.clone(), node.kind, node.size))
        .collect::<Vec<_>>();
    listed.sort_by(|left, right| left.0.cmp(&right.0));
    listed
}

/// A failed durable agent lists a directory of its newest snapshot, with the index of the snapshot
/// record, in both modes and without a start. Each file of the listing reads from the same source.
#[test]
#[timeout("4m")]
async fn a_failed_agent_lists_the_directory_of_its_newest_snapshot_without_a_start(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_with_overrides(
            deps,
            &context,
            failing_without_retries(snapshotting(&store, CONFIRMATION_WAIT, None)),
        )
        .await?;
        let agent = Agent::start(
            &executor,
            &context,
            initial_file_system,
            "failed-listing",
            &[],
        )
        .await?;
        agent
            .apply_all(&executor, &[Operation::Mkdir { path: "logs" }])
            .await?;
        let (index, _) = agent
            .apply_and_confirm(
                &executor,
                Operation::Write {
                    path: "logs/a.txt",
                    content: "saved",
                },
            )
            .await?;
        agent
            .fail_after_write(&executor, "logs/b.txt", "after the snapshot")
            .await?;
        let loads = executor.instance_load_count(&agent.worker_id.agent_id);

        let mut listings = Vec::new();
        for mode in [FileReadMode::NewestSnapshot, FileReadMode::Latest] {
            let (source, nodes) = executor
                .list_files_in_mode(&agent.worker_id, "/logs", mode)
                .await?;
            listings.push((mode, source, listed(&nodes)));
        }
        let (read_source, bytes) = executor
            .read_file(&agent.worker_id, "/logs/a.txt", false)
            .await?;

        // The listing gives the saved directory, without the file of the failed invocation.
        let saved = vec![("a.txt".to_string(), AgentFileSystemNodeKind::File, Some(5))];
        assert_eq!(
            listings,
            vec![
                (
                    FileReadMode::NewestSnapshot,
                    FileReadSource::Snapshot { index },
                    saved.clone()
                ),
                (
                    FileReadMode::Latest,
                    FileReadSource::Snapshot { index },
                    saved
                ),
            ]
        );
        assert_eq!(
            (read_source, bytes.as_ref()),
            (FileReadSource::Snapshot { index }, b"saved".as_slice())
        );
        // No listing starts the agent, which restores the whole tree.
        assert_eq!(store.restored_names(), Vec::<String>::new());
        assert_eq!(
            executor.instance_load_count(&agent.worker_id.agent_id),
            loads
        );
        assert_eq!(
            executor.get_worker_metadata(&agent.worker_id).await?.status,
            AgentStatus::Failed
        );
        Ok(())
    })
    .await
}

/// A failed agent without a snapshot has no files to list, in both modes.
#[test]
#[timeout("4m")]
async fn a_failed_agent_without_a_snapshot_has_no_listable_files(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor =
            start_with_overrides(deps, &context, without_snapshot_records(&store)).await?;
        let agent = Agent::start(
            &executor,
            &context,
            initial_file_system,
            "failed-listing-without-snapshot",
            &[],
        )
        .await?;
        agent.apply_all(&executor, &[write("a.txt")]).await?;
        agent
            .fail_after_write(&executor, "a.txt", "after the write")
            .await?;

        let mut errors = Vec::new();
        for mode in [FileReadMode::NewestSnapshot, FileReadMode::Latest] {
            let error = executor
                .list_files_in_mode(&agent.worker_id, "/", mode)
                .await
                .expect_err("a failed agent without a snapshot has no listable files");
            errors.push((mode, error.downcast_ref::<FileReadError>().copied()));
        }

        assert_eq!(
            errors,
            vec![
                (
                    FileReadMode::NewestSnapshot,
                    Some(FileReadError::FilesNotReconstructible)
                ),
                (
                    FileReadMode::Latest,
                    Some(FileReadError::FilesNotReconstructible)
                ),
            ]
        );
        assert_eq!(
            executor.get_worker_metadata(&agent.worker_id).await?.status,
            AgentStatus::Failed
        );
        Ok(())
    })
    .await
}

/// An unloaded agent lists its newest snapshot without a start, and `latest` loads it and lists
/// its live files.
#[test]
#[timeout("4m")]
async fn an_unloaded_agent_lists_its_newest_snapshot_and_latest_loads_it(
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
            "unloaded-listing",
            &[],
        )
        .await?;
        let (index, name) = agent.apply_and_confirm(&executor, write("a.txt")).await?;
        agent.stop(&executor, &context).await?;
        let loads = executor.instance_load_count(&agent.worker_id.agent_id);
        let a_txt = ("a.txt".to_string(), AgentFileSystemNodeKind::File, Some(5));

        let (source, nodes) = executor
            .list_files_in_mode(&agent.worker_id, "/", FileReadMode::NewestSnapshot)
            .await?;
        let unloaded_after_snapshot = (
            executor.instance_load_count(&agent.worker_id.agent_id) == loads,
            executor.worker_is_loaded(&agent.worker_id).await,
            store.restored_names(),
        );
        let (latest_source, latest_nodes) = executor
            .list_files_in_mode(&agent.worker_id, "/", FileReadMode::Latest)
            .await?;

        assert_eq!(source, FileReadSource::Snapshot { index });
        assert!(listed(&nodes).contains(&a_txt), "{nodes:?}");
        assert_eq!(unloaded_after_snapshot, (true, false, Vec::<String>::new()));
        assert_eq!(latest_source, FileReadSource::Live);
        assert!(listed(&latest_nodes).contains(&a_txt), "{latest_nodes:?}");
        // The start of the listing with `latest` restores the snapshot.
        assert_eq!(store.restored_names(), vec![name]);
        Ok(())
    })
    .await
}

/// A never-live fork refuses a listing, a `Live` mode file read and a wallet read with
/// `AgentNeverLive`, and none of them starts it, also after a real executor restart.
#[test]
#[timeout("4m")]
async fn a_never_live_fork_refuses_listings_live_reads_and_wallet_reads(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor =
            start_with_overrides(deps, &context, without_snapshot_records(&store)).await?;
        let agent = Agent::start(
            &executor,
            &context,
            initial_file_system,
            "never-live-inspections",
            &[],
        )
        .await?;
        agent.apply_all(&executor, &[write("a.txt")]).await?;
        let fork = never_live_fork(&executor, &agent).await?;
        let tip = crate::never_live::tip(&executor, &fork).await?;

        assert_inspections_refused(&executor, &fork).await?;
        assert_not_started(&executor, &fork, tip).await?;
        let executor = executor.restart(Teardown::Release).await?;
        assert_inspections_refused(&executor, &fork).await?;
        assert_not_started(&executor, &fork, tip).await?;
        Ok(())
    })
    .await
}

/// A never-live fork with a queued automatic update starts only to apply that update, so no read
/// starts it. A file read in either mode reads the snapshot that the start of the update would
/// restore. The start of an automatic update to the current revision selects no snapshot record,
/// so the read gives `FilesNotReconstructible`. A listing, a `Live` mode file read and a wallet read
/// are refused with `AgentNeverLive`. The update stays pending.
#[test]
#[timeout("4m")]
async fn no_read_starts_a_never_live_fork_with_a_pending_update(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_with_overrides(
            deps,
            &context,
            failing_without_retries(snapshotting(&store, CONFIRMATION_WAIT, None)),
        )
        .await?;
        let agent = Agent::start(
            &executor,
            &context,
            initial_file_system,
            "never-live-pending-update",
            &[],
        )
        .await?;
        agent.apply_and_confirm(&executor, write("a.txt")).await?;
        let fork = never_live_fork(&executor, &agent).await?;
        let revision = executor
            .get_worker_metadata(&fork)
            .await?
            .component_revision;
        executor.auto_update_worker(&fork, revision, true).await?;
        assert!(
            has_pending_update(&executor, &fork).await?,
            "the update of {fork} is not pending"
        );
        let tip = crate::never_live::tip(&executor, &fork).await?;

        for latest in [false, true] {
            let error = executor
                .read_file(&fork, "/a.txt", latest)
                .await
                .expect_err("the start of the update restores no snapshot");
            assert!(
                error
                    .to_string()
                    .contains("FILE_READ_ERROR_FILES_NOT_RECONSTRUCTIBLE"),
                "latest: {latest}: {error:#}"
            );
        }
        assert_inspections_refused(&executor, &fork).await?;
        assert_not_started(&executor, &fork, tip).await?;
        assert!(
            has_pending_update(&executor, &fork).await?,
            "a read applied the update of {fork}"
        );
        Ok(())
    })
    .await
}

/// A never-live fork that is starting for its update, held after its generation prepared the
/// instance, reads like an unloaded fork: a file read in either mode gives at once what the
/// selection gives, and takes neither the resident nor the live path. The pending automatic
/// update to the current revision selects no snapshot record, so the read gives
/// `FilesNotReconstructible`. The read starts nothing more, and the update completes after the
/// hold.
#[test]
#[timeout("4m")]
async fn a_never_live_fork_starting_for_its_update_reads_without_the_live_path(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] initial_file_system: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    with_snapshot_store(|store| async move {
        let executor = start_with_overrides(
            deps,
            &context,
            failing_without_retries(snapshotting(&store, CONFIRMATION_WAIT, None)),
        )
        .await?;
        let agent = Agent::start(
            &executor,
            &context,
            initial_file_system,
            "never-live-starting",
            &[],
        )
        .await?;
        agent.apply_and_confirm(&executor, write("a.txt")).await?;
        let fork = never_live_fork(&executor, &agent).await?;
        let forked = crate::never_live::tip(&executor, &fork).await?;
        let revision = executor
            .get_worker_metadata(&fork)
            .await?
            .component_revision;

        let (prepared, release) = executor.gate_next_prepared_instance(&fork.agent_id);
        executor.auto_update_worker(&fork, revision, false).await?;
        within(
            CALL_TIMEOUT,
            "the update generation to prepare its instance",
            prepared,
        )
        .await??;
        for latest in [false, true] {
            let error = within(
                CALL_TIMEOUT,
                "a file read of the starting fork",
                executor.read_file(&fork, "/a.txt", latest),
            )
            .await?
            .expect_err("the start of the update restores no snapshot");
            assert!(
                error
                    .to_string()
                    .contains("FILE_READ_ERROR_FILES_NOT_RECONSTRUCTIBLE"),
                "latest: {latest}: {error:#}"
            );
        }
        let _ = release.send(());

        let outcomes = crate::never_live::settled_update_outcomes(&executor, &fork, forked).await?;
        assert!(
            matches!(
                outcomes.as_slice(),
                [outcome] if matches!(outcome.entry, PublicOplogEntry::SuccessfulUpdate(_))
            ),
            "{outcomes:?}"
        );
        assert_eq!(
            executor.instance_load_count(&fork.agent_id),
            1,
            "a read started {fork} again"
        );
        Ok(())
    })
    .await
}
