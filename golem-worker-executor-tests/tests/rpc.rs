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
use async_trait::async_trait;
use axum::Router;
use axum::routing::post;
use golem_api_grpc::invocation_session_protocol::InvocationSessionState;
use golem_api_grpc::proto::golem::worker::{
    InputStreamItem, InvocationAccepted, InvocationFailureKind, InvocationRequest,
    InvocationResponse, InvocationStart, ResumeAttach, ResumeOperation, StreamConsumerCancelled,
    StreamCursor, StreamDirection, StreamEnd, StreamInvocationIdentity, StreamTerminalAuthor,
    input_stream_item, invocation_request, invocation_response, invocation_session_completion,
    invocation_session_result, stream_terminal,
};
use golem_common::model::account::AccountId;
use golem_common::model::agent::ParsedAgentKey;
use golem_common::model::caller::Caller;
use golem_common::model::card::{AgentResourcePattern, AgentVerb};
use golem_common::model::component::ComponentDto;
use golem_common::model::durable_stream::{
    AttachmentId, AttemptId, ResumeAttemptDescriptor, SessionStreamRole,
    StreamAttachmentFinalizationReason, StreamEndpointSide, StreamError, StreamItemsRecord,
    StreamResumeOperation, StreamSessionKey, StreamSessionRecord, StreamTerminal,
    StreamTerminalOrigin, StreamTerminalRecord,
};
use golem_common::model::oplog::payload::HostRequestGolemRpcInvoke;
use golem_common::model::oplog::{
    OplogEntry, OplogIndex, PublicAgentInvocation, PublicOplogEntry, PublicOplogEntryWithIndex,
};
use golem_common::model::{
    AgentFingerprint, AgentId, AgentStatus, IdempotencyKey, InvocationRequestKey, OwnedAgentId,
    PromiseId,
};
use golem_common::schema::schema_value::ResultValuePayload;
use golem_common::schema::{FromSchema, IntoSchema, SchemaValue, TypedSchemaValue};
use golem_common::{agent_key, data_value};
use golem_schema::proto::golem::schema::{RecordValue, SchemaValueStreamReference, schema_value};
use golem_service_base::model::auth::AuthCtx;
use golem_test_framework::dsl::{AgentResult, TestDsl};
use golem_worker_executor::services::HasOplog;
use golem_worker_executor::services::direct_invocation_auth::{
    DirectInvocationAuthService, EnvironmentOwnerAccountId,
};
use golem_worker_executor::services::rpc::RpcError;
use golem_worker_executor::worker::EvictionClass;
use golem_worker_executor_test_utils::callers;
use golem_worker_executor_test_utils::{
    LastUniqueId, PrecompiledComponent, RecordingRpc, RpcCheckpoint, TestContext,
    TestExecutorOverrides, TestWorkerExecutor, WorkerExecutorTestDependencies, start,
    start_with_concurrent_agent_limit_and_overrides, start_with_overrides,
};
use pretty_assertions::assert_eq;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use test_r::{inherit_test_dep, test, timeout};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tracing::Instrument;

mod create_crash_window;
mod gc_timed_cleanup;
mod guest_invocation_handles;
mod held_response_restart;
mod hint_before_rpc_start;
mod input_gc;
mod interrupted_open_input_session;
mod invocation_result;
mod kept_handle_deleting_child;
mod replay_barrier_probe;
mod task_updates;
mod transient_remote_failures;
mod websocket_crash_probe;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("agent_rpc_rust")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_sdk_rust")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_sdk_moonbit")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("tool_streaming_scala")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_rpc")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("agent_counters")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("host_api_tests")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("tool_streaming_effect_caller")]
    PrecompiledComponent
);
inherit_test_dep!(
    #[tagged_as("large_dynamic_memory")]
    PrecompiledComponent
);
inherit_test_dep!(Tracing);

#[test]
#[timeout("2 minutes")]
async fn oversized_invocation_opening_frame_preserves_the_transport_error(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.grpc.max_message_size = 1024;
            })),
            ..Default::default()
        },
    )
    .await?;
    let client = executor
        .client
        .clone()
        .max_encoding_message_size(16 * 1024)
        .max_decoding_message_size(16 * 1024);
    for compressed in [false, true] {
        let mut client = if compressed {
            client
                .clone()
                .send_compressed(tonic::codec::CompressionEncoding::Gzip)
        } else {
            client.clone()
        };
        let request = InvocationRequest {
            request: Some(invocation_request::Request::Start(InvocationStart {
                method_name: Some("x".repeat(2048)),
                idempotency_key: Some(IdempotencyKey::fresh().into()),
                ..Default::default()
            })),
        };
        let status = match client
            .invoke_agent_session(tokio_stream::iter([request]))
            .await
        {
            Err(status) => status,
            Ok(response) => response.into_inner().message().await.unwrap_err(),
        };
        assert_eq!(
            status.code(),
            if compressed {
                tonic::Code::ResourceExhausted
            } else {
                tonic::Code::OutOfRange
            }
        );
        assert!(
            golem_common::retriable_error::is_grpc_message_size_limit(&status),
            "expected the original gRPC size-limit error, got {status}"
        );
        assert!(status.message().contains("1024"));
    }

    // A decodable but invalid opening frame is rejected without waiting for request EOF.
    let (request_tx, request_rx) = tokio::sync::mpsc::channel(1);
    request_tx.send(InvocationRequest::default()).await?;
    let mut responses = client
        .clone()
        .invoke_agent_session(tokio_stream::wrappers::ReceiverStream::new(request_rx))
        .await?
        .into_inner();
    assert!(matches!(
        responses.message().await?.unwrap().response,
        Some(invocation_response::Response::Rejected(_))
    ));
    drop(request_tx);
    Ok(())
}

#[test]
#[timeout("2 minutes")]
async fn unobserved_async_rpc_suspends_with_timer_and_resumes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.suspend.rpc_suspend_after = Duration::from_secs(1);
                config.suspend.rpc_resume_after = Duration::from_secs(3);
                config.suspend.wait_suspend_check_interval = Duration::from_millis(100);
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let target_id = agent_key!("RpcBlockingCounter", "unobserved-target");
    executor
        .start_agent(&component.id, target_id.clone())
        .await?;
    let promise = executor
        .invoke_and_await_agent(&component, &target_id, "create_promise", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    let caller_id = agent_key!("CancelTester", "unobserved-caller");
    let caller = executor
        .start_agent(&component.id, caller_id.clone())
        .await?;
    let loads = executor.instance_load_count(&caller.agent_id);
    let invocation = executor.invoke_and_await_agent(
        &component,
        &caller_id,
        "await_counter_after_timer",
        data_value!("unobserved-target", promise.clone()),
    );
    tokio::pin!(invocation);
    tokio::select! {
        result = &mut invocation => panic!("caller finished before suspension: {result:?}"),
        unloaded = tokio::time::timeout(Duration::from_secs(15), async {
            executor.wait_for_status(&caller, AgentStatus::Suspended, Duration::from_secs(10)).await?;
            while executor.worker_is_loaded(&OwnedAgentId::new(context.default_environment_id, &caller.agent_id)).await {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok::<(), anyhow::Error>(())
        }) => { unloaded??; }
    }
    executor
        .complete_promise(&executor.context.default_environment_id, &promise, vec![])
        .await?;
    let value = tokio::time::timeout(Duration::from_secs(45), invocation)
        .await??
        .into_typed::<u64>()?;
    assert_eq!(value, 7);
    assert!(executor.instance_load_count(&caller.agent_id) > loads);
    let count = executor
        .invoke_and_await_agent(&component, &target_id, "get_value", data_value!())
        .await?
        .into_typed::<u64>()?;
    assert_eq!(count, 7);
    let name = executor
        .invoke_and_await_agent(&component, &caller_id, "name", data_value!())
        .await?
        .into_typed::<String>()?;
    assert_eq!(name, "unobserved-caller");
    Ok(())
}

#[test]
#[timeout("2 minutes")]
async fn raw_rpc_resumes_after_suspension(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    raw_rpc_suspension_case(last_unique_id, deps, component, true, false).await
}

#[test]
#[timeout("2 minutes")]
async fn raw_rpc_completed_history_replays(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    raw_rpc_suspension_case(last_unique_id, deps, component, false, true).await
}

#[test]
#[timeout("2m")]
async fn raw_rpc_local_denial_replays_without_dispatch(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let overrides = TestExecutorOverrides {
        wrap_rpc: Some(Arc::new({
            let attempts = attempts.clone();
            move |rpc| Arc::new(RecordingRpc::new(rpc, "spin", attempts.clone()))
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .without_default_host_permissions("RpcAuthTester")
        .store()
        .await?;
    let caller_id = agent_key!("RpcAuthTester", "sync-denied-caller");
    let caller = executor
        .start_agent(&component.id, caller_id.clone())
        .await?;
    let first = executor
        .invoke_and_await_agent(&component, &caller_id, "try_ephemeral_call", data_value!())
        .await?;
    assert!(
        matches!(first.value(), Some(SchemaValue::Variant(value)) if value.case == 1),
        "{first:?}"
    );
    let prefix = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    let start = prefix.iter().find(|entry| matches!(&entry.entry, PublicOplogEntry::Start(s) if s.function_name == "golem::rpc::wasm-rpc::invoke_and_await")).expect("invocation denial, not activation denial").oplog_index;
    assert!(prefix.iter().any(
        |entry| matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == start)
    ));
    assert!(attempts.lock().unwrap().is_empty());
    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    // A new invocation reconstructs the old denial instead of returning a cached result.
    let second = tokio::time::timeout(
        Duration::from_secs(30),
        executor.invoke_and_await_agent(
            &component,
            &caller_id,
            "try_ephemeral_call",
            data_value!(),
        ),
    )
    .await??;
    assert_eq!(second.value(), first.value());
    assert!(attempts.lock().unwrap().is_empty());
    Ok(())
}

/// An awaited call of a method that the target type does not have is rejected from the recorded
/// target type before it starts: it dispatches nothing, records no RPC `Start` and opens no
/// invocation span, and a reconstruction of the caller gives the same rejection.
#[test]
#[timeout("2m")]
async fn invalid_awaited_rpc_is_rejected_before_it_starts(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let overrides = TestExecutorOverrides {
        wrap_rpc: Some(Arc::new({
            let attempts = attempts.clone();
            move |rpc| {
                Arc::new(RecordingRpc::new(
                    rpc,
                    "method-that-does-not-exist",
                    attempts.clone(),
                ))
            }
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let caller_id = agent_key!("RpcAuthTester", "invalid-awaited-dropped");
    let caller = executor
        .start_agent(&component.id, caller_id.clone())
        .await?;
    let first = executor
        .invoke_and_await_agent(
            &component,
            &caller_id,
            "invalid_awaited_call_dropped_after_poll",
            data_value!(),
        )
        .await?;
    // `Some(RpcCallOutcome::RemoteInternalError)`: the first poll completes the rejected call.
    assert!(
        matches!(first.value(), Some(SchemaValue::Option { inner: Some(outcome) })
            if matches!(outcome.as_ref(), SchemaValue::Variant(value) if value.case == 4)),
        "{first:?}"
    );
    assert!(attempts.lock().unwrap().is_empty());

    let oplog = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    assert_invalid_call_recorded_no_rpc_start(&oplog);

    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let second = executor
        .invoke_and_await_agent(
            &component,
            &caller_id,
            "invalid_awaited_call_dropped_after_poll",
            data_value!(),
        )
        .await?;
    assert_eq!(second.value(), first.value());
    assert!(attempts.lock().unwrap().is_empty());
    let recovered = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    assert_invalid_call_recorded_no_rpc_start(&recovered);
    Ok(())
}

fn assert_invalid_call_recorded_no_rpc_start(oplog: &[PublicOplogEntryWithIndex]) {
    assert!(
        !oplog.iter().any(
            |entry| matches!(&entry.entry, PublicOplogEntry::Start(start)
            if start.function_name == "golem::rpc::wasm-rpc::invoke_and_await")
        ),
        "a rejected call must not record an RPC Start: {oplog:#?}"
    );
    for entry in oplog {
        let PublicOplogEntry::Start(start) = &entry.entry else {
            continue;
        };
        if start.function_name != "golem::rpc::wasm-rpc::upsert" {
            continue;
        }
        let span_id = &start
            .span_started
            .as_ref()
            .expect("connection creation must embed its span")
            .span_id;
        assert_eq!(
            oplog
                .iter()
                .filter(|closing| matches!(&closing.entry,
                    PublicOplogEntry::SpanClosed(closed) if &closed.span_finished.span_id == span_id))
                .count(),
            1,
            "the dropped connection must close its span once"
        );
    }
}

#[test]
#[timeout("2m")]
async fn raw_rpc_local_denial_recovers_from_committed_start(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    rpc_local_denial_prefix_case(last_unique_id, deps, fixture, "try_ephemeral_call").await
}

async fn rpc_local_denial_prefix_case(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    fixture: &PrecompiledComponent,
    method: &'static str,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let overrides = TestExecutorOverrides {
        wrap_rpc: Some(Arc::new({
            let attempts = attempts.clone();
            move |rpc| Arc::new(RecordingRpc::new(rpc, "spin", attempts.clone()))
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .without_default_host_permissions("RpcAuthTester")
        .store()
        .await?;
    let caller_id = agent_key!("RpcAuthTester", "sync-denied-start-caller");
    let caller = executor
        .start_agent(&component.id, caller_id.clone())
        .await?;
    let key = IdempotencyKey::fresh();
    let mut gate = executor
        .gate_next_rpc_commit(&caller.agent_id, RpcCheckpoint::Start)
        .await;
    let invocation = {
        let executor = executor.clone();
        let component = component.clone();
        let caller_id = caller_id.clone();
        let key = key.clone();
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &caller_id,
                    &key,
                    method,
                    data_value!(),
                )
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(30), gate.committed()).await?;

    let prefix = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    let start = prefix
        .iter()
        .find(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Start(start)
            if start.function_name == "golem::rpc::wasm-rpc::invoke_and_await")
        })
        .expect("invocation denial, not activation denial");
    let PublicOplogEntry::Start(start_entry) = &start.entry else {
        unreachable!()
    };
    let span_id = start_entry
        .span_started
        .as_ref()
        .map(|span| span.span_id.clone());
    assert!(
        span_id.is_some(),
        "the RPC Start must embed its invocation span"
    );
    assert!(!prefix.iter().any(
        |entry| matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == start.oplog_index)
    ));
    assert!(attempts.lock().unwrap().is_empty());
    let start_index = start.oplog_index;

    gate.abort_return();
    invocation.abort();
    let _ = invocation.await;
    drop(gate);
    drop(executor);

    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let denied = tokio::time::timeout(
        Duration::from_secs(30),
        executor.invoke_and_await_agent_with_key(
            &component,
            &caller_id,
            &key,
            method,
            data_value!(),
        ),
    )
    .await??;
    assert!(
        matches!(denied.value(), Some(SchemaValue::Variant(value)) if value.case == 1),
        "{denied:?}"
    );
    let recovered = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    let terminal = recovered
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::End(end) if end.start_index == start_index => Some(end),
            _ => None,
        })
        .expect("the recorded denial must be completed");
    assert_eq!(
        terminal
            .span_finished
            .as_ref()
            .map(|span| span.span_id.clone()),
        span_id
    );
    if let Some(span) = &terminal.span_finished {
        assert_eq!(
            span.outcome,
            golem_common::model::oplog::PublicSpanOutcome::Denied
        );
    }
    assert_eq!(
        recovered
            .iter()
            .filter(|entry| matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == start_index))
            .count(),
        1
    );
    assert!(attempts.lock().unwrap().is_empty());

    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let replayed = executor
        .invoke_and_await_agent(&component, &caller_id, method, data_value!())
        .await?;
    assert_eq!(replayed.value(), denied.value());
    assert!(
        attempts.lock().unwrap().is_empty(),
        "neither incomplete nor completed denial replay may dispatch RPC"
    );
    let replayed_oplog = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    assert_eq!(
        replayed_oplog
            .iter()
            .filter(|entry| matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == start_index))
            .count(),
        1,
        "completed denial replay must retain exactly one terminal for the recovered Start"
    );

    Ok(())
}

#[test]
#[timeout("3m")]
async fn raw_rpc_recovers_from_committed_crash_prefixes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for checkpoint in [RpcCheckpoint::Start, RpcCheckpoint::End] {
        let context = TestContext::new(last_unique_id);
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let overrides = TestExecutorOverrides {
            wrap_rpc: Some(Arc::new({
                let attempts = attempts.clone();
                move |rpc| Arc::new(RecordingRpc::new(rpc, "inc_by", attempts.clone()))
            })),
            ..Default::default()
        };
        let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
        let component = executor
            .component_dep(&context.default_environment_id, fixture)
            .store()
            .await?;
        let caller_id = agent_key!("CancelTester", "sync-prefix-caller");
        let caller = executor
            .start_agent(&component.id, caller_id.clone())
            .await?;
        let key = IdempotencyKey::fresh();
        let mut gate = executor
            .gate_next_rpc_commit(&caller.agent_id, checkpoint)
            .await;
        let invocation = {
            let executor = executor.clone();
            let component = component.clone();
            let caller_id = caller_id.clone();
            let key = key.clone();
            tokio::spawn(async move {
                executor
                    .invoke_and_await_agent_with_key(
                        &component,
                        &caller_id,
                        &key,
                        "grow_memory_before_rpc_activation",
                        data_value!("sync-prefix-target"),
                    )
                    .await
            })
        };
        tokio::time::timeout(Duration::from_secs(30), gate.committed()).await?;
        let prefix = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
        let starts: Vec<_> = prefix
            .iter()
            .filter_map(|entry| {
                matches!(&entry.entry, PublicOplogEntry::Start(start)
                if start.function_name == "golem::rpc::wasm-rpc::invoke_and_await")
                .then_some(entry.oplog_index)
            })
            .collect();
        assert_eq!(starts.len(), 1);
        let start = starts[0];
        let invocation_span = prefix
            .iter()
            .find_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(entry)
                    if entry.function_name == "golem::rpc::wasm-rpc::invoke_and_await" =>
                {
                    entry.span_started.as_ref().map(|span| span.span_id.clone())
                }
                _ => None,
            })
            .expect("the RPC Start must embed its invocation span");
        assert_eq!(
            prefix
                .iter()
                .filter(
                    |e| matches!(&e.entry, PublicOplogEntry::End(end) if end.start_index == start)
                )
                .count(),
            usize::from(checkpoint == RpcCheckpoint::End)
        );
        let attempts_before = attempts.lock().unwrap().clone();
        gate.abort_return();
        invocation.abort();
        let _ = invocation.await;
        drop(gate);
        drop(executor);

        let executor = start_with_overrides(deps, &context, overrides).await?;
        tokio::time::timeout(
            Duration::from_secs(30),
            executor.invoke_and_await_agent_with_key(
                &component,
                &caller_id,
                &key,
                "grow_memory_before_rpc_activation",
                data_value!("sync-prefix-target"),
            ),
        )
        .await??;
        let count = executor
            .invoke_and_await_agent(
                &component,
                &agent_key!("RpcCounter", "sync-prefix-target"),
                "get_value",
                data_value!(),
            )
            .await?
            .into_typed::<u64>()?;
        assert_eq!(count, 1, "checkpoint {checkpoint:?}");
        {
            let attempts = attempts.lock().unwrap();
            assert_eq!(
                attempts.len(),
                1,
                "completed RPC must not redispatch at {checkpoint:?}"
            );
            assert!(attempts[0].is_some());
            if checkpoint == RpcCheckpoint::End {
                assert_eq!(*attempts, attempts_before);
            }
        }
        let recovered = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
        assert_eq!(recovered.iter().filter(|e| matches!(&e.entry, PublicOplogEntry::Start(s) if s.function_name == "golem::rpc::wasm-rpc::invoke_and_await")).count(), 1);
        assert_eq!(
            recovered
                .iter()
                .filter(
                    |e| matches!(&e.entry, PublicOplogEntry::End(end) if end.start_index == start)
                )
                .count(),
            1
        );
        assert!(recovered.iter().any(|entry| matches!(&entry.entry,
            PublicOplogEntry::End(end)
                if end.start_index == start
                    && end.span_finished.as_ref().is_some_and(|span| span.span_id == invocation_span)
        )));
    }
    Ok(())
}

async fn raw_rpc_suspension_case(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    fixture: &PrecompiledComponent,
    suspend: bool,
    restart: bool,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let recorded_attempts = attempts.clone();
    let overrides = TestExecutorOverrides {
        configure: Some(Arc::new(|config| {
            config.suspend.rpc_suspend_after = Duration::from_secs(2);
            config.suspend.rpc_resume_after = Duration::from_secs(1);
        })),
        wrap_rpc: Some(Arc::new(move |rpc| {
            Arc::new(RecordingRpc::new(
                rpc,
                "inc_after_promise",
                recorded_attempts.clone(),
            ))
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let target_name = "raw-rpc-target";
    let target_id = agent_key!("RpcBlockingCounter", target_name);
    let target = executor
        .start_agent(&component.id, target_id.clone())
        .await?;
    let promise = executor
        .invoke_and_await_agent(&component, &target_id, "create_promise", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    if !suspend {
        executor
            .complete_promise(&executor.context.default_environment_id, &promise, vec![])
            .await?;
    }

    let caller_id = agent_key!("CancelTester", "raw-rpc-caller");
    let caller = executor
        .start_agent(&component.id, caller_id.clone())
        .await?;
    let mut invocation = {
        let executor = executor.clone();
        let component = component.clone();
        let caller_id = caller_id.clone();
        let promise = promise.clone();
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent(
                    &component,
                    &caller_id,
                    "await_counter",
                    data_value!(target_name, promise),
                )
                .await
        })
    };

    if suspend {
        executor
            .wait_for_status(&caller, AgentStatus::Suspended, Duration::from_secs(30))
            .await?;
        let prefix = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
        eprintln!("Pending caller:");
        print_rpc_memory_oplog(&prefix);
        let starts: Vec<_> = prefix
            .iter()
            .filter_map(|entry| {
                matches!(&entry.entry, PublicOplogEntry::Start(start)
                if start.function_name == "golem::rpc::wasm-rpc::invoke_and_await")
                .then_some(entry.oplog_index)
            })
            .collect();
        assert_eq!(starts.len(), 1);
        assert!(!prefix.iter().any(|entry| {
            matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == starts[0])
        }));
        executor
            .complete_promise(&executor.context.default_environment_id, &promise, vec![])
            .await?;
    }

    let result = tokio::time::timeout(Duration::from_secs(45), &mut invocation).await;
    let caller_oplog = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    let target_oplog = executor.get_oplog(&target, OplogIndex::INITIAL).await?;
    eprintln!("Caller after wait (suspend={suspend}):");
    print_rpc_memory_oplog(&caller_oplog);
    eprintln!("Target after wait:");
    print_rpc_memory_oplog(&target_oplog);
    eprintln!("RPC attempts: {:?}", attempts.lock().unwrap());
    if result.is_err() {
        invocation.abort();
        let _ = invocation.await;
    }

    let count = executor
        .invoke_and_await_agent(&component, &target_id, "get_value", data_value!())
        .await?
        .into_typed::<u64>()?;
    assert_eq!(
        count, 7,
        "target must execute exactly once even if caller hangs"
    );
    let target_calls = target_oplog
        .iter()
        .filter(|entry| {
            matches!(&entry.entry, PublicOplogEntry::AgentInvocationStarted(started)
            if matches!(&started.invocation, PublicAgentInvocation::AgentMethodInvocation(method)
                if method.method_name == "inc_after_promise"))
        })
        .count();
    assert_eq!(target_calls, 1);
    {
        let attempts = attempts.lock().unwrap();
        assert!(!attempts.is_empty());
        assert!(attempts[0].is_some());
        assert!(attempts.iter().all(|key| key == &attempts[0]));
    }
    let value = result
        .map_err(|_| anyhow::anyhow!("caller did not return (suspend={suspend})"))???
        .into_typed::<u64>()?;
    assert_eq!(value, 7);
    assert_eq!(
        caller_oplog
            .iter()
            .any(|entry| matches!(&entry.entry, PublicOplogEntry::Suspend(_))),
        suspend,
    );
    assert_converted_rpc_span_lifecycle(&caller_oplog, 1);

    if restart {
        let recorded_span_ids = converted_rpc_span_ids(&caller_oplog);
        let attempts_before = attempts.lock().unwrap().len();
        drop(executor);
        let executor = start_with_overrides(deps, &context, overrides).await?;
        // A fresh invocation forces reconstruction; looking up the original key can return
        // its stored result without running the caller's guest again.
        let result = tokio::time::timeout(
            Duration::from_secs(45),
            executor.invoke_and_await_agent(
                &component,
                &caller_id,
                "await_counter",
                data_value!(target_name, promise),
            ),
        )
        .await;
        let oplog = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
        eprintln!("Caller after fresh invocation on restarted executor:");
        print_rpc_memory_oplog(&oplog);
        eprintln!("RPC attempts after restart: {:?}", attempts.lock().unwrap());
        let value = result
            .map_err(|_| anyhow::anyhow!("completed caller history did not replay"))??
            .into_typed::<u64>()?;
        assert_eq!(value, 14);
        assert_eq!(attempts.lock().unwrap().len(), attempts_before + 1);
        let count = executor
            .invoke_and_await_agent(&component, &target_id, "get_value", data_value!())
            .await?
            .into_typed::<u64>()?;
        assert_eq!(
            count, 14,
            "replaying the completed call must not repeat its effect"
        );
        assert_converted_rpc_span_lifecycle(&oplog, 2);
        assert_eq!(
            converted_rpc_span_ids(&oplog)
                .into_iter()
                .take(recorded_span_ids.len())
                .collect::<Vec<_>>(),
            recorded_span_ids,
            "Store loss must reconstruct the recorded RPC span identities"
        );
    }
    Ok(())
}

fn converted_rpc_span_ids(
    oplog: &[PublicOplogEntryWithIndex],
) -> Vec<golem_common::model::invocation_context::SpanId> {
    oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start)
                if matches!(
                    start.function_name.as_str(),
                    "golem::rpc::wasm-rpc::upsert"
                        | "golem::rpc::wasm-rpc::invoke_and_await"
                        | "golem::rpc::wasm-rpc::trigger"
                ) =>
            {
                Some(
                    start
                        .span_started
                        .as_ref()
                        .expect("converted RPC Start must embed opening span metadata")
                        .span_id
                        .clone(),
                )
            }
            _ => None,
        })
        .collect()
}

/// Waits until the last finished invocation in `worker_id`'s oplog settled, and returns the
/// oplog. The result of an invocation is published at the export's return, before its
/// background work drained and before `AgentInvocationSettled`.
async fn oplog_after_last_invocation_settled(
    executor: &impl TestDsl,
    worker_id: &OwnedAgentId,
) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let oplog = executor.get_oplog(worker_id, OplogIndex::INITIAL).await?;
        let finished = oplog
            .iter()
            .rev()
            .find(|entry| matches!(&entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
            .map(|entry| entry.oplog_index);
        let settled = oplog.iter().any(|entry| {
            Some(entry.oplog_index) > finished
                && matches!(&entry.entry, PublicOplogEntry::AgentInvocationSettled(_))
        });
        if finished.is_some() && settled {
            return Ok(oplog);
        }
        if tokio::time::Instant::now() >= deadline {
            anyhow::bail!("the last invocation did not settle: {oplog:#?}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The `Cancelled` of `start_index` lies before the `AgentInvocationSettled` that follows it.
fn assert_cancelled_before_settled(oplog: &[PublicOplogEntryWithIndex], start_index: OplogIndex) {
    let cancelled = oplog
        .iter()
        .find(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Cancelled(cancelled)
                if cancelled.start_index == start_index)
        })
        .map(|entry| entry.oplog_index)
        .unwrap_or_else(|| panic!("the Start at {start_index} has no Cancelled: {oplog:#?}"));
    assert!(
        oplog.iter().any(|entry| entry.oplog_index > cancelled
            && matches!(&entry.entry, PublicOplogEntry::AgentInvocationSettled(_))),
        "the dropped call's Cancelled must precede the invocation's settlement: {oplog:#?}"
    );
}

fn assert_converted_rpc_span_lifecycle(
    oplog: &[PublicOplogEntryWithIndex],
    expected_rpc_count: usize,
) {
    let span_ids = converted_rpc_span_ids(oplog);
    assert_eq!(span_ids.len(), expected_rpc_count * 2, "{oplog:#?}");
    assert_eq!(
        span_ids
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len(),
        span_ids.len(),
        "each connection and invocation must retain a distinct span identity"
    );

    for span_id in &span_ids {
        let finishes = oplog
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::End(end) => end.span_finished.as_ref(),
                PublicOplogEntry::Cancelled(cancelled) => cancelled.span_finished.as_ref(),
                PublicOplogEntry::SpanClosed(closed) => Some(&closed.span_finished),
                _ => None,
            })
            .filter(|finished| &finished.span_id == span_id)
            .count();
        assert_eq!(
            finishes, 1,
            "span {span_id} must close exactly once: {oplog:#?}"
        );
    }

    for entry in oplog {
        let PublicOplogEntry::Start(start) = &entry.entry else {
            continue;
        };
        if start.function_name == "golem::rpc::wasm-rpc::upsert" {
            let terminal = oplog.iter().find_map(|candidate| match &candidate.entry {
                PublicOplogEntry::End(end) if end.start_index == entry.oplog_index => Some(end),
                _ => None,
            });
            assert!(
                terminal.is_some_and(|end| end.span_finished.is_none()),
                "connection creation must leave its lifetime span open for resource cleanup"
            );
        }
    }
}

#[test]
#[timeout("2 minutes")]
async fn memory_growth_before_rpc_activation_control(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    memory_growth_before_rpc_activation(last_unique_id, deps, component, false).await
}

#[test]
#[timeout("2 minutes")]
async fn memory_growth_before_rpc_activation_recovers_after_oom(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    memory_growth_before_rpc_activation(last_unique_id, deps, component, true).await
}

async fn memory_growth_before_rpc_activation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    fixture: &PrecompiledComponent,
    inject_oom: bool,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let caller = agent_key!("CancelTester", "memory-growth");
    let worker = executor.start_agent(&component.id, caller.clone()).await?;
    if inject_oom {
        executor.fail_memory_growth_after_rpc_creation(&worker.agent_id);
    }
    let key = IdempotencyKey::fresh();
    let result = executor
        .invoke_and_await_agent_with_key(
            &component,
            &caller,
            &key,
            "grow_memory_before_rpc_activation",
            data_value!("memory-growth-target"),
        )
        .await;
    let triggered = executor.rpc_memory_failure_triggered(&worker.agent_id);
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let boundary_matches = oplog.windows(3).any(|entries| {
        matches!(&entries[0].entry, PublicOplogEntry::Start(start)
            if start.function_name == "golem::rpc::wasm-rpc::upsert")
            && matches!(&entries[1].entry, PublicOplogEntry::End(end)
                if end.start_index == entries[0].oplog_index)
            && matches!(&entries[2].entry, PublicOplogEntry::Error(error)
                if error.error == "Out of memory")
    });
    eprintln!("Before restart: result={result:?}, injected={triggered}");
    print_rpc_memory_oplog(&oplog);
    drop(executor);

    let executor = start(deps, &context).await?;
    let restarted = executor
        .invoke_and_await_agent_with_key(
            &component,
            &caller,
            &key,
            "grow_memory_before_rpc_activation",
            data_value!("memory-growth-target"),
        )
        .await;
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    eprintln!("After restart: result={restarted:?}");
    print_rpc_memory_oplog(&oplog);
    assert_eq!(triggered, inject_oom);
    if inject_oom {
        assert!(
            boundary_matches,
            "OOM did not immediately follow RPC creation"
        );
    }
    result?;
    restarted?;
    let count = executor
        .invoke_and_await_agent(
            &component,
            &agent_key!("RpcCounter", "memory-growth-target"),
            "get_value",
            data_value!(),
        )
        .await?
        .into_typed::<u64>()?;
    assert_eq!(count, 1);
    Ok(())
}

#[derive(Clone, Copy)]
enum RpcMemoryTestBoundary {
    Completion,
    Delivery,
}

#[test]
#[timeout("2 minutes")]
async fn large_rpc_result_delivery_control(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    rpc_memory_boundary(
        last_unique_id,
        deps,
        component,
        "receive_large_rpc_result",
        RpcMemoryTestBoundary::Completion,
        false,
        Some(4 * 1024 * 1024),
    )
    .await
}

#[test]
#[timeout("2 minutes")]
async fn large_rpc_result_delivery_recovers_after_oom(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    rpc_memory_boundary(
        last_unique_id,
        deps,
        component,
        "receive_large_rpc_result",
        RpcMemoryTestBoundary::Completion,
        true,
        Some(4 * 1024 * 1024),
    )
    .await
}

#[test]
#[timeout("2 minutes")]
async fn rpc_span_finish_control(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    rpc_memory_boundary(
        last_unique_id,
        deps,
        component,
        "grow_memory_after_rpc_result",
        RpcMemoryTestBoundary::Delivery,
        false,
        None,
    )
    .await
}

#[test]
#[timeout("2 minutes")]
async fn rpc_span_finish_recovers_after_oom(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    rpc_memory_boundary(
        last_unique_id,
        deps,
        component,
        "grow_memory_after_rpc_result",
        RpcMemoryTestBoundary::Delivery,
        true,
        None,
    )
    .await
}

async fn rpc_memory_boundary(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    fixture: &PrecompiledComponent,
    method: &str,
    boundary: RpcMemoryTestBoundary,
    inject_oom: bool,
    expected: Option<u64>,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let caller = agent_key!("CancelTester", method);
    let target_name = format!("{method}-target");
    let worker = executor.start_agent(&component.id, caller.clone()).await?;
    if inject_oom {
        match boundary {
            RpcMemoryTestBoundary::Completion => {
                executor.fail_memory_growth_after_rpc_completion(&worker.agent_id)
            }
            RpcMemoryTestBoundary::Delivery => {
                executor.fail_memory_growth_after_rpc_delivery(&worker.agent_id)
            }
        }
    }
    let key = IdempotencyKey::fresh();
    let result = executor
        .invoke_and_await_agent_with_key(
            &component,
            &caller,
            &key,
            method,
            data_value!(target_name.clone()),
        )
        .await;
    let triggered = executor.rpc_memory_failure_triggered(&worker.agent_id);
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    eprintln!("Before restart: result={result:?}, injected={triggered}");
    print_rpc_memory_oplog(&oplog);
    if inject_oom {
        assert!(rpc_memory_boundary_matches(&oplog, boundary));
    }
    assert_eq!(triggered, inject_oom);
    check_rpc_memory_result(result?, expected)?;
    drop(executor);

    let executor = start(deps, &context).await?;
    let restarted = executor
        .invoke_and_await_agent_with_key(
            &component,
            &caller,
            &key,
            method,
            data_value!(target_name.clone()),
        )
        .await?;
    check_rpc_memory_result(restarted, expected)?;
    let count = executor
        .invoke_and_await_agent(
            &component,
            &agent_key!("RpcCounter", target_name),
            "get_value",
            data_value!(),
        )
        .await?
        .into_typed::<u64>()?;
    assert_eq!(count, 1);
    Ok(())
}

fn check_rpc_memory_result(result: AgentResult, expected: Option<u64>) -> anyhow::Result<()> {
    if let Some(expected) = expected {
        assert_eq!(result.into_typed::<u64>()?, expected);
    }
    Ok(())
}

fn rpc_memory_boundary_matches(
    oplog: &[PublicOplogEntryWithIndex],
    boundary: RpcMemoryTestBoundary,
) -> bool {
    let rpc_start = oplog.iter().find_map(|entry| match &entry.entry {
        PublicOplogEntry::Start(start)
            if start.function_name == "golem::rpc::wasm-rpc::invoke_and_await" =>
        {
            Some(entry.oplog_index)
        }
        _ => None,
    });
    match boundary {
        RpcMemoryTestBoundary::Completion => oplog.windows(2).any(|entries| {
            matches!(&entries[0].entry, PublicOplogEntry::End(end)
                if Some(end.start_index) == rpc_start && end.span_finished.is_some())
                && matches!(&entries[1].entry, PublicOplogEntry::Error(error)
                    if error.error == "Out of memory")
        }),
        RpcMemoryTestBoundary::Delivery => oplog.windows(2).any(|entries| {
            matches!(&entries[0].entry, PublicOplogEntry::CompletionDelivered(delivered)
                if Some(delivered.start_index) == rpc_start)
                && matches!(&entries[1].entry, PublicOplogEntry::Error(error)
                    if error.error == "Out of memory")
        }),
    }
}

fn print_rpc_memory_oplog(oplog: &[PublicOplogEntryWithIndex]) {
    for entry in oplog {
        let description = match &entry.entry {
            PublicOplogEntry::Start(start) => format!("Start {}", start.function_name),
            PublicOplogEntry::End(end) => format!("End {:?}", end.start_index),
            PublicOplogEntry::Suspend(_) => "Suspend".to_string(),
            PublicOplogEntry::AgentInvocationStarted(_) => "AgentInvocationStarted".to_string(),
            PublicOplogEntry::AgentInvocationFinished(_) => "AgentInvocationFinished".to_string(),
            PublicOplogEntry::Error(error) => format!("Error {}", error.error),
            _ => continue,
        };
        eprintln!("{:?}: {description}", entry.oplog_index);
    }
}

#[test]
#[timeout("8 minutes")]
async fn durable_operations_after_rpc_delivery_recover_at_live_tail(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for operation in [
        "kv-get",
        "config-get",
        "trigger-rpc",
        "awaited-rpc",
        "span",
        "commit",
        "retry-policy",
    ] {
        durable_operation_after_rpc_delivery(last_unique_id, deps, component, operation).await?;
    }
    Ok(())
}

async fn durable_operation_after_rpc_delivery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    fixture: &PrecompiledComponent,
    operation: &str,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let caller = agent_key!("CancelTester", format!("tail-{operation}"));
    let target_name = format!("tail-{operation}-target");
    let worker = executor.start_agent(&component.id, caller.clone()).await?;
    executor.fail_memory_growth_after_rpc_delivery(&worker.agent_id);
    let key = IdempotencyKey::fresh();

    executor
        .invoke_and_await_agent_with_key(
            &component,
            &caller,
            &key,
            "durable_operation_after_rpc_result",
            data_value!(target_name.clone(), operation),
        )
        .await?;
    assert!(
        executor.rpc_memory_failure_triggered(&worker.agent_id),
        "delivery fault did not trigger for {operation}: {:#?}",
        executor.get_oplog(&worker, OplogIndex::INITIAL).await?
    );
    drop(executor);

    let executor = start(deps, &context).await?;
    executor
        .invoke_and_await_agent_with_key(
            &component,
            &caller,
            &key,
            "durable_operation_after_rpc_result",
            data_value!(target_name.clone(), operation),
        )
        .await?;

    let count = executor
        .invoke_and_await_agent(
            &component,
            &agent_key!("RpcCounter", target_name.clone()),
            "get_value",
            data_value!(),
        )
        .await?
        .into_typed::<u64>()?;
    let expected = if matches!(operation, "trigger-rpc" | "awaited-rpc") {
        8
    } else {
        1
    };
    assert_eq!(count, expected, "RPC side effect repeated for {operation}");

    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_live_tail_operation(&oplog, operation);
    Ok(())
}

fn assert_live_tail_operation(oplog: &[PublicOplogEntryWithIndex], operation: &str) {
    let oom_index = oplog
        .iter()
        .rposition(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Error(error)
            if error.error == "Out of memory")
        })
        .unwrap_or_else(|| panic!("missing injected OOM for {operation}"));
    let live_tail = &oplog[oom_index + 1..];
    let found = live_tail
        .iter()
        .any(|entry| match (operation, &entry.entry) {
            ("kv-get", PublicOplogEntry::Start(start)) => start.function_name.contains("keyvalue"),
            ("config-get", PublicOplogEntry::Start(start)) => {
                start.function_name.contains("config")
            }
            ("trigger-rpc" | "awaited-rpc", PublicOplogEntry::Start(start)) => {
                start.function_name.contains("rpc")
            }
            ("span", PublicOplogEntry::Start(start)) => start.span_started.is_some(),
            // The replication barrier records no entry of its own.
            ("commit", PublicOplogEntry::AgentInvocationFinished(_)) => true,
            ("retry-policy", PublicOplogEntry::SetRetryPolicy(_)) => true,
            _ => false,
        });
    assert!(found, "missing live {operation} oplog boundary after OOM");
}

/// Denies every direct invocation and counts the checks.
struct DenyDirectInvocationAuth {
    checks: Arc<AtomicUsize>,
}

#[async_trait]
impl DirectInvocationAuthService for DenyDirectInvocationAuth {
    async fn check(
        &self,
        _caller_account_id: AccountId,
        _owned_agent_id: &OwnedAgentId,
        _component_id: golem_common::model::component::ComponentId,
        _agent_type: Option<golem_common::model::agent::AgentTypeName>,
        _verb: AgentVerb,
        _resource: AgentResourcePattern,
        _auth_ctx: &AuthCtx,
    ) -> Result<EnvironmentOwnerAccountId, RpcError> {
        self.checks.fetch_add(1, Ordering::SeqCst);
        Err(RpcError::Denied {
            details: "direct invocation denied before schema lookup".to_string(),
        })
    }
}

#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn invalid_start_is_rejected_before_acceptance(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let (requests, receiver) = mpsc::channel(1);
    requests
        .send(InvocationRequest {
            request: Some(invocation_request::Request::Start(InvocationStart {
                target: Some(crate::agent::id_target(&OwnedAgentId::new(
                    context.default_environment_id,
                    &AgentId::random_reserved(),
                ))),
                method_name: Some("run".to_string()),
                input: Some(golem_schema::proto::golem::schema::SchemaValue {
                    value: Some(
                        golem_schema::proto::golem::schema::schema_value::Value::U8Value(1),
                    ),
                }),
                idempotency_key: Some(IdempotencyKey::fresh().into()),
                auth_ctx: None,
                caller: Some(callers::anonymous().into()),
                ..Default::default()
            })),
        })
        .await?;

    let mut responses = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let response = responses
        .message()
        .await?
        .ok_or_else(|| anyhow::anyhow!("invalid invocation start returned no rejection"))?;

    match response.response {
        Some(invocation_response::Response::Rejected(_)) => {}
        other => {
            panic!("invalid invocation start must be rejected before acceptance, got {other:?}")
        }
    }
    assert!(responses.message().await?.is_none());
    Ok(())
}

#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn output_consumer_cancel_after_result_remains_a_valid_terminal_session(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let agent_id = agent_key!("StreamingRpcTarget", "cancel-sibling-output");
    let worker_agent_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let metadata = executor.get_worker_metadata(&worker_agent_id).await?;
    let (_, input) = data_value!().into_parts();
    let key = IdempotencyKey::fresh();
    let start = InvocationRequest {
        request: Some(invocation_request::Request::Start(InvocationStart {
            allow_streams: true,
            captured_method_input: None,
            target: Some(crate::agent::id_target(&worker_agent_id)),
            constructor: None,
            component_id: None,
            method_name: Some("produce_siblings".to_string()),
            input: Some(input.try_into().map_err(anyhow::Error::msg)?),
            request_key: Some(
                InvocationRequestKey::external(executor.idempotency_scope(), Some(&key)).into(),
            ),
            idempotency_key: Some(key.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            environment_id: Some(component.environment_id.into()),
            component_owner_account_id: Some(component.account_id.into()),
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
            freshness_disposition:
                golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
                    as i32,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
            caller: Some(callers::anonymous().into()),
            ..Default::default()
        })),
    };
    let mut state = InvocationSessionState::default();
    state
        .validate_trusted_request(&start)
        .map_err(anyhow::Error::msg)?;
    let (requests, receiver) = mpsc::channel(8);
    requests.send(start).await?;
    let mut responses = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let mut cancellation_sent = false;

    while let Some(response) = responses.message().await? {
        state
            .validate_response(&response)
            .map_err(anyhow::Error::msg)?;
        match response.response {
            Some(invocation_response::Response::Result(result)) => {
                let value = match &result.result {
                    Some(invocation_session_result::Result::MethodResult(value)) => value,
                    other => anyhow::bail!("expected a method result, got {other:?}"),
                };
                let stream_id = match &value.value {
                    Some(schema_value::Value::TupleValue(tuple)) => match tuple.elements.first() {
                        Some(golem_schema::proto::golem::schema::SchemaValue {
                            value: Some(schema_value::Value::StreamReference(reference)),
                        }) => reference.stream_id,
                        other => anyhow::bail!("expected first sibling stream, got {other:?}"),
                    },
                    other => anyhow::bail!("expected sibling tuple result, got {other:?}"),
                };
                let mapping = result
                    .new_stream_mappings
                    .iter()
                    .find(|mapping| mapping.transport_stream_id == stream_id)
                    .ok_or_else(|| anyhow::anyhow!("result omitted the durable output mapping"))?;
                let cancel = InvocationRequest {
                    request: Some(invocation_request::Request::StreamEnd(StreamEnd {
                        transport_stream_id: stream_id,
                        producer_sequence: 0,
                        direction: StreamDirection::Output as i32,
                        authored_by: StreamTerminalAuthor::Guest as i32,
                        outcome: Some(golem_api_grpc::proto::golem::worker::StreamTerminal {
                            terminal: Some(stream_terminal::Terminal::ConsumerCancelled(
                                StreamConsumerCancelled {
                                    details: Some("consumer stopped reading".to_string()),
                                },
                            )),
                        }),
                        durable_stream_id: mapping
                            .handle
                            .as_ref()
                            .and_then(|handle| handle.stream_id),
                        epoch: 1,
                        durable_offset: Vec::new(),
                    })),
                };
                state
                    .validate_trusted_request(&cancel)
                    .map_err(anyhow::Error::msg)?;
                requests.send(cancel).await?;
                cancellation_sent = true;
            }
            Some(invocation_response::Response::Finished(finished)) => {
                assert!(cancellation_sent, "session finished before cancellation");
                assert!(
                    matches!(
                        finished.outcome,
                        Some(invocation_session_completion::Outcome::Success(_))
                    ),
                    "output consumer cancellation must not fail the invocation: {finished:?}"
                );
                assert!(state.is_complete());
                assert!(responses.message().await?.is_none());
                return Ok(());
            }
            Some(invocation_response::Response::Rejected(rejected)) => {
                anyhow::bail!("invocation rejected: {}", rejected.error)
            }
            _ => {}
        }
    }

    anyhow::bail!("invocation response closed without InvocationFinished")
}

fn selected_stream_terminals(oplog: &[PublicOplogEntryWithIndex]) -> Vec<StreamTerminalRecord> {
    oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::StreamTerminal(params) => {
                Some(StreamTerminalRecord::from_value(params.record.value()).unwrap())
            }
            _ => None,
        })
        .collect()
}

#[test]
#[timeout("4 minutes")]
async fn agent_input_terminal_failure_is_not_eof_and_survives_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let mut executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let terminals = [
        StreamTerminal::Failed(StreamError::Cancelled),
        StreamTerminal::Failed(StreamError::Interrupted("input transport lost".into())),
        StreamTerminal::Failed(StreamError::ResourceExhausted("input limit".into())),
        StreamTerminal::Failed(StreamError::Trapped("input producer trapped".into())),
        StreamTerminal::Failed(StreamError::Failed(Box::new(data_value!(
            73u32,
            "declared failure"
        )))),
        StreamTerminal::Failed(StreamError::Abandoned),
        StreamTerminal::Finished,
    ];
    for (index, terminal, restart) in
        terminals
            .into_iter()
            .enumerate()
            .flat_map(|(index, terminal)| {
                [false, true].map(move |restart| (index, terminal.clone(), restart))
            })
    {
        let agent = agent_key!(
            "StreamingRpcTarget",
            format!("input-terminal-{index}-{restart}")
        );
        let worker = executor.start_agent(&component.id, agent.clone()).await?;
        let metadata = executor.get_worker_metadata(&worker).await?;
        let gate = executor
            .invoke_and_await_agent(&component, &agent, "create_output_gate", data_value!())
            .await?
            .into_typed::<PromiseId>()?;
        let key = IdempotencyKey::fresh();
        let input = golem_schema::proto::golem::schema::SchemaValue {
            value: Some(schema_value::Value::RecordValue(RecordValue {
                fields: vec![
                    golem_schema::proto::golem::schema::SchemaValue {
                        value: Some(schema_value::Value::StreamReference(
                            SchemaValueStreamReference { stream_id: 1 },
                        )),
                    },
                    gate.to_value().try_into().map_err(anyhow::Error::msg)?,
                ],
            })),
        };
        let (mut frames, mut responses, accepted) = open_raw_session(
            &executor,
            InvocationStart {
                allow_streams: true,
                captured_method_input: None,
                target: Some(crate::agent::id_target(&worker)),
                constructor: None,
                component_id: None,
                method_name: Some("observe_input_terminal".into()),
                input: Some(input),
                request_key: Some(
                    InvocationRequestKey::external(executor.idempotency_scope(), Some(&key)).into(),
                ),
                idempotency_key: Some(key.clone().into()),
                auth_ctx: Some(executor.auth_ctx().into()),
                environment_id: Some(component.environment_id.into()),
                component_owner_account_id: Some(component.account_id.into()),
                attempt_id: Some(uuid::Uuid::new_v4().into()),
                expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
                caller: Some(callers::anonymous().into()),
                ..Default::default()
            },
        )
        .await?;
        let stream_id = accepted.stream_mappings[0]
            .handle
            .as_ref()
            .unwrap()
            .stream_id;
        frames
            .send(InvocationRequest {
                request: Some(invocation_request::Request::InputItem(InputStreamItem {
                    transport_stream_id: 1,
                    sequence: 0,
                    durable_stream_id: stream_id,
                    epoch: accepted.epoch,
                    payload: Some(input_stream_item::Payload::Value(
                        SchemaValue::U32(17)
                            .try_into()
                            .map_err(anyhow::Error::msg)?,
                    )),
                })),
            })
            .await?;
        let acknowledgment = responses
            .message()
            .await?
            .expect("input item acknowledgment");
        assert!(
            matches!(&acknowledgment.response,
                Some(invocation_response::Response::InputAck(ack))
                    if ack.transport_stream_id == 1 && ack.highest_contiguous_sequence == 0
            ),
            "{acknowledgment:?}"
        );
        frames
            .send(InvocationRequest {
                request: Some(invocation_request::Request::StreamEnd(StreamEnd {
                    transport_stream_id: 1,
                    producer_sequence: 1,
                    durable_stream_id: stream_id,
                    epoch: accepted.epoch,
                    direction: StreamDirection::Input as i32,
                    authored_by: StreamTerminalAuthor::Guest as i32,
                    outcome: Some(terminal.clone().try_into().map_err(anyhow::Error::msg)?),
                    ..Default::default()
                })),
            })
            .await?;
        loop {
            let response = responses
                .message()
                .await?
                .expect("input terminal acknowledgment");
            match response.response {
                Some(invocation_response::Response::InputAck(ack))
                    if ack.highest_contiguous_sequence == 1 =>
                {
                    break;
                }
                Some(invocation_response::Response::InputAck(_)) => {}
                other => anyhow::bail!("terminal read escaped the promise gate: {other:?}"),
            }
        }
        let before =
            selected_stream_terminals(&executor.get_oplog(&worker, OplogIndex::INITIAL).await?);
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].terminal, terminal);
        assert_eq!(
            before[0].authored_by,
            golem_common::model::durable_stream::StreamTerminalAuthor::Guest
        );
        assert_eq!(before[0].origin, StreamTerminalOrigin::Source);
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
                if history.iter().any(|entry| matches!(&entry.entry,
                    PublicOplogEntry::StreamSession(session)
                        if matches!(StreamSessionRecord::from_value(session.record.value()).unwrap(),
                            StreamSessionRecord::ConsumerItemValue(_)))) {
                    assert!(!history.iter().any(|entry| matches!(&entry.entry,
                        PublicOplogEntry::StreamSession(session)
                            if matches!(StreamSessionRecord::from_value(session.record.value()).unwrap(),
                                StreamSessionRecord::ConsumerTerminal(_)))));
                    break Ok::<_, anyhow::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await??;
        if restart {
            // The selected terminal is durable, but the guest cannot read it before this crash.
            // Resume restarts the pending invocation, rather than looking up a failed result.
            drop(frames);
            drop(responses);
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
                    if history.iter().any(|entry| {
                        matches!(&entry.entry,
                        PublicOplogEntry::StreamSession(session)
                            if matches!(StreamSessionRecord::from_value(session.record.value()),
                                Ok(StreamSessionRecord::Detached(record))
                                    if record.epoch == accepted.epoch))
                    }) {
                        break anyhow::Ok(());
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await??;
            drop(executor);
            executor = start(deps, &context).await?;
            let (sender, receiver) = mpsc::channel(8);
            sender
                .send(InvocationRequest {
                    request: Some(invocation_request::Request::ResumeAttach(ResumeAttach {
                        agent_id: Some(worker.agent_id.into()),
                        environment_id: Some(component.environment_id.into()),
                        idempotency_key: accepted.idempotency_key,
                        attachment_id: accepted.attachment_id,
                        attempt_id: Some(uuid::Uuid::new_v4().into()),
                        expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
                        expected_epoch: accepted.epoch,
                        operation: ResumeOperation::Resume as i32,
                        auth_ctx: Some(executor.auth_ctx().into()),
                        caller: Some(callers::anonymous().into()),
                        ..Default::default()
                    })),
                })
                .await?;
            responses = executor
                .client
                .clone()
                .invoke_agent_session(ReceiverStream::new(receiver))
                .await?
                .into_inner();
            let response = responses
                .message()
                .await?
                .expect("recovered input acceptance");
            assert!(
                matches!(
                    response.response,
                    Some(invocation_response::Response::Accepted(_))
                ),
                "{response:?}"
            );
            frames = sender;
        }
        executor
            .complete_promise(&executor.context.default_environment_id, &gate, Vec::new())
            .await?;
        let mut observed = None;
        let mut finished = false;
        while let Some(response) = responses.message().await? {
            match response.response {
                Some(invocation_response::Response::InputAck(_)) => {}
                Some(invocation_response::Response::Result(result)) => {
                    let Some(invocation_session_result::Result::MethodResult(value)) =
                        result.result
                    else {
                        anyhow::bail!("missing terminal observation result")
                    };
                    observed = Some(SchemaValue::try_from(value).map_err(anyhow::Error::msg)?);
                }
                Some(invocation_response::Response::Finished(completion)) => {
                    match completion.outcome {
                        Some(invocation_session_completion::Outcome::Success(_)) => {
                            let expected = match &terminal {
                                StreamTerminal::Finished => {
                                    SchemaValue::Result(ResultValuePayload::Ok {
                                        value: Some(Box::new(SchemaValue::U64(1))),
                                    })
                                }
                                StreamTerminal::Failed(error) => {
                                    SchemaValue::Result(ResultValuePayload::Err {
                                        value: Some(Box::new(SchemaValue::String(format!(
                                            "{error:?}"
                                        )))),
                                    })
                                }
                                _ => unreachable!(),
                            };
                            assert_eq!(observed, Some(expected), "restart={restart}");
                        }
                        Some(invocation_session_completion::Outcome::Failure(failure)) => {
                            anyhow::bail!("stream outcome must be catchable: {failure:?}");
                        }
                        None => anyhow::bail!("terminal observation has no completion outcome"),
                    }
                    finished = true;
                    break;
                }
                other => anyhow::bail!("unexpected terminal observation frame: {other:?}"),
            }
        }
        assert!(finished);
        drop(frames);
        drop(responses);
        let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        assert_eq!(selected_stream_terminals(&history), before);
        let observed_terminals = history
            .iter()
            .filter_map(|entry| {
                let PublicOplogEntry::StreamSession(session) = &entry.entry else {
                    return None;
                };
                match StreamSessionRecord::from_value(session.record.value()).unwrap() {
                    StreamSessionRecord::ConsumerTerminal(record) => Some(record),
                    _ => None,
                }
            })
            .collect::<Vec<_>>();
        assert_eq!(observed_terminals.len(), 1);
        assert_eq!(observed_terminals[0].terminal, terminal);
        assert_eq!(observed_terminals[0].authored_by, before[0].authored_by);
        let invocation_id = executor
            .finalized_invocation_key(
                &worker.agent_id,
                &InvocationRequestKey::external(executor.idempotency_scope(), Some(&key)),
                "observe_input_terminal",
            )
            .await?;
        assert_eq!(history.iter().filter(|entry| matches!(&entry.entry,
            PublicOplogEntry::AgentInvocationStarted(started)
                if matches!(&started.invocation, PublicAgentInvocation::AgentMethodInvocation(method)
                    if method.invocation_id == invocation_id))).count(), 1);
    }
    Ok(())
}

#[test]
#[timeout("2 minutes")]
async fn guest_output_drop_unblocks_writer_and_retains_terminal_after_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let target = agent_key!("StreamingRpcTarget", "guest-drop-probe");
    let caller = agent_key!("StreamingRpcCaller", "guest-drop-probe");
    let worker = executor.start_agent(&component.id, target.clone()).await?;
    let caller_worker = executor.start_agent(&component.id, caller.clone()).await?;
    let gate = executor
        .invoke_and_await_agent(&component, &target, "create_output_gate", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    let caller_key = IdempotencyKey::fresh();
    assert_eq!(
        executor
            .invoke_and_await_agent_with_key(
                &component,
                &caller,
                &caller_key,
                "drop_gated_output",
                data_value!(gate.clone())
            )
            .await?
            .into_typed::<u64>()?,
        42
    );
    let before = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
            let terminals = selected_stream_terminals(&history);
            if !terminals.is_empty() {
                break Ok::<_, anyhow::Error>(terminals);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    assert_eq!(before.len(), 1);
    assert!(matches!(
        before[0].terminal,
        StreamTerminal::ConsumerCancelled { .. }
    ));
    assert_eq!(
        before[0].authored_by,
        golem_common::model::durable_stream::StreamTerminalAuthor::Guest
    );
    assert_eq!(before[0].origin, StreamTerminalOrigin::Control);
    // Only release the next guest write once the real reader drop has committed.
    executor
        .complete_promise(&executor.context.default_environment_id, &gate, Vec::new())
        .await?;
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &target, "increment_scalar", data_value!())
            .await?
            .into_typed::<u64>()?,
        2
    );
    let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(selected_stream_terminals(&history), before);
    let rpc_request = executor
        .get_oplog(&caller_worker, OplogIndex::INITIAL)
        .await?
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start)
                if start.function_name == "golem::rpc::wasm-rpc::invoke_and_await" =>
            {
                Some(
                    HostRequestGolemRpcInvoke::from_value(start.request.as_ref().unwrap().value())
                        .unwrap(),
                )
            }
            _ => None,
        })
        .expect("drop probe RPC Start");
    let rpc_key = executor
        .finalized_invocation_key(
            &worker.agent_id,
            &rpc_request.request_key,
            &rpc_request.method_name,
        )
        .await?;
    let caller_invocation_id = executor
        .finalized_invocation_key(
            &caller_worker.agent_id,
            &InvocationRequestKey::external(executor.idempotency_scope(), Some(&caller_key)),
            "drop_gated_output",
        )
        .await?;
    drop(executor);
    let executor = start(deps, &context).await?;
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &target, "increment_scalar", data_value!())
            .await?
            .into_typed::<u64>()?,
        3
    );
    // Reconstruct the consumer too; returning its cached drop result would not replay the drop.
    executor
        .invoke_and_await_agent(&component, &caller, "create_input_gate", data_value!())
        .await?;
    let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(selected_stream_terminals(&history), before);
    assert_eq!(
        history
            .iter()
            .filter(|entry| matches!(&entry.entry,
        PublicOplogEntry::AgentInvocationStarted(started)
            if matches!(&started.invocation, PublicAgentInvocation::AgentMethodInvocation(method)
                if method.invocation_id == rpc_key)))
            .count(),
        1
    );
    assert_eq!(
        history
            .iter()
            .filter(|entry| matches!(&entry.entry,
        PublicOplogEntry::AgentInvocationFinished(finished)
            if finished.method_name.as_deref() == Some("produce_drop_probe")))
            .count(),
        1
    );
    let caller_history = executor
        .get_oplog(&caller_worker, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        caller_history
            .iter()
            .filter(|entry| matches!(&entry.entry,
        PublicOplogEntry::AgentInvocationStarted(started)
            if matches!(&started.invocation, PublicAgentInvocation::AgentMethodInvocation(method)
                if method.invocation_id == caller_invocation_id)))
            .count(),
        1
    );
    assert_eq!(
        caller_history
            .iter()
            .filter(|entry| matches!(&entry.entry,
        PublicOplogEntry::AgentInvocationFinished(finished)
            if finished.method_name.as_deref() == Some("drop_gated_output")))
            .count(),
        1
    );
    Ok(())
}

#[test]
#[timeout("2 minutes")]
async fn durable_output_producer_suspends_after_result_and_autonomously_resumes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.suspend.suspend_after = Duration::from_secs(1);
                config.suspend.wait_suspend_check_interval = Duration::from_millis(100);
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let parsed_id = agent_key!("StreamingRpcTarget", "post-result-timer");
    let agent_id = executor
        .start_agent(&component.id, parsed_id.clone())
        .await?;
    let metadata = executor.get_worker_metadata(&agent_id).await?;
    let loads = executor.instance_load_count(&agent_id.agent_id);
    let (_, input) = data_value!().into_parts();
    let start_key = IdempotencyKey::fresh();
    let start = InvocationRequest {
        request: Some(invocation_request::Request::Start(InvocationStart {
            allow_streams: true,
            captured_method_input: None,
            target: Some(crate::agent::id_target(&agent_id)),
            constructor: None,
            component_id: None,
            method_name: Some("produce_after_timer".to_string()),
            input: Some(input.try_into().map_err(anyhow::Error::msg)?),
            request_key: Some(
                InvocationRequestKey::external(executor.idempotency_scope(), Some(&start_key))
                    .into(),
            ),
            idempotency_key: Some(start_key.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            environment_id: Some(component.environment_id.into()),
            component_owner_account_id: Some(component.account_id.into()),
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
            caller: Some(callers::anonymous().into()),
            ..Default::default()
        })),
    };
    let mut state = InvocationSessionState::default();
    state
        .validate_trusted_request(&start)
        .map_err(anyhow::Error::msg)?;
    let (requests, receiver) = mpsc::channel(8);
    requests.send(start).await?;
    let mut responses = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let stream_id = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let response = responses
                .message()
                .await?
                .ok_or_else(|| anyhow::anyhow!("closed before result"))?;
            state
                .validate_response(&response)
                .map_err(anyhow::Error::msg)?;
            match response.response {
                Some(invocation_response::Response::Accepted(_))
                | Some(invocation_response::Response::Ready(_)) => {}
                Some(invocation_response::Response::Result(result)) => {
                    let value = match result.result {
                        Some(invocation_session_result::Result::MethodResult(value)) => value,
                        other => anyhow::bail!("expected method result: {other:?}"),
                    };
                    let stream_id = match value.value {
                        Some(schema_value::Value::StreamReference(reference)) => {
                            reference.stream_id
                        }
                        other => anyhow::bail!("expected output stream: {other:?}"),
                    };
                    let [mapping] = result.new_stream_mappings.as_slice() else {
                        anyhow::bail!("expected exactly one output mapping");
                    };
                    assert_eq!(mapping.transport_stream_id, stream_id);
                    assert!(
                        mapping
                            .handle
                            .as_ref()
                            .and_then(|handle| handle.stream_id)
                            .is_some()
                    );
                    return Ok::<_, anyhow::Error>(stream_id);
                }
                other => anyhow::bail!("unexpected response before result: {other:?}"),
            }
        }
    })
    .await??;
    // The synchronous method has returned, but its spawned producer still owns the timer.
    assert_ne!(
        executor.get_worker_metadata(&agent_id).await?.status,
        AgentStatus::Suspended
    );
    assert!(
        executor
            .worker_is_loaded(&OwnedAgentId::new(
                context.default_environment_id,
                &agent_id.agent_id
            ))
            .await
    );
    tokio::select! {
        response = responses.message() => anyhow::bail!("output advanced before observed unload: {response:?}"),
        unloaded = tokio::time::timeout(Duration::from_secs(10), async {
            executor.wait_for_status(&agent_id, AgentStatus::Suspended, Duration::from_secs(8)).await?;
            while executor.worker_is_loaded(&OwnedAgentId::new(context.default_environment_id, &agent_id.agent_id)).await {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok::<(), anyhow::Error>(())
        }) => { unloaded??; }
    }
    let mut values = Vec::new();
    let mut offsets = BTreeSet::new();
    let mut ends = 0;
    let mut finishes = 0;
    tokio::time::timeout(Duration::from_secs(60), async {
        while let Some(response) = responses.message().await? {
            state
                .validate_response(&response)
                .map_err(anyhow::Error::msg)?;
            match response.response {
                Some(invocation_response::Response::OutputItem(item)) => {
                    assert_eq!(item.transport_stream_id, stream_id);
                    assert_eq!(item.producer_sequence, values.len() as u64);
                    assert_eq!(ends, 0);
                    assert!(offsets.insert(item.durable_offset));
                    let value = match item.value.and_then(|value| value.value) {
                        Some(schema_value::Value::U32Value(value)) => value,
                        other => anyhow::bail!("expected u32 output: {other:?}"),
                    };
                    values.push(value);
                }
                Some(invocation_response::Response::StreamEnd(end)) => {
                    assert!(matches!(
                        end.outcome
                            .as_ref()
                            .and_then(|outcome| outcome.terminal.as_ref()),
                        Some(stream_terminal::Terminal::Finished(_))
                    ));
                    assert_eq!(end.transport_stream_id, stream_id);
                    assert_eq!(end.producer_sequence, 3);
                    assert!(offsets.insert(end.durable_offset));
                    assert_eq!(values, vec![23, 169, 7]);
                    ends += 1;
                }
                Some(invocation_response::Response::Finished(finished)) => {
                    assert_eq!(ends, 1);
                    assert!(matches!(
                        finished.outcome,
                        Some(invocation_session_completion::Outcome::Success(_))
                    ));
                    finishes += 1;
                }
                other => anyhow::bail!("unexpected resumed output response: {other:?}"),
            }
        }
        Ok::<(), anyhow::Error>(())
    })
    .await??;
    assert!(state.is_complete());
    assert_eq!(values, vec![23, 169, 7]);
    assert_eq!(ends, 1);
    assert_eq!(finishes, 1);
    assert_eq!(offsets.len(), 4);
    assert!(executor.instance_load_count(&agent_id.agent_id) > loads);
    let oplog = executor.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
    let mut recorded_offsets = BTreeSet::new();
    let mut recorded_ends = 0;
    for entry in &oplog {
        match &entry.entry {
            PublicOplogEntry::StreamItems(params) => {
                let record = StreamItemsRecord::from_value(params.record.value())
                    .map_err(anyhow::Error::msg)?;
                for offset in record.offsets {
                    assert!(recorded_offsets.insert(offset.as_bytes().to_vec()));
                }
            }
            PublicOplogEntry::StreamTerminal(params) => {
                recorded_ends += 1;
                let record = StreamTerminalRecord::from_value(params.record.value())
                    .map_err(anyhow::Error::msg)?;
                assert_eq!(record.terminal, StreamTerminal::Finished);
                assert_eq!(record.sequence, 3);
                assert!(recorded_offsets.insert(record.offset.as_bytes().to_vec()));
            }
            PublicOplogEntry::Error(_) => {
                anyhow::bail!("producer failed or cancelled: {:?}", entry.entry);
            }
            _ => {}
        }
    }
    assert_eq!(recorded_ends, 1);
    assert_eq!(offsets, recorded_offsets);
    let ping = executor
        .invoke_and_await_agent(&component, &parsed_id, "ping", data_value!())
        .await?
        .into_typed::<u64>()?;
    assert_eq!(ping, 42);
    Ok(())
}

#[test]
#[timeout("2 minutes")]
async fn ephemeral_output_producer_can_be_interrupted_after_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    interrupt_output_producer_after_result(last_unique_id, deps, agent_rpc_rust, true, false).await
}

#[test]
#[timeout("2 minutes")]
async fn durable_byte_output_prefix_survives_autonomous_suspension(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    output_prefix_survives_autonomous_suspension(last_unique_id, deps, fixture, false).await
}

#[test]
#[timeout("2 minutes")]
async fn durable_nested_output_prefix_survives_autonomous_suspension(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    output_prefix_survives_autonomous_suspension(last_unique_id, deps, fixture, true).await
}

async fn output_prefix_survives_autonomous_suspension(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    fixture: &PrecompiledComponent,
    nested: bool,
) -> anyhow::Result<()> {
    use golem_common::model::durable_stream::{
        StreamId, StreamItemsPayload, StreamRecordReference,
    };
    use prost::Message;

    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.suspend.suspend_after = Duration::from_secs(1);
                config.suspend.wait_suspend_check_interval = Duration::from_millis(100);
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let parsed_id = agent_key!("StreamingRpcTarget", "prefix-timer");
    let agent_id = executor
        .start_agent(&component.id, parsed_id.clone())
        .await?;
    let metadata = executor.get_worker_metadata(&agent_id).await?;
    let loads = executor.instance_load_count(&agent_id.agent_id);
    let (_, input) = data_value!().into_parts();
    let start_key = IdempotencyKey::fresh();
    let start = InvocationRequest {
        request: Some(invocation_request::Request::Start(InvocationStart {
            allow_streams: true,
            captured_method_input: None,
            target: Some(crate::agent::id_target(&agent_id)),
            constructor: None,
            component_id: None,
            method_name: Some(
                if nested {
                    "produce_nested_after_prefix_timer"
                } else {
                    "produce_bytes_after_prefix_timer"
                }
                .to_string(),
            ),
            input: Some(input.try_into().map_err(anyhow::Error::msg)?),
            request_key: Some(
                InvocationRequestKey::external(executor.idempotency_scope(), Some(&start_key))
                    .into(),
            ),
            idempotency_key: Some(start_key.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            environment_id: Some(component.environment_id.into()),
            component_owner_account_id: Some(component.account_id.into()),
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
            caller: Some(callers::anonymous().into()),
            ..Default::default()
        })),
    };
    let mut state = InvocationSessionState::default();
    state
        .validate_trusted_request(&start)
        .map_err(anyhow::Error::msg)?;
    let (requests, receiver) = mpsc::channel(8);
    requests.send(start).await?;
    let mut responses = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let mut root = None;
    let mut nested_id = None;
    let mut handles = BTreeMap::new();
    let mut sequences = BTreeMap::<u64, u64>::new();
    let mut offsets = BTreeSet::new();
    let mut values = Vec::new();
    let mut ends = BTreeSet::new();
    let mut wire_items = Vec::new();
    let mut wire_ends = Vec::new();
    let mut finished = 0;
    let mut unloaded = false;
    tokio::time::timeout(Duration::from_secs(60), async {
        while let Some(response) = responses.message().await? {
            state
                .validate_response(&response)
                .map_err(anyhow::Error::msg)?;
            match response.response {
                Some(invocation_response::Response::Accepted(_))
                | Some(invocation_response::Response::Ready(_)) => {}
                Some(invocation_response::Response::Result(result)) => {
                    let Some(invocation_session_result::Result::MethodResult(value)) =
                        result.result
                    else {
                        anyhow::bail!("missing result")
                    };
                    let Some(schema_value::Value::StreamReference(reference)) = value.value else {
                        anyhow::bail!("missing root stream")
                    };
                    assert!(root.replace(reference.stream_id).is_none());
                    let [mapping] = result.new_stream_mappings.as_slice() else {
                        anyhow::bail!("missing root mapping")
                    };
                    assert_eq!(mapping.transport_stream_id, reference.stream_id);
                    assert!(mapping.handle.as_ref().and_then(|h| h.stream_id).is_some());
                    handles.insert(mapping.transport_stream_id, mapping.handle.clone());
                }
                Some(invocation_response::Response::OutputItem(item)) => {
                    wire_items.push(item.clone());
                    assert!(!ends.contains(&item.transport_stream_id));
                    assert_eq!(
                        item.durable_stream_id,
                        handles[&item.transport_stream_id]
                            .as_ref()
                            .and_then(|h| h.stream_id)
                    );
                    let sequence = sequences.entry(item.transport_stream_id).or_default();
                    assert_eq!(item.producer_sequence, *sequence);
                    *sequence += item.logical_item_count;
                    assert!(offsets.insert(item.durable_offset));
                    match item.value.and_then(|v| v.value) {
                        Some(schema_value::Value::RecordValue(record)) if nested => {
                            assert_eq!(Some(item.transport_stream_id), root);
                            let [label, stream] = record.fields.as_slice() else {
                                anyhow::bail!("invalid record")
                            };
                            assert_eq!(
                                label.value,
                                Some(schema_value::Value::StringValue("asymmetric".to_string()))
                            );
                            let Some(schema_value::Value::StreamReference(reference)) =
                                &stream.value
                            else {
                                anyhow::bail!("missing nested reference")
                            };
                            assert!(nested_id.replace(reference.stream_id).is_none());
                            let [mapping] = item.new_stream_mappings.as_slice() else {
                                anyhow::bail!("missing nested mapping")
                            };
                            assert_eq!(mapping.transport_stream_id, reference.stream_id);
                            assert!(mapping.handle.as_ref().and_then(|h| h.stream_id).is_some());
                            assert!(
                                handles
                                    .insert(mapping.transport_stream_id, mapping.handle.clone())
                                    .is_none()
                            );
                        }
                        Some(schema_value::Value::U32Value(value)) if nested => {
                            assert_eq!(Some(item.transport_stream_id), nested_id);
                            assert!(item.new_stream_mappings.is_empty());
                            values.push(value);
                        }
                        Some(schema_value::Value::U8Value(value)) if !nested => {
                            assert_eq!(Some(item.transport_stream_id), root);
                            assert!(item.new_stream_mappings.is_empty());
                            values.push(value);
                        }
                        None if !nested => {
                            assert_eq!(Some(item.transport_stream_id), root);
                            assert!(item.new_stream_mappings.is_empty());
                            assert!(!item.packed_u8.is_empty());
                            assert_eq!(item.logical_item_count, item.packed_u8.len() as u64);
                            values.extend(item.packed_u8.into_iter().map(u32::from));
                        }
                        other => anyhow::bail!("unexpected prefix output: {other:?}"),
                    }
                }
                Some(invocation_response::Response::StreamEnd(end)) => {
                    assert!(matches!(
                        end.outcome
                            .as_ref()
                            .and_then(|outcome| outcome.terminal.as_ref()),
                        Some(stream_terminal::Terminal::Finished(_))
                    ));
                    assert!(unloaded, "terminal before suspension");
                    wire_ends.push(end.clone());
                    assert!(handles.contains_key(&end.transport_stream_id));
                    assert_eq!(
                        end.durable_stream_id,
                        handles[&end.transport_stream_id]
                            .as_ref()
                            .and_then(|h| h.stream_id)
                    );
                    assert_eq!(end.producer_sequence, sequences[&end.transport_stream_id]);
                    assert!(offsets.insert(end.durable_offset));
                    assert!(ends.insert(end.transport_stream_id));
                }
                Some(invocation_response::Response::Finished(completion)) => {
                    assert_eq!(ends.len(), handles.len());
                    assert!(matches!(
                        completion.outcome,
                        Some(invocation_session_completion::Outcome::Success(_))
                    ));
                    finished += 1;
                }
                other => anyhow::bail!("unexpected output: {other:?}"),
            }
            if !unloaded
                && if nested {
                    nested_id.is_some()
                } else {
                    values.len() == 2
                }
            {
                assert_eq!(values, if nested { vec![] } else { vec![23, 169] });
                assert!(
                    executor
                        .worker_is_loaded(&OwnedAgentId::new(
                            context.default_environment_id,
                            &agent_id.agent_id
                        ))
                        .await
                );
                tokio::time::timeout(Duration::from_secs(10), async {
                    executor
                        .wait_for_status(&agent_id, AgentStatus::Suspended, Duration::from_secs(8))
                        .await?;
                    while executor
                        .worker_is_loaded(&OwnedAgentId::new(
                            context.default_environment_id,
                            &agent_id.agent_id,
                        ))
                        .await
                    {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Ok::<(), anyhow::Error>(())
                })
                .await??;
                let mut prefix = BTreeMap::new();
                for entry in executor.get_oplog(&agent_id, OplogIndex::INITIAL).await? {
                    match entry.entry {
                        PublicOplogEntry::StreamItems(params) => {
                            let record = StreamItemsRecord::from_value(params.record.value())
                                .map_err(anyhow::Error::msg)?;
                            let id = StreamId::derive(
                                context.default_environment_id,
                                &agent_id.agent_id,
                                metadata.fingerprint,
                                record.stream_id.0,
                            );
                            prefix.entry(id.0).or_insert_with(Vec::new).push(record);
                        }
                        PublicOplogEntry::StreamTerminal(_) | PublicOplogEntry::Error(_) => {
                            anyhow::bail!("terminal or failure while unloaded")
                        }
                        _ => {}
                    }
                }
                let leaf = if nested {
                    nested_id.unwrap()
                } else {
                    root.unwrap()
                };
                let leaf_id: uuid::Uuid =
                    handles[&leaf].as_ref().unwrap().stream_id.unwrap().into();
                let records = &prefix[&leaf_id];
                assert_eq!(
                    records
                        .iter()
                        .map(|record| record.payload.logical_item_count())
                        .sum::<usize>(),
                    if nested { 1 } else { 2 }
                );
                if nested {
                    assert_eq!(records.len(), 1);
                    assert_eq!(records[0].first_sequence, 0);
                    let StreamItemsPayload::Values(encoded) = &records[0].payload else {
                        anyhow::bail!("child prefix is not a value");
                    };
                    assert_eq!(encoded.len(), 1);
                    assert_eq!(
                        golem_schema::proto::golem::schema::SchemaValue::decode(
                            encoded[0].as_slice()
                        )?
                        .value,
                        Some(schema_value::Value::U32Value(169))
                    );
                    let root_id: uuid::Uuid = handles[&root.unwrap()]
                        .as_ref()
                        .unwrap()
                        .stream_id
                        .unwrap()
                        .into();
                    assert_eq!(prefix[&root_id].len(), 1);
                    assert_eq!(prefix[&root_id][0].first_sequence, 0);
                    let parent = &prefix[&root_id][0];
                    let StreamItemsPayload::Values(encoded) = &parent.payload else {
                        anyhow::bail!("parent prefix is not a value");
                    };
                    assert_eq!(encoded.len(), 1);
                    let value = golem_schema::proto::golem::schema::SchemaValue::decode(
                        encoded[0].as_slice(),
                    )?;
                    let Some(schema_value::Value::RecordValue(record)) = value.value else {
                        anyhow::bail!("parent prefix is not a record");
                    };
                    let [label, child] = record.fields.as_slice() else {
                        anyhow::bail!("invalid persisted parent");
                    };
                    assert_eq!(
                        label.value,
                        Some(schema_value::Value::StringValue("asymmetric".to_string()))
                    );
                    let Some(schema_value::Value::StreamReference(reference)) = &child.value else {
                        anyhow::bail!("persisted parent omitted child");
                    };
                    let child_id = match &parent.nested_stream_ids[reference.stream_id as usize] {
                        StreamRecordReference::Local(local) => {
                            StreamId::derive(
                                context.default_environment_id,
                                &agent_id.agent_id,
                                metadata.fingerprint,
                                local.0,
                            )
                            .0
                        }
                        StreamRecordReference::Foreign(handle) => handle.stream_id.0,
                    };
                    assert_eq!(child_id, leaf_id);
                }
                unloaded = true;
            }
        }
        Ok::<(), anyhow::Error>(())
    })
    .await??;
    assert!(unloaded);
    assert!(state.is_complete());
    assert_eq!(finished, 1);
    assert_eq!(
        values,
        if nested {
            vec![169, 7, 201]
        } else {
            vec![23, 169, 7, 201]
        }
    );
    assert_eq!(handles.len(), if nested { 2 } else { 1 });
    assert!(executor.instance_load_count(&agent_id.agent_id) > loads);
    let mut recorded_offsets = BTreeSet::new();
    let mut journal_items = BTreeMap::new();
    let mut journal_ends = BTreeMap::new();
    let mut recorded_ends = 0;
    for entry in executor.get_oplog(&agent_id, OplogIndex::INITIAL).await? {
        match entry.entry {
            PublicOplogEntry::StreamItems(params) => {
                let record = StreamItemsRecord::from_value(params.record.value())
                    .map_err(anyhow::Error::msg)?;
                let id = StreamId::derive(
                    context.default_environment_id,
                    &agent_id.agent_id,
                    metadata.fingerprint,
                    record.stream_id.0,
                )
                .0;
                let decoded = match &record.payload {
                    StreamItemsPayload::Values(values) => values
                        .iter()
                        .map(|encoded| {
                            golem_schema::proto::golem::schema::SchemaValue::decode(
                                encoded.as_slice(),
                            )
                        })
                        .collect::<Result<Vec<_>, _>>()?,
                    StreamItemsPayload::PackedU8(bytes) => bytes
                        .iter()
                        .map(|byte| golem_schema::proto::golem::schema::SchemaValue {
                            value: Some(schema_value::Value::U8Value(u32::from(*byte))),
                        })
                        .collect(),
                };
                assert_eq!(decoded.len(), record.offsets.len());
                for (index, (mut value, offset)) in
                    decoded.into_iter().zip(&record.offsets).enumerate()
                {
                    if let Some(schema_value::Value::RecordValue(fields)) = &mut value.value {
                        let Some(schema_value::Value::StreamReference(reference)) =
                            &mut fields.fields[1].value
                        else {
                            anyhow::bail!("persisted parent omitted child");
                        };
                        let child_id = match &record.nested_stream_ids[reference.stream_id as usize]
                        {
                            StreamRecordReference::Local(local) => {
                                StreamId::derive(
                                    context.default_environment_id,
                                    &agent_id.agent_id,
                                    metadata.fingerprint,
                                    local.0,
                                )
                                .0
                            }
                            StreamRecordReference::Foreign(handle) => handle.stream_id.0,
                        };
                        let child = nested_id.unwrap();
                        let announced: uuid::Uuid =
                            handles[&child].as_ref().unwrap().stream_id.unwrap().into();
                        assert_eq!(child_id, announced);
                        reference.stream_id = child;
                    }
                    assert!(
                        journal_items
                            .insert(
                                (id, record.first_sequence + index as u64),
                                (value, offset.as_bytes().to_vec())
                            )
                            .is_none()
                    );
                    assert!(recorded_offsets.insert(offset.as_bytes().to_vec()));
                }
            }
            PublicOplogEntry::StreamTerminal(params) => {
                let record = StreamTerminalRecord::from_value(params.record.value())
                    .map_err(anyhow::Error::msg)?;
                let id = StreamId::derive(
                    context.default_environment_id,
                    &agent_id.agent_id,
                    metadata.fingerprint,
                    record.stream_id.0,
                )
                .0;
                assert_eq!(record.terminal, StreamTerminal::Finished);
                assert!(
                    journal_ends
                        .insert((id, record.sequence), record.offset.as_bytes().to_vec())
                        .is_none()
                );
                assert!(recorded_offsets.insert(record.offset.as_bytes().to_vec()));
                recorded_ends += 1;
            }
            PublicOplogEntry::Error(_) => {
                anyhow::bail!("producer failed or cancelled")
            }
            _ => {}
        }
    }
    assert_eq!(recorded_offsets.len(), if nested { 6 } else { 5 });
    assert!(offsets.is_subset(&recorded_offsets));
    if nested {
        assert_eq!(recorded_offsets, offsets);
    }
    assert_eq!(recorded_ends, handles.len());
    let mut covered = 0;
    for item in wire_items {
        let id: uuid::Uuid = item.durable_stream_id.unwrap().into();
        let frame_values = if let Some(value) = item.value {
            vec![value]
        } else {
            item.packed_u8
                .iter()
                .map(|byte| golem_schema::proto::golem::schema::SchemaValue {
                    value: Some(schema_value::Value::U8Value(u32::from(*byte))),
                })
                .collect()
        };
        assert_eq!(frame_values.len() as u64, item.logical_item_count);
        for (index, value) in frame_values.into_iter().enumerate() {
            let (recorded, offset) = &journal_items[&(id, item.producer_sequence + index as u64)];
            assert_eq!(&value, recorded);
            if index as u64 + 1 == item.logical_item_count {
                assert_eq!(&item.durable_offset, offset);
            }
            covered += 1;
        }
    }
    assert_eq!(covered, journal_items.len());
    for end in wire_ends {
        let id: uuid::Uuid = end.durable_stream_id.unwrap().into();
        assert_eq!(
            end.durable_offset,
            journal_ends[&(id, end.producer_sequence)]
        );
    }
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &parsed_id, "ping", data_value!())
            .await?
            .into_typed::<u64>()?,
        42
    );
    Ok(())
}

#[test]
#[timeout("2 minutes")]
async fn durable_output_producer_can_be_interrupted_after_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    interrupt_output_producer_after_result(last_unique_id, deps, agent_rpc_rust, false, false).await
}

#[test]
#[timeout("2 minutes")]
async fn replayed_output_producer_can_be_interrupted_after_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    interrupt_output_producer_after_result(last_unique_id, deps, agent_rpc_rust, false, true).await
}

async fn interrupt_output_producer_after_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_rpc_rust: &PrecompiledComponent,
    ephemeral: bool,
    restart_before_input: bool,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let key = IdempotencyKey::fresh();
    let agent_id = if ephemeral {
        let logical = agent_key!("EphemeralStreamingRpcTarget", "interrupt-output");
        let agent_id = crate::agent::ephemeral_agent_id(
            &executor,
            component.environment_id,
            &logical,
            &key,
            "produce_then_spin",
        );
        crate::agent::create_unkeyed_agent_at(&executor, &component, &logical, &agent_id).await?;
        agent_id
    } else {
        executor
            .start_agent(
                &component.id,
                agent_key!("StreamingRpcTarget", "interrupt-output"),
            )
            .await?
    };
    let metadata = executor.get_worker_metadata(&agent_id).await?;
    let start = InvocationRequest {
        request: Some(invocation_request::Request::Start(InvocationStart {
            allow_streams: true,
            captured_method_input: None,
            target: Some(crate::agent::id_target(&agent_id)),
            constructor: None,
            component_id: None,
            method_name: Some("produce_then_spin".to_string()),
            input: Some(golem_schema::proto::golem::schema::SchemaValue {
                value: Some(schema_value::Value::RecordValue(RecordValue {
                    fields: vec![golem_schema::proto::golem::schema::SchemaValue {
                        value: Some(schema_value::Value::StreamReference(
                            SchemaValueStreamReference { stream_id: 1 },
                        )),
                    }],
                })),
            }),
            request_key: Some(
                InvocationRequestKey::external(executor.idempotency_scope(), Some(&key)).into(),
            ),
            idempotency_key: Some(key.clone().into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            environment_id: Some(component.environment_id.into()),
            component_owner_account_id: Some(component.account_id.into()),
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
            caller: Some(callers::anonymous().into()),
            ..Default::default()
        })),
    };
    let mut state = InvocationSessionState::default();
    state
        .validate_trusted_request(&start)
        .map_err(anyhow::Error::msg)?;
    let (mut requests, receiver) = mpsc::channel(8);
    requests.send(start.clone()).await?;
    let mut responses = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    tokio::time::timeout(Duration::from_secs(30), async {
        let mut result_seen = false;
        let mut first_item_seen = false;
        let mut accepted = None;
        let mut restarted = false;
        loop {
            let response = responses
                .message()
                .await?
                .ok_or_else(|| anyhow::anyhow!("producer ended before the spin handshake"))?;
            state
                .validate_response(&response)
                .map_err(anyhow::Error::msg)?;
            let next_input = match response.response {
                Some(invocation_response::Response::Accepted(value))
                | Some(invocation_response::Response::Ready(value)) => {
                    accepted = Some(value);
                    None
                }
                Some(invocation_response::Response::Result(_)) => {
                    let acceptance = accepted.as_ref().expect("acceptance before result");
                    if restart_before_input && !restarted {
                        executor.simulated_crash(&agent_id).await?;
                        let resume = InvocationRequest {
                            request: Some(invocation_request::Request::ResumeAttach(
                                ResumeAttach {
                                    idempotency_key: acceptance.idempotency_key,
                                    agent_id: Some(agent_id.agent_id.into()),
                                    environment_id: Some(component.environment_id.into()),
                                    attachment_id: acceptance.attachment_id,
                                    attempt_id: Some(uuid::Uuid::new_v4().into()),
                                    expected_callee_fingerprint: Some(
                                        metadata.fingerprint.0.into(),
                                    ),
                                    expected_epoch: acceptance.epoch,
                                    operation: ResumeOperation::Resume as i32,
                                    cursors: Vec::new(),
                                    auth_ctx: Some(executor.auth_ctx().into()),
                                    caller: Some(callers::anonymous().into()),
                                },
                            )),
                        };
                        state = InvocationSessionState::default();
                        state
                            .validate_trusted_request(&resume)
                            .map_err(anyhow::Error::msg)?;
                        let (resumed_requests, receiver) = mpsc::channel(8);
                        resumed_requests.send(resume).await?;
                        requests = resumed_requests;
                        responses = executor
                            .client
                            .clone()
                            .invoke_agent_session(ReceiverStream::new(receiver))
                            .await?
                            .into_inner();
                        accepted = None;
                        restarted = true;
                        continue;
                    }
                    result_seen = true;
                    Some((0, 7))
                }
                Some(invocation_response::Response::OutputItem(item)) => {
                    assert!(result_seen, "output arrived before the return value");
                    assert_eq!(
                        item.value.unwrap().value,
                        Some(schema_value::Value::U32Value(if first_item_seen {
                            8
                        } else {
                            7
                        }))
                    );
                    if first_item_seen {
                        return Ok::<(), anyhow::Error>(());
                    }
                    // A resumed Result can precede reconstruction. Fresh output proves that
                    // the reconstructed producer reached materialization before it may spin.
                    first_item_seen = true;
                    Some((1, 8))
                }
                Some(invocation_response::Response::Finished(_)) => {
                    anyhow::bail!("producer finished before interruption")
                }
                _ => None,
            };
            if let Some((sequence, value)) = next_input {
                let acceptance = accepted.as_ref().expect("acceptance before input");
                let input = acceptance
                    .stream_mappings
                    .iter()
                    .find(|mapping| mapping.transport_stream_id == 1)
                    .expect("input mapping");
                let item = InvocationRequest {
                    request: Some(invocation_request::Request::InputItem(InputStreamItem {
                        transport_stream_id: 1,
                        sequence,
                        payload: Some(input_stream_item::Payload::Value(
                            SchemaValue::U32(value)
                                .try_into()
                                .map_err(anyhow::Error::msg)?,
                        )),
                        durable_stream_id: input
                            .handle
                            .as_ref()
                            .and_then(|handle| handle.stream_id),
                        epoch: acceptance.epoch,
                    })),
                };
                state
                    .validate_trusted_request(&item)
                    .map_err(anyhow::Error::msg)?;
                requests.send(item).await?;
            }
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("producer did not complete its post-result spin handshake"))??;

    // The producer now spins without another stream write or cooperative guest wait.
    tokio::time::timeout(Duration::from_secs(5), executor.interrupt(&agent_id))
        .await
        .map_err(|_| anyhow::anyhow!("post-result interruption was not acknowledged"))??;
    assert_eq!(
        executor.get_worker_metadata(&agent_id).await?.status,
        AgentStatus::Interrupted
    );
    let oplog = executor.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
    assert!(
        oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Interrupted(_)))
    );
    assert!(
        !oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Error(_))),
        "interruption must not become an invocation error or retry"
    );
    assert_interrupted_transport_closed(&mut responses, &mut state).await?;
    drop(requests);
    drop(responses);
    assert_failed_redispatch(&executor, start).await?;
    let method_starts = executor
        .get_oplog(&agent_id, OplogIndex::INITIAL)
        .await?
        .into_iter()
        .filter(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::AgentInvocationStarted(started)
                    if matches!(
                        &started.invocation,
                        PublicAgentInvocation::AgentMethodInvocation(method)
                            if method.method_name == "produce_then_spin"
                    )
            )
        })
        .count();
    assert_eq!(
        method_starts, 1,
        "redispatch restarted the interrupted producer"
    );
    Ok(())
}

async fn assert_interrupted_transport_closed(
    responses: &mut tonic::Streaming<InvocationResponse>,
    state: &mut InvocationSessionState,
) -> anyhow::Result<()> {
    // Owner retirement does not wait for transport delivery. Durable interruption and
    // same-key redispatch are checked separately from this disposable attachment.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let response = match responses.message().await {
                Ok(Some(response)) => response,
                Ok(None) => return Ok(()),
                Err(error)
                    if matches!(
                        error.code(),
                        tonic::Code::Cancelled | tonic::Code::Unavailable
                    ) =>
                {
                    return Ok(());
                }
                Err(error) => return Err(error.into()),
            };
            state
                .validate_response(&response)
                .map_err(anyhow::Error::msg)?;
            if let Some(invocation_response::Response::Finished(finished)) = response.response {
                let Some(invocation_session_completion::Outcome::Failure(failure)) =
                    finished.outcome
                else {
                    anyhow::bail!("interrupted producer completed successfully");
                };
                assert_ne!(failure.kind, InvocationFailureKind::Protocol as i32);
                return Ok(());
            }
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("interrupted transport remained open"))?
}

async fn assert_failed_redispatch(
    executor: &TestWorkerExecutor,
    mut start: InvocationRequest,
) -> anyhow::Result<String> {
    let Some(invocation_request::Request::Start(request)) = start.request.as_mut() else {
        unreachable!("redispatch requires the original Start");
    };
    request.attempt_id = Some(uuid::Uuid::new_v4().into());
    let mut state = InvocationSessionState::default();
    state
        .validate_trusted_request(&start)
        .map_err(anyhow::Error::msg)?;
    let (requests, receiver) = mpsc::channel(1);
    requests.send(start).await?;
    let mut responses = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let failure = tokio::time::timeout(Duration::from_secs(10), async {
        let failure = loop {
            let response = responses
                .message()
                .await?
                .ok_or_else(|| anyhow::anyhow!("same-key redispatch closed without a terminal"))?;
            state
                .validate_response(&response)
                .map_err(anyhow::Error::msg)?;
            match response.response {
                Some(invocation_response::Response::Finished(finished)) => {
                    let Some(invocation_session_completion::Outcome::Failure(failure)) =
                        finished.outcome
                    else {
                        anyhow::bail!("same-key redispatch completed successfully");
                    };
                    assert_ne!(failure.kind, InvocationFailureKind::Protocol as i32);
                    break failure.message;
                }
                Some(invocation_response::Response::Rejected(rejected)) => break rejected.error,
                _ => {}
            }
        };
        assert!(state.is_complete());
        Ok::<_, anyhow::Error>(failure)
    })
    .await
    .map_err(|_| anyhow::anyhow!("same-key redispatch did not terminalize"))??;
    drop(requests);
    Ok(failure)
}

#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn stream_local_output_failure_does_not_fail_sibling_or_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let agent_id = agent_key!("StreamingRpcTarget", "stream-local-sibling-error");
    let worker_agent_id = executor.start_agent(&component.id, agent_id).await?;
    let metadata = executor.get_worker_metadata(&worker_agent_id).await?;
    let (_, input) = data_value!().into_parts();
    let start_key = IdempotencyKey::fresh();
    let start = InvocationRequest {
        request: Some(invocation_request::Request::Start(InvocationStart {
            allow_streams: true,
            captured_method_input: None,
            target: Some(crate::agent::id_target(&worker_agent_id)),
            constructor: None,
            component_id: None,
            method_name: Some("produce_sibling_error".to_string()),
            input: Some(input.try_into().map_err(anyhow::Error::msg)?),
            request_key: Some(
                InvocationRequestKey::external(executor.idempotency_scope(), Some(&start_key))
                    .into(),
            ),
            idempotency_key: Some(start_key.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            environment_id: Some(component.environment_id.into()),
            component_owner_account_id: Some(component.account_id.into()),
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
            freshness_disposition:
                golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
                    as i32,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
            caller: Some(callers::anonymous().into()),
            ..Default::default()
        })),
    };
    let mut state = InvocationSessionState::default();
    state
        .validate_trusted_request(&start)
        .map_err(anyhow::Error::msg)?;
    let (requests, receiver) = mpsc::channel(8);
    requests.send(start).await?;
    let mut responses = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let mut mapped_outputs = 0;
    let mut output_items = 0;
    let mut output_errors = 0;
    let mut output_ends = 0;
    let mut finished_successfully = false;

    while let Some(response) = responses.message().await? {
        state
            .validate_response(&response)
            .map_err(anyhow::Error::msg)?;
        match response.response {
            Some(invocation_response::Response::Accepted(_))
            | Some(invocation_response::Response::Ready(_)) => {}
            Some(invocation_response::Response::Result(result)) => {
                mapped_outputs = result.new_stream_mappings.len();
            }
            Some(invocation_response::Response::OutputItem(_)) => output_items += 1,
            Some(invocation_response::Response::StreamEnd(end)) => {
                match end.outcome.and_then(|outcome| outcome.terminal) {
                    Some(stream_terminal::Terminal::Failed(_)) => output_errors += 1,
                    Some(stream_terminal::Terminal::Finished(_)) => output_ends += 1,
                    other => anyhow::bail!("unexpected output terminal: {other:?}"),
                }
            }
            Some(invocation_response::Response::Finished(finished)) => {
                finished_successfully = matches!(
                    finished.outcome,
                    Some(invocation_session_completion::Outcome::Success(_))
                );
            }
            Some(invocation_response::Response::Rejected(rejected)) => {
                anyhow::bail!("invocation rejected: {}", rejected.error)
            }
            Some(other) => anyhow::bail!("unexpected durable output response: {other:?}"),
            None => anyhow::bail!("empty durable output response"),
        }
    }

    assert!(state.is_complete());
    assert_eq!(mapped_outputs, 2);
    assert_eq!(output_items, 65);
    assert_eq!(output_errors, 1);
    assert_eq!(output_ends, 1);
    assert!(finished_successfully);
    Ok(())
}

#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn streaming_output_retains_invocation_context_during_live_and_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let mut executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let caller = agent_key!("StreamingRpcCaller", "stream-context-lifetime");
    let target = agent_key!("StreamingRpcTarget", "stream-context-lifetime");
    let target_worker = executor.start_agent(&component.id, target.clone()).await?;
    let mut previous_span_id = None;

    for attempt in 0..2 {
        let gate = executor
            .invoke_and_await_agent(&component, &target, "create_output_gate", data_value!())
            .await?
            .into_typed::<PromiseId>()?;
        let checkpoint = executor.oplog_max_index(&target_worker).await?;
        let collect = executor.invoke_and_await_agent(
            &component,
            &caller,
            "collect_context_stream",
            data_value!(gate.clone()),
        );
        let release = async {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let oplog = executor.get_oplog(&target_worker, checkpoint).await?;
                    if oplog
                        .iter()
                        .any(|entry| matches!(entry.entry, PublicOplogEntry::StreamItems(_)))
                    {
                        return Ok::<_, anyhow::Error>(());
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .map_err(|_| anyhow::anyhow!("producer did not persist its first output item"))??;
            executor
                .complete_promise(&executor.context.default_environment_id, &gate, Vec::new())
                .await
        };
        let (result, released) = tokio::join!(collect, release);
        released?;
        let snapshots = result?.into_typed::<Vec<(String, String, String)>>()?;
        assert_eq!(snapshots.len(), 4);
        assert_eq!(snapshots[0].2, "invoke-exported-function");
        assert_eq!(
            snapshots[1], snapshots[0],
            "context changed after guest return"
        );
        assert_eq!(snapshots[2].0, snapshots[0].0);
        assert_ne!(snapshots[2].1, snapshots[0].1);
        assert_eq!(snapshots[2].2, "stream-child");
        assert_eq!(
            snapshots[3], snapshots[0],
            "finishing the child lost its parent"
        );
        assert_ne!(previous_span_id.as_ref(), Some(&snapshots[0].1));
        previous_span_id = Some(snapshots[0].1.clone());

        // A subsequent scalar invocation also joins the producer's completion bookkeeping.
        executor
            .invoke_and_await_agent(&component, &target, "noop", data_value!())
            .await?;
        let oplog = executor
            .get_oplog(&target_worker, OplogIndex::INITIAL)
            .await?;
        assert!(
            !oplog
                .iter()
                .any(|entry| matches!(entry.entry, PublicOplogEntry::Error(_)))
        );
        assert_eq!(
            oplog
                .iter()
                .filter(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_)))
                .count(),
            1 + 3 * (attempt + 1),
            "initialization and each gate/stream/scalar invocation finish exactly once"
        );
        if attempt == 0 {
            executor.shutdown_and_wait_for_invocation_loops().await?;
            drop(executor);
            executor = start(deps, &context).await?;
        }
    }
    Ok(())
}

#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn durable_streaming_output_recovers_after_executor_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    streaming_output_resume_restores_exact_cursors(last_unique_id, deps, agent_rpc_rust, true).await
}

#[test]
#[timeout("2 minutes")]
async fn streaming_sync_rpc_embeds_span_close_in_end(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let caller = agent_key!("StreamingRpcCaller", "embedded-span-terminal");
    let caller_worker = executor.start_agent(&component.id, caller.clone()).await?;

    assert_eq!(
        executor
            .invoke_and_await_agent(
                &component,
                &caller,
                "streaming_increment",
                data_value!(true),
            )
            .await?
            .into_typed::<Vec<u64>>()?,
        vec![1]
    );

    let oplog = executor
        .get_oplog(&caller_worker, OplogIndex::INITIAL)
        .await?;
    assert_converted_rpc_span_lifecycle(&oplog, 1);
    drop(executor);
    let executor = start(deps, &context).await?;
    assert_eq!(
        executor
            .invoke_and_await_agent(
                &component,
                &caller,
                "streaming_increment",
                data_value!(true)
            )
            .await?
            .into_typed::<Vec<u64>>()?,
        vec![2]
    );
    let oplog = executor
        .get_oplog(&caller_worker, OplogIndex::INITIAL)
        .await?;
    assert_converted_rpc_span_lifecycle(&oplog, 2);
    Ok(())
}

#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn resident_ephemeral_streaming_output_resume_restores_cursors_without_duplicates(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    streaming_output_resume_restores_exact_cursors(last_unique_id, deps, agent_rpc_rust, false)
        .await
}

#[test]
#[timeout("3 minutes")]
async fn cancelled_stream_read_retains_recorded_positive_delivery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    for (crash, after_delivery, pending) in [
        (false, false, false),
        (true, false, false),
        (true, true, false),
        (false, false, true),
        (true, false, true),
        (true, true, true),
    ] {
        let name = format!("cancelled-read-{crash}-{after_delivery}-{pending}");
        let target_id = agent_key!("StreamingRpcTarget", name.clone());
        executor
            .start_agent(&component.id, target_id.clone())
            .await?;
        let source_gate = executor
            .invoke_and_await_agent(&component, &target_id, "create_output_gate", data_value!())
            .await?
            .into_typed::<PromiseId>()?;
        let caller_id = agent_key!("StreamingRpcCaller", name);
        let worker = executor
            .start_agent(&component.id, caller_id.clone())
            .await?;
        let resume_gate = executor
            .invoke_and_await_agent(&component, &caller_id, "create_input_gate", data_value!())
            .await?
            .into_typed::<PromiseId>()?;
        let pending_gate = if pending {
            Some(
                executor
                    .invoke_and_await_agent(
                        &component,
                        &caller_id,
                        "create_input_gate",
                        data_value!(),
                    )
                    .await?
                    .into_typed::<PromiseId>()?,
            )
        } else {
            None
        };
        let mut output = executor.capture_output(&worker).await?;
        let invocation = executor.invoke_and_await_agent(
            &component,
            &caller_id,
            "recover_cancelled_output",
            data_value!(
                source_gate.clone(),
                resume_gate.clone(),
                after_delivery,
                pending_gate.clone()
            ),
        );
        tokio::pin!(invocation);
        let checkpoint = async {
            loop {
                let event = output
                    .recv()
                    .await
                    .expect("caller output ended before cancellation");
                if let Some(golem_api_grpc::proto::golem::worker::log_event::Event::Log(log)) =
                    event.event
                {
                    if log.message.ends_with(": native read pending") {
                        executor
                            .complete_promise(
                                &executor.context.default_environment_id,
                                pending_gate.as_ref().unwrap(),
                                vec![],
                            )
                            .await?;
                    }
                    if log.message.ends_with(": native reads cancelled") {
                        break;
                    }
                }
            }
            if after_delivery {
                executor
                    .complete_promise(
                        &executor.context.default_environment_id,
                        &source_gate,
                        vec![],
                    )
                    .await?;
            }
            loop {
                let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
                let records = entries
                    .iter()
                    .filter_map(|entry| match &entry.entry {
                        PublicOplogEntry::StreamSession(session) => {
                            Some(StreamSessionRecord::from_value(session.record.value()).unwrap())
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                let deliveries = records
                    .iter()
                    .filter(|record| matches!(record, StreamSessionRecord::ConsumerItemValue(_)))
                    .count();
                let waiting = entries.iter().any(|entry| {
                    matches!(&entry.entry, PublicOplogEntry::Start(start)
                        if start.function_name == "golem::api::get_promise_result")
                });
                if waiting && deliveries == if after_delivery { 2 } else { 1 } {
                    return Ok::<(), anyhow::Error>(());
                }
                tokio::task::yield_now().await;
            }
        };
        tokio::select! {
            result = invocation.as_mut() => panic!("retention settled before crash: {result:?}"),
            checkpoint = tokio::time::timeout(Duration::from_secs(30), checkpoint) => checkpoint??,
        }
        let loads = executor.instance_load_count(&worker.agent_id);
        if crash {
            executor.simulated_crash(&worker).await?;
        }
        executor
            .complete_promise(
                &executor.context.default_environment_id,
                &resume_gate,
                vec![],
            )
            .await?;
        if !after_delivery {
            executor
                .complete_promise(
                    &executor.context.default_environment_id,
                    &source_gate,
                    vec![],
                )
                .await?;
        }
        let values = tokio::time::timeout(Duration::from_secs(30), invocation.as_mut())
            .await??
            .into_typed::<Vec<u32>>()?;
        assert_eq!(values, [17, 20, 23, 26, 29, 32, 35]);
        if crash {
            assert!(executor.instance_load_count(&worker.agent_id) > loads);
        }
        let records = executor
            .get_oplog(&worker, OplogIndex::INITIAL)
            .await?
            .into_iter()
            .filter_map(|entry| match entry.entry {
                PublicOplogEntry::StreamSession(session) => {
                    Some(StreamSessionRecord::from_value(session.record.value()).unwrap())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        let ordinals = records
            .iter()
            .filter_map(|record| match record {
                StreamSessionRecord::ConsumerItemValue(record) => {
                    Some(record.consumer_read_ordinal)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(ordinals, [0, 1, 2, 3, 4, 5, 6]);
        let terminal_ordinals = records
            .iter()
            .filter_map(|record| match record {
                StreamSessionRecord::ConsumerTerminal(record) => Some(record.consumer_read_ordinal),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(terminal_ordinals, [7]);
        executor.delete_worker(&worker).await?;
    }
    Ok(())
}

#[test]
#[timeout("3 minutes")]
async fn cancelling_ready_stream_read_survives_store_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    for (crash, before_cancel) in [(false, false), (true, false), (true, true)] {
        let name = format!("ready-cancellation-{crash}-{before_cancel}");
        let target_id = agent_key!("StreamingRpcTarget", name.clone());
        executor
            .start_agent(&component.id, target_id.clone())
            .await?;
        let source_gate = executor
            .invoke_and_await_agent(&component, &target_id, "create_output_gate", data_value!())
            .await?
            .into_typed::<PromiseId>()?;
        let caller_id = agent_key!("StreamingRpcCaller", name);
        let worker = executor
            .start_agent(&component.id, caller_id.clone())
            .await?;
        let cancel_gate = executor
            .invoke_and_await_agent(&component, &caller_id, "create_input_gate", data_value!())
            .await?
            .into_typed::<PromiseId>()?;
        let resume_gate = executor
            .invoke_and_await_agent(&component, &caller_id, "create_input_gate", data_value!())
            .await?
            .into_typed::<PromiseId>()?;
        let loads = executor.instance_load_count(&worker.agent_id);
        let invocation = executor.invoke_and_await_agent(
            &component,
            &caller_id,
            "recover_ready_output",
            data_value!(
                source_gate.clone(),
                cancel_gate.clone(),
                resume_gate.clone()
            ),
        );
        tokio::pin!(invocation);
        let checkpoint = async {
            for phase in 0..3 {
                loop {
                    let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
                    let reads = entries.iter().filter(|entry| {
                        matches!(&entry.entry, PublicOplogEntry::StreamSession(session)
                            if matches!(StreamSessionRecord::from_value(session.record.value()).unwrap(),
                                StreamSessionRecord::ConsumerItemValue(_)))
                    }).count();
                    let waits = entries
                        .iter()
                        .filter(|entry| {
                            matches!(&entry.entry, PublicOplogEntry::Start(start)
                            if start.function_name == "golem::api::get_promise_result")
                        })
                        .count();
                    if reads == if phase == 0 { 1 } else { 2 }
                        && waits == if phase == 2 { 2 } else { 1 }
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                if phase == 0 {
                    executor
                        .complete_promise(
                            &executor.context.default_environment_id,
                            &source_gate,
                            vec![],
                        )
                        .await?;
                } else if phase == 1 {
                    if before_cancel {
                        executor.commit_oplog(&worker.agent_id).await?;
                        executor.simulated_crash(&worker).await?;
                    }
                    executor
                        .complete_promise(
                            &executor.context.default_environment_id,
                            &cancel_gate,
                            vec![],
                        )
                        .await?;
                }
            }
            executor.commit_oplog(&worker.agent_id).await?;
            Ok::<(), anyhow::Error>(())
        };
        tokio::select! {
            result = invocation.as_mut() => panic!("ready cancellation settled before checkpoint: {result:?}"),
            checkpoint = tokio::time::timeout(Duration::from_secs(30), checkpoint) => checkpoint??,
        }
        let before = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let promise_start = before
            .iter()
            .find_map(|entry| {
                matches!(&entry.entry, PublicOplogEntry::Start(start)
                if start.function_name == "golem::api::get_promise_result")
                .then_some(entry.oplog_index)
            })
            .expect("cancellation promise Start");
        let promise_delivery = before
            .iter()
            .find_map(|entry| {
                matches!(&entry.entry, PublicOplogEntry::CompletionDelivered(delivered)
                if delivered.start_index == promise_start)
                .then_some(entry.oplog_index)
            })
            .expect("cancellation promise delivery");
        let read_observation = before.iter().find_map(|entry| {
            matches!(&entry.entry, PublicOplogEntry::StreamSession(session)
                if matches!(StreamSessionRecord::from_value(session.record.value()).unwrap(),
                    StreamSessionRecord::ConsumerItemValue(record) if record.consumer_read_ordinal == 1))
                .then_some(entry.oplog_index)
        }).expect("ready read observation");
        assert!(promise_start < read_observation);
        assert!(read_observation < promise_delivery);
        eprintln!(
            "ready cancellation crash={crash} before_cancel={before_cancel}: promise Start {promise_start}, read observation {read_observation}, promise delivery {promise_delivery}"
        );
        if crash && !before_cancel {
            executor.simulated_crash(&worker).await?;
        }
        executor
            .complete_promise(
                &executor.context.default_environment_id,
                &resume_gate,
                vec![],
            )
            .await?;
        let values = tokio::time::timeout(Duration::from_secs(30), invocation.as_mut())
            .await??
            .into_typed::<Vec<u32>>()?;
        assert_eq!(values, [17, 20, 23, 26, 29, 32, 35]);
        if crash {
            assert!(executor.instance_load_count(&worker.agent_id) > loads);
        }
        let entries = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let ordinals = entries
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::StreamSession(session) => {
                    match StreamSessionRecord::from_value(session.record.value()).unwrap() {
                        StreamSessionRecord::ConsumerItemValue(record) => {
                            Some(record.consumer_read_ordinal)
                        }
                        _ => None,
                    }
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(ordinals, [0, 1, 2, 3, 4, 5, 6]);
        let terminals = entries
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::StreamSession(session) => {
                    match StreamSessionRecord::from_value(session.record.value()).unwrap() {
                        StreamSessionRecord::ConsumerTerminal(record) => {
                            Some(record.consumer_read_ordinal)
                        }
                        _ => None,
                    }
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(terminals, [7]);
        executor.delete_worker(&worker).await?;
    }
    Ok(())
}

async fn streaming_output_resume_restores_exact_cursors(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_rpc_rust: &PrecompiledComponent,
    restart_executor: bool,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let overrides = TestExecutorOverrides {
        configure: Some(Arc::new(move |config| {
            // Ephemeral results have no catch-up index; evict history only for durable recovery.
            if restart_executor {
                config.invocation_results.recent_capacity = 0;
                config.invocation_results.bloom_bits = 1;
                config.invocation_results.bloom_hashes = 1;
            }
            // Keep the promise gate valid beyond this test's two-minute deadline.
            config.suspend.ephemeral_max_sleep = Duration::from_secs(180);
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let idempotency_key = IdempotencyKey::fresh();
    let (worker_agent_id, method_name, input, mut gate) = if restart_executor {
        let agent_id = agent_key!("StreamingRpcTarget", "output-restart");
        let worker_agent_id = executor
            .start_agent(&component.id, agent_id.clone())
            .await?;
        let gate = executor
            .invoke_and_await_agent(&component, &agent_id, "create_output_gate", data_value!())
            .await?
            .into_typed::<PromiseId>()?;
        (
            worker_agent_id,
            "produce_gated_siblings",
            data_value!(gate.clone()),
            Some(gate),
        )
    } else {
        let logical = agent_key!("EphemeralStreamingRpcTarget", "resident-output-resume");
        let final_agent_id = crate::agent::ephemeral_agent_id(
            &executor,
            component.environment_id,
            &logical,
            &idempotency_key,
            "produce_gated_siblings",
        );
        crate::agent::create_unkeyed_agent_at(&executor, &component, &logical, &final_agent_id)
            .await?;
        (
            final_agent_id,
            "produce_gated_siblings",
            data_value!(),
            None,
        )
    };
    let metadata = executor.get_worker_metadata(&worker_agent_id).await?;
    let (_, input) = input.into_parts();
    let start_request = InvocationRequest {
        request: Some(invocation_request::Request::Start(InvocationStart {
            allow_streams: true,
            captured_method_input: None,
            target: Some(crate::agent::id_target(&worker_agent_id)),
            constructor: None,
            component_id: None,
            method_name: Some(method_name.to_string()),
            input: Some(input.try_into().map_err(anyhow::Error::msg)?),
            request_key: Some(
                InvocationRequestKey::external(
                    executor.idempotency_scope(),
                    Some(&idempotency_key),
                )
                .into(),
            ),
            idempotency_key: Some(idempotency_key.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            environment_id: Some(component.environment_id.into()),
            component_owner_account_id: Some(component.account_id.into()),
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
            freshness_disposition:
                golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
                    as i32,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
            caller: Some(callers::anonymous().into()),
            ..Default::default()
        })),
    };
    let mut first_state = InvocationSessionState::default();
    first_state
        .validate_trusted_request(&start_request)
        .map_err(anyhow::Error::msg)?;
    let (requests, receiver) = mpsc::channel(1);
    requests.send(start_request.clone()).await?;
    let mut responses = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let accepted = responses
        .message()
        .await?
        .ok_or_else(|| anyhow::anyhow!("streaming output ended before acceptance"))?;
    first_state
        .validate_response(&accepted)
        .map_err(anyhow::Error::msg)?;
    let accepted = match accepted.response {
        Some(invocation_response::Response::Accepted(accepted)) => accepted,
        other => anyhow::bail!("expected durable output acceptance, got {other:?}"),
    };
    let accepted =
        await_session_readiness(&mut responses, Some(&mut first_state), accepted).await?;
    let mut observed_output_items = 0;
    let mut cursors = BTreeMap::new();
    let mut observed_values = BTreeMap::<u64, Vec<SchemaValue>>::new();
    let mut observed_offsets = BTreeMap::<u64, BTreeSet<Vec<u8>>>::new();
    while observed_output_items < 10 {
        let response = responses
            .message()
            .await?
            .ok_or_else(|| anyhow::anyhow!("streaming output ended before cursor checkpoint"))?;
        first_state
            .validate_response(&response)
            .map_err(anyhow::Error::msg)?;
        if !restart_executor
            && let Some(invocation_response::Response::Result(result)) = &response.response
        {
            let value = match &result.result {
                Some(invocation_session_result::Result::MethodResult(value)) => value,
                other => anyhow::bail!("expected gated sibling result, got {other:?}"),
            };
            let Some(schema_value::Value::TupleValue(tuple)) = &value.value else {
                anyhow::bail!("expected gate and sibling tuple");
            };
            let gate_value =
                SchemaValue::try_from(tuple.elements[0].clone()).map_err(anyhow::Error::msg)?;
            let promise = PromiseId::from_value(&gate_value)?;
            assert_eq!(promise.agent_id, worker_agent_id.agent_id);
            gate = Some(promise);
        }
        if let Some(invocation_response::Response::OutputItem(item)) = response.response {
            let value = item
                .value
                .ok_or_else(|| anyhow::anyhow!("durable output item omitted its value"))?
                .try_into()
                .map_err(anyhow::Error::msg)?;
            assert!(
                observed_offsets
                    .entry(item.transport_stream_id)
                    .or_default()
                    .insert(item.durable_offset.clone()),
                "duplicate offset before resume"
            );
            observed_values
                .entry(item.transport_stream_id)
                .or_default()
                .push(value);
            let stream_id = item
                .durable_stream_id
                .ok_or_else(|| anyhow::anyhow!("durable output item omitted its stream ID"))?;
            cursors.insert(
                (stream_id.high_bits, stream_id.low_bits),
                StreamCursor {
                    stream_id: Some(stream_id),
                    last_observed_offset: Some(item.durable_offset),
                },
            );
            observed_output_items += 1;
        }
    }
    let gate = gate.ok_or_else(|| anyhow::anyhow!("streaming output omitted its promise gate"))?;
    if restart_executor {
        let entries = executor.stored_oplog(&worker_agent_id.agent_id).await;
        let returned = entries
            .iter()
            .filter_map(|entry| match entry {
                OplogEntry::AgentInvocationReturned {
                    invocation_id,
                    method_name: Some(method),
                    ..
                } if method == method_name => Some(*invocation_id),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            returned.len(),
            1,
            "the gated output has one authoritative early result"
        );
        assert!(!entries.iter().any(|entry| matches!(entry,
            OplogEntry::AgentInvocationFinished { invocation_id, .. } if *invocation_id == returned[0]
        )), "the early result must precede the terminal while outputs are open");
        let public = executor
            .get_oplog(&worker_agent_id, OplogIndex::INITIAL)
            .await?;
        assert!(!public.iter().any(|entry| matches!(&entry.entry,
            PublicOplogEntry::StreamSession(record)
                if matches!(StreamSessionRecord::from_value(record.record.value()), Ok(StreamSessionRecord::RemoteResult(_)))
        )), "the callee writes no session result copy");
    }
    if restart_executor {
        executor.shutdown_and_wait_for_invocation_loops().await?;
    }
    drop(requests);
    drop(responses);
    let executor = if restart_executor {
        drop(executor);
        start_with_overrides(deps, &context, overrides).await?
    } else {
        executor
    };
    if !restart_executor {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if executor
                    .get_oplog(&worker_agent_id, OplogIndex::INITIAL)
                    .await?
                    .into_iter()
                    .any(|entry| {
                        matches!(
                            entry.entry,
                            PublicOplogEntry::StreamSession(session)
                                if matches!(
                                    StreamSessionRecord::from_value(session.record.value()),
                                    Ok(StreamSessionRecord::Detached(record))
                                        if record.epoch == accepted.epoch
                                )
                        )
                    })
                {
                    return Ok::<(), anyhow::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("ephemeral output session did not detach before resume"))??;
        assert!(
            executor
                .worker_is_loaded(&OwnedAgentId::new(
                    context.default_environment_id,
                    &worker_agent_id.agent_id
                ))
                .await,
            "the gated ephemeral invocation must still be resident before resume"
        );
        let oplog = executor
            .get_oplog(&worker_agent_id, OplogIndex::INITIAL)
            .await?;
        assert!(
            !oplog.into_iter().any(|entry| matches!(
                entry.entry,
                PublicOplogEntry::StreamSession(session)
                    if matches!(
                        StreamSessionRecord::from_value(session.record.value()),
                        Ok(StreamSessionRecord::Finished(_))
                    )
            )),
            "the gated invocation must remain unfinished until resume acceptance"
        );
        assert_eq!(
            executor
                .get_worker_metadata(&worker_agent_id)
                .await?
                .fingerprint,
            metadata.fingerprint
        );
    }
    let Some(invocation_request::Request::Start(start)) = start_request.request.as_ref() else {
        anyhow::bail!("streaming output request is not Start");
    };
    let resume_request = InvocationRequest {
        request: Some(invocation_request::Request::ResumeAttach(ResumeAttach {
            idempotency_key: accepted.idempotency_key,
            agent_id: if restart_executor {
                crate::agent::start_target_id(start)
            } else {
                accepted.agent_id
            },
            environment_id: start.environment_id,
            attachment_id: accepted.attachment_id,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: start.expected_callee_fingerprint,
            expected_epoch: accepted.epoch,
            operation: if restart_executor {
                ResumeOperation::Takeover
            } else {
                ResumeOperation::Resume
            } as i32,
            cursors: cursors.into_values().collect(),
            auth_ctx: start.auth_ctx.clone(),
            caller: start.caller.clone(),
        })),
    };

    // A resume whose caller differs from the pinned one, here only in its original caller, is
    // refused: no resume replaces the recorded caller.
    let mut changed_caller = golem_common::model::caller::Caller::try_from(
        start
            .caller
            .clone()
            .ok_or_else(|| anyhow::anyhow!("the start names its caller"))?,
    )
    .map_err(anyhow::Error::msg)?;
    changed_caller.original = callers::account_principal(AccountId::new());
    let mut changed_request = resume_request.clone();
    if let Some(invocation_request::Request::ResumeAttach(resume)) =
        changed_request.request.as_mut()
    {
        resume.caller = Some(changed_caller.into());
        resume.attempt_id = Some(uuid::Uuid::new_v4().into());
    }
    let (changed_requests, changed_receiver) = mpsc::channel(1);
    changed_requests.send(changed_request).await?;
    let refusal = match executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(changed_receiver))
        .await
    {
        Err(status) => status.message().to_string(),
        Ok(responses) => {
            let mut responses = responses.into_inner();
            match responses.message().await {
                Err(status) => status.message().to_string(),
                Ok(Some(InvocationResponse {
                    response: Some(invocation_response::Response::Rejected(rejected)),
                })) => rejected.error,
                other => anyhow::bail!("a resume with another caller was not refused: {other:?}"),
            }
        }
    };
    assert!(
        refusal.contains("resume identity differs from the pinned caller"),
        "{refusal}"
    );
    drop(changed_requests);

    let mut recovered_state = InvocationSessionState::default();
    recovered_state
        .validate_trusted_request(&resume_request)
        .map_err(anyhow::Error::msg)?;
    let (requests, receiver) = mpsc::channel(1);
    requests.send(resume_request).await?;
    let mut responses = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let mut mapped_outputs = 0;
    let mut output_items = 0;
    let mut output_ends = 0;
    let mut finished_successfully = false;
    while let Some(response) = responses.message().await? {
        recovered_state
            .validate_response(&response)
            .map_err(anyhow::Error::msg)?;
        match response.response {
            Some(invocation_response::Response::Accepted(resumed)) => {
                assert_eq!(resumed.epoch, accepted.epoch + 1);
                executor
                    .complete_promise(&executor.context.default_environment_id, &gate, Vec::new())
                    .await?;
            }
            Some(invocation_response::Response::Result(result)) => {
                mapped_outputs = result.new_stream_mappings.len();
            }
            Some(invocation_response::Response::OutputItem(item)) => {
                let value = item
                    .value
                    .ok_or_else(|| anyhow::anyhow!("resumed output item omitted its value"))?
                    .try_into()
                    .map_err(anyhow::Error::msg)?;
                assert!(
                    observed_offsets
                        .entry(item.transport_stream_id)
                        .or_default()
                        .insert(item.durable_offset),
                    "resume redelivered an observed durable offset"
                );
                observed_values
                    .entry(item.transport_stream_id)
                    .or_default()
                    .push(value);
                output_items += 1;
            }
            Some(invocation_response::Response::StreamEnd(end)) => {
                assert!(matches!(
                    end.outcome.and_then(|outcome| outcome.terminal),
                    Some(stream_terminal::Terminal::Finished(_))
                ));
                output_ends += 1;
            }
            Some(invocation_response::Response::Finished(finished)) => {
                finished_successfully = matches!(
                    finished.outcome,
                    Some(invocation_session_completion::Outcome::Success(_))
                );
            }
            Some(invocation_response::Response::Rejected(rejected)) => {
                anyhow::bail!("recovered invocation rejected: {}", rejected.error)
            }
            Some(other) => anyhow::bail!("unexpected recovered output response: {other:?}"),
            None => anyhow::bail!("empty recovered output response"),
        }
    }
    assert!(recovered_state.is_complete());
    assert_eq!(mapped_outputs, 2);
    assert_eq!(output_items, 66 - observed_output_items);
    assert_eq!(output_ends, 2);
    assert!(finished_successfully);
    let mut actual_stream_values: Vec<Vec<SchemaValue>> = observed_values.into_values().collect();
    actual_stream_values.sort_by_key(Vec::len);
    assert_eq!(
        actual_stream_values,
        vec![
            vec![
                SchemaValue::String("a".into()),
                SchemaValue::String("b".into())
            ],
            (0..64).map(SchemaValue::U32).collect(),
        ],
        "resume must deliver every exact sibling value once"
    );
    if restart_executor {
        let entries = executor.stored_oplog(&worker_agent_id.agent_id).await;
        let returned = entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| match entry {
                OplogEntry::AgentInvocationReturned {
                    invocation_id,
                    method_name: Some(method),
                    ..
                } if method == method_name => {
                    Some((OplogIndex::from_u64(index as u64 + 1), *invocation_id))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            returned.len(),
            1,
            "restart must not write another returned value"
        );
        assert_eq!(entries.iter().filter(|entry| matches!(entry,
            OplogEntry::AgentInvocationFinished { invocation_id, result: golem_common::model::oplog::FinishedResult::Returned(index), .. }
                if *invocation_id == returned[0].1 && *index == returned[0].0
        )).count(), 1, "the terminal must refer to the original return");
        return Ok(());
    }
    let final_agent_id = OwnedAgentId::new(
        component.environment_id,
        &AgentId::try_from(
            accepted
                .agent_id
                .ok_or_else(|| anyhow::anyhow!("ephemeral acceptance omitted final agent ID"))?,
        )
        .map_err(anyhow::Error::msg)?,
    );
    let starts = executor
        .get_oplog(&final_agent_id, OplogIndex::INITIAL)
        .await?
        .into_iter()
        .filter(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
        .count();
    assert_eq!(
        starts, 2,
        "expected initialization plus one method start; ResumeAttach must not execute again"
    );
    Ok(())
}

#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn concurrently_deleting_attached_stream_consumer_and_producer_succeeds(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let name = format!("concurrent-stream-delete-{}", uuid::Uuid::new_v4());
    let caller = agent_key!("StreamingRpcCaller", name.clone());
    let producer = agent_key!("StreamingRpcTarget", name);

    executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "benchmark_producer",
            data_value!(1u32, 4096u32),
        )
        .await?;

    let caller_id = crate::agent::keyed_agent_id(component.environment_id, &caller);
    let producer_id = crate::agent::keyed_agent_id(component.environment_id, &producer);
    let (caller_deleted, producer_deleted) = tokio::join!(
        executor.delete_worker(&caller_id),
        executor.delete_worker(&producer_id),
    );
    caller_deleted?;
    producer_deleted?;
    Ok(())
}

#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn deleting_stream_consumer_after_its_producer_succeeds(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let name = format!("sequential-stream-delete-{}", uuid::Uuid::new_v4());
    let caller = agent_key!("StreamingRpcCaller", name.clone());
    let producer = agent_key!("StreamingRpcTarget", name);

    executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "benchmark_producer",
            data_value!(1u32, 4096u32),
        )
        .await?;

    let caller_id = crate::agent::keyed_agent_id(component.environment_id, &caller);
    let producer_id = crate::agent::keyed_agent_id(component.environment_id, &producer);
    executor.delete_worker(&producer_id).await?;
    executor.delete_worker(&caller_id).await?;
    Ok(())
}

#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn active_ephemeral_compute_interrupt_same_key_does_not_restart_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let logical_agent_id = agent_key!("EphemeralStreamingRpcTarget", "interrupt-spin");
    let idempotency_key = IdempotencyKey::fresh();
    let final_agent_id = crate::agent::ephemeral_agent_id(
        &executor,
        component.environment_id,
        &logical_agent_id,
        &idempotency_key,
        "spin",
    );
    crate::agent::create_unkeyed_agent_at(
        &executor,
        &component,
        &logical_agent_id,
        &final_agent_id,
    )
    .await?;

    let invocation_executor = executor.clone();
    let invocation_component = component.clone();
    let invocation_agent_id = logical_agent_id.clone();
    let invocation_key = idempotency_key.clone();
    let invocation = tokio::spawn(async move {
        invocation_executor
            .invoke_and_await_agent_with_key(
                &invocation_component,
                &invocation_agent_id,
                &invocation_key,
                "spin",
                data_value!(),
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if executor
                .get_oplog(&final_agent_id, OplogIndex::INITIAL)
                .await?
                .into_iter()
                .any(|entry| {
                    matches!(
                        &entry.entry,
                        PublicOplogEntry::AgentInvocationStarted(started)
                            if matches!(
                                &started.invocation,
                                PublicAgentInvocation::AgentMethodInvocation(method)
                                    if method.method_name == "spin"
                            )
                    )
                })
            {
                return Ok::<(), anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("spin did not reach its method-start marker"))??;
    executor.interrupt(&final_agent_id).await?;
    let first = tokio::time::timeout(Duration::from_secs(10), invocation)
        .await
        .map_err(|_| {
            anyhow::anyhow!("active ephemeral invocation did not observe interruption")
        })??;
    assert!(first.is_err(), "interrupted compute unexpectedly succeeded");

    let redispatch = executor
        .invoke_and_await_agent_with_key(
            &component,
            &logical_agent_id,
            &idempotency_key,
            "spin",
            data_value!(),
        )
        .await;
    assert!(
        redispatch.is_err(),
        "same-key redispatch restarted interrupted ephemeral compute"
    );
    assert_eq!(
        executor
            .get_oplog(&final_agent_id, OplogIndex::INITIAL)
            .await?
            .into_iter()
            .filter(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::AgentInvocationStarted(started)
                    if matches!(
                        &started.invocation,
                        PublicAgentInvocation::AgentMethodInvocation(method)
                            if method.method_name == "spin"
                    )
            ))
            .count(),
        1,
        "same-key redispatch must not start a second method invocation"
    );
    Ok(())
}

#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn pending_ephemeral_interrupt_after_acceptance_prevents_method_start(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;

    let target_key = IdempotencyKey::fresh();
    let target_logical = agent_key!("EphemeralStreamingRpcTarget", "pending-cancel-target");
    let target_final = crate::agent::ephemeral_agent_id(
        &executor,
        component.environment_id,
        &target_logical,
        &target_key,
        "spin",
    );

    // An interrupt before the target exists is intentionally a no-op. It must not
    // pre-arm a stop that consumes the later accepted invocation.
    executor.interrupt(&target_final).await?;
    let mut initialization_success =
        executor.gate_next_agent_invocation_success(&target_final.agent_id);
    let (mut state, _frames, mut inbound) = open_invocation_session_with_key(
        &executor,
        &component,
        &target_logical,
        &target_key,
        "spin",
        data_value!(),
    )
    .await?;
    let accepted = tokio::time::timeout(Duration::from_secs(10), inbound.message())
        .await
        .map_err(|_| anyhow::anyhow!("pending invocation was not accepted"))??
        .ok_or_else(|| anyhow::anyhow!("pending invocation ended before acceptance"))?;
    state
        .validate_response(&accepted)
        .map_err(anyhow::Error::msg)?;
    if !matches!(
        accepted.response,
        Some(invocation_response::Response::Accepted(_))
    ) {
        anyhow::bail!("expected pending acceptance after absent interrupt, got {accepted:?}");
    }

    tokio::time::timeout(Duration::from_secs(10), initialization_success.entered())
        .await
        .map_err(|_| anyhow::anyhow!("initialization did not reach its success barrier"))?;
    let active = executor
        .active_agent(&OwnedAgentId::new(
            component.environment_id,
            &target_final.agent_id,
        ))
        .await
        .expect("initialization is resident");
    let execution_status = active.resources().execution_status();
    let interrupt = tokio::spawn({
        let executor = executor.clone();
        let target_final = target_final.clone();
        async move { executor.interrupt(&target_final).await }
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        while !matches!(
            &*execution_status.read().unwrap(),
            golem_worker_executor::model::ExecutionStatus::Interrupting { .. }
        ) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("initialization interrupt was not signalled"))?;
    assert!(
        !interrupt.is_finished(),
        "interrupt acknowledged before initialization settled"
    );
    initialization_success.release();
    tokio::time::timeout(Duration::from_secs(10), interrupt)
        .await
        .map_err(|_| anyhow::anyhow!("initialization interrupt was not acknowledged"))???;
    let finished = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let response = inbound
                .message()
                .await?
                .ok_or_else(|| anyhow::anyhow!("pending invocation closed without a terminal"))?;
            state
                .validate_response(&response)
                .map_err(anyhow::Error::msg)?;
            if let Some(invocation_response::Response::Finished(finished)) = response.response {
                return Ok::<_, anyhow::Error>(finished);
            }
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("pending cancellation did not terminalize"))??;
    assert!(matches!(
        finished.outcome,
        Some(invocation_session_completion::Outcome::Failure(_))
    ));
    assert!(state.is_complete());
    executor
        .wait_for_status(
            &target_final,
            AgentStatus::Interrupted,
            Duration::from_secs(10),
        )
        .await?;
    let method_starts = executor
        .get_oplog(&target_final, OplogIndex::INITIAL)
        .await?
        .into_iter()
        .filter(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::AgentInvocationStarted(started)
                    if matches!(
                        &started.invocation,
                        PublicAgentInvocation::AgentMethodInvocation(method)
                            if method.method_name == "spin"
                    )
            )
        })
        .count();
    assert_eq!(
        method_starts, 0,
        "pending cancellation allowed spin to start after the permit was released"
    );
    Ok(())
}

#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn active_ephemeral_streaming_input_interrupt_resume_same_key_does_not_restart_method(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let idempotency_key = IdempotencyKey::fresh();
    let logical_agent_id = agent_key!("EphemeralStreamingRpcTarget", "interrupt-held-input");
    let worker_agent_id = crate::agent::ephemeral_agent_id(
        &executor,
        component.environment_id,
        &logical_agent_id,
        &idempotency_key,
        "hold_input",
    );
    crate::agent::create_unkeyed_agent_at(
        &executor,
        &component,
        &logical_agent_id,
        &worker_agent_id,
    )
    .await?;
    let metadata = executor.get_worker_metadata(&worker_agent_id).await?;
    let start_request = InvocationRequest {
        request: Some(invocation_request::Request::Start(InvocationStart {
            allow_streams: true,
            captured_method_input: None,
            target: Some(crate::agent::id_target(&worker_agent_id)),
            constructor: None,
            component_id: None,
            method_name: Some("hold_input".to_string()),
            input: Some(golem_schema::proto::golem::schema::SchemaValue {
                value: Some(schema_value::Value::RecordValue(RecordValue {
                    fields: vec![golem_schema::proto::golem::schema::SchemaValue {
                        value: Some(schema_value::Value::StreamReference(
                            SchemaValueStreamReference { stream_id: 1 },
                        )),
                    }],
                })),
            }),
            request_key: Some(
                InvocationRequestKey::external(
                    executor.idempotency_scope(),
                    Some(&idempotency_key),
                )
                .into(),
            ),
            idempotency_key: Some(idempotency_key.clone().into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            environment_id: Some(component.environment_id.into()),
            component_owner_account_id: Some(component.account_id.into()),
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
            freshness_disposition:
                golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
                    as i32,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
            caller: Some(callers::anonymous().into()),
            ..Default::default()
        })),
    };
    let mut state = InvocationSessionState::default();
    state
        .validate_trusted_request(&start_request)
        .map_err(anyhow::Error::msg)?;
    let (requests, receiver) = mpsc::channel(8);
    requests.send(start_request.clone()).await?;
    let mut responses = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let accepted = tokio::time::timeout(Duration::from_secs(10), responses.message())
        .await
        .map_err(|_| anyhow::anyhow!("held-input invocation was not accepted"))??
        .ok_or_else(|| anyhow::anyhow!("held-input session ended before acceptance"))?;
    state
        .validate_response(&accepted)
        .map_err(anyhow::Error::msg)?;
    let Some(invocation_response::Response::Accepted(accepted)) = accepted.response else {
        anyhow::bail!("expected held-input acceptance, got {accepted:?}");
    };
    // A queued acceptance is followed by readiness when the selected revision starts the method.
    tokio::time::timeout(
        Duration::from_secs(10),
        await_session_readiness(&mut responses, Some(&mut state), accepted),
    )
    .await
    .map_err(|_| anyhow::anyhow!("held-input invocation did not become ready"))??;

    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let starts = executor
                .get_oplog(&worker_agent_id, OplogIndex::INITIAL)
                .await?
                .into_iter()
                .filter(|entry| {
                    matches!(
                        &entry.entry,
                        PublicOplogEntry::AgentInvocationStarted(started)
                            if matches!(
                                &started.invocation,
                                PublicAgentInvocation::AgentMethodInvocation(method)
                                    if method.method_name == "hold_input"
                            )
                    )
                })
                .count();
            if starts == 1 {
                return Ok::<(), anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("hold_input did not reach its method-start marker"))??;

    if let Ok(response) =
        tokio::time::timeout(Duration::from_millis(100), responses.message()).await
    {
        panic!("host-wait invocation terminated before interruption: {response:?}");
    }
    executor.interrupt(&worker_agent_id).await?;
    assert_interrupted_transport_closed(&mut responses, &mut state).await?;
    assert_eq!(
        executor.get_worker_metadata(&worker_agent_id).await?.status,
        AgentStatus::Interrupted
    );
    drop(requests);
    drop(responses);

    let resume = executor.resume(&worker_agent_id, false).await;
    assert!(
        resume.is_err(),
        "interrupted ephemeral agent unexpectedly resumed"
    );
    let resume_error = resume.unwrap_err().to_string();
    let inactive_ephemeral_error =
        "An ephemeral agent cannot accept another invocation or be resumed";
    assert!(
        resume_error.contains(inactive_ephemeral_error),
        "explicit resume failed with the wrong category: {resume_error}"
    );

    // Start with a new attempt cannot replace the persisted streaming session;
    // it is rejected at attachment admission before ephemeral lifecycle checks.
    let redispatch_error = assert_failed_redispatch(&executor, start_request).await?;
    assert!(
        redispatch_error.contains("AttemptConflict"),
        "same-key redispatch failed with the wrong category: {redispatch_error}"
    );
    let method_starts = executor
        .get_oplog(&worker_agent_id, OplogIndex::INITIAL)
        .await?
        .into_iter()
        .filter(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::AgentInvocationStarted(started)
                    if matches!(
                        &started.invocation,
                        PublicAgentInvocation::AgentMethodInvocation(method)
                            if method.method_name == "hold_input"
                    )
            )
        })
        .count();
    assert_eq!(
        method_starts, 1,
        "resume or redispatch restarted hold_input"
    );
    Ok(())
}

#[derive(Debug, Eq, PartialEq)]
struct NestedSiblingOutputSnapshot {
    durable_stream_ids: BTreeMap<String, uuid::Uuid>,
    values: BTreeMap<String, Vec<u32>>,
}

async fn read_nested_sibling_output(
    executor: &TestWorkerExecutor,
    request: &InvocationRequest,
) -> anyhow::Result<(NestedSiblingOutputSnapshot, InvocationAccepted)> {
    let mut state = InvocationSessionState::default();
    state
        .validate_trusted_request(request)
        .map_err(anyhow::Error::msg)?;
    let (requests, receiver) = mpsc::channel(1);
    requests.send(request.clone()).await?;
    let mut responses = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let mut root_stream_ids = BTreeSet::new();
    let mut observed_root_stream_ids = BTreeSet::new();
    let mut labels_by_nested_stream = BTreeMap::new();
    let mut pending_values_by_nested_stream = BTreeMap::<u64, Vec<u32>>::new();
    let mut durable_stream_ids = BTreeMap::new();
    let mut values = BTreeMap::<String, Vec<u32>>::new();
    let mut terminal_count = 0;
    let mut finished_successfully = false;
    let mut acceptance = None;

    while let Some(response) = responses.message().await? {
        state
            .validate_response(&response)
            .map_err(anyhow::Error::msg)?;
        match response.response {
            Some(invocation_response::Response::Accepted(accepted))
            | Some(invocation_response::Response::Ready(accepted)) => {
                acceptance = Some(accepted);
            }
            Some(invocation_response::Response::Result(result)) => {
                let value = match result.result {
                    Some(invocation_session_result::Result::MethodResult(value)) => value,
                    other => anyhow::bail!("expected a nested sibling result, got {other:?}"),
                };
                let Some(schema_value::Value::TupleValue(tuple)) = value.value else {
                    anyhow::bail!("expected the nested sibling result to be a tuple");
                };
                if tuple.elements.len() != 2 {
                    anyhow::bail!(
                        "expected two root nested sibling streams, got {}",
                        tuple.elements.len()
                    );
                }
                for element in tuple.elements {
                    let Some(schema_value::Value::StreamReference(reference)) = element.value
                    else {
                        anyhow::bail!("nested sibling result contains a non-stream value");
                    };
                    root_stream_ids.insert(reference.stream_id);
                }
                let mapped_stream_ids = result
                    .new_stream_mappings
                    .iter()
                    .map(|mapping| mapping.transport_stream_id)
                    .collect::<BTreeSet<_>>();
                assert_eq!(mapped_stream_ids, root_stream_ids);
            }
            Some(invocation_response::Response::OutputItem(item)) => {
                let Some(value) = item.value.and_then(|value| value.value) else {
                    anyhow::bail!("nested sibling item has no value");
                };
                if let schema_value::Value::RecordValue(record) = value {
                    observed_root_stream_ids.insert(item.transport_stream_id);
                    let [label, nested] = record.fields.as_slice() else {
                        anyhow::bail!("nested sibling item does not have two fields");
                    };
                    let Some(schema_value::Value::StringValue(label)) = label.value.as_ref() else {
                        anyhow::bail!("nested sibling label is not a string");
                    };
                    let Some(schema_value::Value::StreamReference(nested)) = nested.value.as_ref()
                    else {
                        anyhow::bail!("nested sibling value is not a stream");
                    };
                    let [mapping] = item.new_stream_mappings.as_slice() else {
                        anyhow::bail!("nested sibling item does not introduce exactly one stream");
                    };
                    assert_eq!(mapping.transport_stream_id, nested.stream_id);
                    let durable_stream_id = mapping
                        .handle
                        .as_ref()
                        .and_then(|handle| handle.stream_id)
                        .map(uuid::Uuid::from)
                        .ok_or_else(|| {
                            anyhow::anyhow!("nested sibling mapping has no durable stream ID")
                        })?;
                    if labels_by_nested_stream
                        .insert(nested.stream_id, label.clone())
                        .is_some()
                    {
                        anyhow::bail!("nested sibling transport stream was mapped twice");
                    }
                    if durable_stream_ids
                        .insert(label.clone(), durable_stream_id)
                        .is_some()
                    {
                        anyhow::bail!("nested sibling label was mapped twice");
                    }
                    values.insert(
                        label.clone(),
                        pending_values_by_nested_stream
                            .remove(&nested.stream_id)
                            .unwrap_or_default(),
                    );
                } else {
                    let value = match value {
                        schema_value::Value::U32Value(value) => value,
                        other => {
                            anyhow::bail!("expected a nested sibling u32 item, got {other:?}")
                        }
                    };
                    if let Some(label) = labels_by_nested_stream.get(&item.transport_stream_id) {
                        values
                            .get_mut(label)
                            .expect("known nested sibling label has a value list")
                            .push(value);
                    } else {
                        pending_values_by_nested_stream
                            .entry(item.transport_stream_id)
                            .or_default()
                            .push(value);
                    }
                }
            }
            Some(invocation_response::Response::StreamEnd(end)) => {
                assert!(matches!(
                    end.outcome.and_then(|outcome| outcome.terminal),
                    Some(stream_terminal::Terminal::Finished(_))
                ));
                terminal_count += 1;
            }
            Some(invocation_response::Response::Finished(finished)) => {
                finished_successfully = matches!(
                    finished.outcome,
                    Some(invocation_session_completion::Outcome::Success(_))
                );
            }
            Some(invocation_response::Response::Rejected(rejected)) => {
                anyhow::bail!("nested sibling invocation rejected: {}", rejected.error)
            }
            Some(other) => anyhow::bail!("unexpected nested sibling response: {other:?}"),
            None => anyhow::bail!("empty nested sibling response"),
        }
    }

    assert!(state.is_complete());
    assert!(finished_successfully);
    assert_eq!(terminal_count, 4);
    assert_eq!(observed_root_stream_ids, root_stream_ids);
    assert!(pending_values_by_nested_stream.is_empty());
    assert_eq!(durable_stream_ids.len(), 2);
    assert_eq!(values.get("left"), Some(&vec![1, 2]));
    assert_eq!(values.get("right"), Some(&vec![10, 20, 30]));
    Ok((
        NestedSiblingOutputSnapshot {
            durable_stream_ids,
            values,
        },
        acceptance.ok_or_else(|| anyhow::anyhow!("nested sibling invocation was not accepted"))?,
    ))
}

#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn concurrent_nested_sibling_output_replays_after_executor_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let agent_id = agent_key!("StreamingRpcTarget", "nested-sibling-output-restart");
    let worker_agent_id = executor.start_agent(&component.id, agent_id).await?;
    let metadata = executor.get_worker_metadata(&worker_agent_id).await?;
    let (_, input) = data_value!().into_parts();
    let start_key = IdempotencyKey::fresh();
    let start_request = InvocationRequest {
        request: Some(invocation_request::Request::Start(InvocationStart {
            allow_streams: true,
            captured_method_input: None,
            target: Some(crate::agent::id_target(&worker_agent_id)),
            constructor: None,
            component_id: None,
            method_name: Some("produce_nested_siblings".to_string()),
            input: Some(input.try_into().map_err(anyhow::Error::msg)?),
            request_key: Some(
                InvocationRequestKey::external(executor.idempotency_scope(), Some(&start_key))
                    .into(),
            ),
            idempotency_key: Some(start_key.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            environment_id: Some(component.environment_id.into()),
            component_owner_account_id: Some(component.account_id.into()),
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
            freshness_disposition:
                golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
                    as i32,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
            caller: Some(callers::anonymous().into()),
            ..Default::default()
        })),
    };

    let (first, accepted) = read_nested_sibling_output(&executor, &start_request).await?;
    drop(executor);

    let executor = start(deps, &context).await?;
    let Some(invocation_request::Request::Start(start)) = start_request.request.as_ref() else {
        anyhow::bail!("nested sibling output request is not Start");
    };
    let resume_request = InvocationRequest {
        request: Some(invocation_request::Request::ResumeAttach(ResumeAttach {
            idempotency_key: accepted.idempotency_key,
            agent_id: crate::agent::start_target_id(start),
            environment_id: start.environment_id,
            attachment_id: accepted.attachment_id,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: start.expected_callee_fingerprint,
            expected_epoch: accepted.epoch,
            operation: ResumeOperation::Resume as i32,
            cursors: Vec::new(),
            auth_ctx: start.auth_ctx.clone(),
            caller: start.caller.clone(),
        })),
    };
    let (replayed, _) = read_nested_sibling_output(&executor, &resume_request).await?;
    assert_eq!(replayed, first);
    Ok(())
}

#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn malformed_request_after_streaming_result_terminalizes_open_streams(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let agent_id = agent_key!("StreamingRpcTarget", "malformed-after-result");
    let worker_agent_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let metadata = executor.get_worker_metadata(&worker_agent_id).await?;
    let input = golem_schema::proto::golem::schema::SchemaValue {
        value: Some(schema_value::Value::RecordValue(RecordValue {
            fields: vec![golem_schema::proto::golem::schema::SchemaValue {
                value: Some(schema_value::Value::StreamReference(
                    SchemaValueStreamReference { stream_id: 1 },
                )),
            }],
        })),
    };
    let start_key = IdempotencyKey::fresh();
    let start = InvocationRequest {
        request: Some(invocation_request::Request::Start(InvocationStart {
            allow_streams: true,
            captured_method_input: None,
            target: Some(crate::agent::id_target(&worker_agent_id)),
            constructor: None,
            component_id: None,
            method_name: Some("transform".to_string()),
            input: Some(input),
            request_key: Some(
                InvocationRequestKey::external(executor.idempotency_scope(), Some(&start_key))
                    .into(),
            ),
            idempotency_key: Some(start_key.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            environment_id: Some(component.environment_id.into()),
            component_owner_account_id: Some(component.account_id.into()),
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
            freshness_disposition:
                golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
                    as i32,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
            caller: Some(callers::anonymous().into()),
            ..Default::default()
        })),
    };
    let mut state = InvocationSessionState::default();
    state
        .validate_trusted_request(&start)
        .map_err(anyhow::Error::msg)?;
    let (requests, receiver) = mpsc::channel(8);
    requests.send(start.clone()).await?;
    let mut responses = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let mut expected_stream_ids = vec![1];
    let mut terminal_stream_ids = Vec::new();
    let mut accepted = false;
    let mut result_received = false;

    while let Some(response) = responses.message().await? {
        state
            .validate_response(&response)
            .map_err(anyhow::Error::msg)?;
        match response.response {
            Some(invocation_response::Response::Accepted(_)) => {
                assert!(!accepted, "invocation was accepted more than once");
                accepted = true;
            }
            Some(invocation_response::Response::Ready(_)) => {}
            Some(invocation_response::Response::Result(result)) => {
                assert!(accepted, "streaming result preceded volatile acceptance");
                result_received = true;
                let value = match result.result {
                    Some(invocation_session_result::Result::MethodResult(value)) => value,
                    other => anyhow::bail!("expected a method result, got {other:?}"),
                };
                expected_stream_ids.extend(match value.value {
                    Some(schema_value::Value::StreamReference(reference)) => {
                        vec![reference.stream_id]
                    }
                    other => anyhow::bail!("expected transform stream, got {other:?}"),
                });
                requests.send(start.clone()).await?;
            }
            Some(invocation_response::Response::StreamEnd(end)) => {
                assert!(matches!(
                    end.outcome.and_then(|outcome| outcome.terminal),
                    Some(stream_terminal::Terminal::Failed(_))
                ));
                terminal_stream_ids.push(end.transport_stream_id);
            }
            Some(invocation_response::Response::Finished(finished)) => {
                assert!(accepted, "post-enqueue failure preceded acceptance");
                assert!(
                    result_received,
                    "protocol failure preceded the streaming result"
                );
                let failure = match finished.outcome {
                    Some(invocation_session_completion::Outcome::Failure(failure)) => failure,
                    other => anyhow::bail!("expected protocol failure, got {other:?}"),
                };
                assert_eq!(failure.kind, InvocationFailureKind::Protocol as i32);
                expected_stream_ids.sort_unstable();
                terminal_stream_ids.sort_unstable();
                assert_eq!(terminal_stream_ids, expected_stream_ids);
                assert!(state.is_complete());
                assert!(responses.message().await?.is_none());
                let oplog = executor
                    .get_oplog(&worker_agent_id, OplogIndex::INITIAL)
                    .await?;
                assert!(
                    oplog.iter().any(|entry| matches!(
                        &entry.entry,
                        PublicOplogEntry::AgentInvocationStarted(started)
                            if matches!(
                                &started.invocation,
                                PublicAgentInvocation::AgentMethodInvocation(method)
                                    if method.method_name == "transform"
                            )
                    )),
                    "durable streaming invocation was not journaled"
                );
                return Ok(());
            }
            Some(invocation_response::Response::Rejected(rejected)) => {
                anyhow::bail!("invocation rejected: {}", rejected.error)
            }
            _ => {}
        }
    }

    anyhow::bail!("invocation response closed without InvocationFinished")
}

pub fn origin_observer_start(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    target: &OwnedAgentId,
    caller: &OwnedAgentId,
    caller_type: &str,
    fingerprint: uuid::Uuid,
    key: &IdempotencyKey,
    method: &str,
) -> InvocationStart {
    InvocationStart {
        allow_streams: true,
        captured_method_input: None,
        target: Some(crate::agent::id_target(target)),
        method_name: Some(method.to_string()),
        input: Some(golem_schema::proto::golem::schema::SchemaValue {
            value: Some(schema_value::Value::RecordValue(RecordValue {
                fields: vec![golem_schema::proto::golem::schema::SchemaValue {
                    value: Some(schema_value::Value::StreamReference(
                        SchemaValueStreamReference { stream_id: 1 },
                    )),
                }],
            })),
        }),
        request_key: Some(
            InvocationRequestKey::external(executor.idempotency_scope(), Some(key)).into(),
        ),
        idempotency_key: Some(key.clone().into()),
        context: Some(golem_api_grpc::proto::golem::worker::InvocationContext {
            parent: Some(caller.agent_id.into()),
            ..Default::default()
        }),
        auth_ctx: Some(executor.auth_ctx().into()),
        caller: Some(
            callers::agent(
                caller.agent_id,
                golem_common::model::agent::AgentTypeName(caller_type.to_string()),
            )
            .into(),
        ),
        environment_id: Some(component.environment_id.into()),
        component_owner_account_id: Some(component.account_id.into()),
        mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
        freshness_disposition:
            golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist as i32,
        attempt_id: Some(uuid::Uuid::new_v4().into()),
        expected_callee_fingerprint: Some(fingerprint.into()),
        origin_invocation: Some(StreamInvocationIdentity {
            callee_environment_id: Some(component.environment_id.into()),
            callee: Some(caller.agent_id.into()),
            callee_fingerprint: Some(uuid::Uuid::new_v4().into()),
            idempotency_key: Some(golem_common::model::InvocationId::new().into()),
        }),
        ..Default::default()
    }
}

async fn await_session_readiness(
    responses: &mut tonic::Streaming<InvocationResponse>,
    mut state: Option<&mut InvocationSessionState>,
    accepted: InvocationAccepted,
) -> anyhow::Result<InvocationAccepted> {
    if accepted.component_revision.is_some() {
        return Ok(accepted);
    }
    let response = responses
        .message()
        .await?
        .ok_or_else(|| anyhow::anyhow!("queued session ended before readiness"))?;
    if let Some(state) = state.as_mut() {
        state
            .validate_response(&response)
            .map_err(anyhow::Error::msg)?;
    }
    match response.response {
        Some(invocation_response::Response::Ready(ready)) => Ok(ready),
        other => anyhow::bail!("expected execution readiness, got {other:?}"),
    }
}

pub async fn open_raw_session(
    executor: &TestWorkerExecutor,
    start: InvocationStart,
) -> anyhow::Result<(
    mpsc::Sender<InvocationRequest>,
    tonic::Streaming<InvocationResponse>,
    InvocationAccepted,
)> {
    let (requests, receiver) = mpsc::channel(8);
    requests
        .send(InvocationRequest {
            request: Some(invocation_request::Request::Start(start)),
        })
        .await?;
    let mut responses = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let first = responses
        .message()
        .await?
        .ok_or_else(|| anyhow::anyhow!("session closed before acceptance"))?;
    let Some(invocation_response::Response::Accepted(accepted)) = first.response else {
        anyhow::bail!("expected acceptance, got {first:?}");
    };
    let accepted = await_session_readiness(&mut responses, None, accepted).await?;
    Ok((requests, responses, accepted))
}

#[test]
#[timeout("3 minutes")]
async fn session_failure_causes_survive_executor_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    #[tagged_as("agent_sdk_rust")] agent_sdk_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::InterruptKind;
    use golem_common::model::durable_stream::SessionFailure;
    use golem_common::model::{NamedRetryPolicy, Predicate, RetryPolicy};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let attempts = Arc::new(AtomicUsize::new(0));
    let server_attempts = attempts.clone();
    let _server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        while let Ok((connection, _)) = listener.accept().await {
            server_attempts.fetch_add(1, Ordering::SeqCst);
            drop(connection);
        }
    }));

    for cause in [
        "invocation",
        "interrupt",
        "protocol",
        "recovery-exit",
        "method",
        "ephemeral-suspend",
    ] {
        let context = TestContext::new(last_unique_id);
        let overrides = TestExecutorOverrides {
            configure: Some(Arc::new(move |config| {
                config.max_in_function_retry_delay = Duration::from_millis(1);
            })),
            retry_policies: Some(vec![NamedRetryPolicy {
                name: "session-failure".into(),
                priority: 100,
                predicate: Predicate::True,
                policy: RetryPolicy::CountBox {
                    max_retries: 2,
                    inner: Box::new(RetryPolicy::Periodic(Duration::from_millis(10))),
                },
            }]),
            ..Default::default()
        };
        let mut executor = start_with_overrides(deps, &context, overrides.clone()).await?;
        let component = executor
            .component_dep(
                &context.default_environment_id,
                if cause == "method" {
                    agent_sdk_rust
                } else {
                    agent_rpc_rust
                },
            )
            .store()
            .await?;
        let key = IdempotencyKey::fresh();
        let target = if cause == "ephemeral-suspend" {
            let logical = agent_key!("EphemeralStreamingRpcTarget", cause);
            let target = crate::agent::ephemeral_agent_id(
                &executor,
                component.environment_id,
                &logical,
                &key,
                "produce_then_spin",
            );
            crate::agent::create_unkeyed_agent_at(&executor, &component, &logical, &target).await?;
            target
        } else {
            executor
                .start_agent_with(
                    &component.id,
                    if cause == "method" {
                        agent_key!("RustMethodFailure", cause)
                    } else {
                        agent_key!("StreamingRpcTarget", cause)
                    },
                    std::collections::HashMap::from([(
                        "SESSION_FAILURE_RETRY_PORT".into(),
                        port.to_string(),
                    )]),
                    Vec::new(),
                )
                .await?
        };
        let metadata = executor.get_worker_metadata(&target).await?;
        let method = if cause == "ephemeral-suspend" {
            "produce_then_spin"
        } else if cause == "method" {
            "fail_input"
        } else if cause == "recovery-exit" {
            "exit_after_input"
        } else if cause == "invocation" {
            "fail_with_retries"
        } else {
            "consume"
        };
        let mut start = origin_observer_start(
            &executor,
            &component,
            &target,
            &target,
            "StreamingRpcCaller",
            metadata.fingerprint.0,
            &key,
            method,
        );
        start.origin_invocation = None;
        start.context = None;
        start.caller = Some(callers::anonymous().into());
        let mut failure_gate = matches!(cause, "invocation" | "interrupt")
            .then(|| executor.gate_next_invocation_failure_return(&target.agent_id));
        let (mut requests, mut responses, mut accepted) =
            open_raw_session(&executor, start.clone()).await?;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if executor.get_oplog(&target, OplogIndex::INITIAL).await?.iter().any(|entry| {
                    matches!(&entry.entry, PublicOplogEntry::AgentInvocationStarted(started)
                        if matches!(&started.invocation, PublicAgentInvocation::AgentMethodInvocation(invocation)
                            if invocation.method_name == method))
                }) {
                    break Ok::<(), anyhow::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await??;
        let resume_request =
            |accepted: &InvocationAccepted, operation: ResumeOperation| InvocationRequest {
                request: Some(invocation_request::Request::ResumeAttach(ResumeAttach {
                    idempotency_key: accepted.idempotency_key,
                    agent_id: crate::agent::start_target_id(&start),
                    environment_id: start.environment_id,
                    attachment_id: accepted.attachment_id,
                    attempt_id: Some(uuid::Uuid::new_v4().into()),
                    expected_callee_fingerprint: start.expected_callee_fingerprint,
                    expected_epoch: accepted.epoch,
                    operation: operation as i32,
                    cursors: Vec::new(),
                    auth_ctx: start.auth_ctx.clone(),
                    caller: start.caller.clone(),
                })),
            };
        let mut ephemeral_worker = None;
        match cause {
            "invocation" => {} // The failed HTTP call exhausts its named retry policy.
            "method" => {}     // The export returns a method failure, not a guest trap.
            "ephemeral-suspend" => {
                loop {
                    let response = responses.message().await?.expect("early stream result");
                    if matches!(
                        response.response,
                        Some(invocation_response::Response::Result(_))
                    ) {
                        break;
                    }
                }
                ephemeral_worker = Some(
                    executor
                        .active_agent(&target)
                        .await
                        .expect("the ephemeral invocation is active")
                        .primary(),
                );
                executor
                    .interrupt_loaded_worker(
                        &target.agent_id,
                        InterruptKind::Suspend(golem_common::model::Timestamp::now_utc()),
                    )
                    .await?;
            }
            "interrupt" => {
                executor
                    .interrupt_loaded_worker(
                        &target.agent_id,
                        InterruptKind::Interrupt(golem_common::model::Timestamp::now_utc()),
                    )
                    .await?
            }
            "protocol" => {
                requests
                    .send(InvocationRequest {
                        request: Some(invocation_request::Request::Start(start.clone())),
                    })
                    .await?
            }
            "recovery-exit" => {
                drop(requests);
                drop(responses);
                drop(executor);
                executor = start_with_overrides(deps, &context, overrides.clone()).await?;
                let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
                let (release_tx, release_rx) = tokio::sync::oneshot::channel();
                executor.probe_next_instance_preparation(
                    &target.agent_id,
                    move |_| {
                        Box::pin(async move {
                            let _ = entered_tx.send(());
                            let _ = release_rx.await;
                            Ok(())
                        })
                    },
                    |_| {
                        Box::pin(async {
                            panic!("recovery should give up, not finish preparation")
                        })
                    },
                );
                let (tx, receiver) = mpsc::channel(8);
                tx.send(resume_request(&accepted, ResumeOperation::Takeover))
                    .await?;
                requests = tx;
                responses = executor
                    .client
                    .clone()
                    .invoke_agent_session(ReceiverStream::new(receiver))
                    .await?
                    .into_inner();
                let first = responses.message().await?.expect("resumed acceptance");
                let Some(invocation_response::Response::Accepted(resumed)) = first.response else {
                    anyhow::bail!("expected resumed acceptance: {first:?}");
                };
                accepted = resumed;
                let recovery_executor = executor.clone();
                let recovery_target = target.clone();
                let recovery =
                    tokio::spawn(
                        async move { recovery_executor.resume(&recovery_target, false).await },
                    );
                tokio::time::timeout(Duration::from_secs(10), entered_rx).await??;
                requests
                    .send(InvocationRequest {
                        request: Some(invocation_request::Request::StreamEnd(StreamEnd {
                            transport_stream_id: 1,
                            producer_sequence: 0,
                            direction: StreamDirection::Input as i32,
                            authored_by: StreamTerminalAuthor::Guest as i32,
                            outcome: Some(StreamTerminal::Finished.try_into().unwrap()),
                            durable_stream_id: accepted.stream_mappings[0]
                                .handle
                                .as_ref()
                                .unwrap()
                                .stream_id,
                            epoch: accepted.epoch,
                            ..Default::default()
                        })),
                    })
                    .await?;
                let _ = release_tx.send(());
                let _ = recovery.await?;
            }
            _ => unreachable!(),
        }
        let live_failure = loop {
            let response = responses.message().await?.expect("session completion");
            if let Some(invocation_response::Response::Finished(finished)) = response.response {
                let Some(invocation_session_completion::Outcome::Failure(failure)) =
                    finished.outcome
                else {
                    anyhow::bail!("expected {cause} failure: {finished:?}");
                };
                break failure;
            }
        };
        if cause == "method" {
            executor
                .wait_for_status(&target, AgentStatus::Idle, Duration::from_secs(30))
                .await?;
            assert!(
                executor
                    .stored_oplog(&target.agent_id)
                    .await
                    .iter()
                    .any(|entry| matches!(
                        entry,
                        OplogEntry::AgentInvocationFailed {
                            awaits_settlement: true,
                            ..
                        }
                    ))
            );
        }
        let oplog = executor.get_oplog(&target, OplogIndex::INITIAL).await?;
        if let Some((entered, _)) = &mut failure_gate {
            let details = tokio::time::timeout(Duration::from_secs(10), entered).await??;
            if cause == "interrupt" {
                assert_eq!(
                    live_failure.message,
                    "Runtime error: Interrupted via the Golem API"
                );
            }
            assert!(
                selected_stream_terminals(&oplog)
                    .iter()
                    .any(|record| record.terminal
                        == StreamTerminal::Failed(StreamError::Trapped(details.clone()))),
                "{cause}: the stream-terminal message changed from {details:?}"
            );
        }
        let finished = oplog
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::StreamSession(session) => {
                    match StreamSessionRecord::from_value(session.record.value()).unwrap() {
                        StreamSessionRecord::Finished(record) => Some(record.result),
                        _ => None,
                    }
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(finished.len(), 1, "{cause}");
        match (cause, &finished[0]) {
            ("ephemeral-suspend", Err(SessionFailure::Invocation)) => {
                use golem_api_grpc::proto::golem::worker::agent_error;
                use golem_api_grpc::proto::golem::worker::v1::worker_execution_error;
                use golem_service_base::error::worker_executor::WorkerExecutorError;
                use golem_worker_executor::model::LookupResult;

                let worker = ephemeral_worker.as_ref().unwrap();
                let oplog = worker.oplog();
                let entries = oplog
                    .read_exact(
                        OplogIndex::INITIAL,
                        oplog.current_oplog_index().await.as_u64(),
                    )
                    .await?;
                assert!(entries.values().any(|entry| matches!(
                    entry,
                    OplogEntry::Error {
                        error: golem_common::model::oplog::AgentError::EphemeralCannotSuspend(_),
                        ..
                    }
                )));
                let invocation_id =
                    golem_common::model::InvocationId(accepted.idempotency_key.unwrap().into());
                let lookup = worker.lookup_invocation_result(&invocation_id).await;
                assert!(
                    matches!(
                        &lookup,
                        Ok(LookupResult::Complete(Err(WorkerExecutorError::InvocationFailed {
                            error: golem_common::model::oplog::AgentError::EphemeralCannotSuspend(error),
                            ..
                        }))) if error.reason == "suspended while an invocation was active"
                    ),
                    "{lookup:?}"
                );
                assert_eq!(
                    live_failure.message,
                    "Component trapped: Ephemeral agent cannot suspend"
                );
                let Some(worker_execution_error::Error::InvocationFailed(failure)) = live_failure
                    .worker_error
                    .as_ref()
                    .and_then(|error| error.error.as_ref())
                else {
                    anyhow::bail!("expected the recorded invocation failure: {live_failure:?}");
                };
                assert!(
                    matches!(
                        failure.error.as_ref().and_then(|error| error.error.as_ref()),
                        Some(agent_error::Error::EphemeralCannotSuspend(error))
                            if error.reason == "suspended while an invocation was active"
                    ),
                    "{failure:?}"
                );
            }
            ("method", Err(SessionFailure::Invocation)) => {
                assert!(
                    live_failure
                        .message
                        .contains("method gave up with an input stream"),
                    "{live_failure:?}"
                );
                assert_eq!(
                    oplog
                        .iter()
                        .filter(|entry| matches!(
                            entry.entry,
                            PublicOplogEntry::AgentInvocationFailed(_)
                        ))
                        .count(),
                    1
                );
                assert!(oplog.iter().any(|entry| matches!(
                    entry.entry,
                    PublicOplogEntry::AgentInvocationSettled(_)
                )));
                assert!(
                    !oplog
                        .iter()
                        .any(|entry| matches!(entry.entry, PublicOplogEntry::Error(_)))
                );
            }
            ("invocation", Err(SessionFailure::Invocation)) => {
                assert!(
                    oplog
                        .iter()
                        .filter(|entry| matches!(entry.entry, PublicOplogEntry::Error(_)))
                        .count()
                        >= 2,
                    "the retry policy did not exhaust its attempts"
                );
                assert!(
                    attempts.load(Ordering::SeqCst) >= 2,
                    "the HTTP call was not retried"
                );
                assert!(
                    live_failure
                        .message
                        .contains("session failure after exhausted HTTP retry policy"),
                    "{live_failure:?}"
                );
            }
            ("interrupt", Err(SessionFailure::Interrupted(InterruptKind::Interrupt(_)))) => {}
            ("recovery-exit", Err(SessionFailure::Invocation)) => {
                assert!(
                    oplog
                        .iter()
                        .any(|entry| matches!(entry.entry, PublicOplogEntry::Exited(_)))
                );
                assert!(live_failure.message.contains("exited"), "{live_failure:?}");
            }
            ("protocol", Err(SessionFailure::Protocol(message))) => {
                assert_eq!(
                    message,
                    "invocation start or resume-attach may only appear as the first request"
                );
                assert_eq!(message, &live_failure.message);
            }
            _ => anyhow::bail!("wrong persisted {cause} cause: {finished:?}"),
        }
        // The start observer has sent its failure while the loop is still held after the callback.
        // Its fallback write must not replace the cause or the caller's stream-terminal message.
        if let Some((_, release)) = failure_gate.take() {
            let _ = release.send(());
        }
        let expected_message = match &finished[0] {
            Err(SessionFailure::Invocation) if cause == "recovery-exit" => {
                "Runtime error: Process exited".to_string()
            }
            Err(SessionFailure::Invocation) => live_failure.message,
            Err(SessionFailure::Interrupted(kind)) => kind.to_string(),
            Err(SessionFailure::Protocol(message)) => message.clone(),
            Ok(()) => unreachable!(),
        };
        drop(requests);
        drop(responses);
        drop(ephemeral_worker);
        drop(executor);
        let executor = start_with_overrides(deps, &context, overrides).await?;
        let (requests, receiver) = mpsc::channel(1);
        requests
            .send(resume_request(&accepted, ResumeOperation::Resume))
            .await?;
        let mut responses = executor
            .client
            .clone()
            .invoke_agent_session(ReceiverStream::new(receiver))
            .await?
            .into_inner();
        if cause == "ephemeral-suspend" {
            let response = responses
                .message()
                .await?
                .expect("ephemeral resume rejection");
            let Some(invocation_response::Response::Rejected(rejection)) = response.response else {
                anyhow::bail!("expected ephemeral resume rejection: {response:?}");
            };
            assert_eq!(
                rejection.error,
                "Invalid request: An ephemeral agent cannot accept another invocation or be resumed"
            );
            assert!(responses.message().await?.is_none());
            continue;
        }
        loop {
            let response = responses.message().await?.expect("resumed completion");
            if let Some(invocation_response::Response::Finished(finished)) = response.response {
                let Some(invocation_session_completion::Outcome::Failure(failure)) =
                    finished.outcome
                else {
                    anyhow::bail!("expected resumed {cause} failure: {finished:?}");
                };
                assert_eq!(failure.message, expected_message, "{cause}");
                assert_eq!(
                    failure.kind,
                    if cause == "protocol" {
                        InvocationFailureKind::Protocol
                    } else {
                        InvocationFailureKind::Execution
                    } as i32
                );
                break;
            }
        }
    }
    Ok(())
}

#[test]
#[timeout("2 minutes")]
async fn queued_stream_sessions_accept_before_preparation_and_deliver_selected_outcomes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let target = executor
        .start_agent(
            &component.id,
            agent_key!("StreamingRpcTarget", "queued-ready"),
        )
        .await?;
    let caller = crate::agent::keyed_agent_id(
        component.environment_id,
        &agent_key!("StreamingRpcCaller", "queued-ready"),
    );
    let fingerprint = executor.get_worker_metadata(&target).await?.fingerprint.0;
    let start_request = |method| {
        origin_observer_start(
            &executor,
            &component,
            &target,
            &caller,
            "StreamingRpcCaller",
            fingerprint,
            &IdempotencyKey::fresh(),
            method,
        )
    };
    let (gate_tx, mut gate_rx, gate) =
        open_raw_session(&executor, start_request("consume")).await?;
    let mut queued = Vec::new();
    for method in ["consume", "missing_queued_method"] {
        let request = InvocationRequest {
            request: Some(invocation_request::Request::Start(start_request(method))),
        };
        let mut state = InvocationSessionState::default();
        state
            .validate_trusted_request(&request)
            .map_err(anyhow::Error::msg)?;
        let (frames, receiver) = mpsc::channel(8);
        frames.send(request).await?;
        let mut responses = executor
            .client
            .clone()
            .invoke_agent_session(ReceiverStream::new(receiver))
            .await?
            .into_inner();
        let response = tokio::time::timeout(Duration::from_secs(10), responses.message())
            .await??
            .expect("queued acceptance before the gate releases");
        state
            .validate_response(&response)
            .map_err(anyhow::Error::msg)?;
        let Some(invocation_response::Response::Accepted(accepted)) = response.response else {
            anyhow::bail!("expected queued acceptance: {response:?}");
        };
        assert!(accepted.component_revision.is_none());
        assert!(accepted.stream_mappings.is_empty());
        queued.push((frames, responses, state, accepted));
    }
    gate_tx
        .send(InvocationRequest {
            request: Some(invocation_request::Request::StreamEnd(StreamEnd {
                transport_stream_id: 1,
                producer_sequence: 0,
                direction: StreamDirection::Input as i32,
                authored_by: StreamTerminalAuthor::Guest as i32,
                outcome: Some(StreamTerminal::Finished.try_into().unwrap()),
                durable_stream_id: gate.stream_mappings[0].handle.as_ref().unwrap().stream_id,
                epoch: gate.epoch,
                ..Default::default()
            })),
        })
        .await?;
    while let Some(response) = gate_rx.message().await? {
        if matches!(
            response.response,
            Some(invocation_response::Response::Finished(_))
        ) {
            break;
        }
    }
    let (frames, mut responses, mut state, accepted) = queued.remove(0);
    let ready = await_session_readiness(&mut responses, Some(&mut state), accepted).await?;
    assert_eq!(ready.component_revision, Some(component.revision.get()));
    let stream_id = ready.stream_mappings[0].handle.as_ref().unwrap().stream_id;
    for frame in [
        invocation_request::Request::InputItem(InputStreamItem {
            transport_stream_id: 1,
            sequence: 0,
            durable_stream_id: stream_id,
            epoch: ready.epoch,
            payload: Some(input_stream_item::Payload::Value(
                SchemaValue::U32(37)
                    .try_into()
                    .map_err(anyhow::Error::msg)?,
            )),
        }),
        invocation_request::Request::StreamEnd(StreamEnd {
            transport_stream_id: 1,
            producer_sequence: 1,
            direction: StreamDirection::Input as i32,
            authored_by: StreamTerminalAuthor::Guest as i32,
            outcome: Some(StreamTerminal::Finished.try_into().unwrap()),
            durable_stream_id: stream_id,
            epoch: ready.epoch,
            ..Default::default()
        }),
    ] {
        let request = InvocationRequest {
            request: Some(frame),
        };
        state
            .validate_trusted_request(&request)
            .map_err(anyhow::Error::msg)?;
        frames.send(request).await?;
    }
    let mut output = None;
    while !state.is_complete() {
        let response = responses
            .message()
            .await?
            .expect("selected invocation completion");
        state
            .validate_response(&response)
            .map_err(anyhow::Error::msg)?;
        if let Some(invocation_response::Response::Result(result)) = response.response {
            let Some(invocation_session_result::Result::MethodResult(value)) = result.result else {
                anyhow::bail!("missing method result");
            };
            output = Some(SchemaValue::try_from(value).map_err(anyhow::Error::msg)?);
        }
    }
    assert_eq!(
        output,
        Some(SchemaValue::List {
            elements: vec![SchemaValue::U32(37)]
        })
    );
    let (_frames, mut responses, mut state, _) = queued.remove(0);
    let failure = responses
        .message()
        .await?
        .expect("selected validation failure");
    state
        .validate_response(&failure)
        .map_err(anyhow::Error::msg)?;
    assert!(matches!(failure.response,
        Some(invocation_response::Response::Finished(ref completion))
            if matches!(completion.outcome, Some(invocation_session_completion::Outcome::Failure(_)))));
    assert!(state.is_complete());
    Ok(())
}

/// A streaming invocation queued behind another one has no prepared session when a handle
/// starts awaiting it. Its result still reaches the handle with its stream handles once it runs.
#[test]
#[timeout("2 minutes")]
async fn handle_await_of_a_queued_streaming_invocation_keeps_its_stream_handles(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        InvocationHandleOperation, invocation_handle_response, invocation_handle_success,
    };

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let target = executor
        .start_agent(
            &component.id,
            agent_key!("StreamingRpcTarget", "queued-handle-await"),
        )
        .await?;
    let caller = crate::agent::keyed_agent_id(
        component.environment_id,
        &agent_key!("StreamingRpcCaller", "queued-handle-await"),
    );
    let fingerprint = executor.get_worker_metadata(&target).await?.fingerprint.0;
    let start_request = |method| {
        origin_observer_start(
            &executor,
            &component,
            &target,
            &caller,
            "StreamingRpcCaller",
            fingerprint,
            &IdempotencyKey::fresh(),
            method,
        )
    };
    // `consume` keeps the agent busy until its input ends.
    let (gate_tx, mut gate_rx, gate) =
        open_raw_session(&executor, start_request("consume")).await?;
    let request = InvocationRequest {
        request: Some(invocation_request::Request::Start(start_request(
            "transform",
        ))),
    };
    let mut state = InvocationSessionState::default();
    state
        .validate_trusted_request(&request)
        .map_err(anyhow::Error::msg)?;
    let (queued_frames, receiver) = mpsc::channel(8);
    queued_frames.send(request).await?;
    let mut queued_responses = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let response = tokio::time::timeout(Duration::from_secs(10), queued_responses.message())
        .await??
        .expect("queued acceptance before the gate releases");
    state
        .validate_response(&response)
        .map_err(anyhow::Error::msg)?;
    let Some(invocation_response::Response::Accepted(accepted)) = response.response else {
        anyhow::bail!("expected queued acceptance: {response:?}");
    };
    assert!(accepted.component_revision.is_none(), "transform is queued");
    let queued_key = accepted.idempotency_key.unwrap().into();

    let observing = crate::invocation_reads::handle_operation(
        &executor,
        &target,
        &caller.agent_id,
        queued_key,
        InvocationHandleOperation::Await,
    );
    tokio::pin!(observing);
    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut observing)
            .await
            .is_err(),
        "the queued invocation has no result yet"
    );
    gate_tx
        .send(InvocationRequest {
            request: Some(invocation_request::Request::StreamEnd(StreamEnd {
                transport_stream_id: 1,
                producer_sequence: 0,
                direction: StreamDirection::Input as i32,
                authored_by: StreamTerminalAuthor::Guest as i32,
                outcome: Some(StreamTerminal::Finished.try_into().unwrap()),
                durable_stream_id: gate.stream_mappings[0].handle.as_ref().unwrap().stream_id,
                epoch: gate.epoch,
                ..Default::default()
            })),
        })
        .await?;
    while let Some(response) = gate_rx.message().await? {
        if matches!(
            response.response,
            Some(invocation_response::Response::Finished(_))
        ) {
            break;
        }
    }
    let observed = tokio::time::timeout(Duration::from_secs(20), observing).await??;
    let invocation_handle_response::Result::Success(observed) = observed else {
        anyhow::bail!("handle observation failed: {observed:?}");
    };
    let Some(invocation_handle_success::Result::Output(handle_result)) = observed.result else {
        anyhow::bail!("handle missed the committed result: {observed:?}");
    };
    assert!(
        !handle_result.new_stream_mappings.is_empty(),
        "the queued invocation's output stream must keep its handle: {handle_result:?}"
    );
    assert_eq!(
        handle_result.component_revision,
        Some(component.revision.get())
    );
    Ok(())
}

#[test]
#[timeout("2 minutes")]
async fn queued_scalar_session_keeps_its_projection_across_execution_retirement(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for resume in [false, true] {
        let context = TestContext::new(last_unique_id);
        let executor = start(deps, &context).await?;
        let component = executor
            .component_dep(&context.default_environment_id, agent_rpc_rust)
            .store()
            .await?;
        let target = executor
            .start_agent(
                &component.id,
                agent_key!("StreamingRpcTarget", format!("queued-projection-{resume}")),
            )
            .await?;
        let caller = crate::agent::keyed_agent_id(
            component.environment_id,
            &agent_key!("StreamingRpcCaller", "queued-projection"),
        );
        let fingerprint = executor.get_worker_metadata(&target).await?.fingerprint;
        let holding = origin_observer_start(
            &executor,
            &component,
            &target,
            &caller,
            "StreamingRpcCaller",
            fingerprint.0,
            &IdempotencyKey::fresh(),
            "consume",
        );
        let (holding_tx, mut holding_rx, holding) = open_raw_session(&executor, holding).await?;
        let active = executor.active_agent(&target).await.unwrap();
        let worker = active.primary();
        let mut start = origin_observer_start(
            &executor,
            &component,
            &target,
            &caller,
            "StreamingRpcCaller",
            fingerprint.0,
            &IdempotencyKey::fresh(),
            "ping",
        );
        start.input = Some(golem_schema::proto::golem::schema::SchemaValue {
            value: Some(schema_value::Value::RecordValue(RecordValue {
                fields: Vec::new(),
            })),
        });
        let mut opening = InvocationRequest {
            request: Some(invocation_request::Request::Start(start.clone())),
        };
        let (mut frames, receiver) = mpsc::channel(8);
        frames.send(opening.clone()).await?;
        let mut responses = executor
            .client
            .clone()
            .invoke_agent_session(ReceiverStream::new(receiver))
            .await?
            .into_inner();
        let mut state = InvocationSessionState::default();
        state
            .validate_trusted_request(&opening)
            .map_err(anyhow::Error::msg)?;
        let response = responses
            .message()
            .await?
            .expect("queued scalar acceptance");
        state
            .validate_response(&response)
            .map_err(anyhow::Error::msg)?;
        let Some(invocation_response::Response::Accepted(mut accepted)) = response.response else {
            anyhow::bail!("expected queued scalar acceptance: {response:?}");
        };
        assert!(accepted.component_revision.is_none());
        assert!(accepted.stream_mappings.is_empty());
        let session_key = StreamSessionKey {
            callee_environment_id: component.environment_id,
            callee: target.agent_id,
            callee_fingerprint: fingerprint,
            idempotency_key: accepted.idempotency_key.unwrap().into(),
        };
        if resume {
            drop(frames);
            drop(responses);
            // The original Start handler must finish cleanup before the Resume handler can
            // be the sole authority reader of this prepared scalar session.
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let oplog = executor.get_oplog(&target, OplogIndex::INITIAL).await?;
                    if oplog.into_iter().any(|entry| {
                        matches!(entry.entry, PublicOplogEntry::StreamSession(session)
                            if matches!(StreamSessionRecord::from_value(session.record.value()),
                                Ok(StreamSessionRecord::Detached(record))
                                    if record.session_key == session_key.idempotency_key
                                        && record.epoch == accepted.epoch))
                    }) {
                        return anyhow::Ok(());
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await??;
            opening = InvocationRequest {
                request: Some(invocation_request::Request::ResumeAttach(ResumeAttach {
                    idempotency_key: accepted.idempotency_key,
                    agent_id: accepted.agent_id,
                    environment_id: start.environment_id,
                    attachment_id: accepted.attachment_id,
                    attempt_id: Some(uuid::Uuid::new_v4().into()),
                    expected_callee_fingerprint: start.expected_callee_fingerprint,
                    expected_epoch: accepted.epoch,
                    operation: ResumeOperation::Resume as i32,
                    cursors: Vec::new(),
                    auth_ctx: start.auth_ctx.clone(),
                    caller: start.caller.clone(),
                })),
            };
            let (resumed_frames, receiver) = mpsc::channel(8);
            frames = resumed_frames;
            frames.send(opening.clone()).await?;
            responses = executor
                .client
                .clone()
                .invoke_agent_session(ReceiverStream::new(receiver))
                .await?
                .into_inner();
            state = InvocationSessionState::default();
            state
                .validate_trusted_request(&opening)
                .map_err(anyhow::Error::msg)?;
            let response = responses
                .message()
                .await?
                .expect("queued Resume acceptance");
            state
                .validate_response(&response)
                .map_err(anyhow::Error::msg)?;
            let Some(invocation_response::Response::Accepted(resumed)) = response.response else {
                anyhow::bail!("expected queued Resume acceptance: {response:?}");
            };
            assert!(resumed.component_revision.is_none());
            assert!(resumed.stream_mappings.is_empty());
            accepted = resumed;
        }
        let attempt = AttemptId(accepted.attempt_id.unwrap().into());
        let (entered, release) =
            executor.gate_prepared_session_authority(session_key.clone(), attempt, accepted.epoch);
        holding_tx
            .send(InvocationRequest {
                request: Some(invocation_request::Request::StreamEnd(StreamEnd {
                    transport_stream_id: 1,
                    producer_sequence: 0,
                    direction: StreamDirection::Input as i32,
                    authored_by: StreamTerminalAuthor::Guest as i32,
                    outcome: Some(StreamTerminal::Finished.try_into().unwrap()),
                    durable_stream_id: holding.stream_mappings[0]
                        .handle
                        .as_ref()
                        .unwrap()
                        .stream_id,
                    epoch: holding.epoch,
                    ..Default::default()
                })),
            })
            .await?;
        while let Some(response) = holding_rx.message().await? {
            if matches!(
                response.response,
                Some(invocation_response::Response::Finished(_))
            ) {
                break;
            }
        }
        tokio::time::timeout(Duration::from_secs(10), entered).await??;
        // Keep the handler's prepared authority response paused, but let the scalar execution
        // finish durably before Interrupt so only its pending projection crosses retirement.
        let prepared = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let mut prepared = None;
                let mut session_finished = false;
                let mut invocation_finished = false;
                for entry in executor.get_oplog(&target, OplogIndex::INITIAL).await? {
                    match entry.entry {
                        PublicOplogEntry::AgentInvocationFinished(finished)
                            if finished.method_name.as_deref() == Some("ping") =>
                        {
                            invocation_finished = true;
                        }
                        PublicOplogEntry::StreamSession(session) => {
                            match StreamSessionRecord::from_value(session.record.value())
                                .map_err(anyhow::Error::msg)?
                            {
                                StreamSessionRecord::Prepared(record)
                                    if record.session_key == session_key.idempotency_key =>
                                {
                                    assert!(record.stream_mappings.is_empty());
                                    prepared = Some(record);
                                }
                                StreamSessionRecord::Finished(record)
                                    if record.session_key
                                        == golem_common::model::durable_stream::StreamRegistrationInvocation::Local(session_key.idempotency_key) =>
                                {
                                    assert_eq!(record.result, Ok(()));
                                    session_finished = true;
                                }
                                StreamSessionRecord::TopologyPrepared(record) => {
                                    assert_ne!(record.session_key, session_key)
                                }
                                StreamSessionRecord::TopologyActivated(record) => {
                                    assert_ne!(record.session_key, session_key)
                                }
                                _ => {}
                            }
                        }
                        _ => {}
                    }
                }
                if session_finished && invocation_finished {
                    return anyhow::Ok(prepared.expect("the scalar session was prepared"));
                }
                tokio::task::yield_now().await;
            }
        }).await??;
        // Public Interrupt intentionally ignores an idle worker. Keep a different invocation
        // running so this request actually retires execution, without changing the scalar session.
        let control = origin_observer_start(
            &executor,
            &component,
            &target,
            &caller,
            "StreamingRpcCaller",
            fingerprint.0,
            &IdempotencyKey::fresh(),
            "consume",
        );
        let (_control_frames, _control_responses, _) = open_raw_session(&executor, control).await?;
        tokio::time::timeout(Duration::from_secs(10), async {
            while executor.get_worker_metadata(&target).await?.status != AgentStatus::Running {
                tokio::task::yield_now().await;
            }
            anyhow::Ok(())
        })
        .await??;
        executor.interrupt(&target).await?;
        assert!(Arc::ptr_eq(
            &active,
            &executor.active_agent(&target).await.unwrap()
        ));
        let refused = worker
            .resume_durable_streaming_invocation(ResumeAttemptDescriptor {
                format_version: 1,
                operation: StreamResumeOperation::Resume,
                session_key,
                attachment_id: AttachmentId(accepted.attachment_id.unwrap().into()),
                expected_callee_fingerprint: fingerprint,
                attempt_id: AttemptId(uuid::Uuid::new_v4()),
                expected_epoch: accepted.epoch,
                effective_identity: prepared.attempt.effective_identity,
                cursors: Vec::new(),
                live_join_buffer_events: 32,
            })
            .await;
        assert!(
            matches!(
                &refused,
                Err(golem_service_base::error::worker_executor::WorkerExecutorError::Runtime { details })
                    if details == "RecoveryRequired"
            ),
            "fresh resume after public Interrupt returned {:?}",
            refused.as_ref().err()
        );
        assert!(Arc::ptr_eq(
            &active,
            &executor.active_agent(&target).await.unwrap()
        ));
        release.send(()).unwrap();
        let ready = await_session_readiness(&mut responses, Some(&mut state), accepted).await?;
        assert_eq!(ready.component_revision, Some(component.revision.get()));
        assert!(ready.stream_mappings.is_empty());
        let mut result = None;
        while !state.is_complete() {
            let response = responses
                .message()
                .await?
                .expect("admitted scalar projection completion");
            state
                .validate_response(&response)
                .map_err(anyhow::Error::msg)?;
            match response.response {
                Some(invocation_response::Response::Result(result_frame)) => {
                    let Some(invocation_session_result::Result::MethodResult(value)) =
                        result_frame.result
                    else {
                        anyhow::bail!("missing scalar method result");
                    };
                    result = Some(SchemaValue::try_from(value).map_err(anyhow::Error::msg)?);
                }
                Some(invocation_response::Response::Finished(finished)) => assert!(matches!(
                    finished.outcome,
                    Some(invocation_session_completion::Outcome::Success(_))
                )),
                other => anyhow::bail!("unexpected scalar projection frame: {other:?}"),
            }
        }
        assert_eq!(result, Some(SchemaValue::U64(42)));
        drop(frames);
    }
    Ok(())
}

#[test]
#[timeout("2 minutes")]
async fn joined_origin_observer_receives_result_before_original_protocol_failure(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        InvocationHandleOperation, invocation_handle_response, invocation_handle_success,
    };

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let target = crate::agent::keyed_agent_id(
        component.environment_id,
        &agent_key!("StreamingRpcTarget", "observer-result-failure"),
    );
    let caller = crate::agent::keyed_agent_id(
        component.environment_id,
        &agent_key!("StreamingRpcCaller", "observer-result-failure"),
    );
    executor
        .start_agent(
            &component.id,
            agent_key!("StreamingRpcTarget", "observer-result-failure"),
        )
        .await?;
    let fingerprint = executor.get_worker_metadata(&target).await?.fingerprint.0;
    let start = origin_observer_start(
        &executor,
        &component,
        &target,
        &caller,
        "StreamingRpcCaller",
        fingerprint,
        &IdempotencyKey::fresh(),
        "transform",
    );
    let (original_tx, mut original_rx, original_accepted) =
        open_raw_session(&executor, start.clone()).await?;
    let original_result = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let response = original_rx
                .message()
                .await?
                .ok_or_else(|| anyhow::anyhow!("original closed before Result"))?;
            if matches!(
                response.response,
                Some(invocation_response::Response::Result(_))
            ) {
                return Ok::<_, anyhow::Error>(response);
            }
        }
    })
    .await??;
    let handle_key = original_accepted.idempotency_key.unwrap().into();
    // A handle observes the published result while the input stream is still open.
    let observed = tokio::time::timeout(
        Duration::from_secs(5),
        crate::invocation_reads::handle_operation(
            &executor,
            &target,
            &caller.agent_id,
            handle_key,
            InvocationHandleOperation::Await,
        ),
    )
    .await??;
    let invocation_handle_response::Result::Success(observed) = observed else {
        anyhow::bail!("handle observation failed: {observed:?}");
    };
    let Some(invocation_handle_success::Result::Output(handle_result)) = observed.result else {
        anyhow::bail!("handle missed the committed result: {observed:?}");
    };
    assert!(!handle_result.new_stream_mappings.is_empty());
    let Some(invocation_response::Response::Result(original_value)) = &original_result.response
    else {
        unreachable!();
    };
    assert_eq!(handle_result.result, original_value.result);
    assert_eq!(
        handle_result.component_revision,
        original_value.component_revision
    );
    let mut observer = start.clone();
    observer.attempt_id = Some(uuid::Uuid::new_v4().into());
    observer.durable_input_mappings = original_accepted.stream_mappings.clone();
    original_tx
        .send(InvocationRequest {
            request: Some(invocation_request::Request::Start(start)),
        })
        .await?;
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let response = original_rx
                .message()
                .await?
                .ok_or_else(|| anyhow::anyhow!("original closed before failed Finished"))?;
            if let Some(invocation_response::Response::Finished(finished)) = response.response {
                assert!(matches!(
                    finished.outcome,
                    Some(invocation_session_completion::Outcome::Failure(_))
                ));
                return Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await??;
    // Both records must already exist when the observer joins: scheduling must not
    // let the failed terminal hide the result's durable stream handles.
    let after_failure = crate::invocation_reads::handle_operation(
        &executor,
        &target,
        &caller.agent_id,
        handle_key,
        InvocationHandleOperation::Await,
    )
    .await?;
    assert!(matches!(after_failure,
        invocation_handle_response::Result::Success(value)
            if value.result == Some(invocation_handle_success::Result::Output(handle_result))));
    let mut fresh = observer.clone();
    let fresh_key = IdempotencyKey::fresh();
    fresh.request_key =
        Some(InvocationRequestKey::external(executor.idempotency_scope(), Some(&fresh_key)).into());
    fresh.idempotency_key = Some(fresh_key.into());
    let (_observer_tx, mut observer_rx, observer_accepted) =
        open_raw_session(&executor, observer).await?;
    assert!(observer_accepted.joined_origin_observer);
    assert!(observer_accepted.attachment_id.is_none());
    let mut saw_result = false;
    let failure = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let response = observer_rx
                .message()
                .await?
                .ok_or_else(|| anyhow::anyhow!("observer closed before failed Finished"))?;
            match response.response {
                Some(invocation_response::Response::Result(result)) => {
                    saw_result = true;
                    assert!(
                        !result.new_stream_mappings.is_empty(),
                        "observer Result omitted stream handles"
                    );
                }
                Some(invocation_response::Response::Finished(finished)) => {
                    break Ok::<_, anyhow::Error>(finished);
                }
                _ => {}
            }
        }
    })
    .await??;
    assert!(saw_result, "failed Finished preceded persisted Result");
    assert!(matches!(
        failure.outcome,
        Some(invocation_session_completion::Outcome::Failure(_))
    ));
    assert!(matches!(
        original_result.response,
        Some(invocation_response::Response::Result(_))
    ));
    let error = open_raw_session(&executor, fresh)
        .await
        .expect_err("a fresh invocation must not start on a failed worker");
    assert!(error.to_string().contains("Previous invocation failed"));
    Ok(())
}

#[test]
#[timeout("2 minutes")]
async fn joined_origin_observer_promptly_receives_failure_without_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let parsed = agent_key!("StreamingRpcTarget", "observer-failure-first");
    let target = executor.start_agent(&component.id, parsed).await?;
    let caller = crate::agent::keyed_agent_id(
        component.environment_id,
        &agent_key!("StreamingRpcCaller", "observer-failure-first"),
    );
    let fingerprint = executor.get_worker_metadata(&target).await?.fingerprint.0;
    let start = origin_observer_start(
        &executor,
        &component,
        &target,
        &caller,
        "StreamingRpcCaller",
        fingerprint,
        &IdempotencyKey::fresh(),
        "hold_input",
    );
    let (original_tx, _original_rx, accepted) = open_raw_session(&executor, start.clone()).await?;
    let mut observer = start.clone();
    observer.attempt_id = Some(uuid::Uuid::new_v4().into());
    observer.durable_input_mappings = accepted.stream_mappings;
    let (_observer_tx, mut observer_rx, observer_accepted) =
        open_raw_session(&executor, observer).await?;
    assert!(observer_accepted.joined_origin_observer);
    original_tx
        .send(InvocationRequest {
            request: Some(invocation_request::Request::Start(start)),
        })
        .await?;
    let response = tokio::time::timeout(Duration::from_secs(10), observer_rx.message())
        .await??
        .ok_or_else(|| anyhow::anyhow!("observer closed before Finished"))?;
    assert!(
        matches!(response.response, Some(invocation_response::Response::Finished(ref finished)) if matches!(finished.outcome, Some(invocation_session_completion::Outcome::Failure(_))))
    );
    Ok(())
}

#[test]
#[timeout("2 minutes")]
async fn joined_origin_observer_disconnect_and_control_do_not_detach_original(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for forbidden_control in [false, true] {
        let context = TestContext::new(last_unique_id);
        let executor = start(deps, &context).await?;
        let component = executor
            .component_dep(&context.default_environment_id, agent_rpc_rust)
            .store()
            .await?;
        let name = format!("observer-control-{forbidden_control}");
        let target = executor
            .start_agent(
                &component.id,
                agent_key!("StreamingRpcTarget", name.clone()),
            )
            .await?;
        let caller = crate::agent::keyed_agent_id(
            component.environment_id,
            &agent_key!("StreamingRpcCaller", name),
        );
        let fingerprint = executor.get_worker_metadata(&target).await?.fingerprint.0;
        let start = origin_observer_start(
            &executor,
            &component,
            &target,
            &caller,
            "StreamingRpcCaller",
            fingerprint,
            &IdempotencyKey::fresh(),
            "consume",
        );
        let (original_tx, mut original_rx, accepted) =
            open_raw_session(&executor, start.clone()).await?;
        let mapping = accepted.stream_mappings[0].clone();
        let stream_id = mapping
            .handle
            .as_ref()
            .and_then(|handle| handle.stream_id)
            .expect("stream id");
        let mut observer = start;
        observer.attempt_id = Some(uuid::Uuid::new_v4().into());
        observer.durable_input_mappings = accepted.stream_mappings;
        let (observer_tx, mut observer_rx, observer_accepted) =
            open_raw_session(&executor, observer).await?;
        assert!(observer_accepted.joined_origin_observer);
        if forbidden_control {
            observer_tx
                .send(InvocationRequest {
                    request: Some(invocation_request::Request::StreamEnd(StreamEnd {
                        transport_stream_id: 1,
                        producer_sequence: 0,
                        direction: StreamDirection::Input as i32,
                        authored_by: StreamTerminalAuthor::Guest as i32,
                        outcome: Some(
                            StreamTerminal::Finished
                                .try_into()
                                .expect("finished terminal"),
                        ),
                        durable_stream_id: Some(stream_id),
                        epoch: accepted.epoch,
                        ..Default::default()
                    })),
                })
                .await?;
            let failed = tokio::time::timeout(Duration::from_secs(10), observer_rx.message())
                .await??
                .expect("observer protocol failure");
            assert!(
                matches!(failed.response, Some(invocation_response::Response::Finished(ref finished)) if matches!(finished.outcome, Some(invocation_session_completion::Outcome::Failure(_))))
            );
        } else {
            drop(observer_tx);
            drop(observer_rx);
        }
        original_tx
            .send(InvocationRequest {
                request: Some(invocation_request::Request::InputItem(InputStreamItem {
                    transport_stream_id: 1,
                    sequence: 0,
                    payload: Some(input_stream_item::Payload::Value(
                        SchemaValue::U32(7).try_into().map_err(anyhow::Error::msg)?,
                    )),
                    durable_stream_id: Some(stream_id),
                    epoch: accepted.epoch,
                })),
            })
            .await?;
        original_tx
            .send(InvocationRequest {
                request: Some(invocation_request::Request::StreamEnd(StreamEnd {
                    transport_stream_id: 1,
                    producer_sequence: 1,
                    direction: StreamDirection::Input as i32,
                    authored_by: StreamTerminalAuthor::Guest as i32,
                    outcome: Some(
                        StreamTerminal::Finished
                            .try_into()
                            .expect("finished terminal"),
                    ),
                    durable_stream_id: Some(stream_id),
                    epoch: accepted.epoch,
                    ..Default::default()
                })),
            })
            .await?;
        let result = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let response = original_rx
                    .message()
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("original closed before success"))?;
                if let Some(invocation_response::Response::Result(result)) = response.response {
                    return Ok::<_, anyhow::Error>(result);
                }
            }
        })
        .await??;
        let value = match result.result {
            Some(invocation_session_result::Result::MethodResult(value)) => {
                SchemaValue::try_from(value).map_err(anyhow::Error::msg)?
            }
            other => anyhow::bail!("unexpected result: {other:?}"),
        };
        assert_eq!(
            value,
            SchemaValue::List {
                elements: vec![SchemaValue::U32(7)],
            }
        );
    }
    Ok(())
}

#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn resident_ephemeral_streaming_input_resume_restores_lost_ack_high_water(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let idempotency_key = IdempotencyKey::fresh();
    let logical_agent_id = agent_key!("EphemeralStreamingRpcTarget", "resident-input-resume");
    let worker_agent_id = crate::agent::ephemeral_agent_id(
        &executor,
        component.environment_id,
        &logical_agent_id,
        &idempotency_key,
        "transform",
    );
    crate::agent::create_unkeyed_agent_at(
        &executor,
        &component,
        &logical_agent_id,
        &worker_agent_id,
    )
    .await?;
    let metadata = executor.get_worker_metadata(&worker_agent_id).await?;
    let input = golem_schema::proto::golem::schema::SchemaValue {
        value: Some(schema_value::Value::RecordValue(RecordValue {
            fields: vec![golem_schema::proto::golem::schema::SchemaValue {
                value: Some(schema_value::Value::StreamReference(
                    SchemaValueStreamReference { stream_id: 1 },
                )),
            }],
        })),
    };
    let start_request = InvocationRequest {
        request: Some(invocation_request::Request::Start(InvocationStart {
            allow_streams: true,
            captured_method_input: None,
            target: Some(crate::agent::id_target(&worker_agent_id)),
            constructor: None,
            component_id: None,
            method_name: Some("transform".to_string()),
            input: Some(input),
            request_key: Some(
                InvocationRequestKey::external(
                    executor.idempotency_scope(),
                    Some(&idempotency_key),
                )
                .into(),
            ),
            idempotency_key: Some(idempotency_key.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            environment_id: Some(component.environment_id.into()),
            component_owner_account_id: Some(component.account_id.into()),
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
            freshness_disposition:
                golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
                    as i32,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
            caller: Some(callers::anonymous().into()),
            ..Default::default()
        })),
    };
    let mut first_state = InvocationSessionState::default();
    first_state
        .validate_trusted_request(&start_request)
        .map_err(anyhow::Error::msg)?;
    let (requests, receiver) = mpsc::channel(8);
    requests.send(start_request.clone()).await?;
    let mut responses = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let accepted = responses
        .message()
        .await?
        .ok_or_else(|| anyhow::anyhow!("ephemeral input ended before acceptance"))?;
    first_state
        .validate_response(&accepted)
        .map_err(anyhow::Error::msg)?;
    let accepted = match accepted.response {
        Some(invocation_response::Response::Accepted(accepted)) => accepted,
        other => anyhow::bail!("expected ephemeral input acceptance, got {other:?}"),
    };
    let accepted =
        await_session_readiness(&mut responses, Some(&mut first_state), accepted).await?;
    let mapping = accepted
        .stream_mappings
        .first()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("ephemeral acceptance omitted its input mapping"))?;
    let durable_stream_id = mapping
        .handle
        .as_ref()
        .and_then(|handle| handle.stream_id)
        .ok_or_else(|| anyhow::anyhow!("ephemeral input mapping omitted its stream ID"))?;
    let durable_stream_uuid: uuid::Uuid = durable_stream_id.into();
    let producer_fingerprint = golem_common::model::AgentFingerprint(
        mapping
            .handle
            .as_ref()
            .unwrap()
            .expected_producer_fingerprint
            .unwrap()
            .into(),
    );

    let make_item = |sequence, value| InvocationRequest {
        request: Some(invocation_request::Request::InputItem(InputStreamItem {
            transport_stream_id: 1,
            sequence,
            payload: Some(input_stream_item::Payload::Value(
                SchemaValue::U32(value)
                    .try_into()
                    .expect("u32 schema value"),
            )),
            durable_stream_id: Some(durable_stream_id),
            epoch: accepted.epoch,
        })),
    };
    let first_item = make_item(0, 7);
    first_state
        .validate_trusted_request(&first_item)
        .map_err(anyhow::Error::msg)?;
    requests.send(first_item).await?;
    let mut values = Vec::<SchemaValue>::new();
    let mut offsets = BTreeSet::new();
    let first_ack = loop {
        let response = responses
            .message()
            .await?
            .ok_or_else(|| anyhow::anyhow!("ephemeral input ended before its first ACK"))?;
        first_state
            .validate_response(&response)
            .map_err(anyhow::Error::msg)?;
        match response.response {
            Some(invocation_response::Response::InputAck(ack)) => break ack,
            // The empty-cursor resume below observes output from the beginning.
            Some(invocation_response::Response::Result(_))
            | Some(invocation_response::Response::OutputItem(_)) => {}
            other => {
                anyhow::bail!("unexpected response before first ephemeral input ACK: {other:?}")
            }
        }
    };
    assert_eq!(first_ack.highest_contiguous_sequence, 0);
    assert_eq!(first_ack.logical_item_count, 1);
    assert!(!first_ack.resulting_offset.is_empty());

    let lost_ack_item = make_item(1, 19);
    first_state
        .validate_trusted_request(&lost_ack_item)
        .map_err(anyhow::Error::msg)?;
    requests.send(lost_ack_item).await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let second_input_was_recorded = executor
                .get_oplog(&worker_agent_id, OplogIndex::INITIAL)
                .await?
                .into_iter()
                .any(|entry| {
                    matches!(
                        entry.entry,
                        PublicOplogEntry::StreamItems(params)
                            if matches!(
                                StreamItemsRecord::from_value(params.record.value()),
                                Ok(record)
                                    if golem_common::model::durable_stream::StreamId::derive(
                                        context.default_environment_id,
                                        &worker_agent_id.agent_id,
                                        producer_fingerprint,
                                        record.stream_id.0,
                                    ).0 == durable_stream_uuid
                                        && record.first_sequence == 1
                            )
                    )
                });
            if second_input_was_recorded {
                return Ok::<(), anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("second input was not accepted before transport loss"))??;
    drop(requests);
    drop(responses);

    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if executor
                .get_oplog(&worker_agent_id, OplogIndex::INITIAL)
                .await?
                .into_iter()
                .any(|entry| {
                    matches!(
                        entry.entry,
                        PublicOplogEntry::StreamSession(session)
                            if matches!(
                                StreamSessionRecord::from_value(session.record.value()),
                                Ok(StreamSessionRecord::Detached(record))
                                    if record.epoch == accepted.epoch
                            )
                    )
                })
            {
                return Ok::<(), anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("ephemeral input session did not detach before resume"))??;

    let Some(invocation_request::Request::Start(start)) = start_request.request.as_ref() else {
        anyhow::bail!("ephemeral input request is not Start");
    };
    let resume_request = InvocationRequest {
        request: Some(invocation_request::Request::ResumeAttach(ResumeAttach {
            idempotency_key: accepted.idempotency_key,
            agent_id: accepted.agent_id,
            environment_id: start.environment_id,
            attachment_id: accepted.attachment_id,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: start.expected_callee_fingerprint,
            expected_epoch: accepted.epoch,
            operation: ResumeOperation::Resume as i32,
            cursors: Vec::new(),
            auth_ctx: start.auth_ctx.clone(),
            caller: start.caller.clone(),
        })),
    };
    let mut resumed_state = InvocationSessionState::default();
    resumed_state
        .validate_trusted_request(&resume_request)
        .map_err(anyhow::Error::msg)?;
    let (requests, receiver) = mpsc::channel(8);
    requests.send(resume_request).await?;
    let mut responses = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let resumed = responses
        .message()
        .await?
        .ok_or_else(|| anyhow::anyhow!("ephemeral resume ended before acceptance"))?;
    resumed_state
        .validate_response(&resumed)
        .map_err(anyhow::Error::msg)?;
    let resumed = match resumed.response {
        Some(invocation_response::Response::Accepted(accepted)) => accepted,
        other => anyhow::bail!("expected resumed ephemeral acceptance, got {other:?}"),
    };
    assert_eq!(resumed.attachment_id, accepted.attachment_id);
    assert_eq!(resumed.epoch, accepted.epoch + 1);
    let resumed_mapping = resumed
        .stream_mappings
        .first()
        .ok_or_else(|| anyhow::anyhow!("resumed acceptance omitted its input mapping"))?;
    assert_eq!(resumed_mapping.handle, mapping.handle);
    assert!(matches!(
        &resumed_mapping.high_water,
        Some(high_water)
            if high_water.highest_contiguous_sequence == 1
                && high_water.resulting_offset != first_ack.resulting_offset
                && !high_water.terminal
    ));

    let final_item = InvocationRequest {
        request: Some(invocation_request::Request::InputItem(InputStreamItem {
            transport_stream_id: 1,
            sequence: 2,
            payload: Some(input_stream_item::Payload::Value(
                SchemaValue::U32(3).try_into().map_err(anyhow::Error::msg)?,
            )),
            durable_stream_id: Some(durable_stream_id),
            epoch: resumed.epoch,
        })),
    };
    resumed_state
        .validate_trusted_request(&final_item)
        .map_err(anyhow::Error::msg)?;
    requests.send(final_item).await?;
    let end = InvocationRequest {
        request: Some(invocation_request::Request::StreamEnd(StreamEnd {
            transport_stream_id: 1,
            producer_sequence: 3,
            direction: StreamDirection::Input as i32,
            authored_by: StreamTerminalAuthor::Guest as i32,
            outcome: Some(
                StreamTerminal::Finished
                    .try_into()
                    .expect("finished terminal"),
            ),
            durable_stream_id: Some(durable_stream_id),
            epoch: resumed.epoch,
            ..Default::default()
        })),
    };
    resumed_state
        .validate_trusted_request(&end)
        .map_err(anyhow::Error::msg)?;
    requests.send(end).await?;

    while !resumed_state.is_complete() {
        let response = responses
            .message()
            .await?
            .ok_or_else(|| anyhow::anyhow!("resumed ephemeral input closed before completion"))?;
        resumed_state
            .validate_response(&response)
            .map_err(anyhow::Error::msg)?;
        match response.response {
            Some(invocation_response::Response::OutputItem(item)) => {
                assert!(
                    offsets.insert(item.durable_offset),
                    "duplicate output offset"
                );
                values.push(
                    item.value
                        .ok_or_else(|| anyhow::anyhow!("output omitted its value"))?
                        .try_into()
                        .map_err(anyhow::Error::msg)?,
                );
            }
            Some(
                invocation_response::Response::Accepted(_)
                | invocation_response::Response::InputAck(_)
                | invocation_response::Response::Result(_),
            ) => {}
            Some(invocation_response::Response::StreamEnd(end)) => assert!(matches!(
                end.outcome.and_then(|outcome| outcome.terminal),
                Some(stream_terminal::Terminal::Finished(_))
            )),
            Some(invocation_response::Response::Finished(finished)) => assert!(matches!(
                finished.outcome,
                Some(invocation_session_completion::Outcome::Success(_))
            )),
            Some(other) => anyhow::bail!("unexpected resumed input response: {other:?}"),
            None => anyhow::bail!("empty resumed input response"),
        }
    }
    assert_eq!(
        values,
        vec![
            SchemaValue::U32(70),
            SchemaValue::U32(190),
            SchemaValue::U32(30)
        ]
    );
    assert_eq!(offsets.len(), 3);
    let starts = executor
        .get_oplog(&worker_agent_id, OplogIndex::INITIAL)
        .await?
        .into_iter()
        .filter(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::AgentInvocationStarted(started)
                    if matches!(
                        &started.invocation,
                        PublicAgentInvocation::AgentMethodInvocation(method)
                            if method.method_name == "transform"
                    )
            )
        })
        .count();
    assert_eq!(starts, 1, "ResumeAttach must not restart transform");
    Ok(())
}

#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn consumed_scalar_input_survives_automatic_unload(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    consumed_input_boundary(last_unique_id, deps, fixture, "scalar").await
}

#[test]
#[timeout("2 minutes")]
async fn consumed_byte_input_survives_automatic_unload(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    consumed_input_boundary(last_unique_id, deps, fixture, "byte").await
}

#[test]
#[timeout("2 minutes")]
async fn consumed_nested_input_survives_automatic_unload(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    consumed_input_boundary(last_unique_id, deps, fixture, "nested").await
}

/// A serial agent whose invocation waits for stream input suspends, but stays busy: a second call
/// waits until the invocation returns.
#[test]
#[timeout("2 minutes")]
async fn a_stream_input_wait_on_a_serial_agent_keeps_a_second_call_pending(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.suspend.suspend_after = Duration::from_secs(1);
                config.suspend.wait_suspend_check_interval = Duration::from_millis(100);
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let parsed = agent_key!("StreamingRpcTarget", "stream-wait-pending");
    let target = executor.start_agent(&component.id, parsed.clone()).await?;
    let caller = crate::agent::keyed_agent_id(
        component.environment_id,
        &agent_key!("StreamingRpcCaller", "stream-wait-pending"),
    );
    let fingerprint = executor.get_worker_metadata(&target).await?.fingerprint.0;
    let (frames, mut responses, accepted) = open_raw_session(
        &executor,
        origin_observer_start(
            &executor,
            &component,
            &target,
            &caller,
            "StreamingRpcCaller",
            fingerprint,
            &IdempotencyKey::fresh(),
            "consume",
        ),
    )
    .await?;
    let loads = executor.instance_load_count(&target.agent_id);
    executor
        .wait_for_status(&target, AgentStatus::Suspended, Duration::from_secs(10))
        .await?;

    let ping = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        async move {
            executor
                .invoke_and_await_agent(&component, &parsed, "ping", data_value!())
                .await?
                .into_typed::<u64>()
        }
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        while executor.instance_load_count(&target.agent_id) == loads {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        !ping.is_finished(),
        "the second call ran during the input wait"
    );

    let stream_id = accepted.stream_mappings[0]
        .handle
        .as_ref()
        .unwrap()
        .stream_id;
    for frame in [
        invocation_request::Request::InputItem(InputStreamItem {
            transport_stream_id: 1,
            sequence: 0,
            durable_stream_id: stream_id,
            epoch: accepted.epoch,
            payload: Some(input_stream_item::Payload::Value(
                SchemaValue::U32(37)
                    .try_into()
                    .map_err(anyhow::Error::msg)?,
            )),
        }),
        invocation_request::Request::StreamEnd(StreamEnd {
            transport_stream_id: 1,
            producer_sequence: 1,
            direction: StreamDirection::Input as i32,
            authored_by: StreamTerminalAuthor::Guest as i32,
            outcome: Some(StreamTerminal::Finished.try_into().unwrap()),
            durable_stream_id: stream_id,
            epoch: accepted.epoch,
            ..Default::default()
        }),
    ] {
        frames
            .send(InvocationRequest {
                request: Some(frame),
            })
            .await?;
    }
    let mut output = None;
    while let Some(response) =
        tokio::time::timeout(Duration::from_secs(30), responses.message()).await??
    {
        match response.response {
            Some(invocation_response::Response::Result(result)) => {
                let Some(invocation_session_result::Result::MethodResult(value)) = result.result
                else {
                    anyhow::bail!("missing method result");
                };
                output = Some(SchemaValue::try_from(value).map_err(anyhow::Error::msg)?);
            }
            Some(invocation_response::Response::Finished(_)) => break,
            _ => {}
        }
    }
    assert_eq!(
        output,
        Some(SchemaValue::List {
            elements: vec![SchemaValue::U32(37)]
        })
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(30), ping).await???,
        42
    );
    Ok(())
}

#[test]
#[timeout("2 minutes")]
async fn generated_input_source_timer_suspends_in_flight_transfer(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.suspend.suspend_after = Duration::from_secs(1);
                config.suspend.rpc_suspend_after = Duration::from_secs(1);
                config.suspend.rpc_resume_after = Duration::from_secs(3);
                config.suspend.wait_suspend_check_interval = Duration::from_millis(100);
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let parsed = agent_key!("StreamingRpcCaller", "input-source-timer");
    let caller = executor.start_agent(&component.id, parsed.clone()).await?;
    let loads = executor.instance_load_count(&caller.agent_id);
    let metadata = executor.get_worker_metadata(&caller).await?;
    let target_parsed = agent_key!("StreamingRpcTarget", "input-source-timer");
    let target = executor
        .start_agent(&component.id, target_parsed.clone())
        .await?;
    let invocation = executor.invoke_and_await_agent(
        &component,
        &parsed,
        "transfer_input_after_timer",
        data_value!(),
    );
    tokio::pin!(invocation);
    tokio::select! {
        result = &mut invocation => anyhow::bail!("transfer completed before unload: {result:?}"),
        unloaded = tokio::time::timeout(Duration::from_secs(12), async {
            executor.wait_for_status(&caller, AgentStatus::Suspended, Duration::from_secs(10)).await?;
            while executor.worker_is_loaded(&OwnedAgentId::new(context.default_environment_id, &caller.agent_id)).await { tokio::time::sleep(Duration::from_millis(10)).await; }
            Ok::<(), anyhow::Error>(())
        }) => { unloaded??; }
    }
    let before = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let oplog = executor.get_oplog(&target, OplogIndex::INITIAL).await?;
            let count = input_consumer_history(&oplog)?
                .iter()
                .map(|record| match record {
                    StreamSessionRecord::ConsumerItemValue(record) => record.logical_item_count(),
                    _ => 0,
                })
                .sum::<usize>();
            if count >= 2 {
                return Ok::<_, anyhow::Error>(oplog);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    assert!(before.iter().any(
        |entry| matches!(&entry.entry, PublicOplogEntry::AgentInvocationStarted(start)
                if matches!(&start.invocation, PublicAgentInvocation::AgentMethodInvocation(method)
                    if method.method_name == "consume"))
    ));
    assert!(!before.iter().any(
        |entry| matches!(&entry.entry, PublicOplogEntry::AgentInvocationFinished(end)
                if end.method_name.as_deref() == Some("consume"))
    ));
    let prefix = input_consumer_history(&before)?;
    assert_eq!(
        prefix
            .iter()
            .map(|record| match record {
                StreamSessionRecord::ConsumerItemValue(record) => record.logical_item_count(),
                _ => 0,
            })
            .sum::<usize>(),
        2
    );
    assert!(
        !prefix
            .iter()
            .any(|record| matches!(record, StreamSessionRecord::ConsumerTerminal(_)))
    );
    let values = tokio::time::timeout(Duration::from_secs(60), invocation)
        .await??
        .into_typed::<Vec<u32>>()?;
    assert_eq!(values, vec![23, 169, 7, 201]);
    assert!(executor.instance_load_count(&caller.agent_id) > loads);
    assert_eq!(
        executor.get_worker_metadata(&caller).await?.fingerprint,
        metadata.fingerprint
    );
    let target_oplog = executor.get_oplog(&target, OplogIndex::INITIAL).await?;
    let target_history = input_consumer_history(&target_oplog)?;
    assert!(target_history.starts_with(&prefix));
    let observed = input_observations(
        &target_oplog,
        context.default_environment_id,
        &target.agent_id,
        executor.get_worker_metadata(&target).await?.fingerprint,
    )?;
    let prefix_observed = input_observations(
        &before,
        context.default_environment_id,
        &target.agent_id,
        executor.get_worker_metadata(&target).await?.fingerprint,
    )?;
    assert_eq!(
        prefix_observed
            .values()
            .map(|(value, _)| value.clone())
            .collect::<Vec<_>>(),
        vec![Some(SchemaValue::U32(23)), Some(SchemaValue::U32(169))]
    );
    let mut produced = BTreeMap::new();
    for entry in executor.get_oplog(&caller, OplogIndex::INITIAL).await? {
        use golem_common::model::durable_stream::{StreamId, StreamItemsPayload};
        match entry.entry {
            PublicOplogEntry::StreamItems(params) => {
                let record = StreamItemsRecord::from_value(params.record.value())
                    .map_err(anyhow::Error::msg)?;
                let stream = StreamId::derive(
                    context.default_environment_id,
                    &caller.agent_id,
                    metadata.fingerprint,
                    record.stream_id.0,
                )
                .0;
                let values = match record.payload {
                    StreamItemsPayload::Values(values) => values
                        .iter()
                        .map(|value| decode_input_value(value))
                        .collect::<anyhow::Result<Vec<_>>>()?,
                    StreamItemsPayload::PackedU8(bytes) => {
                        bytes.into_iter().map(SchemaValue::U8).collect()
                    }
                };
                assert_eq!(values.len(), record.offsets.len());
                for (index, (value, offset)) in values.into_iter().zip(record.offsets).enumerate() {
                    assert!(
                        produced
                            .insert(
                                (stream, record.first_sequence + index as u64),
                                (Some(value), offset.as_bytes().to_vec())
                            )
                            .is_none()
                    );
                }
            }
            PublicOplogEntry::StreamTerminal(params) => {
                let record = StreamTerminalRecord::from_value(params.record.value())
                    .map_err(anyhow::Error::msg)?;
                assert_eq!(record.terminal, StreamTerminal::Finished);
                let stream = StreamId::derive(
                    context.default_environment_id,
                    &caller.agent_id,
                    metadata.fingerprint,
                    record.stream_id.0,
                )
                .0;
                assert!(
                    produced
                        .insert(
                            (stream, record.sequence),
                            (None, record.offset.as_bytes().to_vec())
                        )
                        .is_none()
                );
            }
            _ => {}
        }
    }
    assert_eq!(observed, produced);
    let mut source_offsets = BTreeSet::new();
    let mut items = 0;
    let mut ends = 0;
    for record in &target_history {
        match record {
            StreamSessionRecord::ConsumerItemValue(record) => {
                for index in 0..record.logical_item_count() {
                    assert!(source_offsets.insert(record.source_offset_at(index).unwrap()));
                }
                items += record.logical_item_count();
            }
            StreamSessionRecord::ConsumerTerminal(record) => {
                assert_eq!(record.terminal, StreamTerminal::Finished);
                assert!(source_offsets.insert(record.source_offset));
                ends += 1;
            }
            _ => unreachable!(),
        }
    }
    assert_eq!((items, ends), (4, 1));
    for (id, method_name) in [
        (&caller, "transfer_input_after_timer"),
        (&target, "consume"),
    ] {
        let oplog = executor.get_oplog(id, OplogIndex::INITIAL).await?;
        assert_eq!(
            oplog
                .iter()
                .filter(|entry| matches!(&entry.entry, PublicOplogEntry::AgentInvocationStarted(start)
                    if matches!(&start.invocation, PublicAgentInvocation::AgentMethodInvocation(method)
                        if method.method_name == method_name)))
                .count(),
            1
        );
        assert_eq!(
            oplog
                .iter()
                .filter(
                    |entry| matches!(&entry.entry, PublicOplogEntry::AgentInvocationFinished(end)
                    if end.method_name.as_deref() == Some(method_name))
                )
                .count(),
            1
        );
        assert!(
            !oplog
                .iter()
                .any(|entry| matches!(entry.entry, PublicOplogEntry::Error(_)))
        );
        for entry in &oplog {
            if let PublicOplogEntry::StreamTerminal(params) = &entry.entry {
                let record = StreamTerminalRecord::from_value(params.record.value())
                    .map_err(anyhow::Error::msg)?;
                assert_eq!(record.terminal, StreamTerminal::Finished);
            }
        }
    }
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &parsed, "call_stream_free", data_value!())
            .await?
            .into_typed::<u64>()?,
        1
    );
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &target_parsed, "ping", data_value!())
            .await?
            .into_typed::<u64>()?,
        42
    );
    Ok(())
}

async fn consumed_input_boundary(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    fixture: &PrecompiledComponent,
    kind: &str,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.suspend.suspend_after = Duration::from_secs(1);
                config.suspend.wait_suspend_check_interval = Duration::from_millis(100);
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let parsed = agent_key!("StreamingRpcTarget", format!("consumed-{kind}"));
    let id = executor.start_agent(&component.id, parsed.clone()).await?;
    let metadata = executor.get_worker_metadata(&id).await?;
    let loads = executor.instance_load_count(&id.agent_id);
    let wire = |value: SchemaValue| value.try_into().map_err(anyhow::Error::msg);
    let stream = |stream_id| golem_schema::proto::golem::schema::SchemaValue {
        value: Some(schema_value::Value::StreamReference(
            SchemaValueStreamReference { stream_id },
        )),
    };
    let numbers = [23, 169, 7, 201];
    let (method, argument, streams, expected) = match kind {
        "byte" => {
            let values = numbers
                .iter()
                .map(|value| SchemaValue::U8(*value as u8))
                .collect::<Vec<_>>();
            (
                "consume_bytes_before_timer",
                stream(1),
                vec![values.clone()],
                SchemaValue::List { elements: values },
            )
        }
        "nested" => {
            let labels = vec![
                SchemaValue::String("left".into()),
                SchemaValue::String("right".into()),
            ];
            let values = numbers
                .iter()
                .map(|value| SchemaValue::U32(*value))
                .collect::<Vec<_>>();
            let argument = golem_schema::proto::golem::schema::SchemaValue {
                value: Some(schema_value::Value::RecordValue(RecordValue {
                    fields: vec![
                        stream(1),
                        golem_schema::proto::golem::schema::SchemaValue {
                            value: Some(schema_value::Value::OptionValue(Box::new(
                                golem_schema::proto::golem::schema::OptionValue {
                                    inner: Some(Box::new(stream(2))),
                                },
                            ))),
                        },
                    ],
                })),
            };
            (
                "consume_nested_before_timer",
                argument,
                vec![labels.clone(), values.clone()],
                SchemaValue::Tuple {
                    elements: vec![
                        SchemaValue::List { elements: labels },
                        SchemaValue::List { elements: values },
                    ],
                },
            )
        }
        _ => {
            let values = numbers
                .iter()
                .map(|value| SchemaValue::U32(*value))
                .collect::<Vec<_>>();
            (
                "consume_before_timer",
                stream(1),
                vec![values.clone()],
                SchemaValue::List { elements: values },
            )
        }
    };
    let start_key = IdempotencyKey::fresh();
    let start = InvocationRequest {
        request: Some(invocation_request::Request::Start(InvocationStart {
            allow_streams: true,
            captured_method_input: None,
            target: Some(crate::agent::id_target(&id)),
            constructor: None,
            component_id: None,
            method_name: Some(method.into()),
            input: Some(golem_schema::proto::golem::schema::SchemaValue {
                value: Some(schema_value::Value::RecordValue(RecordValue {
                    fields: vec![argument],
                })),
            }),
            request_key: Some(
                InvocationRequestKey::external(executor.idempotency_scope(), Some(&start_key))
                    .into(),
            ),
            idempotency_key: Some(start_key.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            environment_id: Some(component.environment_id.into()),
            component_owner_account_id: Some(component.account_id.into()),
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
            caller: Some(callers::anonymous().into()),
            ..Default::default()
        })),
    };
    let mut state = InvocationSessionState::default();
    state
        .validate_trusted_request(&start)
        .map_err(anyhow::Error::msg)?;
    let (requests, receiver) = mpsc::channel(8);
    requests.send(start).await?;
    let mut responses = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let response = responses.message().await?.unwrap();
    state
        .validate_response(&response)
        .map_err(anyhow::Error::msg)?;
    let Some(invocation_response::Response::Accepted(accepted)) = response.response else {
        anyhow::bail!("not accepted")
    };
    let accepted = await_session_readiness(&mut responses, Some(&mut state), accepted).await?;
    assert_eq!(accepted.stream_mappings.len(), streams.len());
    let mut acknowledged = BTreeMap::new();
    for (index, values) in streams.iter().enumerate() {
        let transport_stream_id = index as u64 + 1;
        let mapping = accepted
            .stream_mappings
            .iter()
            .find(|mapping| mapping.transport_stream_id == transport_stream_id)
            .unwrap();
        let durable_stream_id = mapping.handle.as_ref().unwrap().stream_id;
        for (sequence, value) in values.iter().enumerate() {
            let item = InvocationRequest {
                request: Some(invocation_request::Request::InputItem(InputStreamItem {
                    transport_stream_id,
                    sequence: sequence as u64,
                    payload: Some(input_stream_item::Payload::Value(wire(value.clone())?)),
                    durable_stream_id,
                    epoch: accepted.epoch,
                })),
            };
            state
                .validate_trusted_request(&item)
                .map_err(anyhow::Error::msg)?;
            requests.send(item).await?;
            let response = responses.message().await?.unwrap();
            state
                .validate_response(&response)
                .map_err(anyhow::Error::msg)?;
            let Some(invocation_response::Response::InputAck(ack)) = response.response else {
                anyhow::bail!("expected item ACK")
            };
            assert_eq!(ack.highest_contiguous_sequence, sequence as u64);
            assert_eq!(ack.logical_item_count, 1);
            assert!(!ack.resulting_offset.is_empty());
            let stream_uuid: uuid::Uuid = durable_stream_id.unwrap().into();
            assert!(
                acknowledged
                    .insert(
                        (stream_uuid, sequence as u64),
                        (Some(value.clone()), ack.resulting_offset)
                    )
                    .is_none()
            );
            if index == 0 && sequence == 0 {
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        if input_consumer_history(
                            &executor.get_oplog(&id, OplogIndex::INITIAL).await?,
                        )?
                        .iter()
                        .any(|record| matches!(record, StreamSessionRecord::ConsumerItemValue(_)))
                        {
                            return Ok::<(), anyhow::Error>(());
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                })
                .await??;
                // A wait for outstanding external input is passive: the agent suspends, and
                // the next item wakes it.
                executor
                    .wait_for_status(&id, AgentStatus::Suspended, Duration::from_secs(10))
                    .await?;
                tokio::time::timeout(Duration::from_secs(10), async {
                    while executor
                        .worker_is_loaded(&OwnedAgentId::new(
                            context.default_environment_id,
                            &id.agent_id,
                        ))
                        .await
                    {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await?;
                assert_eq!(executor.instance_load_count(&id.agent_id), loads);
                assert!(
                    executor
                        .get_oplog(&id, OplogIndex::INITIAL)
                        .await?
                        .iter()
                        .any(|entry| matches!(entry.entry, PublicOplogEntry::Suspend(_)))
                );
            }
            if index == 0 && sequence == 1 {
                tokio::time::timeout(Duration::from_secs(10), async {
                    while executor.instance_load_count(&id.agent_id) == loads {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await?;
            }
        }
        let end = InvocationRequest {
            request: Some(invocation_request::Request::StreamEnd(StreamEnd {
                transport_stream_id,
                producer_sequence: values.len() as u64,
                direction: StreamDirection::Input as i32,
                authored_by: StreamTerminalAuthor::Guest as i32,
                outcome: Some(
                    StreamTerminal::Finished
                        .try_into()
                        .expect("finished terminal"),
                ),
                durable_stream_id,
                epoch: accepted.epoch,
                ..Default::default()
            })),
        };
        state
            .validate_trusted_request(&end)
            .map_err(anyhow::Error::msg)?;
        requests.send(end).await?;
        let response = responses.message().await?.unwrap();
        state
            .validate_response(&response)
            .map_err(anyhow::Error::msg)?;
        let Some(invocation_response::Response::InputAck(ack)) = response.response else {
            anyhow::bail!("expected terminal ACK")
        };
        assert_eq!(ack.highest_contiguous_sequence, values.len() as u64);
        assert!(!ack.resulting_offset.is_empty());
        let stream_uuid: uuid::Uuid = durable_stream_id.unwrap().into();
        assert!(
            acknowledged
                .insert(
                    (stream_uuid, values.len() as u64),
                    (None, ack.resulting_offset)
                )
                .is_none()
        );
    }
    tokio::select! {
        response = responses.message() => anyhow::bail!("result before unload: {response:?}"),
        unloaded = tokio::time::timeout(Duration::from_secs(10), async {
            executor.wait_for_status(&id, AgentStatus::Suspended, Duration::from_secs(8)).await?;
            while executor.worker_is_loaded(&OwnedAgentId::new(context.default_environment_id, &id.agent_id)).await { tokio::time::sleep(Duration::from_millis(10)).await; }
            Ok::<(), anyhow::Error>(())
        }) => { unloaded??; }
    }
    let oplog = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
    assert!(!oplog.iter().any(
        |entry| matches!(&entry.entry, PublicOplogEntry::AgentInvocationFinished(end)
                if end.method_name.as_deref() == Some(method))
    ));
    let consumed = input_consumer_history(&oplog)?;
    let mut item_count = 0;
    let mut terminals = 0;
    let mut journal_offsets = BTreeSet::new();
    for record in &consumed {
        match record {
            StreamSessionRecord::ConsumerItemValue(record) => {
                for index in 0..record.logical_item_count() {
                    assert!(
                        journal_offsets
                            .insert(record.source_offset_at(index).unwrap().as_bytes().to_vec())
                    );
                }
                item_count += record.logical_item_count();
            }
            StreamSessionRecord::ConsumerTerminal(record) => {
                assert_eq!(record.terminal, StreamTerminal::Finished);
                assert!(journal_offsets.insert(record.source_offset.as_bytes().to_vec()));
                terminals += 1;
            }
            _ => unreachable!(),
        }
    }
    assert_eq!(item_count, streams.iter().map(Vec::len).sum::<usize>());
    assert_eq!(terminals, streams.len());
    assert_eq!(
        input_observations(
            &oplog,
            context.default_environment_id,
            &id.agent_id,
            metadata.fingerprint
        )?,
        acknowledged
    );
    let mut results = 0;
    let mut finishes = 0;
    while !state.is_complete() {
        let response = responses.message().await?.unwrap();
        state
            .validate_response(&response)
            .map_err(anyhow::Error::msg)?;
        match response.response {
            Some(invocation_response::Response::Result(result)) => {
                let Some(invocation_session_result::Result::MethodResult(value)) = result.result
                else {
                    anyhow::bail!("failed result")
                };
                assert_eq!(
                    SchemaValue::try_from(value).map_err(anyhow::Error::msg)?,
                    expected
                );
                results += 1;
            }
            Some(invocation_response::Response::Finished(finished)) => {
                assert!(matches!(
                    finished.outcome,
                    Some(invocation_session_completion::Outcome::Success(_))
                ));
                finishes += 1;
            }
            other => anyhow::bail!("unexpected resumed response: {other:?}"),
        }
    }
    assert_eq!((results, finishes), (1, 1));
    assert!(executor.instance_load_count(&id.agent_id) > loads);
    assert_eq!(
        executor.get_worker_metadata(&id).await?.fingerprint,
        metadata.fingerprint
    );
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &parsed, "scalar_value", data_value!())
            .await?
            .into_typed::<u64>()?,
        1
    );
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &parsed, "ping", data_value!())
            .await?
            .into_typed::<u64>()?,
        42
    );
    let oplog = executor.get_oplog(&id, OplogIndex::INITIAL).await?;
    assert_eq!(input_consumer_history(&oplog)?, consumed);
    let mut consumed_at_suspend = Vec::new();
    let mut consumed_count = 0;
    for entry in &oplog {
        if let PublicOplogEntry::StreamSession(session) = &entry.entry {
            match StreamSessionRecord::from_value(session.record.value())
                .map_err(anyhow::Error::msg)?
            {
                StreamSessionRecord::ConsumerItemValue(record) => {
                    consumed_count += record.logical_item_count()
                }
                StreamSessionRecord::ConsumerTerminal(_) => consumed_count += 1,
                _ => {}
            }
        }
        if matches!(entry.entry, PublicOplogEntry::Suspend(_)) {
            consumed_at_suspend.push(consumed_count);
        }
    }
    // The first suspension waits for the second input item; the last one waits for the timer.
    assert_eq!(consumed_at_suspend.first(), Some(&1));
    assert_eq!(consumed_at_suspend.last(), Some(&acknowledged.len()));
    assert!(
        !oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Error(_)))
    );
    for entry in &oplog {
        if let PublicOplogEntry::StreamTerminal(params) = &entry.entry {
            let record = StreamTerminalRecord::from_value(params.record.value())
                .map_err(anyhow::Error::msg)?;
            assert_eq!(record.terminal, StreamTerminal::Finished);
        }
    }
    Ok(())
}

fn decode_input_value(bytes: &[u8]) -> anyhow::Result<SchemaValue> {
    use prost::Message;
    SchemaValue::try_from(golem_schema::proto::golem::schema::SchemaValue::decode(
        bytes,
    )?)
    .map_err(anyhow::Error::msg)
}

type InputObservations = BTreeMap<(uuid::Uuid, u64), (Option<SchemaValue>, Vec<u8>)>;

fn input_observations(
    oplog: &[PublicOplogEntryWithIndex],
    environment: golem_common::model::environment::EnvironmentId,
    agent: &AgentId,
    fingerprint: golem_common::model::AgentFingerprint,
) -> anyhow::Result<InputObservations> {
    use golem_common::model::durable_stream::{StreamId, StreamRecordReference};
    let mut result = BTreeMap::new();
    let mut next_ordinals = BTreeMap::new();
    for observation in input_consumer_history(oplog)? {
        let (reader, ordinal, values) = match observation {
            StreamSessionRecord::ConsumerItemValue(record) => {
                let values: Vec<SchemaValue> = if record.packed_u8 {
                    record.value.iter().copied().map(SchemaValue::U8).collect()
                } else {
                    vec![decode_input_value(&record.value)?]
                };
                let values = values
                    .into_iter()
                    .enumerate()
                    .map(|(index, value)| {
                        (
                            Some(value),
                            record.source_offset_at(index).unwrap().as_bytes().to_vec(),
                        )
                    })
                    .collect::<Vec<_>>();
                (record.reader_id, record.consumer_read_ordinal, values)
            }
            StreamSessionRecord::ConsumerTerminal(record) => {
                assert_eq!(record.terminal, StreamTerminal::Finished);
                (
                    record.reader_id,
                    record.consumer_read_ordinal,
                    vec![(None, record.source_offset.as_bytes().to_vec())],
                )
            }
            _ => unreachable!(),
        };
        let introducing = oplog
            .iter()
            .find(|entry| entry.oplog_index == reader.introducing_oplog_index)
            .ok_or_else(|| anyhow::anyhow!("consumer reader binding entry missing"))?;
        let PublicOplogEntry::StreamSession(session) = &introducing.entry else {
            anyhow::bail!("consumer reader was not introduced by a session binding");
        };
        let bindings = match StreamSessionRecord::from_value(session.record.value())
            .map_err(anyhow::Error::msg)?
        {
            StreamSessionRecord::Prepared(record) => record.stream_mappings,
            StreamSessionRecord::Mapping(record) => vec![record.mapping],
            StreamSessionRecord::RemoteResult(record) => record.stream_mappings,
            StreamSessionRecord::ConsumerItemValue(record) => record.recursive_mappings,
            _ => anyhow::bail!("consumer reader entry has no binding table"),
        };
        let binding = bindings
            .get(reader.binding_slot as usize)
            .ok_or_else(|| anyhow::anyhow!("consumer binding slot missing"))?;
        let stream = match &binding.source {
            StreamRecordReference::Local(local) => {
                StreamId::derive(environment, agent, fingerprint, local.0).0
            }
            StreamRecordReference::Foreign(handle) => handle.stream_id.0,
        };
        // Ordinals count logical items, including each byte in a packed read, not batches.
        let next = next_ordinals.entry(stream).or_insert(0);
        assert_eq!(ordinal, *next);
        *next += values.len() as u64;
        for (index, value) in values.into_iter().enumerate() {
            assert!(
                result
                    .insert((stream, ordinal + index as u64), value)
                    .is_none()
            );
        }
    }
    Ok(result)
}

fn input_consumer_history(
    oplog: &[PublicOplogEntryWithIndex],
) -> anyhow::Result<Vec<StreamSessionRecord>> {
    let mut result = Vec::new();
    for entry in oplog {
        if let PublicOplogEntry::StreamSession(session) = &entry.entry {
            let record = StreamSessionRecord::from_value(session.record.value())
                .map_err(anyhow::Error::msg)?;
            if matches!(
                record,
                StreamSessionRecord::ConsumerItemValue(_)
                    | StreamSessionRecord::ConsumerTerminal(_)
            ) {
                result.push(record);
            }
        }
    }
    Ok(result)
}

#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn durable_streaming_input_recovers_after_executor_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let agent_id = agent_key!("StreamingRpcTarget", "disconnect-after-acceptance");
    let worker_agent_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let metadata = executor.get_worker_metadata(&worker_agent_id).await?;
    let input = golem_schema::proto::golem::schema::SchemaValue {
        value: Some(schema_value::Value::RecordValue(RecordValue {
            fields: vec![golem_schema::proto::golem::schema::SchemaValue {
                value: Some(schema_value::Value::StreamReference(
                    SchemaValueStreamReference { stream_id: 1 },
                )),
            }],
        })),
    };
    let idempotency_key = IdempotencyKey::fresh();
    let attempt_id = Some(uuid::Uuid::new_v4().into());
    let start_request = InvocationRequest {
        request: Some(invocation_request::Request::Start(InvocationStart {
            allow_streams: true,
            captured_method_input: None,
            target: Some(crate::agent::id_target(&worker_agent_id)),
            constructor: None,
            component_id: None,
            method_name: Some("consume".to_string()),
            input: Some(input),
            request_key: Some(
                InvocationRequestKey::external(
                    executor.idempotency_scope(),
                    Some(&idempotency_key),
                )
                .into(),
            ),
            idempotency_key: Some(idempotency_key.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            environment_id: Some(component.environment_id.into()),
            component_owner_account_id: Some(component.account_id.into()),
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
            freshness_disposition:
                golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
                    as i32,
            attempt_id,
            expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
            caller: Some(callers::anonymous().into()),
            ..Default::default()
        })),
    };

    let mut state = InvocationSessionState::default();
    state
        .validate_trusted_request(&start_request)
        .map_err(anyhow::Error::msg)?;
    let (requests, receiver) = mpsc::channel(8);
    requests.send(start_request.clone()).await?;
    let mut responses = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let first = responses
        .message()
        .await?
        .ok_or_else(|| anyhow::anyhow!("streaming invocation ended before acceptance"))?;
    state
        .validate_response(&first)
        .map_err(anyhow::Error::msg)?;
    let first_accepted = match first.response {
        Some(invocation_response::Response::Accepted(accepted)) => accepted,
        other => anyhow::bail!("expected durable acceptance, got {other:?}"),
    };
    let first_accepted =
        await_session_readiness(&mut responses, Some(&mut state), first_accepted).await?;
    let first_mapping = first_accepted
        .stream_mappings
        .first()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("durable acceptance omitted its input mapping"))?;
    let first_durable_stream_id = first_mapping
        .handle
        .as_ref()
        .and_then(|handle| handle.stream_id)
        .ok_or_else(|| anyhow::anyhow!("durable input mapping omitted its stream ID"))?;
    let first_item = InvocationRequest {
        request: Some(invocation_request::Request::InputItem(InputStreamItem {
            transport_stream_id: 1,
            sequence: 0,
            payload: Some(input_stream_item::Payload::Value(
                SchemaValue::U32(1).try_into().map_err(anyhow::Error::msg)?,
            )),
            durable_stream_id: Some(first_durable_stream_id),
            epoch: first_accepted.epoch,
        })),
    };
    state
        .validate_trusted_request(&first_item)
        .map_err(anyhow::Error::msg)?;
    requests.send(first_item.clone()).await?;
    let first_ack = responses
        .message()
        .await?
        .ok_or_else(|| anyhow::anyhow!("durable input ended before its first ACK"))?;
    state
        .validate_response(&first_ack)
        .map_err(anyhow::Error::msg)?;
    let first_ack_value = match &first_ack.response {
        Some(invocation_response::Response::InputAck(ack)) => ack.clone(),
        other => anyhow::bail!("expected first durable input ACK, got {other:?}"),
    };

    for (sequence, value) in [(1_u64, 2_u32), (2, 3)] {
        let item = InvocationRequest {
            request: Some(invocation_request::Request::InputItem(InputStreamItem {
                transport_stream_id: 1,
                sequence,
                payload: Some(input_stream_item::Payload::Value(
                    SchemaValue::U32(value)
                        .try_into()
                        .map_err(anyhow::Error::msg)?,
                )),
                durable_stream_id: Some(first_durable_stream_id),
                epoch: first_accepted.epoch,
            })),
        };
        state
            .validate_trusted_request(&item)
            .map_err(anyhow::Error::msg)?;
        requests.send(item.clone()).await?;
        let ack = responses
            .message()
            .await?
            .ok_or_else(|| anyhow::anyhow!("durable input ended before its ACK"))?;
        state.validate_response(&ack).map_err(anyhow::Error::msg)?;
        assert!(matches!(
            &ack.response,
            Some(invocation_response::Response::InputAck(ack))
                if ack.highest_contiguous_sequence == sequence
                    && ack.logical_item_count == 1
                    && !ack.resulting_offset.is_empty()
        ));
    }
    let end = InvocationRequest {
        request: Some(invocation_request::Request::StreamEnd(StreamEnd {
            transport_stream_id: 1,
            producer_sequence: 3,
            direction: StreamDirection::Input as i32,
            authored_by: StreamTerminalAuthor::Guest as i32,
            outcome: Some(
                StreamTerminal::Finished
                    .try_into()
                    .expect("finished terminal"),
            ),
            durable_stream_id: Some(first_durable_stream_id),
            epoch: first_accepted.epoch,
            ..Default::default()
        })),
    };
    state
        .validate_trusted_request(&end)
        .map_err(anyhow::Error::msg)?;
    requests.send(end).await?;
    drop(requests);

    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let oplog = executor
                .get_oplog(&worker_agent_id, OplogIndex::INITIAL)
                .await?;
            let terminal_committed = oplog.iter().any(|entry| {
                matches!(&entry.entry, PublicOplogEntry::StreamTerminal(params)
                    if StreamTerminalRecord::from_value(params.record.value()).unwrap().terminal
                        == StreamTerminal::Finished)
            });
            let invocation_finished = oplog.iter().any(|entry| {
                matches!(&entry.entry, PublicOplogEntry::AgentInvocationFinished(finished)
                    if finished.method_name.as_deref() == Some("consume"))
            });
            if terminal_committed && invocation_finished {
                return Ok::<(), anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("invocation did not finish with its terminal ACK unread"))??;
    let before_restart = executor
        .get_oplog(&worker_agent_id, OplogIndex::INITIAL)
        .await?;
    let committed_terminals = before_restart
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::StreamTerminal(params) => Some((
                entry.oplog_index,
                StreamTerminalRecord::from_value(params.record.value()).unwrap(),
            )),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(committed_terminals.len(), 1);
    assert_eq!(committed_terminals[0].1.terminal, StreamTerminal::Finished);
    let consumed_before_restart = input_consumer_history(&before_restart)?;
    drop(responses);
    drop(executor);

    let executor = golem_worker_executor_test_utils::start(deps, &context).await?;
    let Some(invocation_request::Request::Start(start)) = start_request.request.as_ref() else {
        anyhow::bail!("durable input restart request is not Start");
    };
    let resume_request = InvocationRequest {
        request: Some(invocation_request::Request::ResumeAttach(ResumeAttach {
            idempotency_key: first_accepted.idempotency_key,
            agent_id: crate::agent::start_target_id(start),
            environment_id: start.environment_id,
            attachment_id: first_accepted.attachment_id,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: start.expected_callee_fingerprint,
            expected_epoch: first_accepted.epoch,
            operation: ResumeOperation::Resume as i32,
            cursors: Vec::new(),
            auth_ctx: start.auth_ctx.clone(),
            caller: start.caller.clone(),
        })),
    };
    let mut final_state = InvocationSessionState::default();
    final_state
        .validate_trusted_request(&resume_request)
        .map_err(anyhow::Error::msg)?;
    let (requests, receiver) = mpsc::channel(8);
    requests.send(resume_request).await?;
    let mut responses = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let accepted = responses
        .message()
        .await?
        .ok_or_else(|| anyhow::anyhow!("terminal retry ended before acceptance"))?;
    final_state
        .validate_response(&accepted)
        .map_err(anyhow::Error::msg)?;
    let accepted = match accepted.response {
        Some(invocation_response::Response::Accepted(accepted)) => accepted,
        other => anyhow::bail!("expected terminal retry acceptance, got {other:?}"),
    };
    assert_eq!(accepted.attachment_id, first_accepted.attachment_id);
    assert_ne!(accepted.attempt_id, first_accepted.attempt_id);
    assert_eq!(accepted.epoch, first_accepted.epoch + 1);
    assert_eq!(accepted.stream_mappings.len(), 1);
    let mapping = accepted
        .stream_mappings
        .first()
        .ok_or_else(|| anyhow::anyhow!("terminal retry acceptance omitted its input mapping"))?;
    assert_eq!(mapping.transport_stream_id, 1);
    assert_eq!(mapping.handle, first_mapping.handle);
    assert!(matches!(
        &mapping.high_water,
        Some(high_water)
            if high_water.highest_contiguous_sequence == 3
                && high_water.resulting_offset != first_ack_value.resulting_offset
                && high_water.terminal
    ));

    let mut result = None;
    let mut terminal_ack_count = 0;
    while !final_state.is_complete() {
        let response = responses
            .message()
            .await?
            .ok_or_else(|| anyhow::anyhow!("terminal retry closed before completion"))?;
        final_state
            .validate_response(&response)
            .map_err(anyhow::Error::msg)?;
        match response.response {
            Some(invocation_response::Response::InputAck(ack)) => {
                terminal_ack_count += 1;
                assert_eq!(ack.highest_contiguous_sequence, 3);
                assert_eq!(ack.logical_item_count, 1);
                assert!(!ack.resulting_offset.is_empty());
            }
            Some(invocation_response::Response::Result(invocation_result)) => {
                let value = match invocation_result.result {
                    Some(invocation_session_result::Result::MethodResult(value)) => value,
                    other => anyhow::bail!("expected method result, got {other:?}"),
                };
                result = Some(SchemaValue::try_from(value).map_err(anyhow::Error::msg)?);
            }
            Some(invocation_response::Response::Finished(finished)) => assert!(
                matches!(
                    finished.outcome,
                    Some(invocation_session_completion::Outcome::Success(_))
                ),
                "unexpected terminal retry completion: {finished:?}"
            ),
            Some(other) => anyhow::bail!("unexpected terminal retry response: {other:?}"),
            None => anyhow::bail!("empty terminal retry response"),
        }
    }
    assert_eq!(terminal_ack_count, 0);
    assert_eq!(
        result,
        Some(SchemaValue::List {
            elements: vec![
                SchemaValue::U32(1),
                SchemaValue::U32(2),
                SchemaValue::U32(3)
            ],
        })
    );

    // A new guest invocation forces reconstruction even if the completed session was served
    // from its persisted result without loading the guest.
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &agent_id, "ping", data_value!())
            .await?
            .into_typed::<u64>()?,
        42
    );
    assert!(executor.instance_load_count(&worker_agent_id.agent_id) > 0);
    let oplog = executor
        .get_oplog(&worker_agent_id, OplogIndex::INITIAL)
        .await?;
    let recovered_terminals = oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::StreamTerminal(params) => Some((
                entry.oplog_index,
                StreamTerminalRecord::from_value(params.record.value()).unwrap(),
            )),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(recovered_terminals, committed_terminals);
    assert_eq!(input_consumer_history(&oplog)?, consumed_before_restart);
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(&entry.entry, PublicOplogEntry::AgentInvocationStarted(started)
                if matches!(&started.invocation, PublicAgentInvocation::AgentMethodInvocation(method)
                    if method.method_name == "consume")))
            .count(),
        1,
        "reconstruction must not queue another consume invocation"
    );
    assert_eq!(
        oplog
            .iter()
            .filter(
                |entry| matches!(&entry.entry, PublicOplogEntry::AgentInvocationFinished(finished)
                if finished.method_name.as_deref() == Some("consume"))
            )
            .count(),
        1,
        "reconstruction must preserve the completed consume invocation"
    );
    Ok(())
}

#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn resuming_a_finished_session_with_guest_cancelled_input_replays_completion(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let agent_id = agent_key!("StreamingRpcTarget", "resume-after-guest-drop");
    let worker_agent_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let metadata = executor.get_worker_metadata(&worker_agent_id).await?;
    let input = golem_schema::proto::golem::schema::SchemaValue {
        value: Some(schema_value::Value::RecordValue(RecordValue {
            fields: vec![golem_schema::proto::golem::schema::SchemaValue {
                value: Some(schema_value::Value::StreamReference(
                    SchemaValueStreamReference { stream_id: 1 },
                )),
            }],
        })),
    };
    let start_key = IdempotencyKey::fresh();
    let start_request = InvocationRequest {
        request: Some(invocation_request::Request::Start(InvocationStart {
            allow_streams: true,
            captured_method_input: None,
            target: Some(crate::agent::id_target(&worker_agent_id)),
            constructor: None,
            component_id: None,
            method_name: Some("drop_input".to_string()),
            input: Some(input),
            request_key: Some(
                InvocationRequestKey::external(executor.idempotency_scope(), Some(&start_key))
                    .into(),
            ),
            idempotency_key: Some(start_key.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            environment_id: Some(component.environment_id.into()),
            component_owner_account_id: Some(component.account_id.into()),
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
            freshness_disposition:
                golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
                    as i32,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
            caller: Some(callers::anonymous().into()),
            ..Default::default()
        })),
    };

    let mut state = InvocationSessionState::default();
    state
        .validate_trusted_request(&start_request)
        .map_err(anyhow::Error::msg)?;
    let (requests, receiver) = mpsc::channel(8);
    requests.send(start_request.clone()).await?;
    let mut responses = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let first = responses
        .message()
        .await?
        .ok_or_else(|| anyhow::anyhow!("streaming invocation ended before acceptance"))?;
    state
        .validate_response(&first)
        .map_err(anyhow::Error::msg)?;
    let first_accepted = match first.response {
        Some(invocation_response::Response::Accepted(accepted)) => accepted,
        other => anyhow::bail!("expected durable acceptance, got {other:?}"),
    };
    let first_accepted =
        await_session_readiness(&mut responses, Some(&mut state), first_accepted).await?;
    let first_mapping = first_accepted
        .stream_mappings
        .first()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("durable acceptance omitted its input mapping"))?;

    let mut first_input_cancelled = false;
    let mut first_result = None;
    while !state.is_complete() {
        let response = responses
            .message()
            .await?
            .ok_or_else(|| anyhow::anyhow!("first attempt closed before completion"))?;
        state
            .validate_response(&response)
            .map_err(anyhow::Error::msg)?;
        match response.response {
            Some(invocation_response::Response::StreamEnd(cancel)) => {
                assert_eq!(cancel.transport_stream_id, 1);
                assert_eq!(cancel.direction, StreamDirection::Input as i32);
                assert!(matches!(
                    cancel.outcome.and_then(|outcome| outcome.terminal),
                    Some(stream_terminal::Terminal::ConsumerCancelled(_))
                ));
                first_input_cancelled = true;
            }
            Some(invocation_response::Response::Result(invocation_result)) => {
                let value = match invocation_result.result {
                    Some(invocation_session_result::Result::MethodResult(value)) => value,
                    other => anyhow::bail!("expected method result, got {other:?}"),
                };
                first_result = Some(SchemaValue::try_from(value).map_err(anyhow::Error::msg)?);
            }
            Some(invocation_response::Response::Finished(finished)) => assert!(
                matches!(
                    finished.outcome,
                    Some(invocation_session_completion::Outcome::Success(_))
                ),
                "unexpected first attempt completion: {finished:?}"
            ),
            Some(other) => anyhow::bail!("unexpected first attempt response: {other:?}"),
            None => anyhow::bail!("empty first attempt response"),
        }
    }
    assert!(
        first_input_cancelled,
        "the guest drop did not cancel the input stream"
    );
    assert_eq!(first_result, Some(SchemaValue::U64(42)));
    drop(requests);
    drop(responses);

    // Finished precedes asynchronous attachment cleanup; Resume requires the persisted detach.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            for entry in executor
                .get_oplog(&worker_agent_id, OplogIndex::INITIAL)
                .await?
            {
                if let PublicOplogEntry::StreamSession(session) = entry.entry
                    && matches!(
                        StreamSessionRecord::from_value(session.record.value())
                            .map_err(anyhow::Error::msg)?,
                        StreamSessionRecord::Detached(record)
                            if record.epoch == first_accepted.epoch
                    )
                {
                    return Ok::<(), anyhow::Error>(());
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("finished session did not detach before resume"))??;

    let Some(invocation_request::Request::Start(start)) = start_request.request.as_ref() else {
        anyhow::bail!("durable input resume request is not Start");
    };
    let resume_request = InvocationRequest {
        request: Some(invocation_request::Request::ResumeAttach(ResumeAttach {
            idempotency_key: first_accepted.idempotency_key,
            agent_id: crate::agent::start_target_id(start),
            environment_id: start.environment_id,
            attachment_id: first_accepted.attachment_id,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: start.expected_callee_fingerprint,
            expected_epoch: first_accepted.epoch,
            operation: ResumeOperation::Resume as i32,
            cursors: Vec::new(),
            auth_ctx: start.auth_ctx.clone(),
            caller: start.caller.clone(),
        })),
    };
    let mut final_state = InvocationSessionState::default();
    final_state
        .validate_trusted_request(&resume_request)
        .map_err(anyhow::Error::msg)?;
    let (requests, receiver) = mpsc::channel(8);
    requests.send(resume_request).await?;
    let mut responses = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let accepted = responses
        .message()
        .await?
        .ok_or_else(|| anyhow::anyhow!("resume ended before acceptance"))?;
    final_state
        .validate_response(&accepted)
        .map_err(anyhow::Error::msg)?;
    let accepted = match accepted.response {
        Some(invocation_response::Response::Accepted(accepted)) => accepted,
        other => anyhow::bail!("expected resume acceptance, got {other:?}"),
    };
    assert_eq!(accepted.attachment_id, first_accepted.attachment_id);
    assert_ne!(accepted.attempt_id, first_accepted.attempt_id);
    assert_eq!(accepted.epoch, first_accepted.epoch + 1);
    assert_eq!(accepted.stream_mappings.len(), 1);
    let mapping = accepted
        .stream_mappings
        .first()
        .ok_or_else(|| anyhow::anyhow!("resume acceptance omitted its input mapping"))?;
    assert_eq!(mapping.transport_stream_id, 1);
    assert_eq!(mapping.handle, first_mapping.handle);
    assert!(
        matches!(&mapping.high_water, Some(high_water) if high_water.terminal),
        "resume acceptance did not announce the cancelled input as terminal: {mapping:?}"
    );

    let mut result = None;
    while !final_state.is_complete() {
        let response = responses
            .message()
            .await?
            .ok_or_else(|| anyhow::anyhow!("resumed session closed before completion"))?;
        final_state
            .validate_response(&response)
            .map_err(anyhow::Error::msg)?;
        match response.response {
            Some(invocation_response::Response::Result(invocation_result)) => {
                let value = match invocation_result.result {
                    Some(invocation_session_result::Result::MethodResult(value)) => value,
                    other => anyhow::bail!("expected method result, got {other:?}"),
                };
                result = Some(SchemaValue::try_from(value).map_err(anyhow::Error::msg)?);
            }
            Some(invocation_response::Response::Finished(finished)) => assert!(
                matches!(
                    finished.outcome,
                    Some(invocation_session_completion::Outcome::Success(_))
                ),
                "unexpected resumed completion: {finished:?}"
            ),
            Some(other) => anyhow::bail!("unexpected resumed session response: {other:?}"),
            None => anyhow::bail!("empty resumed session response"),
        }
    }
    assert_eq!(result, Some(SchemaValue::U64(42)));
    Ok(())
}

#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn reacquire_permits_restart_preserves_accepted_queued_live_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("large_dynamic_memory")] large_dynamic_memory: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const EXECUTOR_MEMORY_BYTES: u64 = 32 * 1024 * 1024;
    const GROWTH_MIB: u64 = 30;
    const QUEUE_GATE_MILLIS: u64 = 5_000;

    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.memory.system_memory_override = Some(EXECUTOR_MEMORY_BYTES);
                config.memory.worker_memory_ratio = 1.0;
                config.memory.component_size_coefficient = 0.0;
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, large_dynamic_memory)
        .store()
        .await?;

    let victim_agent = agent_key!("LargeDynamicMemoryAgent", "live-queue-reacquire-victim");
    let victim_worker = executor
        .start_agent(&component.id, victim_agent.clone())
        .await?;
    let victim_owned = OwnedAgentId::new(context.default_environment_id, &victim_worker.agent_id);
    tokio::time::timeout(Duration::from_secs(10), async {
        while executor.worker_eviction_class(&victim_owned).await != Some(EvictionClass::LoadedIdle)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the co-resident worker must become idle and evictable");

    let target_agent = agent_key!("LargeDynamicMemoryAgent", "live-queue-reacquire-target");
    let target_worker = executor
        .start_agent(&component.id, target_agent.clone())
        .await?;
    let target_owned = OwnedAgentId::new(context.default_environment_id, &target_worker.agent_id);
    let victim_bytes = executor.worker_memory_requirement(&victim_owned).await?;
    let target_bytes = executor.worker_memory_requirement(&target_owned).await?;
    let growth_bytes = GROWTH_MIB * 1024 * 1024;
    assert!(victim_bytes + target_bytes <= EXECUTOR_MEMORY_BYTES);
    assert!(target_bytes + growth_bytes <= EXECUTOR_MEMORY_BYTES);
    assert!(victim_bytes + target_bytes + growth_bytes > EXECUTOR_MEMORY_BYTES);

    let blocker_executor = executor.clone();
    let blocker_component = component.clone();
    let blocker_agent = target_agent.clone();
    let blocker = tokio::spawn(async move {
        blocker_executor
            .invoke_and_await_agent(
                &blocker_component,
                &blocker_agent,
                "run_with_memory_and_work",
                data_value!(0u64, QUEUE_GATE_MILLIS),
            )
            .await
    });
    executor
        .wait_for_status(
            &target_worker,
            AgentStatus::Running,
            Duration::from_secs(10),
        )
        .await?;

    executor
        .invoke_agent(
            &component,
            &target_agent,
            "run_with_memory_and_work",
            data_value!(GROWTH_MIB, 0u64),
        )
        .await?;

    let (mut state, _frames, mut inbound) = open_invocation_session(
        &executor,
        &component,
        &target_agent,
        "run_with_memory_and_work",
        data_value!(0u64, 0u64),
    )
    .await?;
    let accepted = tokio::time::timeout(Duration::from_secs(3), inbound.message())
        .await
        .map_err(|_| anyhow::anyhow!("live invocation was not accepted while durable work ran"))??
        .ok_or_else(|| anyhow::anyhow!("live invocation ended before acceptance"))?;
    state
        .validate_response(&accepted)
        .map_err(anyhow::Error::msg)?;
    assert!(matches!(
        accepted.response,
        Some(invocation_response::Response::Accepted(_))
    ));
    assert!(
        !blocker.is_finished(),
        "the queue gate ended before the live invocation was accepted"
    );

    let blocker_result = blocker.await??;
    assert_eq!(blocker_result.into_typed::<u64>()?, 0);

    let live_result = tokio::time::timeout(
        Duration::from_secs(60),
        receive_invocation_session(&mut state, &mut inbound),
    )
    .await
    .map_err(|_| {
        anyhow::anyhow!("accepted live invocation was stranded by permit reacquisition restart")
    })??
    .map_err(anyhow::Error::msg)?;
    assert_eq!(live_result, SchemaValue::U64(0));
    assert!(
        !executor.worker_is_loaded(&victim_owned).await,
        "the durable growth must force permit reacquisition and evict the idle worker"
    );

    Ok(())
}

#[test]
#[timeout("120s")]
#[ignore = "a same-key call on a fork must resolve to the copied invocation, but forks do not derive invocation IDs yet"]
async fn fork_and_revert_streaming_rpc_join_the_original_remote_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for remote in [false, true] {
        let context = TestContext::new(last_unique_id);
        let (mut executor, mut remote_evidence) = if remote {
            let (executor, evidence) =
                crate::fork::start_with_remote_streaming_rpc(deps, &context).await?;
            (executor, Some(evidence))
        } else {
            (
                crate::fork::start_with_local_resume(deps, &context, false).await?,
                None,
            )
        };
        let component = executor
            .component_dep(&context.default_environment_id, agent_rpc_rust)
            .store()
            .await?;
        for (synchronous, cut_point) in [
            (false, "start"),
            (false, "caller-attempt"),
            (false, "end"),
            (true, "start"),
            (true, "caller-attempt"),
            (true, "end"),
        ] {
            let name = format!("fork-rpc-{remote}-{synchronous}-{cut_point}");
            let caller = agent_key!("StreamingRpcCaller", name.clone());
            let provider = agent_key!("StreamingRpcTarget", name.clone());
            let caller_id = executor.start_agent(&component.id, caller.clone()).await?;
            let provider_id = executor
                .start_agent(&component.id, provider.clone())
                .await?;
            let key = IdempotencyKey::fresh();
            assert_eq!(
                executor
                    .invoke_and_await_agent_with_key(
                        &component,
                        &caller,
                        &key,
                        "streaming_increment",
                        data_value!(synchronous),
                    )
                    .await?
                    .into_typed::<Vec<u64>>()?,
                vec![1]
            );
            let history = executor.get_oplog(&caller_id, OplogIndex::INITIAL).await?;
            let (start_index, request) = history
                .iter()
                .find_map(|entry| match &entry.entry {
                    PublicOplogEntry::Start(start)
                        if start.function_name == "golem::rpc::wasm-rpc::invoke_and_await" =>
                    {
                        Some((
                            entry.oplog_index,
                            HostRequestGolemRpcInvoke::from_value(
                                start.request.as_ref().unwrap().value(),
                            )
                            .unwrap(),
                        ))
                    }
                    _ => None,
                })
                .expect("streaming RPC Start");
            let cut = match cut_point {
                "end" => history
                    .iter()
                    .find_map(|entry| match &entry.entry {
                        PublicOplogEntry::End(end) if end.start_index == start_index => {
                            Some(entry.oplog_index)
                        }
                        _ => None,
                    })
                    .expect("streaming RPC End"),
                "caller-attempt" => history
                    .iter()
                    .find_map(|entry| match &entry.entry {
                        PublicOplogEntry::StreamSession(session)
                            if matches!(
                                StreamSessionRecord::from_value(session.record.value()).unwrap(),
                                StreamSessionRecord::CallerAttempt(_)
                            ) =>
                        {
                            Some(entry.oplog_index)
                        }
                        _ => None,
                    })
                    .expect("streaming RPC caller attempt"),
                _ => start_index,
            };
            let fork = executor.fork_worker(&caller_id, cut).await?;
            assert_eq!(
                crate::agent::invoke_and_await_agent_by_id(
                    &executor,
                    &component,
                    &fork,
                    Some(&key),
                    "streaming_increment",
                    data_value!(synchronous),
                )
                .await?
                .into_typed::<Vec<u64>>()?,
                vec![1],
                "the fork must join the original provider invocation"
            );
            if let Some(evidence) = &remote_evidence {
                assert!(evidence.sessions.load(Ordering::SeqCst) > 0);
                if cut_point != "end" {
                    assert!(
                        evidence.joined_observer_acceptances.load(Ordering::SeqCst) > 0,
                        "an incomplete forked call must observe the existing invocation"
                    );
                }
                assert_eq!(
                    evidence.resume_attach_requests.load(Ordering::SeqCst),
                    0,
                    "a fork must not take over the original caller attachment"
                );
            }
            executor
                .revert(
                    &caller_id,
                    golem_common::model::agent::RevertWorkerTarget::RevertToOplogIndex(
                        golem_common::model::agent::RevertToOplogIndex {
                            last_oplog_index: cut,
                        },
                    ),
                )
                .await?;
            assert_eq!(
                executor
                    .invoke_and_await_agent_with_key(
                        &component,
                        &caller,
                        &key,
                        "streaming_increment",
                        data_value!(synchronous),
                    )
                    .await?
                    .into_typed::<Vec<u64>>()?,
                vec![1],
                "the reverted caller must join the same provider invocation"
            );
            drop(executor);
            if remote {
                let (restarted, evidence) =
                    crate::fork::start_with_remote_streaming_rpc(deps, &context).await?;
                executor = restarted;
                remote_evidence = Some(evidence);
            } else {
                executor = crate::fork::start_with_local_resume(deps, &context, false).await?;
            }
            executor
                .invoke_and_await_agent(&component, &caller, "create_input_gate", data_value!())
                .await?;
            assert_eq!(
                executor
                    .invoke_and_await_agent_with_key(
                        &component,
                        &caller,
                        &key,
                        "streaming_increment",
                        data_value!(synchronous),
                    )
                    .await?
                    .into_typed::<Vec<u64>>()?,
                vec![1]
            );
            crate::agent::invoke_and_await_agent_by_id(
                &executor,
                &component,
                &fork,
                None,
                "create_input_gate",
                data_value!(),
            )
            .await?;
            assert_eq!(
                crate::agent::invoke_and_await_agent_by_id(
                    &executor,
                    &component,
                    &fork,
                    Some(&key),
                    "streaming_increment",
                    data_value!(synchronous),
                )
                .await?
                .into_typed::<Vec<u64>>()?,
                vec![1]
            );
            assert_eq!(
                executor
                    .invoke_and_await_agent(&component, &provider, "scalar_value", data_value!())
                    .await?
                    .into_typed::<u64>()?,
                1,
            );
            let provider_history = executor
                .get_oplog(&provider_id, OplogIndex::INITIAL)
                .await?;
            let executions = provider_history
                .iter()
                .filter_map(|entry| match &entry.entry {
                    PublicOplogEntry::AgentInvocationStarted(started) => {
                        match &started.invocation {
                            PublicAgentInvocation::AgentMethodInvocation(method)
                                if method.method_name == "increment_stream_input"
                                    || method.method_name == "increment_stream" =>
                            {
                                Some(method.invocation_id)
                            }
                            _ => None,
                        }
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            let target_key = executor
                .finalized_invocation_key(
                    &provider_id.agent_id,
                    &request.request_key,
                    &request.method_name,
                )
                .await?;
            assert_eq!(executions, vec![target_key]);
            assert_eq!(
                executor
                    .invoke_and_await_agent(
                        &component,
                        &provider,
                        "increment_scalar",
                        data_value!()
                    )
                    .await?
                    .into_typed::<u64>()?,
                2,
            );
            for agent in [&caller_id, &fork, &provider_id] {
                let history = executor.get_oplog(agent, OplogIndex::INITIAL).await?;
                let errors = history
                    .iter()
                    .filter(|entry| matches!(entry.entry, PublicOplogEntry::Error(_)))
                    .collect::<Vec<_>>();
                assert!(
                    errors.is_empty(),
                    "reconstruction must succeed without trap retries: {agent}: {errors:?}"
                );
            }
        }
    }
    Ok(())
}

#[test]
#[timeout("120s")]
#[ignore = "stream-slot reads and export forks require a route scope, which agent RPC sessions do not have yet"]
async fn forks_of_agent_rpc_outputs_finish_without_inherited_attachments(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_api_grpc::proto::golem::workerexecutor::v1::{
        ForkStreamSlotRequest, ReadStreamSlotRequest, StreamSlotReadAdmission,
        fork_stream_slot_response, read_stream_slot_response, stream_slot_item,
    };
    use prost::Message;

    let context = TestContext::new(last_unique_id);
    let executor = crate::fork::start_with_local_resume(deps, &context, false).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let name = "fork-agent-output";
    let caller = agent_key!("StreamingRpcCaller", name);
    let source = agent_key!("StreamingRpcTarget", name);
    executor.start_agent(&component.id, caller.clone()).await?;
    let source_id = executor.start_agent(&component.id, source.clone()).await?;
    assert_eq!(
        executor
            .invoke_and_await_agent(
                &component,
                &caller,
                "streaming_increment",
                data_value!(false)
            )
            .await?
            .into_typed::<Vec<u64>>()?,
        vec![1]
    );
    let history = executor.get_oplog(&source_id, OplogIndex::INITIAL).await?;
    let cut = history
        .iter()
        .find_map(|entry| {
            matches!(entry.entry, PublicOplogEntry::StreamItems(_)).then_some(entry.oplog_index)
        })
        .expect("committed output item");
    let (session, source_invocation_key) = history
        .iter()
        .find_map(|entry| {
            if let PublicOplogEntry::StreamSession(session) = &entry.entry
                && let StreamSessionRecord::Prepared(record) =
                    StreamSessionRecord::from_value(session.record.value()).unwrap()
            {
                return Some((record.public_session_id, record.session_key));
            }
            None
        })
        .expect("prepared streaming invocation");
    for exported in [false, true] {
        let target_id = crate::fork::fresh_fork_target(&source_id);
        let invocation_key = if exported {
            let response = executor
                .client
                .clone()
                .fork_stream_slot(ForkStreamSlotRequest {
                    source_agent_id: Some(source_id.agent_id.into()),
                    target_agent_id: Some(target_id.agent_id.into()),
                    environment_id: Some(component.environment_id.into()),
                    auth_ctx: Some(AuthCtx::System.into()),
                    session: session.clone(),
                    slot: "$result".into(),
                    expected_method: "increment_stream_input".into(),
                    source_path: "/source/output".into(),
                    max_forks_per_session: 10,
                    max_forks_per_second: 100,
                    max_copied_bytes: 64 * 1024 * 1024,
                    route_scope: "[\"environment\",\"1\",\"route\"]".into(),
                    caller: Some(callers::anonymous().into()),
                    ..Default::default()
                })
                .await?
                .into_inner();
            let result = response.result;
            let Some(fork_stream_slot_response::Result::Success(success)) = result else {
                anyhow::bail!("{result:?}");
            };
            success
                .invocation_key
                .expect("export fork returns its invocation key")
        } else {
            crate::fork::fork_worker_to(&executor, &source_id, &target_id, cut).await?;
            source_invocation_key.into()
        };
        // This queued invocation can finish only after the fork's open output has drained.
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(20),
                crate::agent::invoke_and_await_agent_by_id(
                    &executor,
                    &component,
                    &target_id,
                    None,
                    "increment_scalar",
                    data_value!()
                )
            )
            .await??
            .into_typed::<u64>()?,
            2
        );
        let read = executor
            .client
            .clone()
            .read_stream_slot(ReadStreamSlotRequest {
                agent_id: Some(target_id.agent_id.into()),
                environment_id: Some(component.environment_id.into()),
                auth_ctx: Some(AuthCtx::System.into()),
                session: session.clone(),
                slot: "$result".into(),
                expected_method: "increment_stream_input".into(),
                max_items: 100,
                max_bytes: 1_000_000,
                admission: StreamSlotReadAdmission::Continuation as i32,
                invocation_key: Some(invocation_key),
                route_scope: "[\"environment\",\"1\",\"route\"]".into(),
                ..Default::default()
            })
            .await?
            .into_inner()
            .message()
            .await?
            .unwrap();
        let Some(read_stream_slot_response::Result::Success(read)) = read.result else {
            anyhow::bail!("{read:?}");
        };
        assert_eq!(read.items.len(), 1);
        let Some(stream_slot_item::Content::Value(bytes)) = &read.items[0].content else {
            anyhow::bail!("missing output value");
        };
        assert_eq!(
            SchemaValue::try_from(golem_schema::proto::golem::schema::SchemaValue::decode(
                bytes.as_slice()
            )?)
            .map_err(anyhow::Error::msg)?,
            SchemaValue::U64(1)
        );
        let history = executor.get_oplog(&target_id, OplogIndex::INITIAL).await?;
        let fork_cut = history
            .iter()
            .find_map(|entry| {
                matches!(&entry.entry, PublicOplogEntry::StreamSession(session)
                    if matches!(StreamSessionRecord::from_value(session.record.value()).unwrap(),
                        StreamSessionRecord::ForkCut(_)))
                .then_some(entry.oplog_index)
            })
            .expect("fork cut marker");
        // Export forks retain the source terminal before reopening the selected stream.
        assert_eq!(
            history
                .iter()
                .filter(|entry| entry.oplog_index > fork_cut
                    && matches!(&entry.entry, PublicOplogEntry::StreamTerminal(params)
                        if StreamTerminalRecord::from_value(params.record.value()).unwrap().terminal
                            == StreamTerminal::Finished))
                .count(),
            1
        );
        assert!(
            !history.iter().any(|entry| {
                matches!(&entry.entry, PublicOplogEntry::StreamSession(session)
                if matches!(StreamSessionRecord::from_value(session.record.value()).unwrap(),
                    StreamSessionRecord::AttachmentPrepared(_)
                    | StreamSessionRecord::AttachmentActivated(_)) && entry.oplog_index > fork_cut)
            }),
            "fork output must finish without a new consumer attachment"
        );
    }
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &source, "increment_scalar", data_value!())
            .await?
            .into_typed::<u64>()?,
        2
    );
    Ok(())
}

#[test]
#[timeout("120s")]
#[ignore = "a same-key call on a fork must resolve to the copied invocation, but forks do not derive invocation IDs yet"]
async fn fork_dropping_inherited_rpc_output_does_not_cancel_original_reader(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for (cut_at_start, forwarded_drop) in
        [(true, false), (false, false), (true, true), (false, true)]
    {
        let context = TestContext::new(last_unique_id);
        let (executor, _) = crate::fork::start_with_remote_streaming_rpc(deps, &context).await?;
        let component = executor
            .component_dep(&context.default_environment_id, agent_rpc_rust)
            .store()
            .await?;
        let name = format!(
            "fork-drop-inherited-rpc-output-{}-{}",
            if cut_at_start { "start" } else { "end" },
            if forwarded_drop {
                "forwarded"
            } else {
                "direct"
            }
        );
        let original = agent_key!("StreamingRpcCaller", name);
        let provider = agent_key!("StreamingRpcTarget", name);
        let downstream = agent_key!("StreamingRpcTarget", format!("{name}-forwarded-drop"));
        let original_id = executor
            .start_agent(&component.id, original.clone())
            .await?;
        let provider_id = executor
            .start_agent(&component.id, provider.clone())
            .await?;
        let downstream_id = executor
            .start_agent(&component.id, downstream.clone())
            .await?;
        let gate = executor
            .invoke_and_await_agent(&component, &provider, "create_output_gate", data_value!())
            .await?
            .into_typed::<PromiseId>()?;
        let invocation_key = IdempotencyKey::fresh();
        let invocation = tokio::spawn({
            let executor = executor.clone();
            let component = component.clone();
            let original_for_invocation = original.clone();
            let original_agent_id = original_id.agent_id.to_string();
            let gate = gate.clone();
            let invocation_key = invocation_key.clone();
            async move {
                executor
                    .invoke_and_await_agent_with_key(
                        &component,
                        &original_for_invocation,
                        &invocation_key,
                        "fork_drop_inherited_output",
                        data_value!(gate, original_agent_id, forwarded_drop),
                    )
                    .await
            }
        });

        let (cut, rpc_request) = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let caller_history = executor
                    .get_oplog(&original_id, OplogIndex::INITIAL)
                    .await?;
                let rpc = caller_history.iter().find_map(|entry| match &entry.entry {
                    PublicOplogEntry::Start(start)
                        if start.function_name == "golem::rpc::wasm-rpc::invoke_and_await" =>
                    {
                        Some((
                            entry.oplog_index,
                            HostRequestGolemRpcInvoke::from_value(
                                start.request.as_ref().unwrap().value(),
                            )
                            .unwrap(),
                        ))
                    }
                    _ => None,
                });
                if let Some((start, rpc_request)) = rpc {
                    let end = caller_history.iter().find_map(|entry| {
                    matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == start)
                        .then_some(entry.oplog_index)
                });
                    let provider_has_item = executor
                        .get_oplog(&provider_id, OplogIndex::INITIAL)
                        .await?
                        .iter()
                        .any(|entry| matches!(entry.entry, PublicOplogEntry::StreamItems(_)));
                    if let Some(end) = end
                        && provider_has_item
                    {
                        break Ok::<_, anyhow::Error>((
                            if cut_at_start { start } else { end },
                            rpc_request,
                        ));
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("RPC did not reach End with an open output"))??;

        let fork_id = executor.fork_worker(&original_id, cut).await?;
        assert_eq!(
            crate::agent::invoke_and_await_agent_by_id(
                &executor,
                &component,
                &fork_id,
                Some(&invocation_key),
                "fork_drop_inherited_output",
                data_value!(
                    gate.clone(),
                    original_id.agent_id.to_string(),
                    forwarded_drop
                ),
            )
            .await?
            .into_typed::<Vec<u64>>()?,
            Vec::<u64>::new(),
            "the fork must drop its inherited output reader"
        );
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let provider_history = executor
                    .get_oplog(&provider_id, OplogIndex::INITIAL)
                    .await?;
                let expected_consumer = if forwarded_drop {
                    &downstream_id.agent_id
                } else {
                    &fork_id.agent_id
                };
                let finalized_stream = provider_history.iter().find_map(|entry| {
                    let PublicOplogEntry::StreamSession(session) = &entry.entry else {
                        return None;
                    };
                    match StreamSessionRecord::from_value(session.record.value()).unwrap() {
                        StreamSessionRecord::AttachmentFinalized(record)
                            if record.reason
                                == StreamAttachmentFinalizationReason::ConsumerFinalized
                                && record.key.consumer == *expected_consumer =>
                        {
                            Some(record.key.stream_id)
                        }
                        _ => None,
                    }
                });
                let downstream_input_cancelled = !forwarded_drop
                    || executor
                        .get_oplog(&downstream_id, OplogIndex::INITIAL)
                        .await?
                        .iter()
                        .any(|entry| {
                            matches!(&entry.entry, PublicOplogEntry::StreamSession(session)
                            if matches!(
                                StreamSessionRecord::from_value(session.record.value()).unwrap(),
                                StreamSessionRecord::ConsumerCancelIntent(record)
                                    if record.cancellation.direction == SessionStreamRole::Input
                                        && record.cancellation.side == StreamEndpointSide::Consumer
                                        && matches!(record.cancellation.terminal,
                                            StreamTerminal::ConsumerCancelled { .. })
                            ))
                        });
                if finalized_stream.is_some() && downstream_input_cancelled {
                    break Ok::<_, anyhow::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("fork reader finalization was not committed"))??;

        assert!(
            !executor
                .get_oplog(&provider_id, OplogIndex::INITIAL)
                .await?
                .iter()
                .any(|entry| matches!(&entry.entry, PublicOplogEntry::StreamTerminal(params)
                    if matches!(StreamTerminalRecord::from_value(params.record.value()).unwrap().terminal,
                        StreamTerminal::ConsumerCancelled { .. }))),
            "dropping an inherited output must not cancel the shared source"
        );

        invocation.abort();
        let _ = invocation.await;
        drop(executor);
        let (executor, _) = crate::fork::start_with_remote_streaming_rpc(deps, &context).await?;
        executor
            .complete_promise(&executor.context.default_environment_id, &gate, Vec::new())
            .await?;
        assert_eq!(
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &original,
                    &invocation_key,
                    "fork_drop_inherited_output",
                    data_value!(
                        gate.clone(),
                        original_id.agent_id.to_string(),
                        forwarded_drop
                    ),
                )
                .await?
                .into_typed::<Vec<u64>>()?,
            vec![1, 1],
            "the original consumer must drain the source after cold recovery"
        );

        let cancel_count_before_new_rpc = executor
            .get_oplog(&provider_id, OplogIndex::INITIAL)
            .await?
            .iter()
            .filter(|entry| matches!(&entry.entry, PublicOplogEntry::StreamTerminal(params)
                if matches!(StreamTerminalRecord::from_value(params.record.value()).unwrap().terminal,
                    StreamTerminal::ConsumerCancelled { .. })))
            .count();
        crate::agent::invoke_and_await_agent_by_id(
            &executor,
            &component,
            &fork_id,
            None,
            "drop_new_increment_output",
            data_value!(),
        )
        .await?;
        let provider_history = executor
            .get_oplog(&provider_id, OplogIndex::INITIAL)
            .await?;
        assert_eq!(
            provider_history
                .iter()
                .filter(|entry| matches!(&entry.entry, PublicOplogEntry::StreamTerminal(params)
                    if matches!(StreamTerminalRecord::from_value(params.record.value()).unwrap().terminal,
                        StreamTerminal::ConsumerCancelled { .. })))
                .count(),
            cancel_count_before_new_rpc + 1,
            "a new RPC made by the fork must retain source cancellation"
        );
        let executions = provider_history
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::AgentInvocationStarted(started) => match &started.invocation {
                    PublicAgentInvocation::AgentMethodInvocation(method)
                        if method.method_name == "increment_gated_stream"
                            || method.method_name == "increment_many_stream" =>
                    {
                        Some(method.invocation_id)
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(executions.len(), 2);
        let rpc_key = executor
            .finalized_invocation_key(
                &provider_id.agent_id,
                &rpc_request.request_key,
                &rpc_request.method_name,
            )
            .await?;
        assert_eq!(executions[0], rpc_key);
        assert_ne!(executions[0], executions[1]);
        assert_eq!(
            executor
                .invoke_and_await_agent(&component, &provider, "increment_scalar", data_value!())
                .await?
                .into_typed::<u64>()?,
            3,
            "the inherited RPC and the fork's new RPC must each execute exactly once"
        );
    }
    Ok(())
}

#[test]
#[timeout("120s")]
async fn fork_completed_stream_reconstructs_state_without_repeating_output(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = crate::fork::start_with_local_resume(deps, &context, false).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let source = agent_key!("StreamingRpcTarget", "fork-completed-stream");
    let source_id = executor.start_agent(&component.id, source.clone()).await?;
    let metadata = executor.get_worker_metadata(&source_id).await?;
    let (_, input) = data_value!().into_parts();
    let start_key = IdempotencyKey::fresh();
    let start = InvocationRequest {
        request: Some(invocation_request::Request::Start(InvocationStart {
            allow_streams: true,
            captured_method_input: None,
            target: Some(crate::agent::id_target(&source_id)),
            constructor: None,
            component_id: None,
            method_name: Some("increment_stream".into()),
            input: Some(input.try_into().map_err(anyhow::Error::msg)?),
            request_key: Some(
                InvocationRequestKey::external(executor.idempotency_scope(), Some(&start_key))
                    .into(),
            ),
            idempotency_key: Some(start_key.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            environment_id: Some(component.environment_id.into()),
            component_owner_account_id: Some(component.account_id.into()),
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
            caller: Some(callers::anonymous().into()),
            ..Default::default()
        })),
    };
    let mut state = InvocationSessionState::default();
    state
        .validate_trusted_request(&start)
        .map_err(anyhow::Error::msg)?;
    let (frames, receiver) = mpsc::channel(1);
    frames.send(start).await?;
    let mut responses = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let mut items = Vec::new();
    let mut ends = 0;
    let mut finished = false;
    while let Some(response) = responses.message().await? {
        state
            .validate_response(&response)
            .map_err(anyhow::Error::msg)?;
        match response.response {
            Some(invocation_response::Response::OutputItem(item)) => {
                items.push(
                    SchemaValue::try_from(item.value.expect("output value"))
                        .map_err(anyhow::Error::msg)?,
                );
            }
            Some(invocation_response::Response::StreamEnd(end)) => {
                assert!(matches!(
                    end.outcome.and_then(|outcome| outcome.terminal),
                    Some(stream_terminal::Terminal::Finished(_))
                ));
                ends += 1;
            }
            Some(invocation_response::Response::Finished(completion)) => {
                assert!(matches!(
                    completion.outcome,
                    Some(invocation_session_completion::Outcome::Success(_))
                ));
                finished = true;
            }
            Some(invocation_response::Response::Accepted(_))
            | Some(invocation_response::Response::Ready(_))
            | Some(invocation_response::Response::Result(_)) => {}
            other => anyhow::bail!("unexpected output response: {other:?}"),
        }
    }
    assert_eq!(items, vec![SchemaValue::U64(1)]);
    assert_eq!(ends, 1);
    assert!(finished && state.is_complete());
    drop(frames);
    drop(responses);
    let prefix = executor.get_oplog(&source_id, OplogIndex::INITIAL).await?;
    let cut = prefix.last().unwrap().oplog_index;
    let target_id = executor.fork_worker(&source_id, cut).await?;
    let scalar = crate::agent::invoke_and_await_agent_by_id(
        &executor,
        &component,
        &target_id,
        None,
        "increment_scalar",
        data_value!(),
    )
    .await?
    .into_typed::<u64>()?;
    assert_eq!(scalar, 2);
    executor
        .revert(
            &target_id,
            golem_common::model::agent::RevertWorkerTarget::RevertToOplogIndex(
                golem_common::model::agent::RevertToOplogIndex {
                    last_oplog_index: cut,
                },
            ),
        )
        .await?;
    let scalar_after_revert = crate::agent::invoke_and_await_agent_by_id(
        &executor,
        &component,
        &target_id,
        None,
        "increment_scalar",
        data_value!(),
    )
    .await?
    .into_typed::<u64>()?;
    assert_eq!(scalar_after_revert, 2);
    // The fork's copied output and guest state must no longer depend on the source oplog.
    executor.delete_worker(&source_id).await?;
    drop(executor);
    let executor = crate::fork::start_with_local_resume(deps, &context, false).await?;
    let scalar = crate::agent::invoke_and_await_agent_by_id(
        &executor,
        &component,
        &target_id,
        None,
        "increment_scalar",
        data_value!(),
    )
    .await?
    .into_typed::<u64>()?;
    assert_eq!(scalar, 3);
    let history = executor.get_oplog(&target_id, OplogIndex::INITIAL).await?;
    let output_records = history
        .iter()
        .filter(|entry| matches!(entry.entry, PublicOplogEntry::StreamItems(_)))
        .collect::<Vec<_>>();
    assert_eq!(output_records.len(), 1);
    assert!(output_records[0].oplog_index <= cut);
    Ok(())
}

#[test]
#[timeout("120s")]
async fn reverted_retained_stream_start_reports_current_epoch_for_resume(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    reverted_retained_stream_start(last_unique_id, deps, agent_rpc_rust, None).await
}

/// The revert folds the stream-session records from storage, where each of them is external
/// here, so it loads them before the fold.
#[test]
#[timeout("120s")]
async fn reverted_retained_stream_start_with_external_stream_session_records(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    reverted_retained_stream_start(last_unique_id, deps, agent_rpc_rust, Some(1)).await
}

async fn reverted_retained_stream_start(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_rpc_rust: &PrecompiledComponent,
    max_payload_size: Option<usize>,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(move |config| {
                if let Some(max_payload_size) = max_payload_size {
                    config.oplog.max_payload_size = max_payload_size;
                }
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let agent = agent_key!("StreamingRpcTarget", "retained-start-revert");
    let worker_id = executor.start_agent(&component.id, agent).await?;
    wait_for_agent_initialization(&executor, &worker_id).await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    let key = IdempotencyKey::fresh();
    let stored_key = executor
        .external_invocation_key(&worker_id.agent_id, &key, "consume")
        .await?;
    let start = InvocationStart {
        allow_streams: true,
        captured_method_input: None,
        target: Some(crate::agent::id_target(&worker_id)),
        constructor: None,
        component_id: None,
        method_name: Some("consume".into()),
        input: Some(golem_schema::proto::golem::schema::SchemaValue {
            value: Some(schema_value::Value::RecordValue(RecordValue {
                fields: vec![golem_schema::proto::golem::schema::SchemaValue {
                    value: Some(schema_value::Value::StreamReference(
                        SchemaValueStreamReference { stream_id: 1 },
                    )),
                }],
            })),
        }),
        request_key: Some(
            InvocationRequestKey::external(executor.idempotency_scope(), Some(&key)).into(),
        ),
        idempotency_key: Some(key.clone().into()),
        auth_ctx: Some(executor.auth_ctx().into()),
        environment_id: Some(component.environment_id.into()),
        component_owner_account_id: Some(component.account_id.into()),
        attempt_id: Some(uuid::Uuid::new_v4().into()),
        expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
        caller: Some(callers::anonymous().into()),
        ..Default::default()
    };
    let request = InvocationRequest {
        request: Some(invocation_request::Request::Start(start.clone())),
    };
    let (old_frames, receiver) = mpsc::channel(8);
    old_frames.send(request.clone()).await?;
    let mut old_responses = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let accepted = old_responses.message().await?.unwrap();
    let Some(invocation_response::Response::Accepted(accepted)) = accepted.response else {
        anyhow::bail!("expected acceptance: {accepted:?}");
    };
    let accepted = await_session_readiness(&mut old_responses, None, accepted).await?;
    assert_eq!(accepted.epoch, 1);
    // Revert must retain the running invocation, not delete its start: processed invocations
    // are deliberately not put back on the pending queue by ordinary revert.
    let cut = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let history = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
            if let Some(index) = history.iter().find_map(|entry| {
                matches!(&entry.entry,
                    PublicOplogEntry::AgentInvocationStarted(record)
                        if matches!(&record.invocation,
                            PublicAgentInvocation::AgentMethodInvocation(method)
                                if method.invocation_id == stored_key))
                .then_some(entry.oplog_index)
            }) {
                break Ok::<_, anyhow::Error>(index);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    // Persist a suffix to remove, independently of the guest's incidental host calls.
    old_frames
        .send(InvocationRequest {
            request: Some(invocation_request::Request::InputItem(InputStreamItem {
                transport_stream_id: 1,
                sequence: 0,
                durable_stream_id: accepted.stream_mappings[0]
                    .handle
                    .as_ref()
                    .unwrap()
                    .stream_id,
                epoch: accepted.epoch,
                payload: Some(input_stream_item::Payload::Value(
                    SchemaValue::U32(17)
                        .try_into()
                        .map_err(anyhow::Error::msg)?,
                )),
            })),
        })
        .await?;
    assert!(matches!(
        old_responses.message().await?.unwrap().response,
        Some(invocation_response::Response::InputAck(_))
    ));
    executor
        .revert(
            &worker_id,
            golem_common::model::agent::RevertWorkerTarget::RevertToOplogIndex(
                golem_common::model::agent::RevertToOplogIndex {
                    last_oplog_index: cut,
                },
            ),
        )
        .await?;
    drop(old_frames);
    drop(old_responses);

    let (frames, receiver) = mpsc::channel(8);
    frames.send(request.clone()).await?;
    let mut responses = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let response = responses.message().await?.unwrap();
    let Some(invocation_response::Response::Accepted(accepted)) = response.response else {
        anyhow::bail!("{response:?}");
    };
    assert_eq!(accepted.epoch, 2);
    assert!(matches!(
        responses.message().await?.unwrap().response,
        Some(invocation_response::Response::AttachmentRevoked(_))
    ));
    drop(frames);
    drop(responses);

    let resume = InvocationRequest {
        request: Some(invocation_request::Request::ResumeAttach(ResumeAttach {
            agent_id: crate::agent::start_target_id(&start),
            environment_id: start.environment_id,
            idempotency_key: accepted.idempotency_key,
            expected_callee_fingerprint: start.expected_callee_fingerprint,
            auth_ctx: start.auth_ctx,
            attachment_id: accepted.attachment_id,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_epoch: accepted.epoch,
            operation: ResumeOperation::Resume as i32,
            caller: Some(callers::anonymous().into()),
            ..Default::default()
        })),
    };
    let mut state = InvocationSessionState::default();
    state
        .validate_trusted_request(&resume)
        .map_err(anyhow::Error::msg)?;
    let (frames, receiver) = mpsc::channel(8);
    frames.send(resume.clone()).await?;
    let mut responses = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let response = responses.message().await?.unwrap();
    state
        .validate_response(&response)
        .map_err(anyhow::Error::msg)?;
    let Some(invocation_response::Response::Accepted(accepted)) = response.response else {
        anyhow::bail!("{response:?}");
    };
    assert_eq!(accepted.epoch, 3);

    // Replaying Start while another attempt is still attached must report its current epoch.
    let (replayed_frames, receiver) = mpsc::channel(8);
    replayed_frames.send(request).await?;
    let mut replayed_responses = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let response = replayed_responses.message().await?.unwrap();
    let Some(invocation_response::Response::Accepted(replayed)) = response.response else {
        anyhow::bail!("{response:?}");
    };
    assert_eq!(replayed.epoch, 3);
    assert!(matches!(
        replayed_responses.message().await?.unwrap().response,
        Some(invocation_response::Response::AttachmentRevoked(_))
    ));
    let mut takeover = resume;
    let Some(invocation_request::Request::ResumeAttach(attach)) = &mut takeover.request else {
        unreachable!();
    };
    attach.expected_epoch = replayed.epoch;
    attach.attempt_id = Some(uuid::Uuid::new_v4().into());
    attach.operation = ResumeOperation::Takeover as i32;
    let old_frames = frames;
    let old_responses = responses;
    let (frames, receiver) = mpsc::channel(8);
    state = InvocationSessionState::default();
    state
        .validate_trusted_request(&takeover)
        .map_err(anyhow::Error::msg)?;
    frames.send(takeover).await?;
    let mut responses = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let response = responses.message().await?.unwrap();
    state
        .validate_response(&response)
        .map_err(anyhow::Error::msg)?;
    let Some(invocation_response::Response::Accepted(accepted)) = response.response else {
        anyhow::bail!("{response:?}");
    };
    assert_eq!(accepted.epoch, 4);
    drop(old_frames);
    drop(old_responses);
    drop(replayed_frames);
    drop(replayed_responses);

    let stream = accepted.stream_mappings[0]
        .handle
        .as_ref()
        .unwrap()
        .stream_id;
    for frame in [
        InvocationRequest {
            request: Some(invocation_request::Request::InputItem(InputStreamItem {
                transport_stream_id: 1,
                sequence: 0,
                durable_stream_id: stream,
                epoch: accepted.epoch,
                payload: Some(input_stream_item::Payload::Value(
                    SchemaValue::U32(29)
                        .try_into()
                        .map_err(anyhow::Error::msg)?,
                )),
            })),
        },
        InvocationRequest {
            request: Some(invocation_request::Request::StreamEnd(StreamEnd {
                transport_stream_id: 1,
                producer_sequence: 1,
                direction: StreamDirection::Input as i32,
                authored_by: StreamTerminalAuthor::Guest as i32,
                outcome: Some(
                    StreamTerminal::Finished
                        .try_into()
                        .expect("finished terminal"),
                ),
                durable_stream_id: stream,
                epoch: accepted.epoch,
                ..Default::default()
            })),
        },
    ] {
        state
            .validate_trusted_request(&frame)
            .map_err(anyhow::Error::msg)?;
        frames.send(frame).await?;
    }
    let mut result = None;
    while !state.is_complete() {
        let response = responses
            .message()
            .await?
            .expect("resumed session completion");
        state
            .validate_response(&response)
            .map_err(anyhow::Error::msg)?;
        if let Some(invocation_response::Response::Result(result_frame)) = response.response
            && let Some(invocation_session_result::Result::MethodResult(value)) =
                result_frame.result
        {
            result = Some(SchemaValue::try_from(value).map_err(anyhow::Error::msg)?);
        }
    }
    assert_eq!(
        result,
        Some(SchemaValue::List {
            elements: vec![SchemaValue::U32(29)]
        })
    );
    let history = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        history
            .iter()
            .filter(|entry| matches!(&entry.entry,
                PublicOplogEntry::PendingAgentInvocation(record)
                    if matches!(&record.invocation,
                        PublicAgentInvocation::AgentMethodInvocation(method)
                            if method.invocation_id == stored_key)))
            .count(),
        1
    );
    Ok(())
}

#[test]
#[timeout("120s")]
async fn revert_stream_acceptance_removes_pending_inputs_and_fences_old_connections(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::agent::{RevertToOplogIndex, RevertWorkerTarget};

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let agent = agent_key!("StreamingRpcTarget", "revert-stream-acceptance");
    let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
    wait_for_agent_initialization(&executor, &worker_id).await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    let cut = metadata.last_oplog_index;
    let input = golem_schema::proto::golem::schema::SchemaValue {
        value: Some(schema_value::Value::RecordValue(RecordValue {
            fields: vec![golem_schema::proto::golem::schema::SchemaValue {
                value: Some(schema_value::Value::StreamReference(
                    SchemaValueStreamReference { stream_id: 1 },
                )),
            }],
        })),
    };
    let start_key = IdempotencyKey::fresh();
    let request = InvocationRequest {
        request: Some(invocation_request::Request::Start(InvocationStart {
            allow_streams: true,
            captured_method_input: None,
            target: Some(crate::agent::id_target(&worker_id)),
            constructor: None,
            component_id: None,
            method_name: Some("consume".into()),
            input: Some(input),
            request_key: Some(
                InvocationRequestKey::external(executor.idempotency_scope(), Some(&start_key))
                    .into(),
            ),
            idempotency_key: Some(start_key.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            environment_id: Some(component.environment_id.into()),
            component_owner_account_id: Some(component.account_id.into()),
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
            caller: Some(callers::anonymous().into()),
            ..Default::default()
        })),
    };
    let mut old_connections = Vec::new();
    for queued in [false, true] {
        let mut request = request.clone();
        if queued && let Some(invocation_request::Request::Start(start)) = &mut request.request {
            start.idempotency_key = Some(IdempotencyKey::fresh().into());
        }
        let (frames, receiver) = mpsc::channel(8);
        frames.send(request).await?;
        let mut responses = executor
            .client
            .clone()
            .invoke_agent_session(ReceiverStream::new(receiver))
            .await?
            .into_inner();
        let response = responses.message().await?.expect("acceptance response");
        let Some(invocation_response::Response::Accepted(accepted)) = response.response else {
            anyhow::bail!("expected acceptance: {response:?}");
        };
        if queued {
            assert!(accepted.component_revision.is_none());
            assert!(accepted.stream_mappings.is_empty());
            old_connections.push((frames, responses, None));
            continue;
        }
        let accepted = await_session_readiness(&mut responses, None, accepted).await?;
        assert_eq!(accepted.epoch, 1);
        let stream = accepted.stream_mappings[0]
            .handle
            .as_ref()
            .unwrap()
            .stream_id;
        frames
            .send(InvocationRequest {
                request: Some(invocation_request::Request::InputItem(InputStreamItem {
                    transport_stream_id: 1,
                    sequence: 0,
                    durable_stream_id: stream,
                    epoch: accepted.epoch,
                    payload: Some(input_stream_item::Payload::Value(
                        SchemaValue::U32(13)
                            .try_into()
                            .map_err(anyhow::Error::msg)?,
                    )),
                })),
            })
            .await?;
        assert!(matches!(
            responses.message().await?.unwrap().response,
            Some(invocation_response::Response::InputAck(_))
        ));
        old_connections.push((frames, responses, stream));
    }
    executor
        .revert(
            &worker_id,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: cut,
            }),
        )
        .await?;
    assert_eq!(
        executor
            .get_worker_metadata(&worker_id)
            .await?
            .pending_invocation_count,
        0
    );
    for (frames, _, stream) in &old_connections {
        let _ = frames
            .send(InvocationRequest {
                request: Some(invocation_request::Request::InputItem(InputStreamItem {
                    transport_stream_id: 1,
                    sequence: 1,
                    durable_stream_id: *stream,
                    epoch: 1,
                    payload: Some(input_stream_item::Payload::Value(
                        SchemaValue::U32(71)
                            .try_into()
                            .map_err(anyhow::Error::msg)?,
                    )),
                })),
            })
            .await;
    }
    drop(old_connections);
    drop(executor);
    let executor = start(deps, &context).await?;
    let mut state = InvocationSessionState::default();
    state
        .validate_trusted_request(&request)
        .map_err(anyhow::Error::msg)?;
    let (frames, receiver) = mpsc::channel(8);
    frames.send(request).await?;
    let mut responses = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    let response = responses.message().await?.expect("reacceptance response");
    state
        .validate_response(&response)
        .map_err(anyhow::Error::msg)?;
    let Some(invocation_response::Response::Accepted(accepted)) = response.response else {
        anyhow::bail!("expected reacceptance: {response:?}");
    };
    let accepted = await_session_readiness(&mut responses, Some(&mut state), accepted).await?;
    assert_eq!(accepted.epoch, 2);
    let stream = accepted.stream_mappings[0]
        .handle
        .as_ref()
        .unwrap()
        .stream_id;
    let item = InvocationRequest {
        request: Some(invocation_request::Request::InputItem(InputStreamItem {
            transport_stream_id: 1,
            sequence: 0,
            durable_stream_id: stream,
            epoch: accepted.epoch,
            payload: Some(input_stream_item::Payload::Value(
                SchemaValue::U32(29)
                    .try_into()
                    .map_err(anyhow::Error::msg)?,
            )),
        })),
    };
    state
        .validate_trusted_request(&item)
        .map_err(anyhow::Error::msg)?;
    frames.send(item).await?;
    let end = InvocationRequest {
        request: Some(invocation_request::Request::StreamEnd(StreamEnd {
            transport_stream_id: 1,
            producer_sequence: 1,
            direction: StreamDirection::Input as i32,
            authored_by: StreamTerminalAuthor::Guest as i32,
            outcome: Some(
                StreamTerminal::Finished
                    .try_into()
                    .expect("finished terminal"),
            ),
            durable_stream_id: stream,
            epoch: accepted.epoch,
            ..Default::default()
        })),
    };
    state
        .validate_trusted_request(&end)
        .map_err(anyhow::Error::msg)?;
    frames.send(end).await?;
    let mut result = None;
    while !state.is_complete() {
        let response = responses.message().await?.expect("session completion");
        state
            .validate_response(&response)
            .map_err(anyhow::Error::msg)?;
        match response.response {
            Some(invocation_response::Response::InputAck(_)) => {}
            Some(invocation_response::Response::Result(value)) => {
                let Some(invocation_session_result::Result::MethodResult(value)) = value.result
                else {
                    anyhow::bail!("missing method result")
                };
                result = Some(SchemaValue::try_from(value).map_err(anyhow::Error::msg)?);
            }
            Some(invocation_response::Response::Finished(completion)) => assert!(matches!(
                completion.outcome,
                Some(invocation_session_completion::Outcome::Success(_))
            )),
            other => anyhow::bail!("unexpected response: {other:?}"),
        }
    }
    assert_eq!(
        result,
        Some(SchemaValue::List {
            elements: vec![SchemaValue::U32(29)]
        })
    );
    Ok(())
}

async fn invoke_agent_session(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &ParsedAgentKey,
    method_name: &str,
    params: TypedSchemaValue,
) -> anyhow::Result<Result<SchemaValue, String>> {
    let (mut state, _frames, mut inbound) =
        open_invocation_session(executor, component, agent_id, method_name, params).await?;
    receive_invocation_session(&mut state, &mut inbound).await
}

async fn wait_for_agent_initialization(
    executor: &TestWorkerExecutor,
    agent_id: &OwnedAgentId,
) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let metadata = executor.get_worker_metadata(agent_id).await?;
            if metadata.status == AgentStatus::Idle
                && metadata.pending_invocation_count == 0
                && metadata.last_oplog_index > OplogIndex::INITIAL
            {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("timed out waiting for {agent_id} initialization"))?
}

async fn open_invocation_session(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &ParsedAgentKey,
    method_name: &str,
    params: TypedSchemaValue,
) -> anyhow::Result<(
    InvocationSessionState,
    mpsc::Sender<InvocationRequest>,
    tonic::Streaming<InvocationResponse>,
)> {
    open_invocation_session_with_key(
        executor,
        component,
        agent_id,
        &IdempotencyKey::fresh(),
        method_name,
        params,
    )
    .await
}

async fn open_invocation_session_with_key(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &ParsedAgentKey,
    idempotency_key: &IdempotencyKey,
    method_name: &str,
    params: TypedSchemaValue,
) -> anyhow::Result<(
    InvocationSessionState,
    mpsc::Sender<InvocationRequest>,
    tonic::Streaming<InvocationResponse>,
)> {
    let (target, constructor) = crate::agent::invocation_target(
        executor,
        component,
        agent_id,
        idempotency_key,
        method_name,
    )?;
    let (_, input) = params.into_parts();
    let input = input.try_into().map_err(anyhow::Error::msg)?;
    let (frames, receiver) = mpsc::channel(8);
    let request = InvocationRequest {
        request: Some(invocation_request::Request::Start(InvocationStart {
            requires_own_record: false,
            allow_streams: true,
            captured_method_input: None,
            target: Some(target),
            constructor,
            component_id: Some(component.id.into()),
            method_name: Some(method_name.to_string()),
            input: Some(input),
            idempotency_key: Some(idempotency_key.clone().into()),
            context: None,
            auth_ctx: Some(executor.auth_ctx().into()),
            caller: Some(callers::anonymous().into()),
            environment_id: Some(component.environment_id.into()),
            config: Vec::new(),
            component_owner_account_id: Some(component.account_id.into()),
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
            schedule_at: None,
            freshness_disposition:
                golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
                    as i32,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: None,
            durable_input_mappings: Vec::new(),
            scope_card: None,
            origin_invocation: None,
            external_tool: None,
            request_key: Some(
                golem_common::model::InvocationRequestKey::external(
                    executor.idempotency_scope(),
                    Some(idempotency_key),
                )
                .into(),
            ),
        })),
    };
    let mut state = InvocationSessionState::default();
    state
        .validate_trusted_request(&request)
        .map_err(anyhow::Error::msg)?;
    frames.send(request).await?;
    let inbound = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();
    Ok((state, frames, inbound))
}

async fn receive_invocation_session(
    state: &mut InvocationSessionState,
    inbound: &mut tonic::Streaming<InvocationResponse>,
) -> anyhow::Result<Result<SchemaValue, String>> {
    let mut result = None;
    let mut terminal = None;
    while let Some(response) = inbound.message().await? {
        state
            .validate_response(&response)
            .map_err(anyhow::Error::msg)?;
        match response.response {
            Some(invocation_response::Response::Accepted(_))
            | Some(invocation_response::Response::Ready(_)) => {}
            Some(invocation_response::Response::Rejected(rejected)) => {
                terminal = Some(Err(rejected.error));
            }
            Some(invocation_response::Response::Result(value)) => {
                if result.is_some() {
                    anyhow::bail!("invocation session returned more than one result");
                }
                result = match value.result {
                    Some(invocation_session_result::Result::MethodResult(value)) => {
                        Some(value.try_into().map_err(anyhow::Error::msg)?)
                    }
                    Some(invocation_session_result::Result::ToolResult(_)) => {
                        anyhow::bail!("method invocation session returned a tool result")
                    }
                    Some(invocation_session_result::Result::NoResult(_)) | None => {
                        anyhow::bail!("invocation session returned no method result")
                    }
                };
            }
            Some(invocation_response::Response::Finished(finished)) => {
                terminal = Some(match finished.outcome {
                    Some(invocation_session_completion::Outcome::Success(_)) => {
                        result.take().map(Ok).ok_or_else(|| {
                            anyhow::anyhow!("invocation session ended without a result")
                        })?
                    }
                    Some(invocation_session_completion::Outcome::Failure(failure)) => {
                        Err(failure.message)
                    }
                    None => anyhow::bail!("invocation session completion has no outcome"),
                });
            }
            Some(other) => {
                anyhow::bail!("unexpected outer invocation session frame: {other:?}")
            }
            None => anyhow::bail!("empty outer invocation session frame"),
        }
    }
    terminal.ok_or_else(|| anyhow::anyhow!("invocation session response ended before completion"))
}

#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn typescript_streaming_guest_abi_e2e(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc")] agent_rpc: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc)
        .store()
        .await?;
    let agent_id = agent_key!("TsStreamingRpcTarget", "typescript-guest-abi");
    let worker_agent_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let metadata = executor.get_worker_metadata(&worker_agent_id).await?;
    let input = golem_schema::proto::golem::schema::SchemaValue {
        value: Some(schema_value::Value::RecordValue(RecordValue {
            fields: vec![golem_schema::proto::golem::schema::SchemaValue {
                value: Some(schema_value::Value::StreamReference(
                    SchemaValueStreamReference { stream_id: 1 },
                )),
            }],
        })),
    };
    let start_key = IdempotencyKey::fresh();
    let start = InvocationRequest {
        request: Some(invocation_request::Request::Start(InvocationStart {
            allow_streams: true,
            captured_method_input: None,
            target: Some(crate::agent::id_target(&worker_agent_id)),
            constructor: None,
            component_id: None,
            method_name: Some("transform".to_string()),
            input: Some(input),
            request_key: Some(
                InvocationRequestKey::external(executor.idempotency_scope(), Some(&start_key))
                    .into(),
            ),
            idempotency_key: Some(start_key.into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            environment_id: Some(component.environment_id.into()),
            component_owner_account_id: Some(component.account_id.into()),
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
            freshness_disposition:
                golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
                    as i32,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
            caller: Some(callers::anonymous().into()),
            ..Default::default()
        })),
    };
    let mut state = InvocationSessionState::default();
    state
        .validate_trusted_request(&start)
        .map_err(anyhow::Error::msg)?;
    let (requests, receiver) = mpsc::channel(8);
    requests.send(start).await?;
    let mut responses = executor
        .client
        .clone()
        .invoke_agent_session(ReceiverStream::new(receiver))
        .await?
        .into_inner();

    let accepted = responses.message().await?.ok_or_else(|| {
        anyhow::anyhow!("TypeScript streaming invocation ended before acceptance")
    })?;
    state
        .validate_response(&accepted)
        .map_err(anyhow::Error::msg)?;
    let accepted = match accepted.response {
        Some(invocation_response::Response::Accepted(accepted)) => accepted,
        other => anyhow::bail!("expected TypeScript streaming acceptance, got {other:?}"),
    };
    let accepted = await_session_readiness(&mut responses, Some(&mut state), accepted).await?;
    let [input_mapping] = accepted.stream_mappings.as_slice() else {
        anyhow::bail!(
            "expected one TypeScript input stream mapping, got {}",
            accepted.stream_mappings.len()
        );
    };
    assert_eq!(input_mapping.transport_stream_id, 1);
    let durable_stream_id = input_mapping
        .handle
        .as_ref()
        .and_then(|handle| handle.stream_id)
        .ok_or_else(|| anyhow::anyhow!("TypeScript input mapping omitted its durable stream ID"))?;

    for (sequence, value) in [(0_u64, 2_u32), (1, 3)] {
        let item = InvocationRequest {
            request: Some(invocation_request::Request::InputItem(InputStreamItem {
                transport_stream_id: 1,
                sequence,
                payload: Some(input_stream_item::Payload::Value(
                    SchemaValue::U32(value)
                        .try_into()
                        .map_err(anyhow::Error::msg)?,
                )),
                durable_stream_id: Some(durable_stream_id),
                epoch: accepted.epoch,
            })),
        };
        state
            .validate_trusted_request(&item)
            .map_err(anyhow::Error::msg)?;
        requests.send(item).await?;
    }
    let end = InvocationRequest {
        request: Some(invocation_request::Request::StreamEnd(StreamEnd {
            transport_stream_id: 1,
            producer_sequence: 2,
            direction: StreamDirection::Input as i32,
            authored_by: StreamTerminalAuthor::Guest as i32,
            outcome: Some(
                StreamTerminal::Finished
                    .try_into()
                    .expect("finished terminal"),
            ),
            durable_stream_id: Some(durable_stream_id),
            epoch: accepted.epoch,
            ..Default::default()
        })),
    };
    state
        .validate_trusted_request(&end)
        .map_err(anyhow::Error::msg)?;
    requests.send(end).await?;

    let mut output_stream_id = None;
    let mut output_values = Vec::new();
    let mut input_acks = 0;
    let mut output_ends = 0;
    let mut finished_successfully = false;
    while let Some(response) = responses.message().await? {
        state
            .validate_response(&response)
            .map_err(anyhow::Error::msg)?;
        match response.response {
            Some(invocation_response::Response::InputAck(_)) => input_acks += 1,
            Some(invocation_response::Response::Result(result)) => {
                let value = match result.result {
                    Some(invocation_session_result::Result::MethodResult(value)) => value,
                    other => anyhow::bail!("expected TypeScript transform result, got {other:?}"),
                };
                let stream_id = match value.value {
                    Some(schema_value::Value::StreamReference(reference)) => reference.stream_id,
                    other => anyhow::bail!("expected TypeScript transform stream, got {other:?}"),
                };
                let [mapping] = result.new_stream_mappings.as_slice() else {
                    anyhow::bail!(
                        "expected one TypeScript output stream mapping, got {}",
                        result.new_stream_mappings.len()
                    );
                };
                assert_eq!(mapping.transport_stream_id, stream_id);
                output_stream_id = Some(stream_id);
            }
            Some(invocation_response::Response::OutputItem(item)) => {
                assert_eq!(Some(item.transport_stream_id), output_stream_id);
                let value = match item.value.and_then(|value| value.value) {
                    Some(schema_value::Value::U32Value(value)) => value,
                    other => anyhow::bail!("expected TypeScript transform u32 item, got {other:?}"),
                };
                output_values.push(value);
            }
            Some(invocation_response::Response::StreamEnd(end)) => {
                assert!(matches!(
                    end.outcome.and_then(|outcome| outcome.terminal),
                    Some(stream_terminal::Terminal::Finished(_))
                ));
                assert_eq!(Some(end.transport_stream_id), output_stream_id);
                output_ends += 1;
            }
            Some(invocation_response::Response::Finished(finished)) => {
                finished_successfully = matches!(
                    finished.outcome,
                    Some(invocation_session_completion::Outcome::Success(_))
                );
            }
            Some(invocation_response::Response::Rejected(rejected)) => {
                anyhow::bail!(
                    "TypeScript streaming invocation rejected: {}",
                    rejected.error
                )
            }
            Some(other) => anyhow::bail!("unexpected TypeScript streaming response: {other:?}"),
            None => anyhow::bail!("empty TypeScript streaming response"),
        }
    }

    assert!(state.is_complete());
    assert_eq!(input_acks, 3);
    assert_eq!(output_values, vec![20, 30]);
    assert_eq!(output_ends, 1);
    assert!(finished_successfully);
    Ok(())
}

#[test]
#[timeout("3 minutes")]
async fn effect_concurrent_stream_with_pending_websocket_readers(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_effect_caller")] effect: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, effect)
        .store()
        .await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let (connected_tx, mut connected_rx) = mpsc::unbounded_channel();
    let (written_tx, mut written_rx) = mpsc::unbounded_channel();
    let mut peer = tokio::task::JoinSet::<anyhow::Result<()>>::new();
    peer.spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let (socket, _) = accepted?;
                    let connected = connected_tx.clone();
                    let written = written_tx.clone();
                    connections.spawn(async move {
                        let mut path = String::new();
                        let mut socket = tokio_tungstenite::accept_hdr_async(
                            socket,
                            |request: &tokio_tungstenite::tungstenite::handshake::server::Request, response| {
                                path = request.uri().path().to_string();
                                Ok(response)
                            },
                        ).await?;
                        if path == "/first" {
                            socket.send(Message::Text("initial frame".into())).await?;
                        }
                        connected.send(path)?;
                        // Never echo: after the initial frame, guest readers must stay pending.
                        while let Some(message) = socket.next().await {
                            match message? {
                                Message::Binary(bytes) => written.send(bytes.to_vec())?,
                                Message::Close(_) => break,
                                _ => {}
                            }
                        }
                        Ok::<_, anyhow::Error>(())
                    });
                }
                completed = connections.join_next(), if !connections.is_empty() => {
                    completed.expect("connection task")??;
                }
            }
        }
    });

    // Warm up without readers, then repeat both contended variants with fresh agents.
    for (readers, runs) in [(0, 1), (1, 10), (2, 20)] {
        for run in 0..runs {
            let name = format!("stream-probe-{readers}-{run}");
            let expected = format!("hello-{readers}-{run}");
            let agent_id = agent_key!("ConcurrentStreamProbe", name, readers as f64, port as f64);
            let worker_id = executor.start_agent(&component.id, agent_id).await?;
            let metadata = executor.get_worker_metadata(&worker_id).await?;
            let input = golem_schema::proto::golem::schema::SchemaValue {
                value: Some(schema_value::Value::RecordValue(RecordValue {
                    fields: vec![golem_schema::proto::golem::schema::SchemaValue {
                        value: Some(schema_value::Value::StreamReference(
                            SchemaValueStreamReference { stream_id: 1 },
                        )),
                    }],
                })),
            };
            let start_key = IdempotencyKey::fresh();
            let request = InvocationRequest {
                request: Some(invocation_request::Request::Start(InvocationStart {
                    allow_streams: true,
                    captured_method_input: None,
                    target: Some(crate::agent::id_target(&worker_id)),
                    constructor: None,
                    component_id: None,
                    method_name: Some("echo".to_string()),
                    input: Some(input),
                    request_key: Some(
                        InvocationRequestKey::external(
                            executor.idempotency_scope(),
                            Some(&start_key),
                        )
                        .into(),
                    ),
                    idempotency_key: Some(start_key.into()),
                    auth_ctx: Some(executor.auth_ctx().into()),
                    environment_id: Some(component.environment_id.into()),
                    component_owner_account_id: Some(component.account_id.into()),
                    mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
                    attempt_id: Some(uuid::Uuid::new_v4().into()),
                    expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
                    caller: Some(callers::anonymous().into()),
                    ..Default::default()
                })),
            };
            let mut state = InvocationSessionState::default();
            state
                .validate_trusted_request(&request)
                .map_err(anyhow::Error::msg)?;
            let (requests, receiver) = mpsc::channel(8);
            requests.send(request).await?;
            let mut responses = executor
                .client
                .clone()
                .invoke_agent_session(ReceiverStream::new(receiver))
                .await?
                .into_inner();
            let budget = Duration::from_secs(if readers == 0 { 60 } else { 10 });
            tokio::time::timeout(budget, async {
                let accepted = responses
                    .message()
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("missing acceptance"))?;
                state
                    .validate_response(&accepted)
                    .map_err(anyhow::Error::msg)?;
                let Some(invocation_response::Response::Accepted(accepted)) = accepted.response
                else {
                    anyhow::bail!("expected acceptance, got {accepted:?}");
                };
                let accepted =
                    await_session_readiness(&mut responses, Some(&mut state), accepted).await?;
                let [mapping] = accepted.stream_mappings.as_slice() else {
                    anyhow::bail!("expected one input stream mapping");
                };
                assert_eq!(mapping.transport_stream_id, 1);
                let stream_id = mapping.handle.as_ref().and_then(|handle| handle.stream_id);
                assert!(stream_id.is_some());
                for request in [
                    invocation_request::Request::InputItem(InputStreamItem {
                        transport_stream_id: 1,
                        sequence: 0,
                        payload: Some(input_stream_item::Payload::Value(
                            SchemaValue::String(expected.clone())
                                .try_into()
                                .map_err(anyhow::Error::msg)?,
                        )),
                        durable_stream_id: stream_id,
                        epoch: accepted.epoch,
                    }),
                    invocation_request::Request::StreamEnd(StreamEnd {
                        transport_stream_id: 1,
                        producer_sequence: 1,
                        direction: StreamDirection::Input as i32,
                        authored_by: StreamTerminalAuthor::Guest as i32,
                        outcome: Some(
                            StreamTerminal::Finished
                                .try_into()
                                .expect("finished terminal"),
                        ),
                        durable_stream_id: stream_id,
                        epoch: accepted.epoch,
                        ..Default::default()
                    }),
                ] {
                    let request = InvocationRequest {
                        request: Some(request),
                    };
                    state
                        .validate_trusted_request(&request)
                        .map_err(anyhow::Error::msg)?;
                    requests.send(request).await?;
                }

                let mut output_stream_id = None;
                let mut values = Vec::new();
                let mut ends = 0;
                let mut finished = false;
                while let Some(response) = responses.message().await? {
                    state
                        .validate_response(&response)
                        .map_err(anyhow::Error::msg)?;
                    match response.response {
                        Some(invocation_response::Response::InputAck(_)) => {}
                        Some(invocation_response::Response::Result(result)) => {
                            let Some(invocation_session_result::Result::MethodResult(value)) =
                                result.result
                            else {
                                anyhow::bail!("expected method result");
                            };
                            let Some(schema_value::Value::StreamReference(reference)) = value.value
                            else {
                                anyhow::bail!("expected output stream");
                            };
                            output_stream_id = Some(reference.stream_id);
                        }
                        Some(invocation_response::Response::OutputItem(item)) => {
                            assert_eq!(Some(item.transport_stream_id), output_stream_id);
                            let Some(schema_value::Value::StringValue(value)) =
                                item.value.and_then(|value| value.value)
                            else {
                                anyhow::bail!("expected string output item");
                            };
                            values.push(value);
                        }
                        Some(invocation_response::Response::StreamEnd(end)) => {
                            assert!(matches!(
                                end.outcome.and_then(|outcome| outcome.terminal),
                                Some(stream_terminal::Terminal::Finished(_))
                            ));
                            assert_eq!(Some(end.transport_stream_id), output_stream_id);
                            ends += 1;
                        }
                        Some(invocation_response::Response::Finished(completion)) => {
                            assert!(matches!(
                                completion.outcome,
                                Some(invocation_session_completion::Outcome::Success(_))
                            ));
                            finished = true;
                        }
                        other => anyhow::bail!("unexpected streaming response: {other:?}"),
                    }
                }
                assert!(state.is_complete());
                assert!(finished);
                assert_eq!(values, vec![expected.clone()]);
                assert_eq!(ends, 1);
                let mut paths = Vec::new();
                for _ in 0..readers {
                    paths.push(connected_rx.recv().await.expect("WebSocket peer stopped"));
                }
                paths.sort();
                assert_eq!(paths, ["/first", "/second"][..readers as usize]);
                if readers > 0 {
                    assert_eq!(
                        written_rx.recv().await.expect("WebSocket peer stopped"),
                        expected.as_bytes()
                    );
                }
                Ok::<_, anyhow::Error>(())
            })
            .await
            .map_err(|_| anyhow::anyhow!("stream stalled with {readers} readers in run {run}"))??;
        }
    }
    if let Some(result) = peer.try_join_next() {
        result??;
    }
    peer.abort_all();
    while peer.join_next().await.is_some() {}
    Ok(())
}

#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn generated_rust_ephemeral_streaming_rpc_uses_fresh_preparation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let caller = agent_key!("StreamingRpcCaller", "fresh-ephemeral-streaming");
    let caller_id = executor.start_agent(&component.id, caller.clone()).await?;

    for synchronous in [false, true] {
        assert_eq!(
            executor
                .invoke_and_await_agent(
                    &component,
                    &caller,
                    "run_ephemeral",
                    data_value!(synchronous)
                )
                .await?
                .into_typed::<Vec<u32>>()?,
            vec![20, 70, 130]
        );
    }
    let history = executor.get_oplog(&caller_id, OplogIndex::INITIAL).await?;
    let targets = history
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start)
                if start.function_name == "golem::rpc::wasm-rpc::invoke_and_await" =>
            {
                Some(
                    HostRequestGolemRpcInvoke::from_value(start.request.as_ref().unwrap().value())
                        .unwrap()
                        .remote_agent_id,
                )
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(targets.len(), 2);
    assert_ne!(targets[0], targets[1]);
    for target in targets {
        assert_eq!(
            executor.oplog_service_call_count(&target, "create_fresh"),
            1
        );
        assert_eq!(executor.oplog_service_call_count(&target, "create"), 0);
        assert_eq!(executor.oplog_service_call_count(&target, "exists"), 0);
    }
    Ok(())
}

#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn generated_rust_client_streaming_rpc_e2e(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let caller_agent_id = agent_key!("StreamingRpcCaller", "generated_streaming_rpc_e2e");
    let caller = executor
        .start_agent(&component.id, caller_agent_id.clone())
        .await?;

    let result = invoke_agent_session(
        &executor,
        &component,
        &caller_agent_id,
        "run",
        data_value!(),
    )
    .await?
    .map_err(anyhow::Error::msg)?;
    let SchemaValue::Record { fields } = result else {
        panic!("expected streaming RPC report record");
    };
    assert_eq!(fields.len(), 10);
    assert_eq!(
        fields[0],
        SchemaValue::List {
            elements: vec![
                SchemaValue::U32(1),
                SchemaValue::U32(2),
                SchemaValue::U32(3)
            ]
        }
    );
    assert_eq!(
        fields[1],
        SchemaValue::List {
            elements: vec![
                SchemaValue::U32(4),
                SchemaValue::U32(5),
                SchemaValue::U32(6)
            ]
        }
    );
    assert_eq!(
        fields[2],
        SchemaValue::List {
            elements: vec![
                SchemaValue::U32(70),
                SchemaValue::U32(80),
                SchemaValue::U32(90)
            ]
        }
    );
    assert_eq!(
        fields[3],
        SchemaValue::List {
            elements: vec![
                SchemaValue::String("left".to_string()),
                SchemaValue::String("right".to_string())
            ]
        }
    );
    assert_eq!(
        fields[4],
        SchemaValue::List {
            elements: vec![SchemaValue::U32(10), SchemaValue::U32(11)]
        }
    );
    assert_eq!(
        fields[5],
        SchemaValue::List {
            elements: vec![
                SchemaValue::String("first".to_string()),
                SchemaValue::String("second".to_string())
            ]
        }
    );
    assert_eq!(
        fields[6],
        SchemaValue::List {
            elements: vec![
                SchemaValue::List {
                    elements: vec![SchemaValue::U32(1), SchemaValue::U32(2)]
                },
                SchemaValue::List {
                    elements: vec![
                        SchemaValue::U32(3),
                        SchemaValue::U32(4),
                        SchemaValue::U32(5)
                    ]
                }
            ]
        }
    );
    assert_eq!(
        fields[7],
        SchemaValue::List {
            elements: vec![
                SchemaValue::String("a".to_string()),
                SchemaValue::String("b".to_string())
            ]
        }
    );
    assert_eq!(
        fields[8],
        SchemaValue::List {
            elements: (0..64).map(SchemaValue::U32).collect()
        }
    );
    assert_eq!(fields[9], SchemaValue::U64(42));

    let producer_error = invoke_agent_session(
        &executor,
        &component,
        &caller_agent_id,
        "call_producer_error",
        data_value!(),
    )
    .await?
    .expect_err("producer stream error must fail the invocation session");
    assert!(
        producer_error.contains("Component trapped"),
        "unexpected producer error: {producer_error}"
    );

    let stream_free_caller_id = agent_key!("StreamingRpcCaller", "stream_free_after_stream_error");
    executor
        .start_agent(&component.id, stream_free_caller_id.clone())
        .await?;
    let first = executor
        .invoke_and_await_agent(
            &component,
            &stream_free_caller_id,
            "call_stream_free",
            data_value!(),
        )
        .await?
        .into_typed::<u64>()?;
    let second = executor
        .invoke_and_await_agent(
            &component,
            &stream_free_caller_id,
            "call_stream_free",
            data_value!(),
        )
        .await?
        .into_typed::<u64>()?;
    assert_eq!((first, second), (1, 2));
    executor.check_oplog_is_queryable(&caller).await?;
    Ok(())
}

#[test]
#[timeout("3 minutes")]
async fn guest_stream_outcomes_preserve_prefix_forwarding_and_replayed_effects(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    for (kind, outcome) in [(0u8, 73u32), (1, 1), (2, 2), (3, 2)] {
        let name = format!("outcome-{kind}");
        let caller_id = agent_key!("StreamingRpcCaller", name.clone());
        let caller = executor
            .start_agent(&component.id, caller_id.clone())
            .await?;
        let result = executor
            .invoke_and_await_agent(
                &component,
                &caller_id,
                "catch_producer_outcome",
                data_value!(kind),
            )
            .await?
            .into_typed::<Vec<u32>>()?;
        assert_eq!(result, vec![17, 29, outcome, 1]);

        executor.simulated_crash(&caller).await?;
        // A fresh call reconstructs the completed reading invocation, including its outcome
        // observation and the effect that was conditional on that outcome.
        executor
            .invoke_and_await_agent(&component, &caller_id, "create_input_gate", data_value!())
            .await?;
        let effect_id = agent_key!("StreamingRpcTarget", format!("{name}-outcome-effect"));
        let count = executor
            .invoke_and_await_agent(&component, &effect_id, "scalar_value", data_value!())
            .await?
            .into_typed::<u64>()?;
        assert_eq!(
            count, 1,
            "outcome-dependent effect repeated for kind {kind}"
        );
    }
    Ok(())
}

#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn rpc_suspension_retries_after_concurrent_http_wait_finishes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let rpc_attempt_keys = Arc::new(Mutex::new(Vec::new()));
    let executor = start_with_concurrent_agent_limit_and_overrides(
        deps,
        &context,
        1,
        TestExecutorOverrides {
            wrap_rpc: Some(Arc::new({
                let rpc_attempt_keys = rpc_attempt_keys.clone();
                move |rpc| {
                    Arc::new(RecordingRpc::new(
                        rpc,
                        "increment_scalar",
                        rpc_attempt_keys.clone(),
                    ))
                }
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;

    let name = "rpc-suspension-retry-after-http";
    let target_id = agent_key!("StreamingRpcTarget", name);
    let caller_id = agent_key!("StreamingRpcCaller", name);
    let target = executor
        .start_agent(&component.id, target_id.clone())
        .await?;
    wait_for_agent_initialization(&executor, &target).await?;
    let caller = executor
        .start_agent(&component.id, caller_id.clone())
        .await?;
    wait_for_agent_initialization(&executor, &caller).await?;

    let request_received = Arc::new(tokio::sync::Semaphore::new(0));
    let response_gate = Arc::new(tokio::sync::Semaphore::new(0));
    let request_count = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await?;
    let port = listener.local_addr()?.port();
    let server = {
        let request_received = request_received.clone();
        let response_gate = response_gate.clone();
        let request_count = request_count.clone();
        tokio::spawn(async move {
            let app = Router::new().route(
                "/gate",
                post(move || {
                    let request_received = request_received.clone();
                    let response_gate = response_gate.clone();
                    let request_count = request_count.clone();
                    async move {
                        request_count.fetch_add(1, Ordering::AcqRel);
                        request_received.add_permits(1);
                        response_gate
                            .acquire()
                            .await
                            .expect("response gate closed")
                            .forget();
                        "released"
                    }
                }),
            );
            axum::serve(listener, app).await.unwrap();
        })
    };

    let invocation = {
        let executor = executor.clone();
        let component = component.clone();
        let caller_id = caller_id.clone();
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent(
                    &component,
                    &caller_id,
                    "call_stream_free_while_fetching",
                    data_value!("127.0.0.1", port),
                )
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(10), request_received.acquire())
        .await
        .map_err(|_| anyhow::anyhow!("caller did not issue the HTTP request"))??
        .forget();

    tokio::time::sleep(Duration::from_secs(31)).await;
    assert_eq!(
        executor.get_worker_metadata(&caller).await?.status,
        AgentStatus::Running,
        "the concurrent HTTP wait must conservatively block RPC suspension"
    );
    let caller_oplog = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    assert!(
        caller_oplog
            .iter()
            .all(|entry| !matches!(entry.entry, PublicOplogEntry::Suspend(_))),
        "the first suspension attempt must not persist a Suspend entry"
    );
    let target_oplog = executor.get_oplog(&target, OplogIndex::INITIAL).await?;
    assert!(
        target_oplog.iter().all(|entry| !matches!(
            &entry.entry,
            PublicOplogEntry::AgentInvocationStarted(started)
                if matches!(&started.invocation,
                    PublicAgentInvocation::AgentMethodInvocation(method)
                        if method.method_name == "increment_scalar")
        )),
        "the target increment ran while it was waiting for the only active-agent slot"
    );

    response_gate.add_permits(1);
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let oplog = executor
                .get_oplog(&caller, OplogIndex::INITIAL)
                .await
                .expect("failed to read caller oplog");
            if oplog
                .iter()
                .any(|entry| matches!(entry.entry, PublicOplogEntry::Suspend(_)))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("RPC suspension was not retried after HTTP completed"))?;

    let first = tokio::time::timeout(Duration::from_secs(10), invocation)
        .await
        .map_err(|_| anyhow::anyhow!("RPC did not complete after its scheduled wake"))???
        .into_typed::<u64>()?;
    assert_eq!(first, 1);
    assert_eq!(request_count.load(Ordering::Acquire), 1);

    let rpc_attempt_keys = rpc_attempt_keys.lock().unwrap().clone();
    assert!(
        rpc_attempt_keys.len() >= 2,
        "RPC suspension must cause at least two dispatch attempts"
    );
    let rpc_idempotency_key = rpc_attempt_keys[0]
        .as_ref()
        .expect("durable RPC attempt must have an idempotency key");
    assert!(
        rpc_attempt_keys
            .iter()
            .all(|key| key.as_ref() == Some(rpc_idempotency_key)),
        "all RPC attempts must reuse the same idempotency key"
    );
    let target_invocation_key = executor
        .finalized_invocation_key(
            &target.agent_id,
            &InvocationRequestKey::Internal(rpc_idempotency_key.clone()),
            "increment_scalar",
        )
        .await?;

    let target_oplog = executor.get_oplog(&target, OplogIndex::INITIAL).await?;
    let started = target_oplog
        .iter()
        .filter(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::AgentInvocationStarted(started)
                    if matches!(&started.invocation,
                        PublicAgentInvocation::AgentMethodInvocation(method)
                            if method.method_name == "increment_scalar"
                                && method.invocation_id == target_invocation_key)
            )
        })
        .count();
    let finished = target_oplog
        .iter()
        .filter(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::AgentInvocationFinished(finished)
                    if finished.method_name.as_deref() == Some("increment_scalar")
            )
        })
        .count();
    assert_eq!(started, 1, "target must start the logical RPC exactly once");
    assert_eq!(
        finished, 1,
        "target must finish the logical RPC exactly once"
    );

    let second = executor
        .invoke_and_await_agent(&component, &target_id, "increment_scalar", data_value!())
        .await?
        .into_typed::<u64>()?;
    assert_eq!(second, 2);

    server.abort();
    Ok(())
}

#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn typescript_client_streaming_rpc_e2e(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc")] agent_rpc: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc)
        .store()
        .await?;
    let caller_agent_id = agent_key!("TsStreamingRpcCaller", "typescript-client-streaming");
    let caller = executor
        .start_agent(&component.id, caller_agent_id.clone())
        .await?;

    let result = invoke_agent_session(
        &executor,
        &component,
        &caller_agent_id,
        "run",
        data_value!(),
    )
    .await?
    .map_err(anyhow::Error::msg)?;
    let SchemaValue::Record { fields } = result else {
        panic!("expected TypeScript streaming RPC report record");
    };
    assert_eq!(fields.len(), 12);
    assert_eq!(
        fields[0],
        SchemaValue::List {
            elements: vec![
                SchemaValue::U32(1),
                SchemaValue::U32(2),
                SchemaValue::U32(3)
            ]
        }
    );
    assert_eq!(
        fields[1],
        SchemaValue::List {
            elements: vec![
                SchemaValue::U32(4),
                SchemaValue::U32(5),
                SchemaValue::U32(6)
            ]
        }
    );
    assert_eq!(
        fields[2],
        SchemaValue::List {
            elements: vec![
                SchemaValue::U32(70),
                SchemaValue::U32(80),
                SchemaValue::U32(90)
            ]
        }
    );
    assert_eq!(
        fields[3],
        SchemaValue::List {
            elements: vec![
                SchemaValue::U32(12),
                SchemaValue::U32(13),
                SchemaValue::U32(14)
            ]
        }
    );
    assert_eq!(
        fields[4],
        SchemaValue::List {
            elements: vec![
                SchemaValue::String("left".to_string()),
                SchemaValue::String("right".to_string())
            ]
        }
    );
    assert_eq!(
        fields[5],
        SchemaValue::List {
            elements: vec![SchemaValue::U32(10), SchemaValue::U32(11)]
        }
    );
    assert_eq!(
        fields[6],
        SchemaValue::List {
            elements: vec![
                SchemaValue::String("first".to_string()),
                SchemaValue::String("second".to_string())
            ]
        }
    );
    assert_eq!(
        fields[7],
        SchemaValue::List {
            elements: vec![
                SchemaValue::List {
                    elements: vec![SchemaValue::U32(1), SchemaValue::U32(2)]
                },
                SchemaValue::List {
                    elements: vec![
                        SchemaValue::U32(3),
                        SchemaValue::U32(4),
                        SchemaValue::U32(5)
                    ]
                }
            ]
        }
    );
    assert_eq!(
        fields[8],
        SchemaValue::List {
            elements: vec![
                SchemaValue::String("a".to_string()),
                SchemaValue::String("b".to_string())
            ]
        }
    );
    assert_eq!(
        fields[9],
        SchemaValue::List {
            elements: (0..64).map(SchemaValue::U32).collect()
        }
    );
    assert_eq!(fields[10], SchemaValue::U32(100));
    assert_eq!(fields[11], SchemaValue::U32(42));

    let producer_error = invoke_agent_session(
        &executor,
        &component,
        &caller_agent_id,
        "callProducerError",
        data_value!(),
    )
    .await?
    .expect_err("TypeScript producer stream error must fail the invocation session");
    assert!(
        producer_error.contains("Component trapped")
            || producer_error.contains("ts-producer-failed"),
        "unexpected TypeScript producer error: {producer_error}"
    );

    let stream_free_caller_id =
        agent_key!("TsStreamingRpcCaller", "typescript-stream-free-after-error");
    executor
        .start_agent(&component.id, stream_free_caller_id.clone())
        .await?;
    let first = executor
        .invoke_and_await_agent(
            &component,
            &stream_free_caller_id,
            "callStreamFree",
            data_value!(),
        )
        .await?
        .into_typed::<u32>()?;
    let second = executor
        .invoke_and_await_agent(
            &component,
            &stream_free_caller_id,
            "callStreamFree",
            data_value!(),
        )
        .await?
        .into_typed::<u32>()?;
    assert_eq!((first, second), (1, 2));
    executor.check_oplog_is_queryable(&caller).await?;
    Ok(())
}

#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn typescript_early_output_drop_releases_streaming_cleanup_before_next_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc")] agent_rpc: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc)
        .store()
        .await?;
    let name = "early-output-drop-cleanup";
    let caller_agent_id = agent_key!("TsStreamingRpcCaller", name);
    executor
        .start_agent(&component.id, caller_agent_id.clone())
        .await?;
    let target_agent_id = agent_key!("TsStreamingRpcTarget", name);
    let target = executor
        .start_agent(&component.id, target_agent_id.clone())
        .await?;
    wait_for_agent_initialization(&executor, &target).await?;
    let mut transform_success = executor.gate_next_agent_invocation_success(&target.agent_id);

    let invocation = {
        let executor = executor.clone();
        let component = component.clone();
        let caller_agent_id = caller_agent_id.clone();
        tokio::spawn(async move {
            executor
                .invoke_and_await_agent(
                    &component,
                    &caller_agent_id,
                    "earlyOutputDropThenPing",
                    data_value!(),
                )
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(30), transform_success.entered())
        .await
        .map_err(|_| anyhow::anyhow!("transform did not reach its success barrier"))?;
    transform_success.release();

    let result = invocation.await??.into_typed::<(u32, u32)>()?;
    assert_eq!(result, (0, 42));

    let oplog = executor.get_oplog(&target, OplogIndex::INITIAL).await?;
    let (transform_started, transform_key) = oplog
        .iter()
        .enumerate()
        .find_map(|(position, entry)| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(started) => match &started.invocation {
                PublicAgentInvocation::AgentMethodInvocation(method)
                    if method.method_name == "transform" =>
                {
                    Some((position, method.invocation_id))
                }
                _ => None,
            },
            _ => None,
        })
        .ok_or_else(|| anyhow::anyhow!("target transform has no Started entry"))?;
    let transform_finished = oplog
        .iter()
        .enumerate()
        .skip(transform_started + 1)
        .find_map(|(position, entry)| {
            matches!(
                &entry.entry,
                PublicOplogEntry::AgentInvocationFinished(finished)
                    if finished.method_name.as_deref() == Some("transform")
            )
            .then_some(position)
        })
        .ok_or_else(|| {
            anyhow::anyhow!("target transform {transform_key} has no matching Finished entry")
        })?;
    let ping_started = oplog
        .iter()
        .enumerate()
        .skip(transform_finished + 1)
        .find_map(|(position, entry)| {
            matches!(
                &entry.entry,
                PublicOplogEntry::AgentInvocationStarted(started)
                    if matches!(
                        &started.invocation,
                        PublicAgentInvocation::AgentMethodInvocation(method)
                            if method.method_name == "ping"
                    )
            )
            .then_some(position)
        })
        .ok_or_else(|| anyhow::anyhow!("target ping has no Started entry"))?;
    assert!(
        oplog[transform_finished + 1..ping_started]
            .iter()
            .all(|entry| !matches!(
                entry.entry,
                PublicOplogEntry::Start(_) | PublicOplogEntry::End(_)
            )),
        "stream cleanup appended positional durable calls after the streaming invocation finished: {:#?}",
        &oplog[transform_finished..=ping_started]
    );
    assert!(
        oplog[transform_finished + 1..ping_started]
            .iter()
            .any(|entry| matches!(
                &entry.entry,
                PublicOplogEntry::StreamSession(session)
                    if matches!(
                        StreamSessionRecord::from_value(session.record.value()),
                        Ok(StreamSessionRecord::Finished(_))
                    )
            )),
        "streaming session was not durably finished before the next invocation started: {:#?}",
        &oplog[transform_finished..=ping_started]
    );

    let ping_finished = oplog
        .iter()
        .enumerate()
        .skip(ping_started + 1)
        .find_map(|(position, entry)| {
            matches!(
                &entry.entry,
                PublicOplogEntry::AgentInvocationFinished(finished)
                    if finished.method_name.as_deref() == Some("ping")
            )
            .then_some(position)
        })
        .ok_or_else(|| anyhow::anyhow!("subsequent invocation has no Finished entry"))?;
    assert!(
        oplog[ping_finished + 1..].iter().all(|entry| !matches!(
            entry.entry,
            PublicOplogEntry::Start(_) | PublicOplogEntry::End(_)
        )),
        "positional durable calls were appended after the final Finished entry: {:#?}",
        &oplog[ping_finished..]
    );
    Ok(())
}

#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn caller_recovery_restarts_input_drain_after_rpc_result_commit(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let caller_agent_id = agent_key!("StreamingRpcCaller", "caller-input-recovery");
    let caller = executor
        .start_agent(&component.id, caller_agent_id.clone())
        .await?;
    wait_for_agent_initialization(&executor, &caller).await?;
    let gate = executor
        .invoke_and_await_agent(
            &component,
            &caller_agent_id,
            "create_input_gate",
            data_value!(),
        )
        .await
        .map_err(|error| anyhow::anyhow!("failed to create caller input gate: {error}"))?
        .into_typed::<PromiseId>()?;
    let executor_for_invocation = executor.clone();
    let component_for_invocation = component.clone();
    let caller_for_invocation = caller_agent_id.clone();
    let gate_for_invocation = gate.clone();
    let invocation = tokio::spawn(
        async move {
            executor_for_invocation
                .invoke_and_await_agent(
                    &component_for_invocation,
                    &caller_for_invocation,
                    "recover_input_after_caller_crash",
                    data_value!(gate_for_invocation),
                )
                .await
        }
        .in_current_span(),
    );
    executor
        .wait_for_status(&caller, AgentStatus::Suspended, Duration::from_secs(30))
        .await?;

    executor.simulated_crash(&caller).await?;
    let oplog = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    assert!(
        !oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Interrupted(_))),
        "a simulated crash of a suspended caller must not permanently interrupt it"
    );
    assert!(!invocation.is_finished());
    executor
        .complete_promise(&executor.context.default_environment_id, &gate, Vec::new())
        .await?;

    let result = invocation
        .await?
        .map_err(|error| anyhow::anyhow!("caller recovery invocation failed: {error}"))?
        .into_typed::<Vec<u32>>()?;
    assert_eq!(result, vec![10, 20, 30]);
    Ok(())
}

#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn callee_recovery_continues_output_after_committed_item(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let name = "callee-output-recovery";
    let target_agent_id = agent_key!("StreamingRpcTarget", name);
    let target = executor
        .start_agent(&component.id, target_agent_id.clone())
        .await?;
    wait_for_agent_initialization(&executor, &target).await?;

    let caller_agent_id = agent_key!("StreamingRpcCaller", name);
    let caller = executor
        .start_agent(&component.id, caller_agent_id.clone())
        .await?;
    wait_for_agent_initialization(&executor, &caller).await?;
    let gate = executor
        .invoke_and_await_agent(
            &component,
            &caller_agent_id,
            "create_input_gate",
            data_value!(),
        )
        .await?
        .into_typed::<PromiseId>()?;
    let executor_for_invocation = executor.clone();
    let component_for_invocation = component.clone();
    let caller_for_invocation = caller_agent_id.clone();
    let gate_for_invocation = gate.clone();
    let invocation = tokio::spawn(
        async move {
            executor_for_invocation
                .invoke_and_await_agent(
                    &component_for_invocation,
                    &caller_for_invocation,
                    "recover_input_after_caller_crash",
                    data_value!(gate_for_invocation),
                )
                .await
        }
        .in_current_span(),
    );
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let oplog = executor.get_oplog(&target, OplogIndex::INITIAL).await?;
            if oplog
                .iter()
                .any(|entry| matches!(entry.entry, PublicOplogEntry::StreamItems(_)))
            {
                return Ok::<(), anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("callee did not commit its first output item"))??;

    let _ = executor.simulated_crash(&target).await;
    executor
        .complete_promise(&executor.context.default_environment_id, &gate, Vec::new())
        .await?;

    let result = invocation
        .await?
        .map_err(|error| anyhow::anyhow!("callee recovery invocation failed: {error}"))?
        .into_typed::<Vec<u32>>()?;
    assert_eq!(result, vec![10, 20, 30]);
    Ok(())
}

#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn durable_rpc_stream_reads_unload_and_recheck_both_owners(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for independent_output in [false, true] {
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(
            deps,
            &context,
            TestExecutorOverrides {
                configure: Some(Arc::new(|config| {
                    config.suspend.wait_suspend_grace = Duration::from_millis(100);
                    config.suspend.wait_suspend_check_interval = Duration::from_millis(100);
                    config.suspend.rpc_resume_after = Duration::from_secs(2);
                })),
                ..Default::default()
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, fixture)
            .store()
            .await?;
        let name = format!("durable-read-{independent_output}");
        let caller_id = agent_key!("StreamingRpcCaller", name.clone());
        let target_id = agent_key!("StreamingRpcTarget", name);
        let caller = executor
            .start_agent(&component.id, caller_id.clone())
            .await?;
        let target = executor
            .start_agent(&component.id, target_id.clone())
            .await?;
        wait_for_agent_initialization(&executor, &caller).await?;
        wait_for_agent_initialization(&executor, &target).await?;
        let (gate_owner, gate_method) = if independent_output {
            (&target_id, "create_output_gate")
        } else {
            (&caller_id, "create_input_gate")
        };
        let gate = executor
            .invoke_and_await_agent(&component, gate_owner, gate_method, data_value!())
            .await?
            .into_typed::<PromiseId>()?;
        let (method, input) = if independent_output {
            (
                "fork_drop_inherited_output",
                data_value!(gate.clone(), caller.agent_id.to_string(), false),
            )
        } else {
            (
                "recover_input_after_caller_crash",
                data_value!(gate.clone()),
            )
        };
        let invocation = executor.invoke_and_await_agent(&component, &caller_id, method, input);
        tokio::pin!(invocation);
        let consumer = if independent_output { &caller } else { &target };
        tokio::select! {
            result = &mut invocation => panic!("stream completed before its gate: {result:?}"),
            established = tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    let history = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
                    let rpc_start = history.iter().find_map(|entry| match &entry.entry {
                        PublicOplogEntry::Start(start)
                            if start.function_name == "golem::rpc::wasm-rpc::invoke_and_await" => Some(entry.oplog_index),
                        _ => None,
                    });
                    let rpc_ended = rpc_start.is_some_and(|start| history.iter().any(|entry|
                        matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == start)));
                    let consumed = input_consumer_history(&executor.get_oplog(consumer, OplogIndex::INITIAL).await?)?;
                    if rpc_ended && consumed.iter().any(|record| matches!(record, StreamSessionRecord::ConsumerItemValue(_))) {
                        return Ok::<(), anyhow::Error>(());
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }) => { established??; }
        }
        let mut observed_unloaded = [false; 2];
        tokio::select! {
            result = &mut invocation => panic!("stream completed before its gate: {result:?}"),
            parked = tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    for (index, owner) in [&caller, &target].into_iter().enumerate() {
                        if executor.get_worker_metadata(owner).await?.status == AgentStatus::Suspended
                            && !executor.worker_is_loaded(owner).await
                        {
                            observed_unloaded[index] = true;
                        }
                    }
                    if observed_unloaded == [true, true] { return Ok::<(), anyhow::Error>(()); }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }) => { parked??; }
        }
        // A promise wakes its waiter, not an arbitrary remote stream consumer. The consumer
        // must independently reconstruct from its persisted recheck before the gate is released.
        let loads = executor.instance_load_count(&consumer.agent_id);
        tokio::select! {
            result = &mut invocation => panic!("stream completed before its gate: {result:?}"),
            resumed = tokio::time::timeout(Duration::from_secs(15), async {
                while executor.instance_load_count(&consumer.agent_id) <= loads {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }) => { resumed?; }
        }
        executor
            .complete_promise(&executor.context.default_environment_id, &gate, Vec::new())
            .await?;
        let result = tokio::time::timeout(Duration::from_secs(30), invocation).await??;
        if independent_output {
            assert_eq!(result.into_typed::<Vec<u64>>()?, vec![1, 1]);
        } else {
            assert_eq!(result.into_typed::<Vec<u32>>()?, vec![10, 20, 30]);
        }
        let history =
            input_consumer_history(&executor.get_oplog(consumer, OplogIndex::INITIAL).await?)?;
        let expected_items = if independent_output { 2 } else { 3 };
        assert_eq!(history.len(), expected_items + 1);
        for (ordinal, record) in history.iter().enumerate() {
            match record {
                StreamSessionRecord::ConsumerItemValue(item) => {
                    assert_eq!(item.consumer_read_ordinal, ordinal as u64);
                    assert!(ordinal < expected_items);
                }
                StreamSessionRecord::ConsumerTerminal(terminal) => {
                    assert_eq!(terminal.consumer_read_ordinal, expected_items as u64);
                    assert_eq!(ordinal, expected_items);
                    assert_eq!(terminal.terminal, StreamTerminal::Finished);
                }
                _ => unreachable!(),
            }
        }
        let follow_up = executor
            .invoke_and_await_agent(&component, &caller_id, "call_stream_free", data_value!())
            .await?
            .into_typed::<u64>()?;
        assert_eq!(follow_up, if independent_output { 2 } else { 1 });
    }
    Ok(())
}

#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn durable_agent_live_await_streaming_is_allowed(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let caller_agent_id = agent_key!("StreamingRpcCaller", "durable-live-await");

    let result = invoke_agent_session(
        &executor,
        &component,
        &caller_agent_id,
        "run",
        data_value!(),
    )
    .await?
    .map_err(anyhow::Error::msg)?;

    let SchemaValue::Record { fields } = result else {
        panic!("expected streaming RPC report record");
    };
    assert_eq!(fields.len(), 10);
    assert_eq!(fields[9], SchemaValue::U64(42));
    Ok(())
}

#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn direct_rpc_classification_uses_the_existing_target_revision(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc")] agent_rpc: &PrecompiledComponent,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let ts_component = executor
        .component_dep(&context.default_environment_id, agent_rpc)
        .store()
        .await?;
    let ts_caller_id = agent_key!("TestAgent", "pinned-ts-rpc-caller");
    let ts_target_id = agent_key!("ChildAgent", 0_f64);
    let ts_caller = executor.start_agent(&ts_component.id, ts_caller_id).await?;
    executor.start_agent(&ts_component.id, ts_target_id).await?;
    executor
        .update_component(&ts_component.id, &agent_rpc_rust.wasm_name)
        .await?;

    // The updated component does not implement the caller's type, so only its ID reaches it.
    let ts_result = executor
        .invoke_and_await_agent_by_id(&ts_component, &ts_caller, None, "run", data_value!(1_f64))
        .await?;
    assert_eq!(
        ts_result.into_return_value(),
        Some(SchemaValue::List {
            elements: vec![SchemaValue::F64(0.0)]
        })
    );

    let rust_component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let rust_name = "pinned-rust-rpc-target";
    let rust_caller_id = agent_key!("StreamingRpcCaller", rust_name);
    let rust_target_id = agent_key!("StreamingRpcTarget", rust_name);
    let rust_caller = executor
        .start_agent(&rust_component.id, rust_caller_id)
        .await?;
    executor
        .start_agent(&rust_component.id, rust_target_id)
        .await?;
    executor
        .update_component(&rust_component.id, &agent_rpc.wasm_name)
        .await?;

    let rust_result = executor
        .invoke_and_await_agent_by_id(
            &rust_component,
            &rust_caller,
            None,
            "call_stream_free",
            data_value!(),
        )
        .await?
        .into_typed::<u64>()?;
    assert_eq!(rust_result, 1);
    Ok(())
}

#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn direct_rpc_authorizes_before_execution_revision_lookup(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc")] agent_rpc: &PrecompiledComponent,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let checks = Arc::new(AtomicUsize::new(0));
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            create_direct_invocation_auth: Some(Arc::new({
                let checks = checks.clone();
                move || {
                    Arc::new(DenyDirectInvocationAuth {
                        checks: checks.clone(),
                    })
                }
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc)
        .store()
        .await?;
    let caller_id = agent_key!("TestAgent", "denied-rpc-caller");
    let caller = executor
        .start_agent(&component.id, caller_id.clone())
        .await?;
    executor
        .update_component(&component.id, &agent_rpc_rust.wasm_name)
        .await?;

    // The updated component does not implement `TestAgent`, so only the ID still reaches it.
    let error = executor
        .invoke_and_await_agent_by_id(&component, &caller, None, "run", data_value!(1_f64))
        .await
        .expect_err("direct RPC must be denied");
    // The executor replaces the details of every denial with one text, so a denied caller
    // learns nothing about the target.
    assert!(
        error
            .to_string()
            .contains("denied: Not allowed to Invoke agent"),
        "unexpected error: {error}"
    );
    assert!(
        checks.load(Ordering::SeqCst) > 0,
        "the denial must come from the direct invocation authorization"
    );
    Ok(())
}

#[test]
#[tracing::instrument]
async fn rust_rpc_with_payload(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;

    let parent_agent_id = agent_key!("RustParent", "rust_rpc_with_payload");
    let parent = executor
        .start_agent(&component.id, parent_agent_id.clone())
        .await?;

    executor.log_output(&parent).await?;

    let spawn_result = executor
        .invoke_and_await_agent(
            &component,
            &parent_agent_id,
            "spawn_child",
            data_value!("hello world"),
        )
        .await?;

    let uuid_as_value = spawn_result
        .into_return_value()
        .expect("Expected a single return value");

    let uuid = <uuid::Uuid as FromSchema>::from_value(&uuid_as_value).expect("UUID expected");

    let child_agent_id = agent_key!("RustChild", uuid);

    let get_result = executor
        .invoke_and_await_agent(&component, &child_agent_id, "get", data_value!())
        .await?;

    let option_payload_as_value = get_result
        .into_return_value()
        .expect("Expected a single return value");

    executor.check_oplog_is_queryable(&parent).await?;

    assert_eq!(
        option_payload_as_value,
        SchemaValue::Option {
            inner: Some(Box::new(SchemaValue::Record {
                fields: vec![
                    SchemaValue::String("hello world".to_string()),
                    uuid_as_value.clone(),
                    SchemaValue::Enum { case: 0 }
                ],
            }))
        }
    );
    Ok(())
}

#[test]
#[tracing::instrument]
async fn rust_rpc_missing_target(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;

    let parent_agent_id = agent_key!("RustParent", "rust_rpc_with_payload");
    let parent = executor
        .start_agent(&component.id, parent_agent_id.clone())
        .await?;

    executor.log_output(&parent).await?;

    let call_result = executor
        .invoke_and_await_agent(
            &component,
            &parent_agent_id,
            "call_ts_agent",
            data_value!("example"),
        )
        .await;

    let error = call_result.unwrap_err();
    let error = format!("{error:?}");
    assert!(
        error.contains("AgentError::InvalidType") && error.contains("SimpleChildAgent"),
        "unexpected missing-target error: {error}"
    );

    let oplog = executor
        .get_oplog(&parent, golem_common::model::oplog::OplogIndex::INITIAL)
        .await?;
    assert!(oplog.iter().any(|entry| matches!(
        entry.entry,
        golem_common::model::oplog::PublicOplogEntry::Error(_)
    )));

    Ok(())
}

#[test]
#[tracing::instrument]
async fn rust_rpc_missing_target_is_recoverable_with_fallible_create(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;

    let parent_agent_id = agent_key!("RustParent", "fallible-create-missing-target");
    let parent = executor
        .start_agent(&component.id, parent_agent_id.clone())
        .await?;

    let result = executor
        .invoke_and_await_agent(
            &component,
            &parent_agent_id,
            "inspect_missing_rpc_type",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;

    assert!(result.contains("RemoteAgentError"));
    assert!(result.contains("InvalidType"));
    assert!(result.contains("MissingReflectedType"));

    let oplog = executor
        .get_oplog(&parent, golem_common::model::oplog::OplogIndex::INITIAL)
        .await?;
    assert!(oplog.iter().all(|entry| !matches!(
        entry.entry,
        golem_common::model::oplog::PublicOplogEntry::Error(_)
    )));

    Ok(())
}

#[test]
#[tracing::instrument]
async fn counter_resource_test_1(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;

    let agent_id = agent_key!("RpcCaller", "counter_resource_test_1");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "test1", data_value!())
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    let result_value = result
        .into_return_value()
        .expect("Expected a single return value");

    assert_eq!(
        result_value,
        SchemaValue::List {
            elements: vec![
                SchemaValue::Tuple {
                    elements: vec![
                        SchemaValue::String("counter_resource_test_1_test1_counter3".to_string()),
                        SchemaValue::U64(3)
                    ]
                },
                SchemaValue::Tuple {
                    elements: vec![
                        SchemaValue::String("counter_resource_test_1_test1_counter2".to_string()),
                        SchemaValue::U64(3)
                    ]
                },
                SchemaValue::Tuple {
                    elements: vec![
                        SchemaValue::String("counter_resource_test_1_test1_counter1".to_string()),
                        SchemaValue::U64(3)
                    ]
                }
            ]
        }
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn counter_resource_test_2(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;

    let agent_id = agent_key!("RpcCaller", "counter_resource_test_2");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let result1 = executor
        .invoke_and_await_agent(&component, &agent_id, "test2", data_value!())
        .await?;

    let result2 = executor
        .invoke_and_await_agent(&component, &agent_id, "test2", data_value!())
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    let result_value1 = result1.into_typed::<u64>()?;
    let result_value2 = result2.into_typed::<u64>()?;

    assert_eq!(result_value1, 1);
    assert_eq!(result_value2, 2);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn counter_resource_test_2_with_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;

    let agent_id = agent_key!("RpcCaller", "counter_resource_test_2_with_restart");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let result1 = executor
        .invoke_and_await_agent(&component, &agent_id, "test2", data_value!())
        .await?;

    drop(executor);
    let executor = start(deps, &context).await?;

    let result2 = executor
        .invoke_and_await_agent(&component, &agent_id, "test2", data_value!())
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    let result_value1 = result1.into_typed::<u64>()?;
    let result_value2 = result2.into_typed::<u64>()?;

    assert_eq!(result_value1, 1);
    assert_eq!(result_value2, 2);

    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn completed_fire_and_forget_rpc_replays_span_before_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let caller_component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let counter_component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let caller = agent_key!("GolemHostApi", "fire-and-forget-replay-caller");
    let counter = agent_key!("Counter", "fire-and-forget-replay-target");

    let caller_worker = executor
        .start_agent(&caller_component.id, caller.clone())
        .await?;
    let invoked = executor
        .invoke_and_await_agent(
            &caller_component,
            &caller,
            "outbound_agent_rpc_trigger_result",
            data_value!("Counter", "fire-and-forget-replay-target", "increment"),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert_eq!(invoked, Ok(()));

    let recorded = executor
        .get_oplog(&caller_worker, OplogIndex::INITIAL)
        .await?;
    assert_converted_rpc_span_lifecycle(&recorded, 1);

    let after_delivery = executor
        .invoke_and_await_agent(&counter_component, &counter, "increment", data_value!())
        .await?
        .into_typed::<u32>()?;
    assert_eq!(after_delivery, 2);

    drop(executor);
    let executor = start(deps, &context).await?;

    executor
        .invoke_and_await_agent(&caller_component, &caller, "get_self_uri", data_value!())
        .await?;

    let after_replay = executor
        .invoke_and_await_agent(&counter_component, &counter, "increment", data_value!())
        .await?
        .into_typed::<u32>()?;
    assert_eq!(after_replay, 3);

    Ok(())
}

const KEPT_RPC_CALLS: [&str; 2] = [
    "kept_agent_rpc_invoke_and_await_result",
    "kept_agent_rpc_trigger_result",
];

async fn assert_kept_rpc_call_is_not_found(
    executor: &TestWorkerExecutor,
    caller_component: &ComponentDto,
    caller: &ParsedAgentKey,
    method: &str,
) -> anyhow::Result<()> {
    let result = executor
        .invoke_and_await_agent(caller_component, caller, method, data_value!("increment"))
        .await?
        .into_typed::<Result<(), String>>()?;
    assert!(
        matches!(&result, Err(error) if error.starts_with("RpcError::NotFound(")),
        "{method} through a handle to a deleted incarnation must fail as not found: {result:?}"
    );
    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn rpc_handle_does_not_reach_a_recreated_child(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let counter_component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let caller = agent_key!("GolemHostApi", "kept-handle-recreated-caller");
    let counter = agent_key!("Counter", "kept-handle-recreated-child");
    executor
        .start_agent(&caller_component.id, caller.clone())
        .await?;

    let kept = executor
        .invoke_and_await_agent(
            &caller_component,
            &caller,
            "keep_agent_rpc",
            data_value!("Counter", "kept-handle-recreated-child", "increment"),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert_eq!(kept, Ok(()));

    let counter_worker = crate::agent::keyed_agent_id(counter_component.environment_id, &counter);
    executor.delete_worker(&counter_worker).await?;
    let recreated = executor
        .invoke_and_await_agent(&counter_component, &counter, "increment", data_value!())
        .await?
        .into_typed::<u32>()?;
    assert_eq!(recreated, 1);

    for method in KEPT_RPC_CALLS {
        assert_kept_rpc_call_is_not_found(&executor, &caller_component, &caller, method).await?;
    }

    let after = executor
        .invoke_and_await_agent(&counter_component, &counter, "increment", data_value!())
        .await?
        .into_typed::<u32>()?;
    assert_eq!(
        after, 2,
        "calls through the old handle must not reach the new incarnation"
    );

    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn rpc_handle_does_not_recreate_a_deleted_child_after_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let counter_component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let caller = agent_key!("GolemHostApi", "kept-handle-deleted-caller");
    let counter = agent_key!("Counter", "kept-handle-deleted-child");
    executor
        .start_agent(&caller_component.id, caller.clone())
        .await?;

    let kept = executor
        .invoke_and_await_agent(
            &caller_component,
            &caller,
            "keep_agent_rpc",
            data_value!("Counter", "kept-handle-deleted-child", "increment"),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert_eq!(kept, Ok(()));

    let counter_worker = crate::agent::keyed_agent_id(counter_component.environment_id, &counter);
    executor.delete_worker(&counter_worker).await?;
    let mut executor = executor;

    // Each call kind runs after its own restart, so each one re-activates the recorded target.
    for method in KEPT_RPC_CALLS {
        drop(executor);
        executor = start(deps, &context).await?;
        assert_kept_rpc_call_is_not_found(&executor, &caller_component, &caller, method).await?;
        assert!(
            executor
                .get_worker_metadata_opt(&counter_worker)
                .await?
                .is_none(),
            "re-activating a recorded RPC target in {method} must not create the deleted child"
        );
    }

    Ok(())
}

// A kept handle is answered for its pinned incarnation before the method is validated, so a
// deleted child stays not found even when the deployed revision no longer has the method.
#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn rpc_handle_to_a_deleted_child_is_not_found_after_its_component_changes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let counter_component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let caller = agent_key!("GolemHostApi", "kept-handle-updated-caller");
    let counter = agent_key!("Counter", "kept-handle-updated-child");
    executor
        .start_agent(&caller_component.id, caller.clone())
        .await?;

    let kept = executor
        .invoke_and_await_agent(
            &caller_component,
            &caller,
            "keep_agent_rpc",
            data_value!("Counter", "kept-handle-updated-child", "increment"),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert_eq!(kept, Ok(()));

    let counter_worker = crate::agent::keyed_agent_id(counter_component.environment_id, &counter);
    executor.delete_worker(&counter_worker).await?;
    // The new deployed revision still has a `Counter` agent type, but without `increment`.
    executor
        .update_component(&counter_component.id, &agent_rpc_rust.wasm_name)
        .await?;

    for method in KEPT_RPC_CALLS {
        assert_kept_rpc_call_is_not_found(&executor, &caller_component, &caller, method).await?;
    }

    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn rpc_handle_does_not_recreate_a_deleted_child_through_a_streaming_call(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const STREAMING_CALL: &str = "kept_agent_rpc_invoke_and_await_u64_stream_result";

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let target_component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let caller = agent_key!("GolemHostApi", "kept-handle-streaming-caller");
    let target = agent_key!("StreamingRpcTarget", "kept-handle-streaming-child");
    executor
        .start_agent(&caller_component.id, caller.clone())
        .await?;

    let kept = executor
        .invoke_and_await_agent(
            &caller_component,
            &caller,
            "keep_agent_rpc",
            data_value!("StreamingRpcTarget", "kept-handle-streaming-child", "ping"),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert_eq!(kept, Ok(()));

    let streamed = executor
        .invoke_and_await_agent(
            &caller_component,
            &caller,
            STREAMING_CALL,
            data_value!("increment_stream"),
        )
        .await?
        .into_typed::<Result<Vec<u64>, String>>()?;
    assert_eq!(streamed, Ok(vec![1]));

    let target_worker = crate::agent::keyed_agent_id(target_component.environment_id, &target);
    executor.delete_worker(&target_worker).await?;
    let mut executor = executor;

    for restarted in [false, true] {
        if restarted {
            drop(executor);
            executor = start(deps, &context).await?;
        }
        let result = executor
            .invoke_and_await_agent(
                &caller_component,
                &caller,
                STREAMING_CALL,
                data_value!("increment_stream"),
            )
            .await?
            .into_typed::<Result<Vec<u64>, String>>()?;
        assert!(
            matches!(&result, Err(error) if error.starts_with("RpcError::NotFound(")),
            "a streaming call through a handle to a deleted child must fail as not found \
             (restarted: {restarted}): {result:?}"
        );
        assert!(
            executor
                .get_worker_metadata_opt(&target_worker)
                .await?
                .is_none(),
            "a streaming call through a handle to a deleted child must not create it \
             (restarted: {restarted})"
        );
    }

    Ok(())
}

#[test]
#[timeout("2m")]
#[tracing::instrument]
async fn rpc_handle_does_not_reach_a_recreated_child_through_a_streaming_call(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    const STREAMING_CALL: &str = "kept_agent_rpc_invoke_and_await_u64_stream_result";

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let target_component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let caller = agent_key!("GolemHostApi", "kept-stream-recreated-caller");
    let target = agent_key!("StreamingRpcTarget", "kept-stream-recreated-child");
    executor
        .start_agent(&caller_component.id, caller.clone())
        .await?;
    let kept = executor
        .invoke_and_await_agent(
            &caller_component,
            &caller,
            "keep_agent_rpc",
            data_value!("StreamingRpcTarget", "kept-stream-recreated-child", "ping"),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert_eq!(kept, Ok(()));
    let streamed = executor
        .invoke_and_await_agent(
            &caller_component,
            &caller,
            STREAMING_CALL,
            data_value!("increment_stream"),
        )
        .await?
        .into_typed::<Result<Vec<u64>, String>>()?;
    assert_eq!(streamed, Ok(vec![1]));

    let target_worker = crate::agent::keyed_agent_id(target_component.environment_id, &target);
    let original = executor
        .get_worker_metadata(&target_worker)
        .await?
        .fingerprint;
    executor.delete_worker(&target_worker).await?;
    let replacement = executor
        .start_agent(&target_component.id, target.clone())
        .await?;
    assert_eq!(replacement, target_worker);
    assert_ne!(
        executor
            .get_worker_metadata(&replacement)
            .await?
            .fingerprint,
        original
    );
    let fresh = executor
        .invoke_and_await_agent(
            &target_component,
            &target,
            "increment_scalar",
            data_value!(),
        )
        .await?
        .into_typed::<u64>()?;
    assert_eq!(fresh, 1);

    let mut executor = executor;
    for restarted in [false, true] {
        if restarted {
            drop(executor);
            executor = start(deps, &context).await?;
        }
        let result = executor
            .invoke_and_await_agent(
                &caller_component,
                &caller,
                STREAMING_CALL,
                data_value!("increment_stream"),
            )
            .await?
            .into_typed::<Result<Vec<u64>, String>>()?;
        assert!(
            matches!(&result, Err(error) if error.starts_with("RpcError::NotFound(")),
            "a stream through the old handle must fail as not found (restarted: {restarted}): {result:?}"
        );
        let value = executor
            .invoke_and_await_agent(&target_component, &target, "scalar_value", data_value!())
            .await?
            .into_typed::<u64>()?;
        assert_eq!(
            value, 1,
            "the stream must not reach the replacement (restarted: {restarted})"
        );
    }
    let fresh = executor
        .invoke_and_await_agent(
            &target_component,
            &target,
            "increment_scalar",
            data_value!(),
        )
        .await?
        .into_typed::<u64>()?;
    assert_eq!(fresh, 2);
    Ok(())
}

#[test]
#[timeout("6m")]
#[tracing::instrument]
async fn fire_and_forget_rpc_recovers_from_committed_crash_prefixes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    for (checkpoint, suffix) in [(RpcCheckpoint::Start, "start"), (RpcCheckpoint::End, "end")] {
        let context = TestContext::new(last_unique_id);
        let executor = start(deps, &context).await?;
        let caller_component = executor
            .component_dep(&context.default_environment_id, host_api_tests)
            .store()
            .await?;
        let counter_component = executor
            .component_dep(&context.default_environment_id, agent_counters)
            .store()
            .await?;
        let caller_id = agent_key!("GolemHostApi", format!("fire-and-forget-{suffix}-caller"));
        let caller = executor
            .start_agent(&caller_component.id, caller_id.clone())
            .await?;
        let counter_name = format!("fire-and-forget-{suffix}-target");
        let counter_id = agent_key!("Counter", counter_name.clone());
        let invocation_key = IdempotencyKey::fresh();
        let mut gate = executor
            .gate_next_rpc_commit(&caller.agent_id, checkpoint)
            .await;

        let invocation = {
            let executor = executor.clone();
            let caller_component = caller_component.clone();
            let caller_id = caller_id.clone();
            let invocation_key = invocation_key.clone();
            let counter_name = counter_name.clone();
            tokio::spawn(async move {
                executor
                    .invoke_and_await_agent_with_key(
                        &caller_component,
                        &caller_id,
                        &invocation_key,
                        "outbound_agent_rpc_trigger_result",
                        data_value!("Counter", counter_name, "increment"),
                    )
                    .await
            })
        };
        gate.committed().await;

        let prefix = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
        let rpc_starts = rpc_start_indices(&prefix);
        assert_eq!(rpc_starts.len(), 1, "checkpoint {checkpoint:?}");
        let invocation_span = prefix
            .iter()
            .find_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(start)
                    if start.function_name == "golem::rpc::wasm-rpc::trigger" =>
                {
                    start.span_started.as_ref().map(|span| span.span_id.clone())
                }
                _ => None,
            })
            .expect("fire-and-forget RPC Start must embed its invocation span");
        let prefix_end_count = prefix
            .iter()
            .filter(|entry| matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == rpc_starts[0]))
            .count();
        assert_eq!(
            prefix_end_count,
            usize::from(checkpoint == RpcCheckpoint::End),
            "wrong terminal prefix at {checkpoint:?}: {prefix:#?}"
        );
        gate.abort_return();
        invocation.abort();
        drop(gate);
        drop(executor);

        let executor = start(deps, &context).await?;

        let reused = executor
            .invoke_and_await_agent_with_key(
                &caller_component,
                &caller_id,
                &invocation_key,
                "outbound_agent_rpc_trigger_result",
                data_value!("Counter", counter_name, "increment"),
            )
            .await?
            .into_typed::<Result<(), String>>()?;
        assert_eq!(reused, Ok(()), "checkpoint {checkpoint:?}");

        let next_counter_value = executor
            .invoke_and_await_agent(&counter_component, &counter_id, "increment", data_value!())
            .await?
            .into_typed::<u32>()?;
        assert_eq!(
            next_counter_value, 2,
            "recovery must execute one callee effect at {checkpoint:?}"
        );

        let recovered = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
        assert_eq!(
            rpc_start_indices(&recovered),
            rpc_starts,
            "recovery must retain the original RPC identity at {checkpoint:?}"
        );
        assert_eq!(
            recovered
                .iter()
                .filter(|entry| matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == rpc_starts[0]))
                .count(),
            1,
            "recovery must attach one terminal to the original RPC Start at {checkpoint:?}"
        );
        assert!(recovered.iter().any(|entry| matches!(&entry.entry,
            PublicOplogEntry::End(end)
                if end.start_index == rpc_starts[0]
                    && end.span_finished.as_ref().is_some_and(|span| span.span_id == invocation_span)
        )), "recovery must close the embedded invocation span at {checkpoint:?}");
    }

    Ok(())
}

#[test]
#[timeout("4 minutes")]
async fn rpc_result_journal_survives_a_crash_before_the_referring_terminal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::oplog::HostResponse;
    use golem_common::model::oplog::payload::types::RecordedRpcResult;

    for synchronous in [true, false] {
        let context = TestContext::new(last_unique_id);
        let executor = start(deps, &context).await?;
        let component = executor
            .component_dep(&context.default_environment_id, fixture)
            .store()
            .await?;
        let key = agent_key!(
            "StreamingRpcCaller",
            format!("result-journal-{synchronous}")
        );
        let caller = executor.start_agent(&component.id, key.clone()).await?;
        let invocation_key = IdempotencyKey::fresh();
        let mut gate = executor
            .gate_next_rpc_commit(&caller.agent_id, RpcCheckpoint::ResultJournal)
            .await;
        let invocation = tokio::spawn({
            let executor = executor.clone();
            let component = component.clone();
            let key = key.clone();
            let invocation_key = invocation_key.clone();
            async move {
                executor
                    .invoke_and_await_agent_with_key(
                        &component,
                        &key,
                        &invocation_key,
                        "streaming_increment",
                        data_value!(synchronous),
                    )
                    .await
            }
        });
        gate.committed().await;
        let before = executor.stored_oplog(&caller.agent_id).await;
        let mut journals = Vec::new();
        for (offset, entry) in before.iter().enumerate() {
            if let OplogEntry::StreamSession { record, .. } = entry
                && let StreamSessionRecord::RemoteResult(result) = executor
                    .stored_payload(&caller.agent_id, record.clone())
                    .await?
            {
                journals.push((OplogIndex::from_u64(offset as u64 + 1), result));
            }
        }
        assert_eq!(journals.len(), 1);
        assert_eq!(journals[0].1.stream_mappings.len(), 1);
        assert!(!invocation.is_finished());
        // The committed prefix contains the journal, not a duplicate host-call value.
        for entry in &before {
            if let OplogEntry::End {
                response: Some(response),
                ..
            } = entry
            {
                assert!(!matches!(
                    executor
                        .stored_payload(&caller.agent_id, response.clone())
                        .await?,
                    HostResponse::GolemRpcInvokeAndAwait(_)
                ));
            }
        }
        gate.abort_return();
        invocation.abort();
        let _ = invocation.await;
        drop(gate);
        drop(executor);
        let executor = start(deps, &context).await?;
        assert_eq!(
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &key,
                    &invocation_key,
                    "streaming_increment",
                    data_value!(synchronous),
                )
                .await?
                .into_typed::<Vec<u64>>()?,
            vec![1]
        );
        let after = executor.stored_oplog(&caller.agent_id).await;
        let mut recovered_journals = Vec::new();
        let mut responses = Vec::new();
        for (offset, entry) in after.iter().enumerate() {
            match entry {
                OplogEntry::StreamSession { record, .. } => {
                    if let StreamSessionRecord::RemoteResult(result) = executor
                        .stored_payload(&caller.agent_id, record.clone())
                        .await?
                    {
                        recovered_journals.push((OplogIndex::from_u64(offset as u64 + 1), result));
                    }
                }
                OplogEntry::End {
                    response: Some(response),
                    ..
                } => {
                    if let HostResponse::GolemRpcInvokeAndAwait(result) = executor
                        .stored_payload(&caller.agent_id, response.clone())
                        .await?
                    {
                        responses.push(result.result);
                    }
                }
                _ => {}
            }
        }
        assert_eq!(
            recovered_journals, journals,
            "replay must retain the value and mappings"
        );
        let [RecordedRpcResult::Remote(reference)] = responses.as_slice() else {
            anyhow::bail!("expected one reference-only response: {responses:?}");
        };
        assert_eq!(reference.index, journals[0].0);
        assert_eq!(reference.session_key, journals[0].1.session_key);
        let public = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
        let rpc_starts = public.iter().filter_map(|entry| matches!(&entry.entry,
            PublicOplogEntry::Start(start) if start.function_name == "golem::rpc::wasm-rpc::invoke_and_await"
        ).then_some(entry.oplog_index)).collect::<Vec<_>>();
        assert!(public.iter().any(|entry| matches!(&entry.entry,
            PublicOplogEntry::End(end) if rpc_starts.contains(&end.start_index)
        )));
        assert_eq!(
            executor
                .invoke_and_await_agent(
                    &component,
                    &key,
                    "streaming_increment",
                    data_value!(synchronous),
                )
                .await?
                .into_typed::<Vec<u64>>()?,
            vec![2],
            "the target executes exactly once"
        );
    }
    Ok(())
}

fn rpc_start_indices(
    oplog: &[golem_common::model::oplog::PublicOplogEntryWithIndex],
) -> Vec<OplogIndex> {
    oplog
        .iter()
        .filter_map(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::Start(start)
                    if start.function_name == "golem::rpc::wasm-rpc::trigger"
            )
            .then_some(entry.oplog_index)
        })
        .collect()
}

#[test]
#[tracing::instrument]
async fn counter_resource_test_3(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;

    let agent_id = agent_key!("RpcCaller", "counter_resource_test_3");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let result1 = executor
        .invoke_and_await_agent(&component, &agent_id, "test3", data_value!())
        .await?;

    let result2 = executor
        .invoke_and_await_agent(&component, &agent_id, "test3", data_value!())
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    let result_value1 = result1.into_typed::<u64>()?;
    let result_value2 = result2.into_typed::<u64>()?;

    assert_eq!(result_value1, 1);
    assert_eq!(result_value2, 2);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn counter_resource_test_3_with_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;

    let agent_id = agent_key!("RpcCaller", "counter_resource_test_3_with_restart");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let result1 = executor
        .invoke_and_await_agent(&component, &agent_id, "test3", data_value!())
        .await?;

    drop(executor);
    let executor = start(deps, &context).await?;

    let result2 = executor
        .invoke_and_await_agent(&component, &agent_id, "test3", data_value!())
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    let result_value1 = result1.into_typed::<u64>()?;
    let result_value2 = result2.into_typed::<u64>()?;

    assert_eq!(result_value1, 1);
    assert_eq!(result_value2, 2);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn context_inheritance(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;

    let agent_id = agent_key!("RpcCaller", "context_inheritance");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "test4", data_value!())
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    let result_value = result
        .into_return_value()
        .expect("Expected a single return value");

    let result_tuple = match &result_value {
        SchemaValue::Tuple { elements } => elements,
        _ => panic!("Unexpected result: {result_value:?}"),
    };
    let args = match &result_tuple[0] {
        SchemaValue::List { elements } => elements.clone(),
        _ => panic!("Unexpected result: {result_value:?}"),
    };
    let mut env = match &result_tuple[1] {
        SchemaValue::List { elements } => elements
            .clone()
            .into_iter()
            .map(|value| match value {
                SchemaValue::Tuple { elements } => match (&elements[0], &elements[1]) {
                    (SchemaValue::String(key), SchemaValue::String(value)) => {
                        (key.clone(), value.clone())
                    }
                    _ => panic!("Unexpected result: {result_value:?}"),
                },
                _ => panic!("Unexpected result: {result_value:?}"),
            })
            .collect::<Vec<_>>(),
        _ => panic!("Unexpected result: {result_value:?}"),
    };
    env.sort_by_key(|(k, _v)| k.clone());

    assert_eq!(args, vec![] as Vec<SchemaValue>);

    let counter = agent_key!("RpcCounter", "context_inheritance_test4_counter");
    let counter_id = crate::agent::keyed_agent_id(component.environment_id, &counter);
    assert_eq!(
        env,
        vec![
            (
                "GOLEM_AGENT_ID".to_string(),
                counter_id.agent_id.to_string()
            ),
            ("GOLEM_AGENT_KEY".to_string(), counter.to_string()),
            ("GOLEM_AGENT_TYPE".to_string(), "RpcCounter".to_string()),
            ("GOLEM_COMPONENT_REVISION".to_string(), "0".to_string()),
        ],
        "the child gets its own identity and none of the parent's environment"
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn counter_resource_test_5(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;

    let agent_id = agent_key!("RpcCaller", "counter_resource_test_5");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "test5", data_value!())
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    let result_value = result
        .into_return_value()
        .expect("Expected a single return value");

    assert_eq!(
        result_value,
        SchemaValue::List {
            elements: vec![
                SchemaValue::U64(3),
                SchemaValue::U64(3),
                SchemaValue::U64(3),
            ]
        }
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn wasm_rpc_bug_32_test(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;

    let agent_id = agent_key!("RpcCaller", "wasm_rpc_bug_32_test");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let input = crate::raw_params(vec![SchemaValue::Enum { case: 0 }]);

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "bug_wasm_rpc_i32", input)
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    let result_value = result
        .into_return_value()
        .expect("Expected a single return value");

    assert_eq!(result_value, SchemaValue::Enum { case: 0 });

    Ok(())
}

#[test]
#[tracing::instrument]
async fn golem_bug_1265_test(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;

    let agent_id = agent_key!("RpcCaller", "golem_bug_1265_test");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "bug_golem1265", data_value!("test"))
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    let result_value = result
        .into_return_value()
        .expect("Expected a single return value");

    assert_eq!(
        result_value,
        SchemaValue::Result(ResultValuePayload::Ok { value: None })
    );

    Ok(())
}

#[test]
#[tracing::instrument]
async fn ephemeral_worker_invocation_via_rpc1(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!("Counter", "ephemeral_worker_invocation_via_rpc1");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let _ = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "increment_through_rpc_to_ephemeral",
            data_value!(),
        )
        .await?;
    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "increment_through_rpc_to_ephemeral",
            data_value!(),
        )
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let value = result.into_typed::<u32>()?;
    assert_eq!(value, 1);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn ephemeral_worker_invocation_via_rpc2(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!("Counter", "ephemeral_worker_invocation_via_rpc2");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let _ = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "increment_through_rpc_to_ephemeral_phantom",
            data_value!(),
        )
        .await;
    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "increment_through_rpc_to_ephemeral_phantom",
            data_value!(),
        )
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let value = result.into_typed::<u32>()?;
    assert_eq!(value, 1);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn ephemeral_rpc_invocations_get_distinct_final_identities(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;
    let agent_id = agent_key!("Counter", "ephemeral_rpc_distinct_ids");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    // Two sequential RPC method calls on the same ephemeral client proxy must
    // each derive a distinct final agent identity from their own durable
    // idempotency key.
    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "ephemeral_ids_through_rpc",
            data_value!(),
        )
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;
    drop(executor);

    let (id1, id2) = result.into_typed::<(String, String)>()?;
    assert!(!id1.is_empty());
    assert!(!id2.is_empty());
    assert_ne!(id1, id2);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn ephemeral_agent_self_rpc_is_allowed(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    // An ephemeral agent invoking its own logical identity via RPC is allowed:
    // the callee is always a fresh instance with a freshly derived identity,
    // never the caller's own invocation queue.
    let agent_id = agent_key!("EphemeralCounter", "ephemeral_self_rpc");
    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "increment_via_self_rpc",
            data_value!(),
        )
        .await?;

    drop(executor);

    let value = result.into_typed::<u32>()?;
    assert_eq!(value, 2);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn failed_ephemeral_invocation_retry_does_not_reexecute(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    let agent_id = agent_key!("EphemeralCounter", "ephemeral_crash_retry");
    let idempotency_key = IdempotencyKey::fresh();

    // The ephemeral agent increments a durable counter via RPC and then
    // panics, so the durable counter observes how many times the method body
    // actually executed.
    let first = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &idempotency_key,
            "increment_remote_then_fail",
            data_value!("ephemeral_crash_retry_target"),
        )
        .await;
    assert!(first.is_err());

    // Retrying the failed invocation with the same idempotency key must not
    // execute the method body again.
    let second = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &idempotency_key,
            "increment_remote_then_fail",
            data_value!("ephemeral_crash_retry_target"),
        )
        .await;
    assert!(second.is_err());

    drop(executor);
    let executor = start(deps, &context).await?;
    let after_restart = executor
        .invoke_and_await_agent_with_key(
            &component,
            &agent_id,
            &idempotency_key,
            "increment_remote_then_fail",
            data_value!("ephemeral_crash_retry_target"),
        )
        .await;
    assert!(after_restart.is_err());

    let target_agent_id = agent_key!("Counter", "ephemeral_crash_retry_target");
    let count = executor
        .invoke_and_await_agent(&component, &target_agent_id, "increment", data_value!())
        .await?
        .into_typed::<u32>()?;

    drop(executor);

    // 1 increment from the single execution of the failing method + 1 from
    // the observation call itself; a re-executed method body would make it 3.
    assert_eq!(count, 2);

    Ok(())
}

/// A triggered invocation queued behind a promise-blocked invocation of the same target is still
/// pending: its handle withdraws it, and awaiting the handle then fails as cancelled. The
/// withdrawn invocation never runs, so the target counter has only the blocked increment.
#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn cancel_pending_triggered_rpc_withdraws_it(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;

    let target_name = "cancel-pending-trigger-target";
    let target_id = agent_key!("RpcBlockingCounter", target_name);
    let target = executor
        .start_agent(&component.id, target_id.clone())
        .await?;
    let promise = executor
        .invoke_and_await_agent(&component, &target_id, "create_promise", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    let caller_id = agent_key!("CancelTester", "cancel-pending-trigger-caller");
    let caller = executor
        .start_agent(&component.id, caller_id.clone())
        .await?;

    let result = executor
        .invoke_and_await_agent(
            &component,
            &caller_id,
            "cancel_pending_trigger",
            data_value!(target_name, promise.clone()),
        )
        .await?;
    // `(true, RpcCallOutcome::Cancelled { .. })`
    assert!(
        matches!(result.value(), Some(SchemaValue::Tuple { elements })
            if matches!(elements.as_slice(), [SchemaValue::Bool(true), SchemaValue::Variant(outcome)]
                if outcome.case == 6)),
        "{result:?}"
    );

    executor
        .complete_promise(&executor.context.default_environment_id, &promise, vec![])
        .await?;
    let count = executor
        .invoke_and_await_agent(&component, &target_id, "get_value", data_value!())
        .await?
        .into_typed::<u64>()?;
    assert_eq!(count, 7, "the cancelled increment must not run");
    let target_oplog = executor.get_oplog(&target, OplogIndex::INITIAL).await?;
    assert!(
        !target_oplog.iter().any(|entry| matches!(&entry.entry,
            PublicOplogEntry::AgentInvocationStarted(started)
                if matches!(&started.invocation, PublicAgentInvocation::AgentMethodInvocation(method)
                    if method.method_name == "inc_by"))),
        "the withdrawn invocation must never start: {target_oplog:#?}"
    );
    executor.check_oplog_is_queryable(&caller).await?;
    Ok(())
}

/// Dropping an awaited call after its first poll cancels the durable call: its `Start` gets a
/// `Cancelled` terminal that closes the embedded invocation span. Whether the target runs is
/// best-effort.
#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn dropping_awaited_rpc_before_completion_cancels_the_call(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;

    let agent_id = agent_key!("CancelTester", "cancel_pending_test");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let pending = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "drop_awaited_call_before_completion",
            data_value!("cancel_pending_counter"),
        )
        .await?
        .into_typed::<bool>()?;
    assert!(
        pending,
        "the first poll must leave the awaited call pending"
    );

    let oplog = oplog_after_last_invocation_settled(&executor, &worker_id).await?;
    assert_converted_rpc_span_lifecycle(&oplog, 1);
    let invoke_start = oplog
        .iter()
        .find(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Start(start)
            if start.function_name == "golem::rpc::wasm-rpc::invoke_and_await")
        })
        .expect("missing awaited RPC Start");
    assert_cancelled_before_settled(&oplog, invoke_start.oplog_index);
    assert!(
        oplog.iter().any(|entry| matches!(&entry.entry,
            PublicOplogEntry::Cancelled(cancelled) if cancelled.span_finished.as_ref().is_some_and(
                |span| span.outcome == golem_common::model::oplog::PublicSpanOutcome::Cancelled
            )
        )),
        "dropping the awaited call must close the RPC span on its Cancelled terminal"
    );
    executor.check_oplog_is_queryable(&worker_id).await?;

    Ok(())
}

/// Dropping a pending trigger records a `Cancelled` for its `Start` that closes the span the
/// `Start` opened, before the invocation settles.
#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn dropping_a_pending_trigger_closes_its_span(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let agent_id = agent_key!("CancelTester", "drop-pending-trigger");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let pending = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "drop_trigger_before_acceptance",
            data_value!("drop-pending-trigger-counter"),
        )
        .await?
        .into_typed::<bool>()?;
    assert!(pending, "the first poll must leave the trigger pending");

    let oplog = oplog_after_last_invocation_settled(&executor, &worker_id).await?;
    let trigger_start = oplog
        .iter()
        .find(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Start(start)
            if start.function_name == "golem::rpc::wasm-rpc::trigger")
        })
        .unwrap_or_else(|| panic!("missing trigger Start: {oplog:#?}"));
    let PublicOplogEntry::Start(start) = &trigger_start.entry else {
        unreachable!()
    };
    let trigger_span = start.span_started.as_ref().unwrap().span_id.clone();
    assert!(
        oplog.iter().any(|entry| matches!(&entry.entry,
            PublicOplogEntry::Cancelled(cancelled)
                if cancelled.start_index == trigger_start.oplog_index
                    && cancelled.span_finished.as_ref().is_some_and(|span| span.span_id == trigger_span))),
        "the dropped trigger must record a Cancelled that closes its span: {oplog:#?}"
    );
    assert_cancelled_before_settled(&oplog, trigger_start.oplog_index);
    executor.check_oplog_is_queryable(&worker_id).await?;
    Ok(())
}

/// A method that records its result after its background work drained, here because its declared
/// result contains a stream, records the `Cancelled` of an awaited call it dropped before its
/// `AgentInvocationFinished`, and the `Cancelled` closes the call's span.
#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn dropped_awaited_rpc_is_cancelled_before_a_drained_method_result(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;

    let target = executor
        .start_agent(
            &component.id,
            agent_key!("StreamingRpcTarget", "drop-then-fail"),
        )
        .await?;
    let caller_id = agent_key!("StreamingRpcCaller", "drop-then-fail");
    executor
        .start_agent(&component.id, caller_id.clone())
        .await?;
    let error = executor
        .invoke_and_await_agent(
            &component,
            &caller_id,
            "call_drop_awaited_call_then_return_error",
            data_value!("drop-then-fail-counter"),
        )
        .await?
        .into_typed::<String>()?;
    assert_eq!(error, "dropped a pending awaited call: true");

    let oplog = executor.get_oplog(&target, OplogIndex::INITIAL).await?;
    let invoke_start = oplog
        .iter()
        .find(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Start(start)
            if start.function_name == "golem::rpc::wasm-rpc::invoke_and_await")
        })
        .unwrap_or_else(|| panic!("missing awaited RPC Start: {oplog:#?}"));
    let invoke_span = match &invoke_start.entry {
        PublicOplogEntry::Start(start) => start.span_started.as_ref().unwrap().span_id.clone(),
        _ => unreachable!(),
    };
    let cancelled = oplog
        .iter()
        .find(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Cancelled(cancelled)
            if cancelled.start_index == invoke_start.oplog_index
                && cancelled.span_finished.as_ref().is_some_and(|span| span.span_id == invoke_span))
        })
        .unwrap_or_else(|| panic!("the dropped call has no span-closing Cancelled: {oplog:#?}"));
    let started = oplog
        .iter()
        .rev()
        .find(|entry| matches!(&entry.entry, PublicOplogEntry::AgentInvocationStarted(_)))
        .unwrap_or_else(|| panic!("the method invocation is not recorded: {oplog:#?}"));
    let finished = oplog
        .iter()
        .find(|entry| {
            entry.oplog_index > started.oplog_index
                && matches!(&entry.entry, PublicOplogEntry::AgentInvocationFinished(_))
        })
        .unwrap_or_else(|| panic!("the method result is not recorded: {oplog:#?}"));
    assert!(
        cancelled.oplog_index < finished.oplog_index,
        "the dropped call's Cancelled must precede the method result: {oplog:#?}"
    );
    executor.check_oplog_is_queryable(&target).await?;

    Ok(())
}

#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn dropping_polled_pending_awaited_rpc_closes_embedded_span(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let recorded_attempts = attempts.clone();
    let overrides = TestExecutorOverrides {
        wrap_rpc: Some(Arc::new(move |rpc| {
            Arc::new(RecordingRpc::new(
                rpc,
                "inc_after_promise",
                recorded_attempts.clone(),
            ))
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;

    let target_id = agent_key!("RpcBlockingCounter", "drop-pending-get-target");
    executor
        .start_agent(&component.id, target_id.clone())
        .await?;
    let promise = executor
        .invoke_and_await_agent(&component, &target_id, "create_promise", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    let caller_id = agent_key!("CancelTester", "drop-pending-get-caller");
    let caller = executor
        .start_agent(&component.id, caller_id.clone())
        .await?;

    executor
        .invoke_and_await_agent(
            &component,
            &caller_id,
            "drop_awaited_call_after_poll",
            data_value!("drop-pending-get-target", promise.clone()),
        )
        .await?;

    let oplog = oplog_after_last_invocation_settled(&executor, &caller).await?;
    assert_converted_rpc_span_lifecycle(&oplog, 1);
    let invoke_start = oplog
        .iter()
        .find(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Start(start)
            if start.function_name == "golem::rpc::wasm-rpc::invoke_and_await")
        })
        .expect("missing awaited RPC Start");
    let invoke_span = match &invoke_start.entry {
        PublicOplogEntry::Start(start) => start.span_started.as_ref().unwrap().span_id.clone(),
        _ => unreachable!(),
    };
    assert!(oplog.iter().any(|entry| matches!(&entry.entry,
        PublicOplogEntry::Cancelled(cancelled)
            if cancelled.start_index == invoke_start.oplog_index
                && cancelled.span_finished.as_ref().is_some_and(|span| span.span_id == invoke_span)
    )), "the dropped pending call must record Cancelled with its embedded span close: {oplog:#?}");
    assert_cancelled_before_settled(&oplog, invoke_start.oplog_index);
    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &promise,
            Vec::new(),
        )
        .await?;
    drop(executor);
    let attempts_before_replay = attempts.lock().unwrap().clone();
    let executor = start_with_overrides(deps, &context, overrides).await?;
    // Querying the persisted result or oplog alone would not reconstruct the caller's Store.
    let name = executor
        .invoke_and_await_agent(&component, &caller_id, "name", data_value!())
        .await?
        .into_typed::<String>()?;
    assert_eq!(name, "drop-pending-get-caller");
    let recovered = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    assert_converted_rpc_span_lifecycle(&recovered, 1);
    assert_eq!(
        *attempts.lock().unwrap(),
        attempts_before_replay,
        "reconstruction must not redispatch the cancelled RPC"
    );

    Ok(())
}

/// Dropping a pending await of an invocation handle only detaches from the invocation: it keeps
/// running, and a handle rebuilt from its ID in a later invocation receives its result, also
/// after the caller is reconstructed. The target runs the invocation once.
#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn dropping_a_handle_await_only_detaches(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;

    let target_name = "detached-await-target";
    let target_id = agent_key!("RpcBlockingCounter", target_name);
    let target = executor
        .start_agent(&component.id, target_id.clone())
        .await?;
    let promise = executor
        .invoke_and_await_agent(&component, &target_id, "create_promise", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    let caller_id = agent_key!("CancelTester", "detached-await-caller");
    let caller = executor
        .start_agent(&component.id, caller_id.clone())
        .await?;

    let pending = executor
        .invoke_and_await_agent(
            &component,
            &caller_id,
            "drop_handle_await",
            data_value!(target_name, promise.clone()),
        )
        .await?
        .into_typed::<bool>()?;
    assert!(
        pending,
        "the await of the blocked invocation must be pending"
    );

    executor
        .complete_promise(&executor.context.default_environment_id, &promise, vec![])
        .await?;
    let awaited = executor
        .invoke_and_await_agent(&component, &caller_id, "await_detached", data_value!())
        .await?
        .into_typed::<u64>()?;
    assert_eq!(awaited, 7);

    drop(executor);
    let executor = start(deps, &context).await?;
    let awaited = executor
        .invoke_and_await_agent(&component, &caller_id, "await_detached", data_value!())
        .await?
        .into_typed::<u64>()?;
    assert_eq!(
        awaited, 7,
        "the rebuilt handle must receive the recorded result"
    );
    let count = executor
        .invoke_and_await_agent(&component, &target_id, "get_value", data_value!())
        .await?
        .into_typed::<u64>()?;
    assert_eq!(count, 7);
    let target_oplog = executor.get_oplog(&target, OplogIndex::INITIAL).await?;
    assert_eq!(
        target_oplog
            .iter()
            .filter(|entry| matches!(&entry.entry,
                PublicOplogEntry::AgentInvocationStarted(started)
                    if matches!(&started.invocation, PublicAgentInvocation::AgentMethodInvocation(method)
                        if method.method_name == "inc_after_promise")))
            .count(),
        1,
        "the detached invocation must run once"
    );
    executor.check_oplog_is_queryable(&caller).await?;
    Ok(())
}

#[test]
#[tracing::instrument]
async fn cancel_completed_triggered_rpc_returns_false(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;

    let agent_id = agent_key!("CancelTester", "cancel_completed_test");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let (cancelled, value) = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "test_cancel_completed",
            data_value!("cancel_completed_counter"),
        )
        .await?
        .into_typed::<(bool, u64)>()?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    assert!(
        !cancelled,
        "cancelling a finished invocation must return false"
    );
    // The counter was incremented by 5, so get_value should return 5
    assert_eq!(value, 5);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn ts_abort_before_await_returns_aborted(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc")] agent_rpc: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc)
        .store()
        .await?;

    let agent_id = agent_key!("TsCancelTester", "ts_abort_test1");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "testAbortBeforeAwait",
            data_value!("ts_abort_counter1"),
        )
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    let result_value = result.into_typed::<String>()?;

    assert_eq!(result_value, "aborted".to_string());

    Ok(())
}

#[test]
#[tracing::instrument]
async fn ts_abort_after_complete_is_noop(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc")] agent_rpc: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc)
        .store()
        .await?;

    let agent_id = agent_key!("TsCancelTester", "ts_abort_test2");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "testAbortAfterComplete",
            data_value!("ts_abort_counter2"),
        )
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    let result_value = result.into_typed::<f64>()?;

    // The counter was incremented by 5, so getValue should return 5.0
    assert_eq!(result_value, 5.0);

    Ok(())
}

/// The TypeScript SDK's invocation handles: a triggered invocation completes and can no longer be
/// cancelled, a handle rebuilt from an ID awaits the result, and a scheduled invocation is
/// cancelled before it starts, so awaiting it fails as cancelled and the counter keeps its value.
#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn ts_invocation_handles(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc")] agent_rpc: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc)
        .store()
        .await?;

    let agent_id = agent_key!("TsCancelTester", "ts_invocation_handles");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "testInvocationHandles",
            data_value!("ts_invocation_handles_counter"),
        )
        .await?;
    executor.check_oplog_is_queryable(&worker_id).await?;

    let Some(SchemaValue::Record { fields }) = result.value() else {
        panic!("expected the invocation handle report record: {result:?}");
    };
    assert_eq!(
        fields.as_slice(),
        [
            SchemaValue::String("completed".to_string()),
            SchemaValue::Bool(false),
            SchemaValue::F64(3.0),
            SchemaValue::String("scheduled".to_string()),
            SchemaValue::Bool(true),
            SchemaValue::String("cancelled".to_string()),
            SchemaValue::String("cancelled".to_string()),
            SchemaValue::F64(3.0),
        ],
        "triggeredStatus, cancelCompleted, rebuiltValue, scheduledStatus, cancelScheduled, \
         cancelledStatus, awaitCancelled, value"
    );

    Ok(())
}

/// The TypeScript SDK reports a typed `cannot-cancel-running` error when a triggered invocation
/// is cancelled after it started, and the invocation still completes.
#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn ts_invocation_handle_cannot_cancel_running(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc")] agent_rpc: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc)
        .store()
        .await?;

    let agent_id = agent_key!("TsCancelTester", "ts_cannot_cancel_running");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "testCancelRunning",
            data_value!("ts_cannot_cancel_running_blocker"),
        )
        .await?;
    executor.check_oplog_is_queryable(&worker_id).await?;

    let Some(SchemaValue::Record { fields }) = result.value() else {
        panic!("expected the cancel-running report record: {result:?}");
    };
    let [
        SchemaValue::String(running_status),
        SchemaValue::String(cancel_error),
        SchemaValue::Bool(completed),
        SchemaValue::F64(value),
        SchemaValue::String(final_status),
    ] = fields.as_slice()
    else {
        panic!("unexpected cancel-running report fields: {fields:?}");
    };
    assert!(
        running_status == "running" || running_status == "waiting",
        "runningStatus: {running_status}"
    );
    assert_eq!(cancel_error, "cannot-cancel-running");
    assert!(*completed);
    assert_eq!(*value, 1.0);
    assert_eq!(final_status, "completed");

    Ok(())
}

/// A TypeScript handle that only a garbage collection releases does not cancel its pending
/// invocation: the invocation still runs and a handle rebuilt from its ID reads its result.
#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn ts_collected_invocation_handle_does_not_cancel_its_invocation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc")] agent_rpc: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc)
        .store()
        .await?;

    let agent_id = agent_key!("TsCancelTester", "ts_collected_handle");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "testCollectedHandle",
            data_value!("ts_collected_handle_blocker"),
        )
        .await?;
    executor.check_oplog_is_queryable(&worker_id).await?;

    let Some(SchemaValue::Record { fields }) = result.value() else {
        panic!("expected the collected-handle report record: {result:?}");
    };
    let [
        SchemaValue::Bool(collected),
        SchemaValue::F64(value),
        SchemaValue::String(final_status),
    ] = fields.as_slice()
    else {
        panic!("unexpected collected-handle report fields: {fields:?}");
    };
    assert!(*collected, "the abandoned handle was not collected");
    assert_eq!(*value, 1.0);
    assert_eq!(final_status, "completed");

    Ok(())
}

#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn ts_ephemeral_final_identity_cannot_be_reused(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc")] agent_rpc: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc)
        .store()
        .await?;
    let agent_id = agent_key!("TestAgent", "ts_ephemeral_final_identity_cannot_be_reused");

    let report = executor
        .invoke_and_await_agent(&component, &agent_id, "ephemeralReuseTest", data_value!())
        .await?
        .into_return_value()
        .expect("expected an ephemeral reuse report");
    let SchemaValue::Record { fields } = report else {
        panic!("expected an ephemeral reuse report record");
    };
    let [
        value,
        final_agent_id,
        invocation_id,
        category,
        error_tag,
        details,
    ] = fields.as_slice()
    else {
        panic!("expected six fields in the ephemeral reuse report");
    };

    assert_eq!(value, &SchemaValue::String("captured".to_string()));
    assert_names_the_capture_invocation(&executor, &component, final_agent_id, invocation_id)
        .await?;
    assert_eq!(category, &SchemaValue::String("not-found".to_string()));
    assert_eq!(error_tag, &SchemaValue::String("not-found".to_string()));
    assert!(
        matches!(details, SchemaValue::String(_)),
        "unexpected ephemeral reuse details: {details:?}"
    );

    Ok(())
}

#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn ts_reflection_discovers_binds_and_invokes_durable_agent(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc")] agent_rpc: &PrecompiledComponent,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc)
        .store()
        .await?;
    let target_component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    assert_ne!(component.id, target_component.id);
    let agent_id = agent_key!(
        "TestAgent",
        "ts_reflection_discovers_binds_and_invokes_durable_agent"
    );

    let report = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "reflectionDiscoveryTest",
            data_value!(),
        )
        .await?
        .into_return_value()
        .expect("expected a reflection discovery report");
    let SchemaValue::Record { fields } = report else {
        panic!("expected a reflection discovery report record");
    };
    let [
        listed,
        type_name,
        method_name,
        first_value,
        second_value,
        missing_name,
        missing_id,
    ] = fields.as_slice()
    else {
        panic!("expected seven fields in the reflection discovery report");
    };

    assert_eq!(listed, &SchemaValue::Bool(true));
    assert_eq!(type_name, &SchemaValue::String("Counter".to_string()));
    assert_eq!(method_name, &SchemaValue::String("get_value".to_string()));
    assert_eq!(
        first_value,
        &SchemaValue::String(
            "counter-reflection-ts_reflection_discovers_binds_and_invokes_durable_agent"
                .to_string()
        )
    );
    assert_eq!(second_value, first_value);
    assert_eq!(missing_name, &SchemaValue::Bool(true));
    assert_eq!(missing_id, &SchemaValue::Bool(true));

    Ok(())
}

#[test]
#[timeout("60s")]
#[tracing::instrument]
async fn ts_reflected_ephemeral_invocation_returns_final_metadata(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc")] agent_rpc: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc)
        .store()
        .await?;
    let agent_id = agent_key!(
        "TestAgent",
        "ts_reflected_ephemeral_invocation_returns_final_metadata"
    );

    let report = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "reflectedEphemeralTest",
            data_value!(),
        )
        .await?
        .into_return_value()
        .expect("expected a reflected ephemeral report");
    let SchemaValue::Record { fields } = report else {
        panic!("expected a reflected ephemeral report record");
    };
    let [value, final_agent_id, invocation_id, proxy_has_agent_id] = fields.as_slice() else {
        panic!("expected four fields in the reflected ephemeral report");
    };

    assert_eq!(value, &SchemaValue::String("reflected".to_string()));
    assert_eq!(proxy_has_agent_id, &SchemaValue::Bool(false));
    assert_names_the_capture_invocation(&executor, &component, final_agent_id, invocation_id)
        .await?;

    Ok(())
}

/// Asserts that an ephemeral call's reported metadata names the final agent and its only started
/// `capture` invocation, in the `<agent-id>.<uuid>` text form.
async fn assert_names_the_capture_invocation(
    executor: &impl TestDsl,
    component: &ComponentDto,
    final_agent_id: &SchemaValue,
    invocation_id: &SchemaValue,
) -> anyhow::Result<()> {
    let SchemaValue::String(final_agent_id) = final_agent_id else {
        panic!("expected the final ephemeral agent ID as a string");
    };
    let final_agent = OwnedAgentId::new(
        component.environment_id,
        &final_agent_id
            .parse::<AgentId>()
            .map_err(anyhow::Error::msg)?,
    );
    let capture_invocation_ids: Vec<SchemaValue> = executor
        .get_oplog(&final_agent, OplogIndex::INITIAL)
        .await?
        .into_iter()
        .filter_map(|entry| match entry.entry {
            PublicOplogEntry::AgentInvocationStarted(started) => match started.invocation {
                PublicAgentInvocation::AgentMethodInvocation(call)
                    if call.method_name == "capture" =>
                {
                    Some(SchemaValue::String(format!(
                        "{final_agent_id}.{}",
                        call.invocation_id
                    )))
                }
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert_eq!(
        capture_invocation_ids,
        vec![invocation_id.clone()],
        "the ephemeral invocation metadata must name the callee's capture invocation"
    );
    Ok(())
}

/// Decodes a promise ID returned by the TS `agent-rpc` component, whose schema encodes each UUID
/// as a `{highBits, lowBits}` record.
fn promise_id_from_ts_value(agent_id: &AgentId, value: &SchemaValue) -> PromiseId {
    let SchemaValue::Record { fields } = value else {
        panic!("Expected a record for PromiseId");
    };
    let [
        _,
        SchemaValue::Record {
            fields: fingerprint,
        },
        SchemaValue::U64(oplog_idx),
    ] = fields.as_slice()
    else {
        panic!("Expected agentId, fingerprint and oplogIdx PromiseId fields");
    };
    let [SchemaValue::U64(high_bits), SchemaValue::U64(low_bits)] = fingerprint.as_slice() else {
        panic!("Expected highBits and lowBits fingerprint fields");
    };
    PromiseId {
        agent_id: *agent_id,
        fingerprint: AgentFingerprint(uuid::Uuid::from_u64_pair(*high_bits, *low_bits)),
        oplog_idx: OplogIndex::from_u64(*oplog_idx),
    }
}

#[test]
#[tracing::instrument]
async fn ts_cancel_unblocks_caller_while_callee_blocked(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc")] agent_rpc: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc)
        .store()
        .await?;

    // Start agent B (TsBlockingAgent) and prepare a promise
    let b_name = "cancel_unblocks_b";
    let b_agent_id = agent_key!("TsBlockingAgent", b_name);
    let b_worker_id = executor
        .start_agent(&component.id, b_agent_id.clone())
        .await?;

    let prepare_result = executor
        .invoke_and_await_agent(&component, &b_agent_id, "prepareBlock", data_value!())
        .await?;

    let promise_id_value = prepare_result
        .into_return_value()
        .expect("Expected a single return value from prepareBlock");

    let promise_id = promise_id_from_ts_value(&b_worker_id.agent_id, &promise_id_value);

    // Start agent A (TsCancelCallerAgent)
    let a_name = "cancel_unblocks_a";
    let a_agent_id = agent_key!("TsCancelCallerAgent", a_name);
    let _a_worker_id = executor
        .start_agent(&component.id, a_agent_id.clone())
        .await?;

    // Spawn fiber: A.callAndAbort(bName, 3000ms delay before abort)
    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let a_agent_id_clone = a_agent_id.clone();

    let mut fiber = tokio::spawn(
        async move {
            executor_clone
                .invoke_and_await_agent(
                    &component_clone,
                    &a_agent_id_clone,
                    "callAndAbort",
                    data_value!(b_name, 3000.0),
                )
                .await
        }
        .in_current_span(),
    );

    // Wait for B to suspend on the promise
    tokio::select! {
        result = &mut fiber => {
            let invoke_result = result??;
            return Err(anyhow::anyhow!("callAndAbort returned before B suspended: {:?}", invoke_result));
        }
        status = executor.wait_for_status(&b_worker_id, AgentStatus::Suspended, Duration::from_secs(30)) => {
            status?;
        }
    }

    // Now wait for A's result (abort fires at 3s, so A should complete relatively soon)
    let a_result = fiber.await??;
    let a_value = a_result.into_typed::<String>()?;
    assert_eq!(a_value, "aborted".to_string());

    // B should still be suspended (cancel unblocked caller but NOT callee)
    let b_status = executor.get_worker_metadata(&b_worker_id).await?.status;
    assert_eq!(b_status, AgentStatus::Suspended);

    // Complete the promise to unblock B
    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &promise_id,
            vec![],
        )
        .await?;

    // Wait for B to return to Idle
    executor
        .wait_for_status(&b_worker_id, AgentStatus::Idle, Duration::from_secs(10))
        .await?;

    // Verify B processed the call
    let count_result = executor
        .invoke_and_await_agent(&component, &b_agent_id, "getCompletedCount", data_value!())
        .await?;

    let count_value = count_result.into_typed::<f64>()?;
    assert_eq!(count_value, 1.0);

    Ok(())
}

#[test]
#[tracing::instrument]
async fn ts_cancel_survives_executor_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc")] agent_rpc: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;

    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc)
        .store()
        .await?;

    // Start agent B (TsBlockingAgent) and prepare a promise
    let b_name = "cancel_restart_b";
    let b_agent_id = agent_key!("TsBlockingAgent", b_name);
    let b_worker_id = executor
        .start_agent(&component.id, b_agent_id.clone())
        .await?;

    let prepare_result = executor
        .invoke_and_await_agent(&component, &b_agent_id, "prepareBlock", data_value!())
        .await?;

    let promise_id_value = prepare_result
        .into_return_value()
        .expect("Expected a single return value from prepareBlock");

    let promise_id = promise_id_from_ts_value(&b_worker_id.agent_id, &promise_id_value);

    // Start agent A (TsCancelCallerAgent)
    let a_name = "cancel_restart_a";
    let a_agent_id = agent_key!("TsCancelCallerAgent", a_name);
    let _a_worker_id = executor
        .start_agent(&component.id, a_agent_id.clone())
        .await?;

    // Spawn fiber: A.callAndAbort(bName, 3000ms)
    let executor_clone = executor.clone();
    let component_clone = component.clone();
    let a_agent_id_clone = a_agent_id.clone();

    let mut fiber = tokio::spawn(
        async move {
            executor_clone
                .invoke_and_await_agent(
                    &component_clone,
                    &a_agent_id_clone,
                    "callAndAbort",
                    data_value!(b_name, 3000.0),
                )
                .await
        }
        .in_current_span(),
    );

    // Wait for B to suspend on the promise
    tokio::select! {
        result = &mut fiber => {
            let invoke_result = result??;
            return Err(anyhow::anyhow!("callAndAbort returned before B suspended: {:?}", invoke_result));
        }
        status = executor.wait_for_status(&b_worker_id, AgentStatus::Suspended, Duration::from_secs(30)) => {
            status?;
        }
    }

    // Wait for A's result
    let a_result = fiber.await??;
    let a_value = a_result.into_typed::<String>()?;
    assert_eq!(a_value, "aborted".to_string());

    // Restart executor
    drop(executor);
    let executor = start(deps, &context).await?;

    // After restart, B should still be suspended (replayed from oplog)
    executor
        .wait_for_status(
            &b_worker_id,
            AgentStatus::Suspended,
            Duration::from_secs(30),
        )
        .await?;

    // Verify A's state survived restart
    let outcome_result = executor
        .invoke_and_await_agent(&component, &a_agent_id, "getLastOutcome", data_value!())
        .await?;

    let outcome_value = outcome_result.into_typed::<String>()?;
    assert_eq!(outcome_value, "aborted".to_string());

    // Complete the promise to unblock B
    executor
        .complete_promise(
            &executor.context.default_environment_id,
            &promise_id,
            vec![],
        )
        .await?;

    // Wait for B to return to Idle
    executor
        .wait_for_status(&b_worker_id, AgentStatus::Idle, Duration::from_secs(10))
        .await?;

    // Verify B processed the call
    let count_result = executor
        .invoke_and_await_agent(&component, &b_agent_id, "getCompletedCount", data_value!())
        .await?;

    let count_value = count_result.into_typed::<f64>()?;
    assert_eq!(count_value, 1.0);

    Ok(())
}

/// A guest `getById` reaches only an existing agent of its own environment. The ID of an agent of
/// the same type in another environment, and the ID of a deleted agent, are not found, and
/// neither lookup creates an agent.
#[test]
#[timeout("2m")]
async fn guest_get_by_id_of_another_environments_or_a_deleted_agent_is_not_found(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let other_environment_id = golem_common::model::environment::EnvironmentId::new();
    let other_component = executor
        .component_dep(&other_environment_id, agent_rpc_rust)
        .unique()
        .store()
        .await?;
    let parent = agent_key!("RustParent", "get-by-id");
    executor.start_agent(&component.id, parent.clone()).await?;
    let get_child_by_id = async |agent_id: &OwnedAgentId| -> anyhow::Result<String> {
        executor
            .invoke_and_await_agent(
                &component,
                &parent,
                "get_child_by_id",
                data_value!(agent_id.agent_id.as_uuid()),
            )
            .await?
            .into_typed::<String>()
    };

    let live = executor
        .start_agent(&component.id, agent_key!("RustChild", uuid::Uuid::new_v4()))
        .await?;
    assert_eq!(get_child_by_id(&live).await?, "found");

    let foreign = executor
        .start_agent(
            &other_component.id,
            agent_key!("RustChild", uuid::Uuid::new_v4()),
        )
        .await?;
    let foreign_here = OwnedAgentId::new(context.default_environment_id, &foreign.agent_id);
    let result = get_child_by_id(&foreign_here).await?;
    assert!(result.starts_with("RemoteNotFound"), "{result}");
    assert!(
        executor
            .get_worker_metadata_opt(&foreign_here)
            .await?
            .is_none()
    );
    assert!(executor.get_worker_metadata_opt(&foreign).await?.is_some());

    let deleted = executor
        .start_agent(&component.id, agent_key!("RustChild", uuid::Uuid::new_v4()))
        .await?;
    executor.delete_worker(&deleted).await?;
    let result = get_child_by_id(&deleted).await?;
    assert!(result.starts_with("RemoteNotFound"), "{result}");
    assert!(executor.get_worker_metadata_opt(&deleted).await?.is_none());
    Ok(())
}
