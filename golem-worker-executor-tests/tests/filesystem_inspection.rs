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

use crate::Tracing;
use crate::execution_observations::WorkerObservations;
use anyhow::Context as _;
use bytes::Bytes;
use golem_api_grpc::proto::golem::worker::AgentTarget;
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    GetFileContentsRequest, create_worker_response, get_file_contents_response,
};
use golem_common::model::account::AccountId;
use golem_common::model::agent::{AgentFileSystemNodeKind, ParsedAgentKey};
use golem_common::model::component::{
    AgentFilePermissions, CanonicalFilePath, ComponentDto, ComponentId,
};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::filesystem::{
    FileByteSelection, FileReadError, FileReadExtent, FileReadHead, FileReadMode,
};
use golem_common::model::oplog::{PublicAgentInvocation, PublicOplogEntry};
use golem_common::model::{AgentStatus, InterruptKind, OplogIndex, OwnedAgentId, Timestamp};
use golem_common::{agent_key, data_value};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::FileReadResponse;
use golem_test_framework::dsl::{
    AgentResult, CALL_TIMEOUT, GATE_TIMEOUT, SETTLE_TIMEOUT, TestDsl,
    count_agent_invocation_pair_since, poll_until, spin_until, within,
};
use golem_test_framework::model::IFSEntry;
use golem_test_framework::oplog::OplogView;
use golem_worker_executor::services::active_agents::ConcurrentAgentPermit;
use golem_worker_executor::worker::Worker;
use golem_worker_executor::workerctx::default::Context;
use golem_worker_executor_test_utils::{
    ExecutorTest, LastUniqueId, PrecompiledComponent, TestContext, TestWorkerExecutor,
    WorkerExecutorTestDependencies, agent_oplog_length, callers, copy_create_entry_to, id_target,
    key_target, start, start_with_concurrent_agent_limit,
};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use tokio::task::JoinHandle;
use tokio_stream::StreamExt;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("initial_file_system")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

fn case(id: &str) -> Value {
    let corpus: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../golem-service-base/tests/fixtures/http-handlers/corpus.json"
    )))
    .unwrap();
    corpus["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["id"] == id)
        .unwrap_or_else(|| panic!("missing corpus case {id}"))
        .clone()
}

fn bytes(hex: &str) -> Vec<u8> {
    assert_eq!(hex.len() % 2, 0);
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect()
}

async fn body(mut response: FileReadResponse) -> anyhow::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.body.next().await {
        let chunk = chunk?;
        assert!(!chunk.is_empty());
        assert!(chunk.len() <= 64 * 1024);
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// Creates the agent without starting it, so that the next read drives its initialization.
async fn prepare(
    executor: &TestWorkerExecutor,
    component_id: &ComponentId,
    key: &ParsedAgentKey,
) -> anyhow::Result<()> {
    let response = executor
        .client
        .clone()
        .prepare_worker(executor.create_keyed_worker_request(component_id, key)?)
        .await?
        .into_inner();
    match response.result {
        Some(create_worker_response::Result::Success(_)) => Ok(()),
        other => anyhow::bail!("prepare_worker failed: {other:?}"),
    }
}

/// A request for the full contents of `path` in `mode`, read anonymously with the executor's auth
/// context.
fn file_contents_request(
    executor: &TestWorkerExecutor,
    target: AgentTarget,
    component_id: Option<ComponentId>,
    component_owner_account_id: AccountId,
    environment_id: EnvironmentId,
    path: &str,
    mode: FileReadMode,
) -> GetFileContentsRequest {
    GetFileContentsRequest {
        target: Some(target),
        component_id: component_id.map(Into::into),
        component_owner_account_id: Some(component_owner_account_id.into()),
        environment_id: Some(environment_id.into()),
        file_path: path.into(),
        auth_ctx: Some(executor.auth_ctx().into()),
        caller: Some(callers::anonymous().into()),
        selection: Some(FileByteSelection::Full.into()),
        mode: golem_api_grpc::proto::golem::worker::FileReadMode::from(mode) as i32,
    }
}

/// The full contents of `path`, read in `Live` mode as a file route reads them. A live corpus
/// case reads this way, because a management read can take the filesystem snapshot instead.
async fn read_live(
    executor: &TestWorkerExecutor,
    agent: &OwnedAgentId,
    path: &str,
) -> anyhow::Result<Bytes> {
    let (_, contents) = executor
        .read_file_in_mode(agent, path, FileReadMode::Live)
        .await?;
    Ok(contents)
}

/// The first frame of an exact file read in `mode`, and whether more frames follow it.
pub(crate) async fn first_read_frame(
    executor: &TestWorkerExecutor,
    agent: &OwnedAgentId,
    path: &str,
    mode: FileReadMode,
) -> anyhow::Result<(Option<get_file_contents_response::Result>, bool)> {
    let mut stream = executor
        .client
        .clone()
        .get_file_contents(file_contents_request(
            executor,
            id_target(agent),
            None,
            executor.context.account_id,
            agent.environment_id,
            path,
            mode,
        ))
        .await?
        .into_inner();
    let first = stream.message().await?.and_then(|frame| frame.result);
    let more = stream.message().await?.is_some();
    Ok((first, more))
}

pub(crate) async fn assert_read_agent_not_found(
    executor: &TestWorkerExecutor,
    agent: &OwnedAgentId,
    path: &str,
    mode: FileReadMode,
) -> anyhow::Result<()> {
    let (frame, more) = first_read_frame(executor, agent, path, mode).await?;
    let Some(get_file_contents_response::Result::Failure(error)) = frame else {
        anyhow::bail!("expected AgentNotFound, got {frame:?}");
    };
    let error = WorkerExecutorError::try_from(error).map_err(|error| anyhow::anyhow!(error))?;
    assert_eq!(error, WorkerExecutorError::worker_not_found(agent.agent_id));
    assert!(!more, "an AgentNotFound failure must end the stream");
    Ok(())
}

pub(crate) async fn read_head(
    executor: &TestWorkerExecutor,
    agent: &OwnedAgentId,
    path: &str,
    mode: FileReadMode,
) -> anyhow::Result<FileReadHead> {
    match first_read_frame(executor, agent, path, mode).await? {
        (Some(get_file_contents_response::Result::Header(header)), more) => {
            let head = FileReadHead::try_from(header)
                .map_err(|error| anyhow::anyhow!("Invalid file metadata: {error}"))?;
            if head == FileReadHead::Absent {
                assert!(!more, "an absent file has no body");
            }
            Ok(head)
        }
        (other, _) => anyhow::bail!("expected a file head, got {other:?}"),
    }
}

#[test]
#[timeout("2m")]
async fn a_key_bound_file_read_rejects_another_keys_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, fixture).await?;
    let owner = agent_key!(
        "Inspection",
        "file-owner",
        "/a.txt",
        b"private".to_vec(),
        false
    );
    let owner_id = executor.start_agent(&component.id, owner).await?;
    assert_eq!(
        executor
            .get_file_contents(&owner_id, "/a.txt")
            .await?
            .as_ref(),
        b"private"
    );
    let requested = agent_key!(
        "Inspection",
        "file-requested",
        "/a.txt",
        Vec::<u8>::new(),
        false
    );
    let collided = executor.keyed_agent_id(context.default_environment_id, &requested)?;
    executor.shutdown_and_wait_for_invocation_loops().await?;
    drop(executor);
    copy_create_entry_to(deps, &context, &owner_id, &collided).await?;

    let executor = start(deps, &context).await?;
    let mut stream = executor
        .client
        .clone()
        .get_file_contents(file_contents_request(
            &executor,
            key_target(&requested)?,
            Some(component.id),
            component.account_id,
            context.default_environment_id,
            "/a.txt",
            FileReadMode::NewestSnapshot,
        ))
        .await?
        .into_inner();
    let first = stream
        .message()
        .await?
        .expect("a collision returns one error frame");
    let Some(get_file_contents_response::Result::Failure(error)) = first.result else {
        panic!("a colliding file read must not return a header or body: {first:?}");
    };
    assert!(matches!(
        WorkerExecutorError::try_from(error).map_err(anyhow::Error::msg)?,
        WorkerExecutorError::AgentKeyCollision { .. }
    ));
    assert!(stream.message().await?.is_none());
    assert_eq!(agent_oplog_length(deps, &context, &collided).await?, 1);
    executor.shutdown_and_wait_for_invocation_loops().await?;
    Ok(())
}

#[test]
#[timeout("2m")]
async fn live_file_inspection_initializes_once_and_restores_without_exports(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, fixture).await?;
    for id in [
        "file-live-initializer-created",
        "lifecycle-live-concurrent-first-access",
    ] {
        check_first_read_initializes_and_restores_without_exports(
            &executor, &context, &component, id,
        )
        .await?;
    }
    Ok(())
}

/// The initializer file bytes of the corpus case `id`.
fn initializer_contents(id: &str) -> Vec<u8> {
    let vector = case(id);
    if id == "file-live-initializer-created" {
        bytes(
            vector["input"]["initializer_files"]["/a.txt"]
                .as_str()
                .unwrap(),
        )
    } else {
        let event = vector["input"]["events"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|event| {
                event
                    .as_str()
                    .unwrap()
                    .strip_prefix("initializer-creates-file:")
            })
            .unwrap();
        bytes(event)
    }
}

/// For the corpus case `id`: a read of a missing agent creates nothing; two reads of a prepared
/// agent initialize it once and invoke no export; after a restore and an unload, a read sees the
/// restored file and starts no invocation.
async fn check_first_read_initializes_and_restores_without_exports(
    executor: &TestWorkerExecutor,
    context: &TestContext,
    component: &ComponentDto,
    id: &str,
) -> anyhow::Result<()> {
    let contents = initializer_contents(id);
    let parsed = agent_key!("Inspection", id, "/a.txt", contents, false);
    let agent = executor.keyed_agent_id(context.default_environment_id, &parsed)?;
    assert!(
        executor.get_worker_metadata_opt(&agent).await?.is_none(),
        "{id}"
    );
    // A missing agent is an error, not an absent file, and a read never creates it.
    assert_read_agent_not_found(executor, &agent, "/a.txt", FileReadMode::Live).await?;
    assert!(
        executor.get_worker_metadata_opt(&agent).await?.is_none(),
        "{id}"
    );
    prepare(executor, &component.id, &parsed).await?;
    let (first, second) = tokio::join!(
        read_live(executor, &agent, "/a.txt"),
        read_live(executor, &agent, "/a.txt")
    );
    let expected: &[u8] = if id == "file-live-initializer-created" {
        b"abc"
    } else {
        b"a"
    };
    assert_eq!(first?.as_ref(), expected, "{id}");
    assert_eq!(second?.as_ref(), expected, "{id}");
    let oplog = executor.get_oplog(&agent, OplogIndex::INITIAL).await?;
    let starts = oplog.invocation_starts();
    for entry in &starts {
        assert!(
            matches!(
                &entry.entry,
                PublicOplogEntry::AgentInvocationStarted(parameters)
                    if matches!(
                        parameters.invocation,
                        PublicAgentInvocation::AgentInitialization(_)
                    )
            ),
            "{id}: inspection invoked an export"
        );
    }
    assert_eq!(starts.len(), 1, "{id}");

    let restore = case("file-live-restore");
    let restored = bytes(
        restore["input"]["restored_files"]["/a.txt"]
            .as_str()
            .unwrap(),
    );
    executor
        .invoke_and_await_agent(
            component,
            &parsed,
            "replace",
            data_value!("/a.txt", restored, 0u64),
        )
        .await?;
    let before = executor.oplog_max_index(&agent).await?;
    let worker = executor.active_agent(&agent).await.unwrap().primary();
    spin_until(GATE_TIMEOUT, "the agent to stop when idle", || async {
        Ok(if worker.stop_if_idle().await {
            Ok(())
        } else {
            Err("the agent is not idle".to_string())
        })
    })
    .await?;
    assert!(
        !executor.worker_is_loaded(&agent).await,
        "file-live-restore"
    );
    assert_eq!(
        read_live(executor, &agent, "/a.txt").await?.as_ref(),
        b"bcd",
        "file-live-restore"
    );
    let oplog = executor.get_oplog(&agent, OplogIndex::INITIAL).await?;
    assert_eq!(
        count_agent_invocation_pair_since(&oplog, before),
        (0, 0),
        "file-live-restore"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
async fn live_file_inspection_initializer_failure_is_not_a_miss(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let id = "file-live-initializer-failure";
    let vector = case(id);
    assert_eq!(vector["input"]["initializer_error"], "trap");
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, fixture).await?;
    let parsed = agent_key!("Inspection", id, "/a.txt", Vec::<u8>::new(), true);
    let agent = executor.keyed_agent_id(context.default_environment_id, &parsed)?;
    prepare(&executor, &component.id, &parsed).await?;
    let error = within(
        SETTLE_TIMEOUT,
        "the first read to drive the failing initialization",
        read_live(&executor, &agent, "/a.txt"),
    )
    .await?
    .unwrap_err();
    assert!(
        error.to_string().contains("FILE_READ_ERROR_LIFECYCLE"),
        "{id}: {error}"
    );
    assert_eq!(
        executor.get_worker_metadata(&agent).await?.status,
        AgentStatus::Failed,
        "{id}"
    );
    let before_rejected_read = executor.oplog_max_index(&agent).await?;
    let error = read_live(&executor, &agent, "/a.txt").await.unwrap_err();
    assert!(
        error.to_string().contains("PreviousInvocationFailed")
            && error.to_string().contains("inspection initializer failed"),
        "{id}: {error}"
    );
    let oplog = executor.get_oplog(&agent, OplogIndex::INITIAL).await?;
    assert_eq!(
        count_agent_invocation_pair_since(&oplog, before_rejected_read),
        (0, 0),
        "{id}: failed status admitted another filesystem operation"
    );
    let starts = oplog.invocation_starts();
    assert!(!starts.is_empty(), "{id}");
    for entry in starts {
        assert!(
            matches!(
                &entry.entry,
                PublicOplogEntry::AgentInvocationStarted(parameters)
                    if matches!(
                        parameters.invocation,
                        PublicAgentInvocation::AgentInitialization(_)
                    )
            ),
            "{id}"
        );
    }
    Ok(())
}

/// A byte selection of the corpus case `id`, the extent the read reports for it and the bytes
/// it returns.
struct SelectionCase {
    id: &'static str,
    selection: FileByteSelection,
    extent: FileReadExtent,
    expected: &'static [u8],
}

#[test]
#[timeout("2m")]
async fn live_file_inspection_corpus_byte_selections(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use FileByteSelection::*;
    use FileReadExtent::{Selected, Unsatisfiable};
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, fixture).await?;
    // These are generic byte-selection expectations, not an HTTP Range parser or header test.
    let cases = [
        SelectionCase {
            id: "file-range-bounded",
            selection: Bounded {
                start: 2,
                end_inclusive: 5,
            },
            extent: Selected {
                offset: 2,
                length: 4,
            },
            expected: b"2345",
        },
        SelectionCase {
            id: "file-range-open-ended",
            selection: OpenEnded { start: 7 },
            extent: Selected {
                offset: 7,
                length: 3,
            },
            expected: b"789",
        },
        SelectionCase {
            id: "file-range-suffix",
            selection: Suffix { length: 4 },
            extent: Selected {
                offset: 6,
                length: 4,
            },
            expected: b"6789",
        },
        SelectionCase {
            id: "file-range-clipped",
            selection: Bounded {
                start: 1,
                end_inclusive: 99,
            },
            extent: Selected {
                offset: 1,
                length: 2,
            },
            expected: b"bc",
        },
        SelectionCase {
            id: "file-range-at-length",
            selection: OpenEnded { start: 3 },
            extent: Unsatisfiable,
            expected: b"",
        },
        SelectionCase {
            id: "file-range-empty-file",
            selection: Bounded {
                start: 0,
                end_inclusive: 0,
            },
            extent: Unsatisfiable,
            expected: b"",
        },
        SelectionCase {
            id: "file-range-zero-suffix",
            selection: Suffix { length: 0 },
            extent: Unsatisfiable,
            expected: b"",
        },
        SelectionCase {
            id: "file-head-ignores-range",
            selection: MetadataOnly,
            extent: Selected {
                offset: 0,
                length: 0,
            },
            expected: b"",
        },
        SelectionCase {
            id: "file-live-no-validators",
            selection: Full,
            extent: Selected {
                offset: 0,
                length: 4,
            },
            expected: b"a\0b\xff",
        },
    ];
    for SelectionCase {
        id,
        selection,
        extent,
        expected,
    } in cases
    {
        let vector = case(id);
        let contents = bytes(vector["input"]["body_hex"].as_str().unwrap());
        let total_size = contents.len() as u64;
        let parsed = agent_key!("Inspection", id, "/a.txt", contents, false);
        let agent = executor.start_agent(&component.id, parsed).await?;
        let owned = agent.clone();
        let worker = executor.active_agent(&owned).await.unwrap().primary();
        let response = worker
            .read_file(
                CanonicalFilePath::from_abs_str("/a.txt").unwrap(),
                selection,
            )
            .await?;
        let FileReadHead::File(metadata) = &response.head else {
            panic!("{id}: {:?}", response.head)
        };
        assert_eq!(metadata.total_size, total_size, "{id}");
        assert_eq!(metadata.selection, extent, "{id}");
        assert_eq!(body(response).await?, expected, "{id}");
    }
    Ok(())
}

/// How long the test watches an update that a backpressured file read holds back.
const UPDATE_HELD_WINDOW: Duration = Duration::from_millis(200);

#[test]
#[timeout("2m")]
async fn live_file_read_does_not_hold_back_a_write(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let id = "lifecycle-live-read-beside-write";
    let vector = case(id);
    let events = vector["input"]["events"].as_array().unwrap();
    let initial = bytes(
        events[0]
            .as_str()
            .unwrap()
            .strip_prefix("initialize-file:")
            .unwrap(),
    );
    let replacement = bytes(
        events
            .iter()
            .find_map(|event| event.as_str().unwrap().strip_prefix("enqueue-write:"))
            .unwrap(),
    );
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, fixture).await?;
    let parsed = agent_key!("Inspection", id, "/a.txt", initial, false);
    let agent = executor.start_agent(&component.id, parsed.clone()).await?;
    let owned = agent.clone();
    let worker = executor.active_agent(&owned).await.unwrap().primary();
    let target = CanonicalFilePath::from_abs_str("/a.txt").unwrap();
    let mut response = worker
        .read_file(target.clone(), FileByteSelection::Full)
        .await?;
    let FileReadHead::File(metadata) = &response.head else {
        panic!("{id}: {:?}", response.head)
    };
    assert_eq!(metadata.total_size, 4, "{id}");
    // The write does not wait for the response to reach its EOF.
    assert_eq!(
        response.body.next().await.unwrap()?.as_ref(),
        b"abcd",
        "{id}"
    );
    let mut write = Box::pin(executor.invoke_and_await_agent(
        &component,
        &parsed,
        "replace",
        data_value!("/a.txt", replacement, 0u64),
    ));
    within(GATE_TIMEOUT, "the write beside the open read", &mut write).await??;
    let queued_read = worker.read_file(target.clone(), FileByteSelection::Full);
    assert!(response.body.next().await.is_none(), "{id}");
    let queued_response = within(GATE_TIMEOUT, "the read after the write", queued_read).await??;
    assert_eq!(
        body(queued_response).await?,
        bytes(vector["expect"]["response_bodies_hex"][1].as_str().unwrap()),
        "{id}"
    );
    let next = worker.read_file(target, FileByteSelection::Full).await?;
    let FileReadHead::File(metadata) = &next.head else {
        panic!("{id}")
    };
    assert_eq!(metadata.total_size, 2, "{id}");
    assert_eq!(body(next).await?, b"xy", "{id}");
    Ok(())
}

#[test]
#[timeout("2m")]
async fn live_file_inspection_drop_releases_update_without_changing_selected_root(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let id = "lifecycle-live-drop-releases-update";
    let vector = case(id);
    assert_eq!(vector["input"]["events"][3], "consumer-drop");
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let file = |source: &str, target: &str| IFSEntry {
        source_path: PathBuf::from(format!("initial-file-system/files/{source}.txt")),
        target_path: CanonicalFilePath::from_abs_str(target).unwrap(),
        permissions: AgentFilePermissions::ReadOnly,
    };
    let directory = tempfile::tempdir()?;
    let large_file = directory.path().join("large.txt");
    std::fs::write(&large_file, vec![42; 3 * 65536])?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .with_files(
            "P3FileSystem",
            &[IFSEntry {
                source_path: large_file,
                target_path: CanonicalFilePath::from_abs_str("/selected/a.txt").unwrap(),
                permissions: AgentFilePermissions::ReadOnly,
            }],
        )
        .store()
        .await?;
    let parsed = agent_key!("P3FileSystem", id);
    let agent = executor.start_agent(&component.id, parsed).await?;
    let owned = agent.clone();
    let worker = executor.active_agent(&owned).await.unwrap().primary();
    let target = CanonicalFilePath::from_abs_str("/selected/a.txt").unwrap();
    let response = worker
        .read_file(target.clone(), FileByteSelection::Full)
        .await?;
    let updated = executor
        .update_component_with_files(
            &component.id,
            "P3FileSystem",
            &fixture.wasm_name,
            vec![file("foo", "/selected/a.txt")],
        )
        .await?;
    let update = {
        let executor = executor.clone();
        let agent = agent.clone();
        tokio::spawn(async move {
            executor
                .auto_update_worker(&agent, updated.revision, false)
                .await
        })
    };
    within(GATE_TIMEOUT, "the update request", update).await???;
    assert!(
        executor
            .wait_for_component_revision(&agent, updated.revision, UPDATE_HELD_WINDOW)
            .await
            .is_err(),
        "{id}: update passed a backpressured file producer"
    );
    drop(response);
    assert_eq!(
        executor
            .wait_for_component_revision(&agent, updated.revision, GATE_TIMEOUT)
            .await?
            .component_revision,
        updated.revision,
        "{id}"
    );
    let next = worker
        .read_file(target.clone(), FileByteSelection::Full)
        .await?;
    assert_eq!(body(next).await?, b"foo\n", "{id}");
    assert_eq!(
        executor
            .get_worker_metadata(&agent)
            .await?
            .component_revision,
        updated.revision,
        "{id}"
    );

    // A later revision moving the provisioned file must not change an already selected root.
    let moved = executor
        .update_component_with_files(
            &component.id,
            "P3FileSystem",
            &fixture.wasm_name,
            vec![file("baz", "/other/a.txt")],
        )
        .await?;
    executor
        .auto_update_worker(&agent, moved.revision, false)
        .await?;
    let missing = worker.read_file(target, FileByteSelection::Full).await?;
    assert_eq!(missing.head, FileReadHead::Absent);
    assert!(body(missing).await?.is_empty());
    assert_eq!(
        executor
            .get_worker_metadata(&agent)
            .await?
            .component_revision,
        moved.revision
    );
    Ok(())
}

#[test]
#[timeout("2m")]
async fn live_file_reads_run_beside_writes_and_wait_across_suspend(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let test = start_active_and_queued_writes(deps, last_unique_id, fixture).await?;
    assert_read_runs_beside_the_writes(&test).await?;
    let (held_permit, read) = suspend_behind_a_held_permit(&test).await?;
    suspend_while_the_startup_waits_for_the_permit(&test, held_permit, &read).await?;
    assert_retained_read_and_writes_complete(test, read).await
}

/// How long a read beside the active write may take.
const READ_BESIDE_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// An agent on an executor that runs one agent at a time, with one write running and one queued
/// behind it.
struct SuspendFixture {
    id: &'static str,
    vector: Value,
    context: TestContext,
    executor: TestWorkerExecutor,
    agent: OwnedAgentId,
    worker: Arc<Worker<Context>>,
    target: CanonicalFilePath,
    before: OplogIndex,
    write: JoinHandle<anyhow::Result<AgentResult>>,
    final_write: JoinHandle<anyhow::Result<AgentResult>>,
}

/// Starts the agent, then a slow write that is running and a final write that is queued.
async fn start_active_and_queued_writes(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    fixture: &PrecompiledComponent,
) -> anyhow::Result<SuspendFixture> {
    let id = "lifecycle-reads-run-beside-invocations";
    let vector = case(id);
    let context = TestContext::new(last_unique_id);
    let executor = start_with_concurrent_agent_limit(deps, &context, 1).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let parsed = agent_key!("Inspection", id, "/a.txt", b"before".to_vec(), false);
    let agent = executor.start_agent(&component.id, parsed.clone()).await?;
    assert_eq!(
        executor.get_file_contents(&agent, "/a.txt").await?.as_ref(),
        b"before"
    );
    let worker = executor
        .production_active_agent(&agent)
        .await
        .unwrap()
        .primary();
    let before = executor.oplog_max_index(&agent).await?;
    let write = executor.spawn_invoke_and_await(
        &component,
        &parsed,
        "replace",
        data_value!("/a.txt", b"after".to_vec(), 5000u64),
    );
    // Wait for active execution, not just a queued invocation.
    spin_until(
        GATE_TIMEOUT,
        "file inspection active first write invocation",
        || async {
            let oplog = executor.get_oplog(&agent, before.next()).await.unwrap();
            Ok(
                if oplog.iter().any(|entry| {
                    matches!(&entry.entry,
                    PublicOplogEntry::AgentInvocationStarted(parameters)
                    if matches!(parameters.invocation, PublicAgentInvocation::AgentMethodInvocation(_)))
                }) {
                    Ok(())
                } else {
                    Err("no method invocation started".to_string())
                },
            )
        },
    )
    .await?;

    let final_write = executor.spawn_invoke_and_await(
        &component,
        &parsed,
        "replace",
        data_value!("/a.txt", b"final".to_vec(), 0u64),
    );
    spin_until(
        GATE_TIMEOUT,
        "file inspection queued final write",
        || async {
            Ok(
                if worker
                    .get_last_known_status()
                    .await
                    .pending_invocations
                    .is_empty()
                {
                    Err("no pending invocation".to_string())
                } else {
                    Ok(())
                },
            )
        },
    )
    .await?;

    Ok(SuspendFixture {
        id,
        vector,
        context,
        executor,
        agent,
        worker,
        target: CanonicalFilePath::from_abs_str("/a.txt").unwrap(),
        before,
        write,
        final_write,
    })
}

/// The read runs beside the active write and the queued one, and sees the current state.
async fn assert_read_runs_beside_the_writes(test: &SuspendFixture) -> anyhow::Result<()> {
    let beside = within(
        READ_BESIDE_WRITE_TIMEOUT,
        "file inspection read beside the active write",
        test.worker
            .read_file(test.target.clone(), FileByteSelection::Full),
    )
    .await??;
    assert_eq!(body(beside).await?, b"before");
    assert!(!test.write.is_finished() && !test.final_write.is_finished());
    Ok(())
}

/// Suspends the agent while another agent waits for the only permit, resumes it, and starts a
/// read that waits for the agent's next residency. Returns the permit that the other agent holds
/// and the read.
async fn suspend_behind_a_held_permit(
    test: &SuspendFixture,
) -> anyhow::Result<(
    ConcurrentAgentPermit,
    JoinHandle<Result<FileReadResponse, FileReadError>>,
)> {
    let SuspendFixture {
        context,
        executor,
        agent,
        worker,
        target,
        ..
    } = test;
    let permit_agent = executor.keyed_agent_id(
        context.default_environment_id,
        &agent_key!("Inspection", "inspection-permit-holder"),
    )?;
    let permit_waiter = executor.acquire_account_concurrent_agent_permit(permit_agent.agent_id);
    tokio::pin!(permit_waiter);
    // Poll the waiter into the scheduler before Suspend releases this worker's permit. This makes
    // the holder precede reconstruction in the permit scheduler without a timing sleep.
    tokio::select! {
        biased;
        _ = &mut permit_waiter => panic!("permit waiter acquired while the worker was running"),
        _ = tokio::task::yield_now() => {}
    }
    worker
        .set_interrupting(InterruptKind::Suspend(Timestamp::now_utc()))
        .await?;
    spin_until(
        GATE_TIMEOUT,
        "file inspection physical unload after first Suspend",
        || async {
            Ok(if executor.worker_is_loaded(agent).await {
                Err("the agent is loaded".to_string())
            } else {
                Ok(())
            })
        },
    )
    .await?;
    let held_permit = within(
        GATE_TIMEOUT,
        "file inspection queued permit holder acquires after first Suspend",
        &mut permit_waiter,
    )
    .await?;
    // Resume is normally driven by a scheduled wakeup; inspection cannot bypass that policy.
    executor
        .resume(agent, false)
        .await
        .context("file inspection first resume")?;
    // Without a resident agent the read waits for its next residency.
    let read = tokio::spawn({
        let worker = worker.clone();
        let target = target.clone();
        async move { worker.read_file(target, FileByteSelection::Full).await }
    });
    tokio::task::yield_now().await;
    assert!(
        !read.is_finished(),
        "read bypassed the concurrent-agent permit"
    );
    spin_until(
        GATE_TIMEOUT,
        "file inspection reconstruction waits for the held permit without a resident instance",
        || async {
            let pending = executor.worker_has_pending_startup(agent).await;
            let loaded = executor.worker_is_loaded(agent).await;
            Ok(if !pending || loaded {
                Err(format!("pending startup: {pending}, loaded: {loaded}"))
            } else {
                Ok(())
            })
        },
    )
    .await?;
    Ok((held_permit, read))
}

/// Suspends the agent while its startup waits for the held permit, releases the permit, and
/// resumes the agent again; the read stays pending through all of it.
async fn suspend_while_the_startup_waits_for_the_permit(
    test: &SuspendFixture,
    held_permit: ConcurrentAgentPermit,
    read: &JoinHandle<Result<FileReadResponse, FileReadError>>,
) -> anyhow::Result<()> {
    let SuspendFixture {
        executor,
        agent,
        worker,
        ..
    } = test;
    worker
        .set_interrupting(InterruptKind::Suspend(Timestamp::now_utc()))
        .await?;
    assert!(
        executor.worker_has_pending_startup(agent).await,
        "Suspend waits for normal permit wakeup before startup can process it"
    );
    tokio::task::yield_now().await;
    assert!(
        !read.is_finished(),
        "permit-wait Suspend discarded the read"
    );
    drop(held_permit);
    let what = "file inspection pending startup and resident unload after second Suspend";
    within(GATE_TIMEOUT, what, async {
        spin_until(GATE_TIMEOUT, what, || async {
            let pending = executor.worker_has_pending_startup(agent).await;
            let loaded = executor.worker_is_loaded(agent).await;
            Ok(if pending || loaded {
                Err(format!("pending startup: {pending}, loaded: {loaded}"))
            } else {
                Ok(())
            })
        })
        .await?;
        anyhow::Ok(worker.join_accepted_stops_for_test().await?)
    })
    .await??;
    let released_permit = within(
        GATE_TIMEOUT,
        "file inspection account permit released after second Suspend",
        executor.acquire_account_concurrent_agent_permit(agent.agent_id),
    )
    .await?;
    drop(released_permit);
    tokio::task::yield_now().await;
    assert!(
        !read.is_finished(),
        "permit-wait Suspend discarded the read"
    );
    executor
        .resume(agent, false)
        .await
        .context("file inspection second resume")?;
    Ok(())
}

/// The retained read completes once the agent is resident again, both writes complete, and the
/// oplog shows the real Suspend and the two invocations.
async fn assert_retained_read_and_writes_complete(
    test: SuspendFixture,
    read: JoinHandle<Result<FileReadResponse, FileReadError>>,
) -> anyhow::Result<()> {
    let SuspendFixture {
        id,
        vector,
        executor,
        agent,
        before,
        write,
        final_write,
        ..
    } = test;
    let response = within(
        CALL_TIMEOUT,
        "file inspection retained read after second resume",
        read,
    )
    .await???;
    // The read runs once the agent is resident again, beside the write that the Suspend
    // interrupted, so it sees the file before or after that write.
    let retained = body(response)
        .await
        .context("file inspection retained read body")?;
    assert!(
        retained == b"before" || retained == b"after",
        "{}",
        String::from_utf8_lossy(&retained)
    );
    write.await.context("file inspection first write join")??;
    final_write
        .await
        .context("file inspection final write join")??;
    assert_eq!(
        executor.get_file_contents(&agent, "/a.txt").await?.as_ref(),
        b"final"
    );
    let oplog = executor.get_oplog(&agent, before.next()).await?;
    assert!(
        oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Suspend(_))),
        "test must exercise real Suspend before inspection"
    );
    assert_eq!(count_agent_invocation_pair_since(&oplog, before), (2, 2));
    assert_eq!(
        vector["expect"]["scheduled_order"],
        serde_json::json!(["b", "a", "c"]),
        "{id}"
    );
    Ok(())
}

/// How long a read or a listing beside an invocation may take.
const BESIDE_INVOCATION_TIMEOUT: Duration = Duration::from_secs(5);
/// How often the test reads the file until it shows the partial write.
const PARTIAL_WRITE_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Reads and listings run beside the invocations of the agent: they return while an invocation
/// holds a write open and show its partial write, a read whose consumer stalls delays neither the
/// running invocation nor a new one, and two reads overlap.
#[test]
#[timeout("2m")]
async fn external_reads_run_beside_an_invocation_that_holds_a_write_open(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let id = "lifecycle-read-beside-invocation";
    let vector = case(id);
    assert_eq!(vector["expect"]["pending_before_release"], false, "{id}");
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, fixture).await?;
    let parsed = agent_key!("Inspection", id, "/a.txt", b"before".to_vec(), false);
    let agent = executor.start_agent(&component.id, parsed.clone()).await?;
    // Larger than the bounded body, so a read whose consumer stalls keeps its producer waiting.
    let large = vec![7u8; 4 * 65536];
    executor
        .invoke_and_await_agent(
            &component,
            &parsed,
            "replace",
            data_value!("/large.bin", large.clone(), 0u64),
        )
        .await?;
    let worker = executor.active_agent(&agent).await.unwrap().primary();

    let write = executor.spawn_invoke_and_await(
        &component,
        &parsed,
        "write_in_parts",
        data_value!("/a.txt", b"first".to_vec(), b"second".to_vec(), 8_000u64),
    );
    within(
        GATE_TIMEOUT,
        "the partial write",
        poll_until(
            GATE_TIMEOUT,
            PARTIAL_WRITE_POLL_INTERVAL,
            "the partial write",
            || async {
                let contents = executor.get_file_contents(&agent, "/a.txt").await?;
                Ok(if contents.as_ref() == b"first" {
                    Ok(())
                } else {
                    Err(format!("{contents:?}"))
                })
            },
        ),
    )
    .await??;
    let listing = within(
        BESIDE_INVOCATION_TIMEOUT,
        "the listing beside the write",
        executor.get_file_system_node(&agent, "/"),
    )
    .await??;
    let partial = listing
        .iter()
        .find(|node| node.name == "a.txt")
        .expect("the listing shows the file being written");
    assert_eq!(partial.kind, AgentFileSystemNodeKind::File);
    assert_eq!(partial.size, Some(5));
    assert!(
        !write.is_finished(),
        "the partial write must be observed while the invocation holds the file open"
    );

    // A read whose consumer takes one chunk and then stalls.
    let target = CanonicalFilePath::from_abs_str("/large.bin").unwrap();
    let mut stalled = worker
        .read_file(target.clone(), FileByteSelection::Full)
        .await?;
    assert_eq!(stalled.body.next().await.unwrap()?.len(), 64 * 1024);
    let overlapping = within(
        BESIDE_INVOCATION_TIMEOUT,
        "the read beside the stalled read",
        worker.read_file(target.clone(), FileByteSelection::Full),
    )
    .await??;
    assert_eq!(body(overlapping).await?, large);

    within(CALL_TIMEOUT, "the write in parts", write).await???;
    within(
        GATE_TIMEOUT,
        "the next write beside the stalled read",
        executor.invoke_and_await_agent(
            &component,
            &parsed,
            "replace",
            data_value!("/b.txt", b"next".to_vec(), 0u64),
        ),
    )
    .await??;
    assert_eq!(
        executor.get_file_contents(&agent, "/a.txt").await?.as_ref(),
        b"firstsecond"
    );
    let mut rest = 64 * 1024;
    while let Some(chunk) = stalled.body.next().await {
        rest += chunk?.len();
    }
    assert_eq!(rest, large.len());
    Ok(())
}

#[test]
#[timeout("2m")]
async fn exact_file_read_grpc_rejects_unsafe_paths_before_activation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, fixture).await?;
    let parsed = agent_key!(
        "Inspection",
        "exact-path",
        "/%2e%2e",
        b"literal-percent-path".to_vec(),
        false
    );
    let agent = executor.keyed_agent_id(context.default_environment_id, &parsed)?;
    for path in ["", "relative", "/sub/../%2e%2e", "//%2e%2e", "/%2e%2e/"] {
        let mut stream = executor
            .client
            .clone()
            .get_file_contents(file_contents_request(
                &executor,
                id_target(&agent),
                None,
                component.account_id,
                context.default_environment_id,
                path,
                FileReadMode::NewestSnapshot,
            ))
            .await?
            .into_inner();
        let first = stream.message().await?.unwrap();
        let Some(get_file_contents_response::Result::ReadFailure(error)) = first.result else {
            panic!("{path:?}: expected a typed path error, got {first:?}");
        };
        assert_eq!(
            FileReadError::try_from(error)?,
            FileReadError::InvalidTarget
        );
        assert!(stream.message().await?.is_none());
        assert!(executor.get_worker_metadata_opt(&agent).await?.is_none());
    }
    prepare(&executor, &component.id, &parsed).await?;
    assert_eq!(
        executor
            .get_file_contents(&agent, "/%2e%2e")
            .await?
            .as_ref(),
        b"literal-percent-path"
    );
    Ok(())
}

pub(crate) async fn file_system_node_is_not_found(
    executor: &TestWorkerExecutor,
    agent: &OwnedAgentId,
    path: &str,
) -> anyhow::Result<bool> {
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        GetFileSystemNodeRequest, get_file_system_node_response,
    };
    let response = executor
        .client
        .clone()
        .get_file_system_node(GetFileSystemNodeRequest {
            agent_id: Some(agent.agent_id.into()),
            path: path.into(),
            environment_id: Some(agent.environment_id.into()),
            component_owner_account_id: Some(executor.context.account_id.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            caller: Some(callers::anonymous().into()),
            mode: golem_api_grpc::proto::golem::worker::FileReadMode::NewestSnapshot as i32,
        })
        .await?
        .into_inner();
    match response.result {
        Some(get_file_system_node_response::Result::NotFound(_)) => Ok(true),
        Some(get_file_system_node_response::Result::Failure(error)) => {
            anyhow::bail!("file system node lookup failed: {error:?}")
        }
        _ => Ok(false),
    }
}

#[test]
#[timeout("2m")]
async fn file_reads_and_listings_of_a_missing_or_deleted_agent_are_not_found_and_create_nothing(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("initial_file_system")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let id = "file-live-agent-absent";
    let vector = case(id);
    assert_eq!(vector["input"]["agent_state"], "absent", "{id}");
    assert_eq!(vector["expect"]["lookup"], "absent", "{id}");
    assert_eq!(vector["expect"]["initializations"], 0, "{id}");
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, fixture).await?;
    let missing = executor.keyed_agent_id(
        context.default_environment_id,
        &agent_key!("Inspection", "missing", "/a.txt", b"abc".to_vec(), false),
    )?;
    let deleted = executor
        .start_agent(
            &component.id,
            agent_key!("Inspection", "deleted", "/a.txt", b"abc".to_vec(), false),
        )
        .await?;
    assert_eq!(
        read_live(&executor, &deleted, "/a.txt").await?.as_ref(),
        b"abc"
    );
    assert!(!file_system_node_is_not_found(&executor, &deleted, "/").await?);
    assert_eq!(
        read_head(&executor, &deleted, "/missing.txt", FileReadMode::Live).await?,
        FileReadHead::Absent,
        "a missing file on an existing agent is absent"
    );
    executor.delete_worker(&deleted).await?;

    for (name, agent) in [("missing", &missing), ("deleted", &deleted)] {
        assert!(
            executor.get_worker_metadata_opt(agent).await?.is_none(),
            "{name}"
        );
        assert_read_agent_not_found(&executor, agent, "/a.txt", FileReadMode::Live).await?;
        assert!(
            file_system_node_is_not_found(&executor, agent, "/").await?,
            "{name}"
        );
        assert!(
            executor.get_worker_metadata_opt(agent).await?.is_none(),
            "{name}: a read path created the agent"
        );
    }
    Ok(())
}
