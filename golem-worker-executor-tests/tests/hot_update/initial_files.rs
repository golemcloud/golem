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
use golem_common::model::IdempotencyKey;
use golem_common::model::oplog::{AgentError, PublicOplogEntryWithIndex};
use golem_test_framework::dsl::{CALL_TIMEOUT, within};
use golem_worker_executor_test_utils::assert_worker_error;
use pretty_assertions::{assert_eq, assert_ne};
use test_r::{inherit_test_dep, test, timeout};

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(UpdateV2);
inherit_test_dep!(UpdateV3);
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

const ONE_FAILED: UpdateCounts = UpdateCounts::new(0, 0, 1);

/// How long a test waits for an idle agent to stop before its cold start.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a second caller with the same idempotency key waits before it gives up.
const SECOND_CALLER_DEADLINE: Duration = Duration::from_millis(50);

/// A read-only initial file at `target` with the content of `source`.
fn read_only_file(source: &str, target: &str) -> anyhow::Result<IFSEntry> {
    Ok(IFSEntry {
        source_path: PathBuf::from(source),
        target_path: CanonicalFilePath::from_abs_str(target).map_err(anyhow::Error::msg)?,
        permissions: AgentFilePermissions::ReadOnly,
    })
}

/// The number of `Error` entries of `kind` in `oplog`.
fn error_count(oplog: &[PublicOplogEntryWithIndex], kind: OplogErrorKind) -> usize {
    oplog.count_of(|entry| matches!(entry, PublicOplogEntry::Error(params) if params.kind == kind))
}

/// While the blob storage cannot give a new initial file of the target at the update point, and
/// the replay reaches the update point inside a host call of the in-flight invocation, the agent
/// retries through recovery: the invocation records no error and no failed update is written,
/// and after the outage the update completes with the file and the invocation finishes on the
/// target.
#[test]
#[timeout("120s")]
async fn a_transient_initial_file_download_at_a_host_call_update_point_retries_and_fails_nothing(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let outage = Arc::new(InitialFileOutage::default());
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        agent_update_v1,
        TestExecutorOverrides {
            wrap_blob_storage: Some(outage.clone().wrap_blob_storage()),
            ..Default::default()
        },
    )
    .await?;
    let mut http_server = TestHttpServer::start().await;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            http_server.env(),
            Vec::new(),
        )
        .await?;

    let mut control = http_server.f1_control(100).await;
    let fiber = executor.spawn_invoke_and_await(&component, &agent_id, "f1", data_value!(50u64));
    control.await_reached().await;

    // The automatic update needs a new initial file while the blob storage is down.
    outage.begin();
    let updated_component = executor
        .update_component_with_files(
            &component.id,
            "UpdateTest",
            v2.0,
            vec![read_only_file(
                "initial-file-system/files/foo.txt",
                "/update-point.txt",
            )?],
        )
        .await?;
    executor
        .auto_update_worker(&worker_id, updated_component.revision, false)
        .await?;
    executor
        .wait_for_metadata(
            &worker_id,
            RECOVERY_RETRY_TIMEOUT,
            "a refused recovery",
            |metadata| {
                outage.refused() > 0 && metadata.last_error_kind == Some(OplogErrorKind::Recovery)
            },
        )
        .await?;
    let during = executor.get_worker_metadata(&worker_id).await?;
    let invocation_errors_during = error_count(
        &executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?,
        OplogErrorKind::Invocation,
    );
    outage.end();

    control.resume();
    let mut control2 = http_server.f1_control(110).await;
    control2.await_reached().await;
    control2.resume();
    let result = fiber.await??;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    let file = executor
        .get_file_contents(&worker_id, "/update-point.txt")
        .await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    let invocation_errors = error_count(&oplog, OplogErrorKind::Invocation);
    let recovery_errors = error_count(&oplog, OplogErrorKind::Recovery);

    drop(executor);
    http_server.abort();

    // During the outage the agent retries through recovery, and the update stays pending.
    assert_eq!(during.last_error_kind, Some(OplogErrorKind::Recovery));
    assert_eq!(during.component_revision, component.revision);
    assert_eq!(UpdateCounts::of(&during), UpdateCounts::new(1, 0, 0));
    assert_eq!(invocation_errors_during, 0);
    // After the outage the invocation finishes on the target without an invocation error.
    assert!(recovery_errors > 0);
    assert_eq!(invocation_errors, 0);
    assert_eq!(result.into_typed::<u64>()?, 150);
    assert_eq!(metadata.component_revision, updated_component.revision);
    assert_eq!(UpdateCounts::of(&metadata), UpdateCounts::new(0, 1, 0));
    assert_eq!(file, Bytes::from_static(b"foo\n"));
    Ok(())
}

/// What the cold start of [`cold_initial_file_start`] meets.
#[derive(Clone, Copy)]
enum ColdStartFailure {
    /// The blob storage is down for the initial file.
    TransientOutage,
    /// The blob storage refuses the initial file.
    Refusal,
    /// The component service cannot give the component once.
    ComponentOutage,
}

/// A cold start keeps its caller pending through an unavailable initial file or component, but a
/// refused source fails the caller and agent instead of retrying until the caller's deadline.
#[test]
#[timeout("120s")]
async fn cold_initial_file_starts_wait_for_a_transient_outage(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    cold_initial_file_start(
        last_unique_id,
        deps,
        agent_update_v1,
        ColdStartFailure::TransientOutage,
    )
    .await
}

#[test]
#[timeout("120s")]
async fn cold_initial_file_starts_fail_for_a_refusal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    cold_initial_file_start(
        last_unique_id,
        deps,
        agent_update_v1,
        ColdStartFailure::Refusal,
    )
    .await
}

#[test]
#[timeout("120s")]
async fn cold_initial_file_starts_wait_for_a_component_outage(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    cold_initial_file_start(
        last_unique_id,
        deps,
        agent_update_v1,
        ColdStartFailure::ComponentOutage,
    )
    .await
}

async fn cold_initial_file_start(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_update_v1: &PrecompiledComponent,
    failure: ColdStartFailure,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let outage = Arc::new(InitialFileOutage::default());
    let component_outage = Arc::new(ComponentServiceOutage::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_blob_storage: Some(outage.clone().wrap_blob_storage()),
            ..Default::default()
        }
        .with_component_service_outage(&component_outage),
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .with_files(
            "RevisionEnvAgent",
            &[read_only_file(
                "initial-file-system/files/foo.txt",
                "/source.txt",
            )?],
        )
        .store()
        .await?;
    let id = agent_key!("RevisionEnvAgent");
    let worker = executor.start_agent(&component.id, id.clone()).await?;
    executor
        .invoke_and_await_agent(&component, &id, "get_revision_from_env_var", data_value!())
        .await?;
    within(STOP_TIMEOUT, "the idle agent to stop", async {
        while !executor.stop_worker_if_idle(&worker).await? {
            tokio::task::yield_now().await;
        }
        anyhow::Ok(())
    })
    .await??;
    match failure {
        ColdStartFailure::ComponentOutage => component_outage.fail_next_get(
            component.revision,
            WorkerExecutorError::ComponentServiceUnavailable {
                component_id: component.id,
                component_revision: Some(component.revision),
                reason: "injected startup outage".to_string(),
            },
        ),
        ColdStartFailure::Refusal => outage.refuse(None),
        ColdStartFailure::TransientOutage => outage.begin(),
    }

    let key = IdempotencyKey::fresh();
    let mut call = Box::pin(executor.invoke_and_await_agent_with_key(
        &component,
        &id,
        &key,
        "get_revision_from_env_var",
        data_value!(),
    ));
    match failure {
        ColdStartFailure::ComponentOutage => {
            let result = within(CALL_TIMEOUT, "the cold start", call).await??;
            assert_eq!(result.into_typed::<String>()?, "0");
            assert_eq!(component_outage.refused(), 1);
            assert_ne!(
                executor.get_worker_metadata(&worker).await?.status,
                AgentStatus::Failed
            );
        }
        ColdStartFailure::Refusal => {
            let error = within(CALL_TIMEOUT, "the refused cold start", call)
                .await?
                .unwrap_err();
            assert_worker_error!(
                error,
                WorkerExecutorError::InvocationFailed {
                    error: AgentError::InternalError(message),
                    ..
                } if message.contains("access denied"),
                "the cold start fails with the refused initial-file source"
            );
            let metadata = executor.get_worker_metadata(&worker).await?;
            assert_eq!(metadata.status, AgentStatus::Failed);
            assert!(
                metadata
                    .last_error
                    .as_deref()
                    .is_some_and(|error| error.contains("access denied")),
                "{metadata:?}"
            );
            assert_eq!(outage.refused(), 1);
        }
        ColdStartFailure::TransientOutage => {
            tokio::select! {
                result = &mut call => panic!("the caller completed during the outage: {result:?}"),
                observed = within(CALL_TIMEOUT, "a retried recovery", async {
                    loop {
                        let metadata = executor.get_worker_metadata(&worker).await?;
                        if outage.refused() >= 2 && metadata.last_error_kind == Some(OplogErrorKind::Recovery) {
                            break anyhow::Ok(());
                        }
                        tokio::task::yield_now().await;
                    }
                }) => { observed??; }
            }
            // A second caller can reach its own deadline without ending the first caller's wait.
            assert!(
                tokio::time::timeout(
                    SECOND_CALLER_DEADLINE,
                    executor.invoke_and_await_agent_with_key(
                        &component,
                        &id,
                        &key,
                        "get_revision_from_env_var",
                        data_value!()
                    )
                )
                .await
                .is_err()
            );
            outage.end();
            let result = within(CALL_TIMEOUT, "the cold start after the outage", call).await??;
            assert_eq!(result.into_typed::<String>()?, "0");
            let metadata = executor.get_worker_metadata(&worker).await?;
            assert_ne!(metadata.status, AgentStatus::Failed);
        }
    }
    Ok(())
}

/// The target's refused initial files fail the update first. The next start reads the source's
/// different content and fails permanently with the refusal, releasing the waiting invocation.
#[test]
#[timeout("120s")]
async fn refusing_initial_files_of_both_revisions_fails_the_update_then_the_source_start(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let outage = Arc::new(InitialFileOutage::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_blob_storage: Some(outage.clone().wrap_blob_storage()),
            ..Default::default()
        },
    )
    .await?;
    let mut http_server = TestHttpServer::start().await;
    let source_file = read_only_file("initial-file-system/files/foo.txt", "/version.txt")?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .with_files("UpdateTest", std::slice::from_ref(&source_file))
        .store()
        .await?;
    let id = agent_key!("UpdateTest");
    let worker = executor
        .start_agent_with(&component.id, id.clone(), http_server.env(), Vec::new())
        .await?;
    let mut control = http_server.f1_control(100).await;
    let mut call =
        Box::pin(executor.invoke_and_await_agent(&component, &id, "f1", data_value!(50u64)));
    tokio::select! {
        result = &mut call => panic!("the invocation did not reach its gate: {result:?}"),
        () = control.await_reached() => {}
    }
    let source_path = outage.reads.lock().unwrap()[0].clone();
    let reads_before = outage.reads.lock().unwrap().len();
    let target = executor
        .update_component_with_files(
            &component.id,
            "UpdateTest",
            v2.0,
            vec![IFSEntry {
                source_path: PathBuf::from("initial-file-system/files/bar.txt"),
                ..source_file
            }],
        )
        .await?;
    outage.refuse(Some(source_path.clone()));
    executor
        .auto_update_worker(&worker, target.revision, false)
        .await?;
    let error = within(CALL_TIMEOUT, "the refused invocation", call)
        .await?
        .unwrap_err();

    // The invocation fails with the refusal.
    assert_worker_error!(
        error,
        WorkerExecutorError::InvocationFailed {
            error: AgentError::InternalError(message),
            ..
        } if message.contains("access denied"),
        "the invocation fails with the refused initial-file source"
    );

    // The update fails first, then the agent fails on its source revision.
    let metadata = executor.get_worker_metadata(&worker).await?;
    assert_eq!(metadata.status, AgentStatus::Failed);
    assert_eq!(metadata.component_revision, component.revision);
    assert_eq!(UpdateCounts::of(&metadata), ONE_FAILED);
    assert!(
        failed_updates(&metadata).any(|update| update
            .details
            .as_deref()
            .is_some_and(|details| details.starts_with("UPDATE_BLOB_STORAGE_REFUSED:"))),
        "{metadata:?}"
    );
    assert!(
        metadata
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains("access denied")),
        "{metadata:?}"
    );

    // The target content is read before the refused source, and the source is not retried.
    let reads = outage.reads.lock().unwrap()[reads_before..].to_vec();
    assert!(reads.len() >= 2, "{reads:?}");
    assert_ne!(
        reads[reads.len() - 2],
        source_path,
        "the target content must be read before the refused source: {reads:?}"
    );
    assert_eq!(reads.last(), Some(&source_path));
    assert_eq!(
        outage.refused(),
        2,
        "the permanent source refusal must not retry"
    );
    http_server.abort();
    Ok(())
}

/// Why the target initial file of [`manual_update_with_unloadable_target_file`] does not load.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TargetFileFailure {
    /// The blob storage refuses the file.
    Refused,
    /// The blob storage has no content for the file.
    Missing,
}

/// A pending manual update starts on its target revision, so that start loads the initial files
/// of the target. A target file that the blob storage refuses, or does not have, fails only the
/// update: the agent starts again on its source revision, which has no initial files, and keeps
/// its state.
#[test]
#[timeout("120s")]
async fn a_manual_update_whose_target_initial_file_does_not_load_fails_only_the_update_when_refused(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    v3: &UpdateV3,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    manual_update_with_unloadable_target_file(
        last_unique_id,
        deps,
        agent_update_v2,
        v3,
        TargetFileFailure::Refused,
    )
    .await
}

#[test]
#[timeout("120s")]
async fn a_manual_update_whose_target_initial_file_does_not_load_fails_only_the_update_when_missing(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v2")] agent_update_v2: &PrecompiledComponent,
    v3: &UpdateV3,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    manual_update_with_unloadable_target_file(
        last_unique_id,
        deps,
        agent_update_v2,
        v3,
        TargetFileFailure::Missing,
    )
    .await
}

async fn manual_update_with_unloadable_target_file(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_update_v2: &PrecompiledComponent,
    v3: &UpdateV3,
    failure: TargetFileFailure,
) -> anyhow::Result<()> {
    let outage = Arc::new(InitialFileOutage::default());
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        agent_update_v2,
        TestExecutorOverrides {
            wrap_blob_storage: Some(outage.clone().wrap_blob_storage()),
            ..Default::default()
        },
    )
    .await?;
    let http_server = TestHttpServer::start().await;
    let agent_id = agent_key!("UpdateTest");
    let worker_id = executor
        .start_agent_with(
            &component.id,
            agent_id.clone(),
            http_server.env(),
            Vec::new(),
        )
        .await?;
    executor
        .invoke_and_await_agent(&component, &agent_id, "f1", data_value!(0u64))
        .await?;
    let before_update = executor
        .invoke_and_await_agent(&component, &agent_id, "f2", data_value!())
        .await?;
    let target = executor
        .update_component_with_files(
            &component.id,
            "UpdateTest",
            v3.0,
            vec![read_only_file(
                "initial-file-system/files/foo.txt",
                "/target.txt",
            )?],
        )
        .await?;
    match failure {
        TargetFileFailure::Missing => outage.lose(),
        TargetFileFailure::Refused => outage.refuse(None),
    }

    executor
        .manual_update_worker(&worker_id, target.revision, false)
        .await?;
    let failed = executor
        .wait_for_update_counts(&worker_id, ONE_FAILED, SETTLE_TIMEOUT)
        .await?;
    let after_update = executor
        .invoke_and_await_agent(&component, &agent_id, "f2", data_value!())
        .await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);
    http_server.abort();

    // The failed update records why the target file did not load.
    let details = failed_updates(&failed)
        .find_map(|update| update.details.clone())
        .unwrap_or_default();
    match failure {
        TargetFileFailure::Missing => assert!(
            !details.starts_with("UPDATE_") && details.contains("File not found"),
            "{details}"
        ),
        TargetFileFailure::Refused => assert!(
            details.starts_with("UPDATE_BLOB_STORAGE_REFUSED:")
                && details.contains("access denied"),
            "{details}"
        ),
    }
    // The agent keeps its state on the source revision.
    assert_eq!(before_update, after_update);
    assert_eq!(metadata.component_revision, component.revision);
    assert_ne!(metadata.status, AgentStatus::Failed);
    assert_eq!(UpdateCounts::of(&metadata), ONE_FAILED);
    assert_eq!(outage.refused(), 1, "only the target start reads the file");
    Ok(())
}

/// Two initial files where the second is under the first, `/a` and `/a/b`. They can never
/// install: the file at `/a` leaves no directory for `/a/b`.
fn nested_initial_files() -> anyhow::Result<Vec<IFSEntry>> {
    [("foo.txt", "/a"), ("bar.txt", "/a/b")]
        .into_iter()
        .map(|(source, target)| {
            read_only_file(&format!("initial-file-system/files/{source}"), target)
        })
        .collect()
}

/// A start whose initial files nest fails before any change. The caller gets the failure
/// promptly, and the start does not run again.
#[test]
#[timeout("120s")]
async fn a_start_with_an_initial_file_under_another_declared_file_fails_once_and_promptly(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_update_v1)
        .with_files("RevisionEnvAgent", &nested_initial_files()?)
        .store()
        .await?;
    let id = agent_key!("RevisionEnvAgent");
    let worker = crate::agent::keyed_agent_id(component.environment_id, &id);

    let error = within(
        CALL_TIMEOUT,
        "the failed start",
        executor.invoke_and_await_agent(
            &component,
            &id,
            "get_revision_from_env_var",
            data_value!(),
        ),
    )
    .await?
    .unwrap_err();
    let metadata = executor.get_worker_metadata(&worker).await?;
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    drop(executor);

    // The caller gets the failure of the nested file, and the start runs once.
    assert_worker_error!(
        error,
        WorkerExecutorError::InvocationFailed {
            error: AgentError::InternalError(message),
            ..
        } if message.contains("a/b"),
        "the start fails at the nested initial file"
    );
    assert_eq!(metadata.status, AgentStatus::Failed);
    assert_eq!(
        error_count(&oplog, OplogErrorKind::Recovery),
        1,
        "the start must not run again"
    );
    Ok(())
}

/// An automatic update whose target initial files nest fails at the update point before any
/// change. The update does not stay pending, and the agent keeps running on its source revision.
#[test]
#[timeout("120s")]
async fn an_update_to_an_initial_file_under_another_declared_file_fails_only_the_update(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_update_v1")] agent_update_v1: &PrecompiledComponent,
    v2: &UpdateV2,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_update_v1).await?;
    let id = agent_key!("RevisionEnvAgent");
    let worker = executor.start_agent(&component.id, id.clone()).await?;
    let before = executor
        .invoke_and_await_agent(&component, &id, "get_revision_from_env_var", data_value!())
        .await?;
    let target = executor
        .update_component_with_files(
            &component.id,
            "RevisionEnvAgent",
            v2.0,
            nested_initial_files()?,
        )
        .await?;

    executor
        .auto_update_worker(&worker, target.revision, false)
        .await?;
    let failed = executor
        .wait_for_update_counts(&worker, ONE_FAILED, SETTLE_TIMEOUT)
        .await?;
    let after = executor
        .invoke_and_await_agent(&component, &id, "get_revision_from_env_var", data_value!())
        .await?;
    let metadata = executor.get_worker_metadata(&worker).await?;
    drop(executor);

    // The failed update names the nested file, and the agent keeps its source revision.
    let details = failed_updates(&failed)
        .find_map(|update| update.details.clone())
        .unwrap_or_default();
    assert!(details.contains("a/b"), "{details}");
    assert_eq!(before, after);
    assert_eq!(metadata.component_revision, component.revision);
    assert_ne!(metadata.status, AgentStatus::Failed);
    Ok(())
}

#[derive(Debug)]
enum InitialFileFailure {
    Unavailable,
    Refused {
        source_before_target: Option<PathBuf>,
    },
    /// The storage has no content for any initial file.
    Missing,
}

/// A blob storage that cannot give the content of an initial file while it is down, as a blob
/// storage whose outage outlived the retry budget of its backend cannot: the failure, and the
/// initial-file reads it observed. Every other operation goes to the storage that it decorates.
#[derive(Debug, Default)]
struct InitialFileOutage {
    failure: std::sync::Mutex<Option<InitialFileFailure>>,
    refused: std::sync::atomic::AtomicUsize,
    reads: std::sync::Mutex<Vec<PathBuf>>,
}

impl InitialFileOutage {
    fn begin(&self) {
        *self.failure.lock().unwrap() = Some(InitialFileFailure::Unavailable);
    }

    fn refuse(&self, source_before_target: Option<PathBuf>) {
        *self.failure.lock().unwrap() = Some(InitialFileFailure::Refused {
            source_before_target,
        });
    }

    fn lose(&self) {
        *self.failure.lock().unwrap() = Some(InitialFileFailure::Missing);
    }

    fn end(&self) {
        *self.failure.lock().unwrap() = None;
    }

    /// The number of initial-file reads that failed or found no content.
    fn refused(&self) -> usize {
        self.refused.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Records a read of `path`. `Ok(true)` lets the read go to the wrapped storage, `Ok(false)`
    /// answers that the storage has no content at `path`, and `Err` fails the read.
    fn check(
        &self,
        namespace: &BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<bool> {
        if !matches!(namespace, BlobStorageNamespace::InitialAgentFiles { .. }) {
            return Ok(true);
        }
        let path = path.to_path_buf();
        self.reads.lock().unwrap().push(path.clone());
        let mut failure = self.failure.lock().unwrap();
        let error = match failure.as_mut() {
            None => return Ok(true),
            Some(InitialFileFailure::Missing) => {
                self.refused
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return Ok(false);
            }
            Some(InitialFileFailure::Unavailable) => {
                anyhow::anyhow!("injected 503: the blob storage is down")
            }
            Some(InitialFileFailure::Refused {
                source_before_target,
            }) => {
                if source_before_target.as_ref() == Some(&path) {
                    return Ok(true);
                }
                // Once the target is refused, the restarted source is refused too.
                *source_before_target = None;
                anyhow::anyhow!(BlobRefusedError {
                    refusal: BlobRefusal::AccessDenied
                })
            }
        };
        self.refused
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(error)
    }
}

#[async_trait::async_trait]
impl BlobStorageDecorator for InitialFileOutage {
    async fn get_raw_at(
        &self,
        inner: &WrappedBlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        if !self.check(&namespace, path)? {
            return Ok(None);
        }
        inner
            .get_raw_at(target_label, op_label, namespace, path)
            .await
    }

    async fn get_stream_at(
        &self,
        inner: &WrappedBlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
    ) -> anyhow::Result<Option<BoxStream<'static, anyhow::Result<Bytes>>>> {
        if !self.check(&namespace, path)? {
            return Ok(None);
        }
        inner
            .get_stream_at(target_label, op_label, namespace, path)
            .await
    }

    async fn get_raw_slice_at(
        &self,
        inner: &WrappedBlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        start: u64,
        end: u64,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        inner
            .get_raw_slice_at(target_label, op_label, namespace, path, start, end)
            .await
    }

    async fn put_stream_at(
        &self,
        inner: &WrappedBlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        path: &NormalizedBlobPath<'_>,
        stream: &dyn ErasedReplayableStream<Item = anyhow::Result<Vec<u8>>, Error = anyhow::Error>,
    ) -> anyhow::Result<()> {
        inner
            .put_stream_at(target_label, op_label, namespace, path, stream)
            .await
    }

    async fn delete_many_at(
        &self,
        inner: &WrappedBlobStorage,
        target_label: &'static str,
        op_label: &'static str,
        namespace: BlobStorageNamespace,
        paths: &[NormalizedBlobPath<'_>],
    ) -> anyhow::Result<()> {
        inner
            .delete_many_at(target_label, op_label, namespace, paths)
            .await
    }
}
