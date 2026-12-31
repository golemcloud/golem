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

//! A nested middleware child that traps on its own while the primary waits on a silent TCP
//! peer: the external caller learns of the trap, and the primary's waits stay open until the
//! peer answers.

use super::support::{
    ENTITY_INVOKE_FN, PROBE_TOOL, RustMiddleware, assert_no_error_entries, extracted_metadata,
    fast_retry, rust_provider_deployment, start_with_agent_sockets,
};
use super::*;
use golem_common::model::oplog::{OplogEntry, PublicOplogEntryWithIndex};
use golem_test_framework::oplog::{Count, OplogRules, OplogView};
use golem_worker_executor::services::HasOplogService;
use golem_worker_executor::services::oplog::TEST_READ;
use golem_worker_executor::worker::Worker;
use golem_worker_executor_test_utils::TestWorkerCtx;
use std::future::Future;
use std::pin::Pin;
use test_r::test;
use tokio::io::AsyncWriteExt;

/// The agent type of the trapped leaf observer fixture.
const OBSERVER_AGENT_TYPE: &str = "TrappedLeafObserver";
/// The WASM file name of the trapped leaf observer fixture.
const OBSERVER_WASM: &str = "golem_it_trapped_leaf_observer_release";
/// The name under which the test stores the Rust middleware.
const MIDDLEWARE_STORED_NAME: &str = "golem-it:tool-streaming-rust-middleware-early-return-failure";
/// The middleware that returns early and whose nested child traps.
const EARLY_RETURN_MIDDLEWARE: &str = "streaming-early-return";
/// The crash checkpoint at which the nested child waits.
const CHILD_CHECKPOINT: &str = "middleware-early-child";
/// How often the test reads the oplog while it waits for the held schedule.
const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// The held schedule: the middleware body's entity `Start` at `parent` has its `End`, the nested
/// child's `Start` at `child` and the primary's two TCP receives at `primary_waits` are open.
struct HeldSchedule {
    parent: OplogIndex,
    child: OplogIndex,
    primary_waits: Vec<OplogIndex>,
}

#[test]
#[tracing::instrument]
#[timeout("3m")]
async fn nested_leaf_trap_notifies_external_caller_while_primary_waits_on_silent_tcp(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let environment_state = Arc::new(TestEnvironmentStateService::default());
    let executor = start_with_agent_sockets(
        deps,
        &context,
        TestExecutorOverrides::configured(|config| config.retry = fast_retry(1))
            .with_environment_state(&environment_state),
    )
    .await?;
    let silent_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let silent_port = silent_listener.local_addr()?.port();
    let mut checkpoints = CrashCheckpointServer::start().await?;
    let provider_component = executor
        .component_dep(&context.default_environment_id, provider)
        .store()
        .await?;
    let caller_component = executor
        .component(&context.default_environment_id, OBSERVER_WASM)
        .store()
        .await?;
    let middleware = RustMiddleware::store(
        &executor,
        &context.default_environment_id,
        deps,
        MIDDLEWARE_STORED_NAME,
    )
    .await?;
    let provider_metadata = extracted_metadata(deps, &provider.wasm_name).await?;
    let mut deployment = rust_provider_deployment(
        context.account_id,
        &provider_component,
        provider_metadata.tools,
    )
    .bound_to(OBSERVER_AGENT_TYPE)
    .build();
    middleware.install_for(
        &mut deployment,
        OBSERVER_AGENT_TYPE,
        PROBE_TOOL,
        &[EARLY_RETURN_MIDDLEWARE],
    );
    environment_state.set_tool_deployment(
        context.default_environment_id,
        caller_component.id,
        caller_component.revision,
        Some(deployment),
    );
    let agent_id = agent_key!(OBSERVER_AGENT_TYPE, "silent-primary");
    let worker_id = executor
        .start_agent_with(
            &caller_component.id,
            agent_id.clone(),
            checkpoints
                .agent_env("")
                .into_iter()
                .chain([(
                    "PRIMARY_SILENT_TCP_PORT".to_string(),
                    silent_port.to_string(),
                )])
                .collect::<HashMap<_, _>>(),
            Vec::new(),
        )
        .await?;
    let worker = executor.active_agent(&worker_id).await.unwrap().primary();
    worker.await_ready_to_process_commands().await?;

    let invocation = executor.invoke_and_await_agent(
        &caller_component,
        &agent_id,
        "nested_trap_while_primary_receives",
        data_value!(),
    );
    tokio::pin!(invocation);
    let mut silent_peer = tokio::select! {
        result = invocation.as_mut() => anyhow::bail!("invocation ended before the primary connected: {result:?}"),
        accepted = within(SETTLE_TIMEOUT, "the primary's connection to the silent TCP peer", silent_listener.accept()) => accepted??.0,
    };
    let child_gate = tokio::select! {
        result = invocation.as_mut() => anyhow::bail!("invocation ended before the nested child gate: {result:?}"),
        arrival = checkpoints.reach(CHILD_CHECKPOINT) => arrival?,
    };
    let schedule = reach_held_schedule(&executor, &worker_id, &worker, &mut invocation).await?;
    child_gate
        .release()
        .expect("release independently trapping child");
    let oplog =
        settle_isolated_child(&executor, &worker_id, &worker, &mut invocation, &schedule).await?;

    // The child trapped on its own: it has a trapped terminal, the parent keeps its End, the
    // primary's waits stay open, and the primary invocation has not finished.
    let operations = worker.owner_execution().tool_operation_metadata();
    assert_eq!(operations.owner_failure, None);
    assert!(operations.operations.is_empty());
    let terminal = oplog
        .call(schedule.child)
        .ends
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::End(end) => end.response.as_ref(),
            _ => None,
        })
        .expect("isolated child has a durable terminal response");
    let terminal = PublicToolOperationTerminal::from_value(terminal.value())?;
    assert_eq!(
        terminal.body_execution,
        SerializableEntityBodyExecution::Trapped
    );
    assert!(terminal.result.is_err());
    assert!(has_end(&oplog, schedule.parent));
    for start in &schedule.primary_waits {
        assert_incomplete(&oplog, *start);
    }
    let parent = schedule.parent;
    OplogRules::of(&oplog)
        .count_indexed(
            "AgentInvocationFinished after the parent Start",
            Count::exactly(0),
            move |entry| {
                entry.oplog_index > parent
                    && matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_))
            },
        )
        .check();
    assert_no_error_entries(&oplog, "the oplog after the child settled");

    // The silent peer answers, and the primary invocation finishes.
    silent_peer.write_all(&[1]).await?;
    silent_peer.shutdown().await?;
    invocation.await?;
    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    for start in schedule.primary_waits {
        assert!(has_end(&oplog, start));
    }
    let child = schedule.child;
    OplogRules::of(&oplog)
        .count_indexed(
            "AgentInvocationFinished after the child Start",
            Count::at_least(1),
            move |entry| {
                entry.oplog_index > child
                    && matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_))
            },
        )
        .check();
    assert_no_error_entries(&oplog, "the oplog after the primary finished");
    drop(silent_peer);
    Ok(())
}

/// Waits until the middleware body has its `End` while its nested child and the primary's two
/// TCP receives are open and committed, and two tool operations are active without an owner
/// failure. Fails when the invocation ends first.
async fn reach_held_schedule<F, T>(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    worker: &Worker<TestWorkerCtx>,
    invocation: &mut Pin<&mut F>,
) -> anyhow::Result<HeldSchedule>
where
    F: Future<Output = T>,
    T: std::fmt::Debug,
{
    within(
        SETTLE_TIMEOUT,
        "the primary silent receive / parent End / child Start schedule",
        async {
            loop {
                // Flush accepted Starts so the held schedule can be inspected in storage.
                executor.commit_oplog(&worker_id.agent_id).await?;
                let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
                let parent = oplog
                    .entity_starts(PublicAgentEntityKind::ToolMiddleware, EARLY_RETURN_MIDDLEWARE)
                    .into_iter()
                    .find(|entry| {
                        matches!(&entry.attribution, PublicOplogEntryAttribution::Entity(entity)
                            if entity.ancestors.is_empty())
                    })
                    .map(|entry| entry.oplog_index);
                let primary_waits = oplog
                    .iter()
                    .filter(|entry| {
                        matches!(&entry.attribution, PublicOplogEntryAttribution::Agent(_))
                            && matches!(&entry.entry, PublicOplogEntry::Start(p)
                                if p.function_name == "sockets::types::tcp-socket::receive"
                                    || p.function_name == "sockets::types::tcp-socket::receive-chunk")
                    })
                    .map(|entry| entry.oplog_index)
                    .collect::<Vec<_>>();
                if let Some(parent) = parent {
                    let child = oplog
                        .starts_of(ENTITY_INVOKE_FN)
                        .into_iter()
                        .find(|entry| {
                            matches!(&entry.entry, PublicOplogEntry::Start(p)
                                if p.parent_start_index == Some(parent))
                        })
                        .map(|entry| entry.oplog_index);
                    if let Some(child) = child
                        && has_end(&oplog, parent)
                        && primary_waits.len() == 2
                    {
                        for start in primary_waits.iter().copied().chain([child]) {
                            assert_incomplete(&oplog, start);
                        }
                        let operations = worker.owner_execution().tool_operation_metadata();
                        assert_eq!(operations.operations.len(), 2);
                        assert_eq!(operations.owner_failure, None);
                        let tip = worker
                            .oplog_service()
                            .get_last_index(worker_id, AgentMode::Durable)
                            .await
                            .unwrap();
                        let committed = worker
                            .oplog_service()
                            .read_exact(
                                TEST_READ,
                                worker_id,
                                AgentMode::Durable,
                                OplogIndex::INITIAL,
                                tip.as_u64(),
                            )
                            .await
                            .unwrap();
                        for start in [parent, child]
                            .into_iter()
                            .chain(primary_waits.iter().copied())
                        {
                            assert!(matches!(committed.get(&start), Some(OplogEntry::Start { .. })));
                        }
                        eprintln!(
                            "SILENT_PRIMARY_READY parent={parent:?} child={child:?} primary_waits={primary_waits:?} committed_tip={tip:?} operations={operations:#?}"
                        );
                        break Ok::<_, anyhow::Error>(HeldSchedule {
                            parent,
                            child,
                            primary_waits,
                        });
                    }
                }
                tokio::select! {
                    result = invocation.as_mut() => anyhow::bail!("invocation ended before accepted primary wait and nested child: {result:?}"),
                    () = tokio::time::sleep(POLL_INTERVAL) => {},
                }
            }
        },
    )
    .await?
}

/// Waits until the released child has its `End` and no tool operation is active, and returns
/// the oplog. Fails when the invocation ends first; on a timeout, fails with the child's state.
async fn settle_isolated_child<F, T>(
    executor: &TestWorkerExecutor,
    worker_id: &OwnedAgentId,
    worker: &Worker<TestWorkerCtx>,
    invocation: &mut Pin<&mut F>,
    schedule: &HeldSchedule,
) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>>
where
    F: Future<Output = T>,
    T: std::fmt::Debug,
{
    let child = schedule.child;
    let settled = within(SETTLE_TIMEOUT, "the isolated child settlement", async {
        loop {
            executor.commit_oplog(&worker_id.agent_id).await?;
            let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
            if has_end(&oplog, child)
                && worker
                    .owner_execution()
                    .tool_operation_metadata()
                    .operations
                    .is_empty()
            {
                break Ok::<_, anyhow::Error>(oplog);
            }
            tokio::select! {
                result = invocation.as_mut() => anyhow::bail!("primary ended before isolated child settlement: {result:?}"),
                () = tokio::time::sleep(POLL_INTERVAL) => {},
            }
        }
    })
    .await;
    match settled {
        Ok(oplog) => oplog,
        Err(_) => {
            let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
            anyhow::bail!(
                "isolated child settlement stalled: child_end={} operations={:?} oplog={oplog:#?}",
                has_end(&oplog, child),
                worker.owner_execution().tool_operation_metadata()
            );
        }
    }
}

fn has_end(oplog: &[PublicOplogEntryWithIndex], start: OplogIndex) -> bool {
    !oplog.call(start).ends.is_empty()
}

fn assert_incomplete(oplog: &[PublicOplogEntryWithIndex], start: OplogIndex) {
    let call = oplog.call(start);
    assert!(
        call.ends.is_empty(),
        "unfinished Start {start:?} must not have End"
    );
    assert!(
        call.cancellations.is_empty(),
        "unfinished Start {start:?} must not have Cancelled"
    );
}
