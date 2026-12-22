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
    InputStreamEnd, InputStreamItem, InvocationAccepted, InvocationFailureKind, InvocationRequest,
    InvocationResponse, InvocationStart, ResumeAttach, ResumeOperation, StreamCancel,
    StreamCancelReason, StreamCancelRole, StreamCursor, StreamInvocationIdentity,
    input_stream_item, invocation_request, invocation_response, invocation_session_completion,
    invocation_session_result,
};
use golem_common::model::account::AccountId;
use golem_common::model::agent::{AgentPrincipal, ParsedAgentId, Principal};
use golem_common::model::card::{AgentResourcePattern, AgentVerb};
use golem_common::model::component::ComponentDto;
use golem_common::model::durable_stream::{
    StreamAttachmentFinalizationReason, StreamCancelRole as DurableStreamCancelRole,
    StreamItemsRecord, StreamSessionRecord,
};
use golem_common::model::oplog::payload::HostRequestGolemRpcInvoke;
use golem_common::model::oplog::{
    OplogIndex, PublicAgentInvocation, PublicOplogEntry, PublicOplogEntryWithIndex,
};
use golem_common::model::{AgentId, AgentStatus, IdempotencyKey, OwnedAgentId, PromiseId};
use golem_common::schema::schema_value::ResultValuePayload;
use golem_common::schema::{FromSchema, SchemaValue, TypedSchemaValue};
use golem_common::{agent_id, data_value};
use golem_schema::proto::golem::schema::{RecordValue, SchemaValueStreamReference, schema_value};
use golem_service_base::model::auth::AuthCtx;
use golem_test_framework::dsl::{AgentResult, TestDsl};
use golem_worker_executor::services::direct_invocation_auth::{
    DirectInvocationAuthService, EnvironmentOwnerAccountId,
};
use golem_worker_executor::services::rpc::RpcError;
use golem_worker_executor::worker::EvictionClass;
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

mod gc_timed_cleanup;
mod held_response_restart;
mod hint_before_rpc_start;
mod input_gc;
mod replay_barrier_probe;
mod stale_client;
mod websocket_crash_probe;

inherit_test_dep!(WorkerExecutorTestDependencies);
inherit_test_dep!(LastUniqueId);
inherit_test_dep!(
    #[tagged_as("agent_rpc_rust")]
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
    let target_id = agent_id!("RpcBlockingCounter", "unobserved-target");
    executor
        .start_agent(&component.id, target_id.clone())
        .await?;
    let promise = executor
        .invoke_and_await_agent(&component, &target_id, "create_promise", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    let caller_id = agent_id!("CancelTester", "unobserved-caller");
    let caller = executor
        .start_agent(&component.id, caller_id.clone())
        .await?;
    let loads = executor.instance_load_count(&caller);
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
            while executor.worker_is_loaded(&OwnedAgentId::new(context.default_environment_id, &caller)).await {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok::<(), anyhow::Error>(())
        }) => { unloaded??; }
    }
    executor.complete_promise(&promise, vec![]).await?;
    let value = tokio::time::timeout(Duration::from_secs(45), invocation)
        .await??
        .into_typed::<u64>()?;
    assert_eq!(value, 7);
    assert!(executor.instance_load_count(&caller) > loads);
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
async fn raw_sync_rpc_vetoes_pending_timer_suspension_temporarily(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let recorded_attempts = attempts.clone();
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.suspend.rpc_suspend_after = Duration::from_secs(1);
                config.suspend.rpc_resume_after = Duration::from_secs(3);
                config.suspend.wait_suspend_check_interval = Duration::from_millis(100);
            })),
            wrap_rpc: Some(Arc::new(move |rpc| {
                Arc::new(RecordingRpc::new(
                    rpc,
                    "inc_after_promise",
                    recorded_attempts.clone(),
                ))
            })),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let target_name = "sync-timer-target";
    let target_id = agent_id!("RpcBlockingCounter", target_name);
    let target = executor
        .start_agent(&component.id, target_id.clone())
        .await?;
    let promise = executor
        .invoke_and_await_agent(&component, &target_id, "create_promise", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    let caller_id = agent_id!("CancelTester", "sync-timer-caller");
    let caller = executor
        .start_agent(&component.id, caller_id.clone())
        .await?;
    let invocation = executor.invoke_and_await_agent(
        &component,
        &caller_id,
        "sync_counter_with_pending_timer",
        data_value!(target_name, promise.clone()),
    );
    tokio::pin!(invocation);
    // Dispatch is the deterministic marker: the guest has already polled its timer.
    tokio::select! {
        result = &mut invocation => panic!("caller returned before dispatch: {result:?}"),
        dispatched = tokio::time::timeout(Duration::from_secs(10), async {
            while attempts.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }) => { dispatched?; }
    }
    let loads = executor.instance_load_count(&caller);
    let owned_caller = OwnedAgentId::new(context.default_environment_id, &caller);
    tokio::select! {
        result = &mut invocation => panic!("caller returned before promise release: {result:?}"),
        resident = async {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
            while tokio::time::Instant::now() < deadline {
                assert!(executor.worker_is_loaded(&owned_caller).await);
                assert_eq!(executor.get_worker_metadata(&caller).await?.status, AgentStatus::Running);
                assert_eq!(executor.instance_load_count(&caller), loads);
                assert!(!executor.get_oplog(&caller, OplogIndex::INITIAL).await?.iter()
                    .any(|entry| matches!(&entry.entry, PublicOplogEntry::Suspend(_))));
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Ok::<(), anyhow::Error>(())
        } => { resident?; }
    }
    assert_eq!(attempts.lock().unwrap().len(), 1);
    executor.complete_promise(&promise, vec![]).await?;
    // Once the borrowed call returns, the same long timer may release the Store.
    tokio::select! {
        result = &mut invocation => panic!("timer finished before suspension: {result:?}"),
        unloaded = tokio::time::timeout(Duration::from_secs(10), async {
            executor.wait_for_status(&caller, AgentStatus::Suspended, Duration::from_secs(8)).await?;
            while executor.worker_is_loaded(&owned_caller).await {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok::<(), anyhow::Error>(())
        }) => { unloaded??; }
    }
    let value = tokio::time::timeout(Duration::from_secs(45), invocation)
        .await??
        .into_typed::<u64>()?;
    assert_eq!(value, 7);
    assert!(executor.instance_load_count(&caller) > loads);
    let target_oplog = executor.get_oplog(&target, OplogIndex::INITIAL).await?;
    assert_eq!(
        target_oplog
            .iter()
            .filter(|entry| {
                matches!(&entry.entry, PublicOplogEntry::AgentInvocationStarted(started)
            if matches!(&started.invocation, PublicAgentInvocation::AgentMethodInvocation(method)
                if method.method_name == "inc_after_promise"))
            })
            .count(),
        1
    );
    {
        let attempts = attempts.lock().unwrap();
        assert_eq!(
            attempts.len(),
            1,
            "completed borrowed RPC must not redispatch on timer replay"
        );
        assert!(attempts[0].is_some());
    }
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &target_id, "get_value", data_value!())
            .await?
            .into_typed::<u64>()?,
        7
    );
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &caller_id, "name", data_value!())
            .await?
            .into_typed::<String>()?,
        "sync-timer-caller"
    );
    assert_eq!(
        executor
            .invoke_and_await_agent(
                &component,
                &caller_id,
                "await_counter",
                data_value!(target_name, promise, false)
            )
            .await?
            .into_typed::<u64>()?,
        14
    );
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &target_id, "get_value", data_value!())
            .await?
            .into_typed::<u64>()?,
        14
    );
    Ok(())
}

#[test]
#[timeout("2 minutes")]
async fn raw_sync_rpc_stays_resident_beyond_suspension_grace(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    raw_rpc_suspension_case(last_unique_id, deps, component, false, true, false).await
}

#[test]
#[timeout("2 minutes")]
async fn raw_async_rpc_resumes_after_suspension(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    raw_rpc_suspension_case(last_unique_id, deps, component, true, true, false).await
}

#[test]
#[timeout("2 minutes")]
async fn raw_sync_rpc_completes_before_suspension(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    raw_rpc_suspension_case(last_unique_id, deps, component, false, false, false).await
}

#[test]
#[timeout("2 minutes")]
async fn raw_sync_rpc_completed_history_replays(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    raw_rpc_suspension_case(last_unique_id, deps, component, false, false, true).await
}

#[test]
#[timeout("2 minutes")]
async fn raw_async_rpc_completed_history_replays(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] component: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    raw_rpc_suspension_case(last_unique_id, deps, component, true, false, true).await
}

#[test]
#[timeout("2m")]
async fn raw_sync_rpc_local_denial_replays_without_span_or_dispatch(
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
    let caller_id = agent_id!("RpcAuthTester", "sync-denied-caller");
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

#[test]
#[timeout("2m")]
async fn invalid_async_rpc_closes_span_before_unused_future_is_dropped(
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
    let caller_id = agent_id!("RpcAuthTester", "invalid-async-unused");
    let caller = executor
        .start_agent(&component.id, caller_id.clone())
        .await?;
    let key = executor
        .invoke_and_await_agent(
            &component,
            &caller_id,
            "invalid_async_call_without_get",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;
    assert!(!key.is_empty());
    assert!(attempts.lock().unwrap().is_empty());

    let oplog = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    let rejection = oplog
        .iter()
        .find(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Start(start)
            if start.function_name == "golem::rpc::wasm-rpc::async-invoke-rejection")
        })
        .expect("missing durable validation rejection");
    let span_id = match &rejection.entry {
        PublicOplogEntry::Start(start) => start.span_started.as_ref().unwrap().span_id.clone(),
        _ => unreachable!(),
    };
    assert!(oplog.iter().any(|entry| matches!(&entry.entry,
        PublicOplogEntry::End(end)
            if end.start_index == rejection.oplog_index
                && end.span_finished.as_ref().is_some_and(|span|
                    span.span_id == span_id
                        && span.outcome == golem_common::model::oplog::PublicSpanOutcome::Failed)
    )));

    drop(executor);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let second_key = executor
        .invoke_and_await_agent(
            &component,
            &caller_id,
            "invalid_async_call_without_get",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;
    assert!(!second_key.is_empty());
    assert!(attempts.lock().unwrap().is_empty());
    let recovered = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    assert_eq!(
        recovered
            .iter()
            .filter(|entry| matches!(&entry.entry, PublicOplogEntry::End(end)
                if end.start_index == rejection.oplog_index))
            .count(),
        1
    );
    Ok(())
}

#[test]
#[timeout("2m")]
async fn raw_sync_rpc_local_denial_recovers_from_committed_start(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    rpc_local_denial_prefix_case(last_unique_id, deps, fixture, "try_ephemeral_call", false).await
}

#[test]
#[timeout("2m")]
async fn raw_async_rpc_local_denial_recovers_from_committed_start(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    rpc_local_denial_prefix_case(
        last_unique_id,
        deps,
        fixture,
        "try_ephemeral_call_async",
        true,
    )
    .await
}

async fn rpc_local_denial_prefix_case(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    fixture: &PrecompiledComponent,
    method: &'static str,
    has_span: bool,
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
    let caller_id = agent_id!("RpcAuthTester", "sync-denied-start-caller");
    let caller = executor
        .start_agent(&component.id, caller_id.clone())
        .await?;
    let key = IdempotencyKey::fresh();
    let mut gate = executor
        .gate_next_rpc_commit(&caller, RpcCheckpoint::Start)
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
    assert_eq!(span_id.is_some(), has_span);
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
async fn raw_sync_rpc_recovers_from_committed_crash_prefixes(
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
        let caller_id = agent_id!("CancelTester", "sync-prefix-caller");
        let caller = executor
            .start_agent(&component.id, caller_id.clone())
            .await?;
        let key = IdempotencyKey::fresh();
        let mut gate = executor.gate_next_rpc_commit(&caller, checkpoint).await;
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
            .expect("sync RPC Start must embed its invocation span");
        assert_eq!(
            prefix
                .iter()
                .filter(
                    |e| matches!(&e.entry, PublicOplogEntry::End(end) if end.start_index == start)
                )
                .count(),
            usize::from(checkpoint == RpcCheckpoint::End)
        );
        let resolutions_before = rpc_resolutions(&prefix);
        assert!(
            !resolutions_before.is_empty(),
            "the crash prefix holds a completed resolution"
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
                &agent_id!("RpcCounter", "sync-prefix-target"),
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
        assert_no_reflection_lookup(&recovered);
        assert_eq!(
            rpc_resolutions(&recovered),
            resolutions_before,
            "a completed resolution replays without a new lookup at {checkpoint:?}"
        );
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
    asynchronous: bool,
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
    let target_id = agent_id!("RpcBlockingCounter", target_name);
    let target = executor
        .start_agent(&component.id, target_id.clone())
        .await?;
    let promise = executor
        .invoke_and_await_agent(&component, &target_id, "create_promise", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    if !suspend {
        executor.complete_promise(&promise, vec![]).await?;
    }

    let caller_id = agent_id!("CancelTester", "raw-rpc-caller");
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
                    data_value!(target_name, promise, asynchronous),
                )
                .await
        })
    };

    if suspend {
        if asynchronous {
            executor
                .wait_for_status(&caller, AgentStatus::Suspended, Duration::from_secs(30))
                .await?;
        } else {
            executor
                .wait_for_status(&target, AgentStatus::Suspended, Duration::from_secs(30))
                .await?;
            tokio::time::sleep(Duration::from_secs(4)).await;
            assert!(!invocation.is_finished());
            assert_eq!(
                executor.get_worker_metadata(&caller).await?.status,
                AgentStatus::Running
            );
        }
        let prefix = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
        eprintln!("Pending caller (async={asynchronous}):");
        print_rpc_memory_oplog(&prefix);
        let starts: Vec<_> = prefix
            .iter()
            .filter_map(|entry| {
                matches!(&entry.entry, PublicOplogEntry::Start(start)
                if start.function_name == "golem::rpc::wasm-rpc::invoke_and_await")
                .then_some(entry.oplog_index)
            })
            .collect();
        if asynchronous {
            assert_eq!(starts.len(), 1);
            assert!(!prefix.iter().any(|entry| {
                matches!(&entry.entry, PublicOplogEntry::End(end) if end.start_index == starts[0])
            }));
        } else {
            // The resident caller need not have flushed its buffered RPC Start yet.
            assert_eq!(attempts.lock().unwrap().len(), 1);
        }
        executor.complete_promise(&promise, vec![]).await?;
    }

    let result = tokio::time::timeout(Duration::from_secs(45), &mut invocation).await;
    let caller_oplog = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    let target_oplog = executor.get_oplog(&target, OplogIndex::INITIAL).await?;
    eprintln!("Caller after wait (async={asynchronous}, suspend={suspend}):");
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
        .map_err(|_| {
            anyhow::anyhow!("caller did not return (async={asynchronous}, suspend={suspend})")
        })???
        .into_typed::<u64>()?;
    assert_eq!(value, 7);
    assert_eq!(
        caller_oplog
            .iter()
            .any(|entry| matches!(&entry.entry, PublicOplogEntry::Suspend(_))),
        suspend && asynchronous,
    );
    if asynchronous {
        assert_converted_rpc_span_lifecycle(&caller_oplog, 1);
    }

    if restart {
        let recorded_span_ids = asynchronous.then(|| converted_rpc_span_ids(&caller_oplog));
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
                data_value!(target_name, promise, asynchronous),
            ),
        )
        .await;
        let oplog = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
        eprintln!("Caller after fresh invocation on restarted executor:");
        print_rpc_memory_oplog(&oplog);
        eprintln!("RPC attempts after restart: {:?}", attempts.lock().unwrap());
        let value = result
            .map_err(|_| {
                anyhow::anyhow!("completed caller history did not replay (async={asynchronous})")
            })??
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
        if let Some(recorded_span_ids) = recorded_span_ids {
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
                    "golem::rpc::wasm-rpc::new"
                        | "golem::rpc::wasm-rpc::invoke_and_await"
                        | "golem::rpc::wasm-rpc::invoke"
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
        assert_eq!(finishes, 1, "span {span_id} must close exactly once");
    }

    for entry in oplog {
        let PublicOplogEntry::Start(start) = &entry.entry else {
            continue;
        };
        if start.function_name == "golem::rpc::wasm-rpc::new" {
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
    let caller = agent_id!("CancelTester", "memory-growth");
    let worker = executor.start_agent(&component.id, caller.clone()).await?;
    if inject_oom {
        executor.fail_memory_growth_after_rpc_creation(&worker);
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
    let triggered = executor.rpc_memory_failure_triggered(&worker);
    let oplog = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let boundary_matches = oplog.windows(3).any(|entries| {
        matches!(&entries[0].entry, PublicOplogEntry::Start(start)
            if start.function_name == "golem::rpc::wasm-rpc::new")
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
            &agent_id!("RpcCounter", "memory-growth-target"),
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
    let caller = agent_id!("CancelTester", method);
    let target_name = format!("{method}-target");
    let worker = executor.start_agent(&component.id, caller.clone()).await?;
    if inject_oom {
        match boundary {
            RpcMemoryTestBoundary::Completion => {
                executor.fail_memory_growth_after_rpc_completion(&worker)
            }
            RpcMemoryTestBoundary::Delivery => {
                executor.fail_memory_growth_after_rpc_delivery(&worker)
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
    let triggered = executor.rpc_memory_failure_triggered(&worker);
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
            &agent_id!("RpcCounter", target_name),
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
        "fire-and-forget-rpc",
        "async-rpc",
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
    let caller = agent_id!("CancelTester", format!("tail-{operation}"));
    let target_name = format!("tail-{operation}-target");
    let worker = executor.start_agent(&component.id, caller.clone()).await?;
    executor.fail_memory_growth_after_rpc_delivery(&worker);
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
        executor.rpc_memory_failure_triggered(&worker),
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
            &agent_id!("RpcCounter", target_name.clone()),
            "get_value",
            data_value!(),
        )
        .await?
        .into_typed::<u64>()?;
    let expected = if matches!(operation, "fire-and-forget-rpc" | "async-rpc") {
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
            ("fire-and-forget-rpc" | "async-rpc", PublicOplogEntry::Start(start)) => {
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

struct DenyDirectInvocationAuth;

#[async_trait]
impl DirectInvocationAuthService for DenyDirectInvocationAuth {
    async fn check(
        &self,
        _caller_account_id: AccountId,
        _owned_agent_id: &OwnedAgentId,
        _verb: AgentVerb,
        _resource: AgentResourcePattern,
        _auth_ctx: &AuthCtx,
    ) -> Result<EnvironmentOwnerAccountId, RpcError> {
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
                agent_id: Some(golem_api_grpc::proto::golem::worker::AgentId {
                    component_id: None,
                    name: "agent".to_string(),
                }),
                method_name: Some("run".to_string()),
                input: Some(golem_schema::proto::golem::schema::SchemaValue {
                    value: Some(
                        golem_schema::proto::golem::schema::schema_value::Value::U8Value(1),
                    ),
                }),
                idempotency_key: Some(IdempotencyKey::fresh().into()),
                auth_ctx: None,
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
    let agent_id = agent_id!("StreamingRpcTarget", "cancel-sibling-output");
    let worker_agent_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let metadata = executor.get_worker_metadata(&worker_agent_id).await?;
    let (_, input) = data_value!().into_parts();
    let key = Some(IdempotencyKey::fresh().into());
    let start = InvocationRequest {
        request: Some(invocation_request::Request::Start(InvocationStart {
            agent_id: Some(worker_agent_id.into()),
            method_name: Some("produce_siblings".to_string()),
            input: Some(input.try_into().map_err(anyhow::Error::msg)?),
            idempotency_key: key,
            auth_ctx: Some(executor.auth_ctx().into()),
            environment_id: Some(component.environment_id.into()),
            component_owner_account_id: Some(component.account_id.into()),
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
            freshness_disposition:
                golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
                    as i32,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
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
                    request: Some(invocation_request::Request::StreamCancel(StreamCancel {
                        transport_stream_id: stream_id,
                        producer_sequence: 0,
                        role: StreamCancelRole::OutputConsumer as i32,
                        reason: StreamCancelReason::Cancelled as i32,
                        details: Some("consumer stopped reading".to_string()),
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
                if let Some(invocation_session_completion::Outcome::Failure(failure)) =
                    finished.outcome
                {
                    assert_ne!(
                        failure.kind,
                        InvocationFailureKind::Protocol as i32,
                        "a validator-approved output-consumer cancellation is not a protocol error: {}",
                        failure.message
                    );
                }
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
    let parsed_id = agent_id!("StreamingRpcTarget", "post-result-timer");
    let agent_id = executor
        .start_agent(&component.id, parsed_id.clone())
        .await?;
    let metadata = executor.get_worker_metadata(&agent_id).await?;
    let loads = executor.instance_load_count(&agent_id);
    let (_, input) = data_value!().into_parts();
    let start = InvocationRequest {
        request: Some(invocation_request::Request::Start(InvocationStart {
            agent_id: Some(agent_id.clone().into()),
            method_name: Some("produce_after_timer".to_string()),
            input: Some(input.try_into().map_err(anyhow::Error::msg)?),
            idempotency_key: Some(IdempotencyKey::fresh().into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            environment_id: Some(component.environment_id.into()),
            component_owner_account_id: Some(component.account_id.into()),
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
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
                Some(invocation_response::Response::Accepted(_)) => {}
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
                &agent_id
            ))
            .await
    );
    tokio::select! {
        response = responses.message() => anyhow::bail!("output advanced before observed unload: {response:?}"),
        unloaded = tokio::time::timeout(Duration::from_secs(10), async {
            executor.wait_for_status(&agent_id, AgentStatus::Suspended, Duration::from_secs(8)).await?;
            while executor.worker_is_loaded(&OwnedAgentId::new(context.default_environment_id, &agent_id)).await {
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
                Some(invocation_response::Response::OutputEnd(end)) => {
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
    assert!(executor.instance_load_count(&agent_id) > loads);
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
            PublicOplogEntry::StreamEnd(params) => {
                recorded_ends += 1;
                let record = golem_common::model::durable_stream::StreamEndRecord::from_value(
                    params.record.value(),
                )
                .map_err(anyhow::Error::msg)?;
                assert_eq!(record.sequence, 3);
                assert!(recorded_offsets.insert(record.offset.as_bytes().to_vec()));
            }
            PublicOplogEntry::Error(_) | PublicOplogEntry::StreamCancel(_) => {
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
        StreamEndResult, StreamId, StreamItemsPayload, StreamRecordReference,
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
    let parsed_id = agent_id!("StreamingRpcTarget", "prefix-timer");
    let agent_id = executor
        .start_agent(&component.id, parsed_id.clone())
        .await?;
    let metadata = executor.get_worker_metadata(&agent_id).await?;
    let loads = executor.instance_load_count(&agent_id);
    let (_, input) = data_value!().into_parts();
    let start = InvocationRequest {
        request: Some(invocation_request::Request::Start(InvocationStart {
            agent_id: Some(agent_id.clone().into()),
            method_name: Some(
                if nested {
                    "produce_nested_after_prefix_timer"
                } else {
                    "produce_bytes_after_prefix_timer"
                }
                .to_string(),
            ),
            input: Some(input.try_into().map_err(anyhow::Error::msg)?),
            idempotency_key: Some(IdempotencyKey::fresh().into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            environment_id: Some(component.environment_id.into()),
            component_owner_account_id: Some(component.account_id.into()),
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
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
                Some(invocation_response::Response::Accepted(_)) => {}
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
                Some(invocation_response::Response::OutputEnd(end)) => {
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
                            &agent_id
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
                            &agent_id,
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
                                &agent_id,
                                metadata.fingerprint,
                                record.stream_id.0,
                            )?;
                            prefix.entry(id.0).or_insert_with(Vec::new).push(record);
                        }
                        PublicOplogEntry::StreamEnd(_)
                        | PublicOplogEntry::StreamCancel(_)
                        | PublicOplogEntry::Error(_) => {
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
                                &agent_id,
                                metadata.fingerprint,
                                local.0,
                            )?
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
    assert!(executor.instance_load_count(&agent_id) > loads);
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
                    &agent_id,
                    metadata.fingerprint,
                    record.stream_id.0,
                )?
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
                                    &agent_id,
                                    metadata.fingerprint,
                                    local.0,
                                )?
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
            PublicOplogEntry::StreamEnd(params) => {
                let record = golem_common::model::durable_stream::StreamEndRecord::from_value(
                    params.record.value(),
                )
                .map_err(anyhow::Error::msg)?;
                let id = StreamId::derive(
                    context.default_environment_id,
                    &agent_id,
                    metadata.fingerprint,
                    record.stream_id.0,
                )?
                .0;
                assert_eq!(record.result, StreamEndResult::Ok);
                assert!(
                    journal_ends
                        .insert((id, record.sequence), record.offset.as_bytes().to_vec())
                        .is_none()
                );
                assert!(recorded_offsets.insert(record.offset.as_bytes().to_vec()));
                recorded_ends += 1;
            }
            PublicOplogEntry::Error(_) | PublicOplogEntry::StreamCancel(_) => {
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
        agent_id!("EphemeralStreamingRpcTarget", "interrupt-output")
            .with_ephemeral_invocation_phantom(&key)
            .map_err(anyhow::Error::msg)?
    } else {
        agent_id!("StreamingRpcTarget", "interrupt-output")
    };
    let agent_id = executor.start_agent(&component.id, agent_id).await?;
    let metadata = executor.get_worker_metadata(&agent_id).await?;
    let start = InvocationRequest {
        request: Some(invocation_request::Request::Start(InvocationStart {
            agent_id: Some(agent_id.clone().into()),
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
            idempotency_key: Some(key.clone().into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            environment_id: Some(component.environment_id.into()),
            component_owner_account_id: Some(component.account_id.into()),
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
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
                Some(invocation_response::Response::Accepted(value)) => {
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
                                    idempotency_key: Some(key.clone().into()),
                                    agent_id: Some(agent_id.clone().into()),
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
                                    principal: None,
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
    let agent_id = agent_id!("StreamingRpcTarget", "stream-local-sibling-error");
    let worker_agent_id = executor.start_agent(&component.id, agent_id).await?;
    let metadata = executor.get_worker_metadata(&worker_agent_id).await?;
    let (_, input) = data_value!().into_parts();
    let start = InvocationRequest {
        request: Some(invocation_request::Request::Start(InvocationStart {
            agent_id: Some(worker_agent_id.into()),
            method_name: Some("produce_sibling_error".to_string()),
            input: Some(input.try_into().map_err(anyhow::Error::msg)?),
            idempotency_key: Some(IdempotencyKey::fresh().into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            environment_id: Some(component.environment_id.into()),
            component_owner_account_id: Some(component.account_id.into()),
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
            freshness_disposition:
                golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
                    as i32,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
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
            Some(invocation_response::Response::Accepted(_)) => {}
            Some(invocation_response::Response::Result(result)) => {
                mapped_outputs = result.new_stream_mappings.len();
            }
            Some(invocation_response::Response::OutputItem(_)) => output_items += 1,
            Some(invocation_response::Response::OutputError(_)) => output_errors += 1,
            Some(invocation_response::Response::OutputEnd(_)) => output_ends += 1,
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
    let caller = agent_id!("StreamingRpcCaller", "stream-context-lifetime");
    let target = agent_id!("StreamingRpcTarget", "stream-context-lifetime");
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
            executor.complete_promise(&gate, Vec::new()).await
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
    let caller = agent_id!("StreamingRpcCaller", "embedded-span-terminal");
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
        let target_id = agent_id!("StreamingRpcTarget", name.clone());
        executor
            .start_agent(&component.id, target_id.clone())
            .await?;
        let source_gate = executor
            .invoke_and_await_agent(&component, &target_id, "create_output_gate", data_value!())
            .await?
            .into_typed::<PromiseId>()?;
        let caller_id = agent_id!("StreamingRpcCaller", name);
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
                            .complete_promise(pending_gate.as_ref().unwrap(), vec![])
                            .await?;
                    }
                    if log.message.ends_with(": native reads cancelled") {
                        break;
                    }
                }
            }
            if after_delivery {
                executor.complete_promise(&source_gate, vec![]).await?;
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
        let loads = executor.instance_load_count(&worker);
        if crash {
            executor.simulated_crash(&worker).await?;
        }
        executor.complete_promise(&resume_gate, vec![]).await?;
        if !after_delivery {
            executor.complete_promise(&source_gate, vec![]).await?;
        }
        let values = tokio::time::timeout(Duration::from_secs(30), invocation.as_mut())
            .await??
            .into_typed::<Vec<u32>>()?;
        assert_eq!(values, [17, 20, 23, 26, 29, 32, 35]);
        if crash {
            assert!(executor.instance_load_count(&worker) > loads);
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
        let target_id = agent_id!("StreamingRpcTarget", name.clone());
        executor
            .start_agent(&component.id, target_id.clone())
            .await?;
        let source_gate = executor
            .invoke_and_await_agent(&component, &target_id, "create_output_gate", data_value!())
            .await?
            .into_typed::<PromiseId>()?;
        let caller_id = agent_id!("StreamingRpcCaller", name);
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
        let loads = executor.instance_load_count(&worker);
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
                    executor.complete_promise(&source_gate, vec![]).await?;
                } else if phase == 1 {
                    if before_cancel {
                        executor.commit_oplog(&worker).await?;
                        executor.simulated_crash(&worker).await?;
                    }
                    executor.complete_promise(&cancel_gate, vec![]).await?;
                }
            }
            executor.commit_oplog(&worker).await?;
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
        executor.complete_promise(&resume_gate, vec![]).await?;
        let values = tokio::time::timeout(Duration::from_secs(30), invocation.as_mut())
            .await??
            .into_typed::<Vec<u32>>()?;
        assert_eq!(values, [17, 20, 23, 26, 29, 32, 35]);
        if crash {
            assert!(executor.instance_load_count(&worker) > loads);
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
        configure: Some(Arc::new(|config| {
            config.invocation_results.recent_capacity = 0;
            config.invocation_results.bloom_bits = 1;
            config.invocation_results.bloom_hashes = 1;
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
        let agent_id = agent_id!("StreamingRpcTarget", "output-restart");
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
        let final_agent_id = agent_id!("EphemeralStreamingRpcTarget", "resident-output-resume")
            .with_ephemeral_invocation_phantom(&idempotency_key)
            .map_err(anyhow::Error::msg)?;
        (
            executor.start_agent(&component.id, final_agent_id).await?,
            "produce_gated_siblings",
            data_value!(),
            None,
        )
    };
    let metadata = executor.get_worker_metadata(&worker_agent_id).await?;
    let (_, input) = input.into_parts();
    let start_request = InvocationRequest {
        request: Some(invocation_request::Request::Start(InvocationStart {
            agent_id: Some(worker_agent_id.clone().into()),
            method_name: Some(method_name.to_string()),
            input: Some(input.try_into().map_err(anyhow::Error::msg)?),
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
            assert_eq!(promise.agent_id, worker_agent_id);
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
                    &worker_agent_id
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
            idempotency_key: start.idempotency_key.clone(),
            agent_id: if restart_executor {
                start.agent_id.clone()
            } else {
                accepted.agent_id.clone()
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
            principal: start.principal.clone(),
        })),
    };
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
                executor.complete_promise(&gate, Vec::new()).await?;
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
            Some(invocation_response::Response::OutputEnd(_)) => output_ends += 1,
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
        return Ok(());
    }
    let final_agent_id: AgentId = accepted
        .agent_id
        .ok_or_else(|| anyhow::anyhow!("ephemeral acceptance omitted final agent ID"))?
        .try_into()
        .map_err(anyhow::Error::msg)?;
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
    let caller = agent_id!("StreamingRpcCaller", name.clone());
    let producer = agent_id!("StreamingRpcTarget", name);

    executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "benchmark_producer",
            data_value!(1u32, 4096u32),
        )
        .await?;

    let caller_id = AgentId::from_agent_id(component.id, &caller).map_err(anyhow::Error::msg)?;
    let producer_id =
        AgentId::from_agent_id(component.id, &producer).map_err(anyhow::Error::msg)?;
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
    let caller = agent_id!("StreamingRpcCaller", name.clone());
    let producer = agent_id!("StreamingRpcTarget", name);

    executor
        .invoke_and_await_agent(
            &component,
            &caller,
            "benchmark_producer",
            data_value!(1u32, 4096u32),
        )
        .await?;

    let caller_id = AgentId::from_agent_id(component.id, &caller).map_err(anyhow::Error::msg)?;
    let producer_id =
        AgentId::from_agent_id(component.id, &producer).map_err(anyhow::Error::msg)?;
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
    let logical_agent_id = agent_id!("EphemeralStreamingRpcTarget", "interrupt-spin");
    let idempotency_key = IdempotencyKey::fresh();
    let final_agent_id = AgentId::from_agent_id(
        component.id,
        &logical_agent_id
            .with_ephemeral_invocation_phantom(&idempotency_key)
            .map_err(anyhow::Error::msg)?,
    )
    .map_err(anyhow::Error::msg)?;
    executor
        .start_agent(
            &component.id,
            logical_agent_id
                .with_ephemeral_invocation_phantom(&idempotency_key)
                .map_err(anyhow::Error::msg)?,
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
    let target_logical = agent_id!("EphemeralStreamingRpcTarget", "pending-cancel-target");
    let target_parsed = target_logical
        .with_ephemeral_invocation_phantom(&target_key)
        .map_err(anyhow::Error::msg)?;
    let target_final =
        AgentId::from_agent_id(component.id, &target_parsed).map_err(anyhow::Error::msg)?;

    // An interrupt before the target exists is intentionally a no-op. It must not
    // pre-arm a stop that consumes the later accepted invocation.
    executor.interrupt(&target_final).await?;
    let mut initialization_success = executor.gate_next_agent_invocation_success(&target_final);
    let (mut state, _frames, mut inbound) = open_invocation_session_with_key(
        &executor,
        &component,
        &target_parsed,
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
        .active_agent(&OwnedAgentId::new(component.environment_id, &target_final))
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
    let final_agent_id = agent_id!("EphemeralStreamingRpcTarget", "interrupt-held-input")
        .with_ephemeral_invocation_phantom(&idempotency_key)
        .map_err(anyhow::Error::msg)?;
    let worker_agent_id = executor.start_agent(&component.id, final_agent_id).await?;
    let metadata = executor.get_worker_metadata(&worker_agent_id).await?;
    let start_request = InvocationRequest {
        request: Some(invocation_request::Request::Start(InvocationStart {
            agent_id: Some(worker_agent_id.clone().into()),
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
    assert!(matches!(
        accepted.response,
        Some(invocation_response::Response::Accepted(_))
    ));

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

    assert!(
        tokio::time::timeout(Duration::from_millis(100), responses.message())
            .await
            .is_err(),
        "host-wait invocation terminated before interruption"
    );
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
            Some(invocation_response::Response::Accepted(accepted)) => {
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
            Some(invocation_response::Response::OutputEnd(_)) => terminal_count += 1,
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
    let agent_id = agent_id!("StreamingRpcTarget", "nested-sibling-output-restart");
    let worker_agent_id = executor.start_agent(&component.id, agent_id).await?;
    let metadata = executor.get_worker_metadata(&worker_agent_id).await?;
    let (_, input) = data_value!().into_parts();
    let start_request = InvocationRequest {
        request: Some(invocation_request::Request::Start(InvocationStart {
            agent_id: Some(worker_agent_id.into()),
            method_name: Some("produce_nested_siblings".to_string()),
            input: Some(input.try_into().map_err(anyhow::Error::msg)?),
            idempotency_key: Some(IdempotencyKey::fresh().into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            environment_id: Some(component.environment_id.into()),
            component_owner_account_id: Some(component.account_id.into()),
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
            freshness_disposition:
                golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
                    as i32,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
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
            idempotency_key: start.idempotency_key.clone(),
            agent_id: start.agent_id.clone(),
            environment_id: start.environment_id,
            attachment_id: accepted.attachment_id,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: start.expected_callee_fingerprint,
            expected_epoch: accepted.epoch,
            operation: ResumeOperation::Resume as i32,
            cursors: Vec::new(),
            auth_ctx: start.auth_ctx.clone(),
            principal: start.principal.clone(),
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
    let agent_id = agent_id!("StreamingRpcTarget", "malformed-after-result");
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
    let start = InvocationRequest {
        request: Some(invocation_request::Request::Start(InvocationStart {
            agent_id: Some(worker_agent_id.clone().into()),
            method_name: Some("transform".to_string()),
            input: Some(input),
            idempotency_key: Some(IdempotencyKey::fresh().into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            environment_id: Some(component.environment_id.into()),
            component_owner_account_id: Some(component.account_id.into()),
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
            freshness_disposition:
                golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
                    as i32,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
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
    let mut expected_stream_ids = Vec::new();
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
            Some(invocation_response::Response::Result(result)) => {
                assert!(accepted, "streaming result preceded volatile acceptance");
                result_received = true;
                let value = match result.result {
                    Some(invocation_session_result::Result::MethodResult(value)) => value,
                    other => anyhow::bail!("expected a method result, got {other:?}"),
                };
                expected_stream_ids = match value.value {
                    Some(schema_value::Value::StreamReference(reference)) => {
                        vec![reference.stream_id]
                    }
                    other => anyhow::bail!("expected transform stream, got {other:?}"),
                };
                requests.send(start.clone()).await?;
            }
            Some(invocation_response::Response::OutputEnd(end)) => {
                terminal_stream_ids.push(end.transport_stream_id);
            }
            Some(invocation_response::Response::OutputError(error)) => {
                terminal_stream_ids.push(error.transport_stream_id);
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

fn origin_observer_start(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    target: &AgentId,
    caller: &AgentId,
    fingerprint: uuid::Uuid,
    key: &IdempotencyKey,
    method: &str,
) -> InvocationStart {
    InvocationStart {
        agent_id: Some(target.clone().into()),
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
        idempotency_key: Some(key.clone().into()),
        context: Some(golem_api_grpc::proto::golem::worker::InvocationContext {
            parent: Some(caller.clone().into()),
            ..Default::default()
        }),
        auth_ctx: Some(executor.auth_ctx().into()),
        principal: Some(
            Principal::Agent(AgentPrincipal {
                agent_id: caller.clone(),
            })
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
            callee: Some(caller.clone().into()),
            callee_fingerprint: Some(uuid::Uuid::new_v4().into()),
            idempotency_key: Some(IdempotencyKey::fresh().into()),
        }),
        ..Default::default()
    }
}

async fn open_raw_session(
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
    Ok((requests, responses, accepted))
}

#[test]
#[timeout("2 minutes")]
async fn joined_origin_observer_receives_result_before_original_protocol_failure(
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
    let target = AgentId::from_agent_id(
        component.id,
        &agent_id!("StreamingRpcTarget", "observer-result-failure"),
    )
    .map_err(anyhow::Error::msg)?;
    let caller = AgentId::from_agent_id(
        component.id,
        &agent_id!("StreamingRpcCaller", "observer-result-failure"),
    )
    .map_err(anyhow::Error::msg)?;
    executor
        .start_agent(
            &component.id,
            agent_id!("StreamingRpcTarget", "observer-result-failure"),
        )
        .await?;
    let fingerprint = executor.get_worker_metadata(&target).await?.fingerprint.0;
    let start = origin_observer_start(
        &executor,
        &component,
        &target,
        &caller,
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
    let parsed = agent_id!("StreamingRpcTarget", "observer-failure-first");
    let target = executor.start_agent(&component.id, parsed).await?;
    let caller = AgentId::from_agent_id(
        component.id,
        &agent_id!("StreamingRpcCaller", "observer-failure-first"),
    )
    .map_err(anyhow::Error::msg)?;
    let fingerprint = executor.get_worker_metadata(&target).await?.fingerprint.0;
    let start = origin_observer_start(
        &executor,
        &component,
        &target,
        &caller,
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
            .start_agent(&component.id, agent_id!("StreamingRpcTarget", name.clone()))
            .await?;
        let caller = AgentId::from_agent_id(component.id, &agent_id!("StreamingRpcCaller", name))
            .map_err(anyhow::Error::msg)?;
        let fingerprint = executor.get_worker_metadata(&target).await?.fingerprint.0;
        let start = origin_observer_start(
            &executor,
            &component,
            &target,
            &caller,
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
                    request: Some(invocation_request::Request::InputEnd(InputStreamEnd {
                        transport_stream_id: 1,
                        sequence: 0,
                        durable_stream_id: Some(stream_id),
                        epoch: accepted.epoch,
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
                request: Some(invocation_request::Request::InputEnd(InputStreamEnd {
                    transport_stream_id: 1,
                    sequence: 1,
                    durable_stream_id: Some(stream_id),
                    epoch: accepted.epoch,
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
    let final_agent_id = agent_id!("EphemeralStreamingRpcTarget", "resident-input-resume")
        .with_ephemeral_invocation_phantom(&idempotency_key)
        .map_err(anyhow::Error::msg)?;
    let worker_agent_id = executor.start_agent(&component.id, final_agent_id).await?;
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
            agent_id: Some(worker_agent_id.clone().into()),
            method_name: Some("transform".to_string()),
            input: Some(input),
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
                                        &worker_agent_id,
                                        producer_fingerprint,
                                        record.stream_id.0,
                                    ).map(|id| id.0).ok() == Some(durable_stream_uuid)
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
            idempotency_key: start.idempotency_key.clone(),
            agent_id: accepted.agent_id.clone(),
            environment_id: start.environment_id,
            attachment_id: accepted.attachment_id,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: start.expected_callee_fingerprint,
            expected_epoch: accepted.epoch,
            operation: ResumeOperation::Resume as i32,
            cursors: Vec::new(),
            auth_ctx: start.auth_ctx.clone(),
            principal: start.principal.clone(),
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
        request: Some(invocation_request::Request::InputEnd(InputStreamEnd {
            transport_stream_id: 1,
            sequence: 3,
            durable_stream_id: Some(durable_stream_id),
            epoch: resumed.epoch,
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
                | invocation_response::Response::Result(_)
                | invocation_response::Response::OutputEnd(_),
            ) => {}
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
    let parsed = agent_id!("StreamingRpcCaller", "input-source-timer");
    let caller = executor.start_agent(&component.id, parsed.clone()).await?;
    let loads = executor.instance_load_count(&caller);
    let metadata = executor.get_worker_metadata(&caller).await?;
    let target_parsed = agent_id!("StreamingRpcTarget", "input-source-timer");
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
            while executor.worker_is_loaded(&OwnedAgentId::new(context.default_environment_id, &caller)).await { tokio::time::sleep(Duration::from_millis(10)).await; }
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
    assert!(executor.instance_load_count(&caller) > loads);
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
        &target,
        executor.get_worker_metadata(&target).await?.fingerprint,
    )?;
    let prefix_observed = input_observations(
        &before,
        context.default_environment_id,
        &target,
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
        use golem_common::model::durable_stream::{
            StreamEndRecord, StreamEndResult, StreamId, StreamItemsPayload,
        };
        match entry.entry {
            PublicOplogEntry::StreamItems(params) => {
                let record = StreamItemsRecord::from_value(params.record.value())
                    .map_err(anyhow::Error::msg)?;
                let stream = StreamId::derive(
                    context.default_environment_id,
                    &caller,
                    metadata.fingerprint,
                    record.stream_id.0,
                )?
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
            PublicOplogEntry::StreamEnd(params) => {
                let record = StreamEndRecord::from_value(params.record.value())
                    .map_err(anyhow::Error::msg)?;
                assert_eq!(record.result, StreamEndResult::Ok);
                let stream = StreamId::derive(
                    context.default_environment_id,
                    &caller,
                    metadata.fingerprint,
                    record.stream_id.0,
                )?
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
                assert!(matches!(
                    record.terminal,
                    golem_common::model::durable_stream::StreamConsumerTerminal::End(_)
                ));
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
        assert!(!oplog.iter().any(|entry| matches!(
            entry.entry,
            PublicOplogEntry::Error(_) | PublicOplogEntry::StreamCancel(_)
        )));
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
    let parsed = agent_id!("StreamingRpcTarget", format!("consumed-{kind}"));
    let id = executor.start_agent(&component.id, parsed.clone()).await?;
    let metadata = executor.get_worker_metadata(&id).await?;
    let loads = executor.instance_load_count(&id);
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
    let start = InvocationRequest {
        request: Some(invocation_request::Request::Start(InvocationStart {
            agent_id: Some(id.clone().into()),
            method_name: Some(method.into()),
            input: Some(golem_schema::proto::golem::schema::SchemaValue {
                value: Some(schema_value::Value::RecordValue(RecordValue {
                    fields: vec![argument],
                })),
            }),
            idempotency_key: Some(IdempotencyKey::fresh().into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            environment_id: Some(component.environment_id.into()),
            component_owner_account_id: Some(component.account_id.into()),
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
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
                // Outstanding external input is Unknown and must remain resident.
                tokio::time::sleep(Duration::from_secs(3)).await;
                assert!(
                    executor
                        .worker_is_loaded(&OwnedAgentId::new(context.default_environment_id, &id))
                        .await
                );
                assert_eq!(executor.instance_load_count(&id), loads);
                assert_eq!(
                    executor.get_worker_metadata(&id).await?.status,
                    AgentStatus::Running
                );
                assert!(
                    !executor
                        .get_oplog(&id, OplogIndex::INITIAL)
                        .await?
                        .iter()
                        .any(|entry| matches!(entry.entry, PublicOplogEntry::Suspend(_)))
                );
            }
        }
        let end = InvocationRequest {
            request: Some(invocation_request::Request::InputEnd(InputStreamEnd {
                transport_stream_id,
                sequence: values.len() as u64,
                durable_stream_id,
                epoch: accepted.epoch,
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
            while executor.worker_is_loaded(&OwnedAgentId::new(context.default_environment_id, &id)).await { tokio::time::sleep(Duration::from_millis(10)).await; }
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
                assert!(matches!(
                    record.terminal,
                    golem_common::model::durable_stream::StreamConsumerTerminal::End(_)
                ));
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
            &id,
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
    assert!(executor.instance_load_count(&id) > loads);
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
            assert_eq!(
                consumed_count,
                acknowledged.len(),
                "suspended with outstanding external input"
            );
        }
    }
    assert!(!oplog.iter().any(|entry| matches!(
        entry.entry,
        PublicOplogEntry::Error(_) | PublicOplogEntry::StreamCancel(_)
    )));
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
    use golem_common::model::durable_stream::{
        StreamConsumerTerminal, StreamEndResult, StreamId, StreamRecordReference,
    };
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
                assert_eq!(
                    record.terminal,
                    StreamConsumerTerminal::End(StreamEndResult::Ok)
                );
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
            StreamSessionRecord::InvocationResult(record) => record.stream_mappings,
            StreamSessionRecord::ConsumerItemValue(record) => record.recursive_mappings,
            _ => anyhow::bail!("consumer reader entry has no binding table"),
        };
        let binding = bindings
            .get(reader.binding_slot as usize)
            .ok_or_else(|| anyhow::anyhow!("consumer binding slot missing"))?;
        let stream = match &binding.source {
            StreamRecordReference::Local(local) => {
                StreamId::derive(environment, agent, fingerprint, local.0)?.0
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
    let agent_id = agent_id!("StreamingRpcTarget", "disconnect-after-acceptance");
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
    let idempotency_key = Some(IdempotencyKey::fresh().into());
    let attempt_id = Some(uuid::Uuid::new_v4().into());
    let start_request = InvocationRequest {
        request: Some(invocation_request::Request::Start(InvocationStart {
            agent_id: Some(worker_agent_id.clone().into()),
            method_name: Some("consume".to_string()),
            input: Some(input),
            idempotency_key,
            auth_ctx: Some(executor.auth_ctx().into()),
            environment_id: Some(component.environment_id.into()),
            component_owner_account_id: Some(component.account_id.into()),
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
            freshness_disposition:
                golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
                    as i32,
            attempt_id,
            expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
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
        request: Some(invocation_request::Request::InputEnd(InputStreamEnd {
            transport_stream_id: 1,
            sequence: 3,
            durable_stream_id: Some(first_durable_stream_id),
            epoch: first_accepted.epoch,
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
            let terminal_committed = oplog
                .iter()
                .any(|entry| matches!(entry.entry, PublicOplogEntry::StreamEnd(_)));
            let invocation_finished = oplog
                .iter()
                .any(|entry| matches!(entry.entry, PublicOplogEntry::AgentInvocationFinished(_)));
            if terminal_committed && invocation_finished {
                return Ok::<(), anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("invocation did not finish with its terminal ACK unread"))??;
    drop(responses);
    drop(executor);

    let executor = golem_worker_executor_test_utils::start(deps, &context).await?;
    let Some(invocation_request::Request::Start(start)) = start_request.request.as_ref() else {
        anyhow::bail!("durable input restart request is not Start");
    };
    let resume_request = InvocationRequest {
        request: Some(invocation_request::Request::ResumeAttach(ResumeAttach {
            idempotency_key: start.idempotency_key.clone(),
            agent_id: start.agent_id.clone(),
            environment_id: start.environment_id,
            attachment_id: first_accepted.attachment_id,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: start.expected_callee_fingerprint,
            expected_epoch: first_accepted.epoch,
            operation: ResumeOperation::Resume as i32,
            cursors: Vec::new(),
            auth_ctx: start.auth_ctx.clone(),
            principal: start.principal.clone(),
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
                        if method.method_name == "consume"
                )
        )),
        "recovered durable invocation was not journaled"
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
    let agent_id = agent_id!("StreamingRpcTarget", "resume-after-guest-drop");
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
    let start_request = InvocationRequest {
        request: Some(invocation_request::Request::Start(InvocationStart {
            agent_id: Some(worker_agent_id.clone().into()),
            method_name: Some("drop_input".to_string()),
            input: Some(input),
            idempotency_key: Some(IdempotencyKey::fresh().into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            environment_id: Some(component.environment_id.into()),
            component_owner_account_id: Some(component.account_id.into()),
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
            freshness_disposition:
                golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
                    as i32,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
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
            Some(invocation_response::Response::StreamCancel(cancel)) => {
                assert_eq!(cancel.transport_stream_id, 1);
                assert_eq!(cancel.role, StreamCancelRole::InputConsumer as i32);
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
            idempotency_key: start.idempotency_key.clone(),
            agent_id: start.agent_id.clone(),
            environment_id: start.environment_id,
            attachment_id: first_accepted.attachment_id,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: start.expected_callee_fingerprint,
            expected_epoch: first_accepted.epoch,
            operation: ResumeOperation::Resume as i32,
            cursors: Vec::new(),
            auth_ctx: start.auth_ctx.clone(),
            principal: start.principal.clone(),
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

    let victim_agent = agent_id!("LargeDynamicMemoryAgent", "live-queue-reacquire-victim");
    let victim_worker = executor
        .start_agent(&component.id, victim_agent.clone())
        .await?;
    let victim_owned = OwnedAgentId::new(context.default_environment_id, &victim_worker);
    tokio::time::timeout(Duration::from_secs(10), async {
        while executor.worker_eviction_class(&victim_owned).await != Some(EvictionClass::LoadedIdle)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the co-resident worker must become idle and evictable");

    let target_agent = agent_id!("LargeDynamicMemoryAgent", "live-queue-reacquire-target");
    let target_worker = executor
        .start_agent(&component.id, target_agent.clone())
        .await?;
    let target_owned = OwnedAgentId::new(context.default_environment_id, &target_worker);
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
            let caller = agent_id!("StreamingRpcCaller", name.clone());
            let provider = agent_id!("StreamingRpcTarget", name.clone());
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
            let fork =
                golem_common::phantom_agent_id!("StreamingRpcCaller", uuid::Uuid::new_v4(), name);
            executor
                .fork_worker(&caller_id, &fork.to_string(), cut)
                .await?;
            assert_eq!(
                executor
                    .invoke_and_await_agent_with_key(
                        &component,
                        &fork,
                        &key,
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
            for agent in [&caller, &fork] {
                executor
                    .invoke_and_await_agent(&component, agent, "create_input_gate", data_value!())
                    .await?;
                assert_eq!(
                    executor
                        .invoke_and_await_agent_with_key(
                            &component,
                            agent,
                            &key,
                            "streaming_increment",
                            data_value!(synchronous),
                        )
                        .await?
                        .into_typed::<Vec<u64>>()?,
                    vec![1]
                );
            }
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
                                Some(method.idempotency_key.clone())
                            }
                            _ => None,
                        }
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(executions, vec![request.idempotency_key]);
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
            let fork_id =
                AgentId::from_agent_id(component.id, &fork).map_err(anyhow::Error::msg)?;
            for agent in [&caller_id, &fork_id, &provider_id] {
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
    let caller = agent_id!("StreamingRpcCaller", name);
    let source = agent_id!("StreamingRpcTarget", name);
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
        let target =
            golem_common::phantom_agent_id!("StreamingRpcTarget", uuid::Uuid::new_v4(), name);
        let target_id =
            AgentId::from_agent_id(component.id, &target).map_err(anyhow::Error::msg)?;
        let invocation_key = if exported {
            let response = executor
                .client
                .clone()
                .fork_stream_slot(ForkStreamSlotRequest {
                    source_agent_id: Some(source_id.clone().into()),
                    target_agent_id: Some(target_id.clone().into()),
                    environment_id: Some(component.environment_id.into()),
                    auth_ctx: Some(AuthCtx::System.into()),
                    session: session.clone(),
                    slot: "$result".into(),
                    expected_method: "increment_stream_input".into(),
                    source_path: "/source/output".into(),
                    max_forks_per_session: 10,
                    max_forks_per_second: 100,
                    max_copied_bytes: 64 * 1024 * 1024,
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
            executor
                .fork_worker(&source_id, &target.to_string(), cut)
                .await?;
            source_invocation_key.clone().into()
        };
        // This queued invocation can finish only after the fork's open output has drained.
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(20),
                executor.invoke_and_await_agent(
                    &component,
                    &target,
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
                agent_id: Some(target_id.clone().into()),
                environment_id: Some(component.environment_id.into()),
                auth_ctx: Some(AuthCtx::System.into()),
                session: session.clone(),
                slot: "$result".into(),
                expected_method: "increment_stream_input".into(),
                max_items: 100,
                max_bytes: 1_000_000,
                admission: StreamSlotReadAdmission::Continuation as i32,
                invocation_key: Some(invocation_key),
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
                    && matches!(entry.entry, PublicOplogEntry::StreamEnd(_)))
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
        let original = agent_id!("StreamingRpcCaller", name);
        let provider = agent_id!("StreamingRpcTarget", name);
        let downstream = agent_id!("StreamingRpcTarget", format!("{name}-forwarded-drop"));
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
            let gate = gate.clone();
            let invocation_key = invocation_key.clone();
            async move {
                executor
                    .invoke_and_await_agent_with_key(
                        &component,
                        &original_for_invocation,
                        &invocation_key,
                        "fork_drop_inherited_output",
                        data_value!(gate, original_for_invocation.to_string(), forwarded_drop),
                    )
                    .await
            }
        });

        let (cut, rpc_key) = tokio::time::timeout(Duration::from_secs(30), async {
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
                            .unwrap()
                            .idempotency_key,
                        ))
                    }
                    _ => None,
                });
                if let Some((start, rpc_key)) = rpc {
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
                            rpc_key,
                        ));
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("RPC did not reach End with an open output"))??;

        let fork =
            golem_common::phantom_agent_id!("StreamingRpcCaller", uuid::Uuid::new_v4(), name);
        let fork_id = AgentId::from_agent_id(component.id, &fork).map_err(anyhow::Error::msg)?;
        executor
            .fork_worker(&original_id, &fork.to_string(), cut)
            .await?;
        assert_eq!(
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &fork,
                    &invocation_key,
                    "fork_drop_inherited_output",
                    data_value!(gate.clone(), original.to_string(), forwarded_drop),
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
                    &downstream_id
                } else {
                    &fork_id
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
                                    if record.role == DurableStreamCancelRole::InputConsumer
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
                .any(|entry| matches!(entry.entry, PublicOplogEntry::StreamCancel(_))),
            "dropping an inherited output must not cancel the shared source"
        );

        invocation.abort();
        let _ = invocation.await;
        drop(executor);
        let (executor, _) = crate::fork::start_with_remote_streaming_rpc(deps, &context).await?;
        executor.complete_promise(&gate, Vec::new()).await?;
        assert_eq!(
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &original,
                    &invocation_key,
                    "fork_drop_inherited_output",
                    data_value!(gate.clone(), original.to_string(), forwarded_drop),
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
            .filter(|entry| matches!(entry.entry, PublicOplogEntry::StreamCancel(_)))
            .count();
        executor
            .invoke_and_await_agent(
                &component,
                &fork,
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
                .filter(|entry| matches!(entry.entry, PublicOplogEntry::StreamCancel(_)))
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
                        Some(method.idempotency_key.clone())
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(executions.len(), 2);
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
    let source = agent_id!("StreamingRpcTarget", "fork-completed-stream");
    let source_id = executor.start_agent(&component.id, source.clone()).await?;
    let metadata = executor.get_worker_metadata(&source_id).await?;
    let (_, input) = data_value!().into_parts();
    let start = InvocationRequest {
        request: Some(invocation_request::Request::Start(InvocationStart {
            agent_id: Some(source_id.clone().into()),
            method_name: Some("increment_stream".into()),
            input: Some(input.try_into().map_err(anyhow::Error::msg)?),
            idempotency_key: Some(IdempotencyKey::fresh().into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            environment_id: Some(component.environment_id.into()),
            component_owner_account_id: Some(component.account_id.into()),
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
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
            Some(invocation_response::Response::OutputEnd(_)) => ends += 1,
            Some(invocation_response::Response::Finished(completion)) => {
                assert!(matches!(
                    completion.outcome,
                    Some(invocation_session_completion::Outcome::Success(_))
                ));
                finished = true;
            }
            Some(invocation_response::Response::Accepted(_))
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
    let target = golem_common::phantom_agent_id!(
        "StreamingRpcTarget",
        uuid::Uuid::new_v4(),
        "fork-completed-stream"
    );
    let target_id = AgentId::from_agent_id(component.id, &target).map_err(anyhow::Error::msg)?;
    executor
        .fork_worker(&source_id, &target.to_string(), cut)
        .await?;
    let scalar = executor
        .invoke_and_await_agent(&component, &target, "increment_scalar", data_value!())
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
    let scalar_after_revert = executor
        .invoke_and_await_agent(&component, &target, "increment_scalar", data_value!())
        .await?
        .into_typed::<u64>()?;
    assert_eq!(scalar_after_revert, 2);
    // The fork's copied output and guest state must no longer depend on the source oplog.
    executor.delete_worker(&source_id).await?;
    drop(executor);
    let executor = crate::fork::start_with_local_resume(deps, &context, false).await?;
    let scalar = executor
        .invoke_and_await_agent(&component, &target, "increment_scalar", data_value!())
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
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let agent = agent_id!("StreamingRpcTarget", "retained-start-revert");
    let worker_id = executor.start_agent(&component.id, agent).await?;
    wait_for_agent_initialization(&executor, &worker_id).await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    let key = IdempotencyKey::fresh();
    let start = InvocationStart {
        agent_id: Some(worker_id.clone().into()),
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
        idempotency_key: Some(key.clone().into()),
        auth_ctx: Some(executor.auth_ctx().into()),
        environment_id: Some(component.environment_id.into()),
        component_owner_account_id: Some(component.account_id.into()),
        attempt_id: Some(uuid::Uuid::new_v4().into()),
        expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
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
                                if method.idempotency_key == key))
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
            agent_id: start.agent_id,
            environment_id: start.environment_id,
            idempotency_key: start.idempotency_key,
            expected_callee_fingerprint: start.expected_callee_fingerprint,
            auth_ctx: start.auth_ctx,
            attachment_id: accepted.attachment_id,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_epoch: accepted.epoch,
            operation: ResumeOperation::Resume as i32,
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
            request: Some(invocation_request::Request::InputEnd(InputStreamEnd {
                transport_stream_id: 1,
                sequence: 1,
                durable_stream_id: stream,
                epoch: accepted.epoch,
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
                            if method.idempotency_key == key)))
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
    let agent = agent_id!("StreamingRpcTarget", "revert-stream-acceptance");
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
    let request = InvocationRequest {
        request: Some(invocation_request::Request::Start(InvocationStart {
            agent_id: Some(worker_id.clone().into()),
            method_name: Some("consume".into()),
            input: Some(input),
            idempotency_key: Some(IdempotencyKey::fresh().into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            environment_id: Some(component.environment_id.into()),
            component_owner_account_id: Some(component.account_id.into()),
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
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
        request: Some(invocation_request::Request::InputEnd(InputStreamEnd {
            transport_stream_id: 1,
            sequence: 1,
            durable_stream_id: stream,
            epoch: accepted.epoch,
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
    agent_id: &ParsedAgentId,
    method_name: &str,
    params: TypedSchemaValue,
) -> anyhow::Result<Result<SchemaValue, String>> {
    let (mut state, _frames, mut inbound) =
        open_invocation_session(executor, component, agent_id, method_name, params).await?;
    receive_invocation_session(&mut state, &mut inbound).await
}

async fn wait_for_agent_initialization(
    executor: &TestWorkerExecutor,
    agent_id: &AgentId,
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
    agent_id: &ParsedAgentId,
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
    agent_id: &ParsedAgentId,
    idempotency_key: &IdempotencyKey,
    method_name: &str,
    params: TypedSchemaValue,
) -> anyhow::Result<(
    InvocationSessionState,
    mpsc::Sender<InvocationRequest>,
    tonic::Streaming<InvocationResponse>,
)> {
    let worker_agent_id = AgentId::from_agent_id(component.id, agent_id)
        .map_err(|error| anyhow::anyhow!("invalid agent id: {error}"))?;
    let (_, input) = params.into_parts();
    let input = input.try_into().map_err(anyhow::Error::msg)?;
    let (frames, receiver) = mpsc::channel(8);
    let request = InvocationRequest {
        request: Some(invocation_request::Request::Start(InvocationStart {
            agent_id: Some(worker_agent_id.into()),
            method_name: Some(method_name.to_string()),
            input: Some(input),
            idempotency_key: Some(idempotency_key.clone().into()),
            context: None,
            auth_ctx: Some(executor.auth_ctx().into()),
            principal: None,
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
            Some(invocation_response::Response::Accepted(_)) => {}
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
    let agent_id = agent_id!("TsStreamingRpcTarget", "typescript-guest-abi");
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
    let start = InvocationRequest {
        request: Some(invocation_request::Request::Start(InvocationStart {
            agent_id: Some(worker_agent_id.into()),
            method_name: Some("transform".to_string()),
            input: Some(input),
            idempotency_key: Some(IdempotencyKey::fresh().into()),
            auth_ctx: Some(executor.auth_ctx().into()),
            environment_id: Some(component.environment_id.into()),
            component_owner_account_id: Some(component.account_id.into()),
            mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
            freshness_disposition:
                golem_api_grpc::proto::golem::worker::InvocationFreshnessDisposition::MayExist
                    as i32,
            attempt_id: Some(uuid::Uuid::new_v4().into()),
            expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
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
        request: Some(invocation_request::Request::InputEnd(InputStreamEnd {
            transport_stream_id: 1,
            sequence: 2,
            durable_stream_id: Some(durable_stream_id),
            epoch: accepted.epoch,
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
            Some(invocation_response::Response::OutputEnd(end)) => {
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
            let agent_id = agent_id!("ConcurrentStreamProbe", name, readers as f64, port as f64);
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
            let request = InvocationRequest {
                request: Some(invocation_request::Request::Start(InvocationStart {
                    agent_id: Some(worker_id.into()),
                    method_name: Some("echo".to_string()),
                    input: Some(input),
                    idempotency_key: Some(IdempotencyKey::fresh().into()),
                    auth_ctx: Some(executor.auth_ctx().into()),
                    environment_id: Some(component.environment_id.into()),
                    component_owner_account_id: Some(component.account_id.into()),
                    mode: golem_api_grpc::proto::golem::worker::AgentInvocationMode::Await as i32,
                    attempt_id: Some(uuid::Uuid::new_v4().into()),
                    expected_callee_fingerprint: Some(metadata.fingerprint.0.into()),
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
                    invocation_request::Request::InputEnd(InputStreamEnd {
                        transport_stream_id: 1,
                        sequence: 1,
                        durable_stream_id: stream_id,
                        epoch: accepted.epoch,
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
                        Some(invocation_response::Response::OutputEnd(end)) => {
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
    let caller = agent_id!("StreamingRpcCaller", "fresh-ephemeral-streaming");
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
    let caller_agent_id = agent_id!("StreamingRpcCaller", "generated_streaming_rpc_e2e");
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

    let stream_free_caller_id = agent_id!("StreamingRpcCaller", "stream_free_after_stream_error");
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
    let target_id = agent_id!("StreamingRpcTarget", name);
    let caller_id = agent_id!("StreamingRpcCaller", name);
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
                                && &method.idempotency_key == rpc_idempotency_key)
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
    let caller_agent_id = agent_id!("TsStreamingRpcCaller", "typescript-client-streaming");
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
        agent_id!("TsStreamingRpcCaller", "typescript-stream-free-after-error");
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
    let caller_agent_id = agent_id!("TsStreamingRpcCaller", name);
    executor
        .start_agent(&component.id, caller_agent_id.clone())
        .await?;
    let target_agent_id = agent_id!("TsStreamingRpcTarget", name);
    let target = executor
        .start_agent(&component.id, target_agent_id.clone())
        .await?;
    wait_for_agent_initialization(&executor, &target).await?;
    let mut transform_success = executor.gate_next_agent_invocation_success(&target);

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
                    Some((position, method.idempotency_key.clone()))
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
    let caller_agent_id = agent_id!("StreamingRpcCaller", "caller-input-recovery");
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
    executor.complete_promise(&gate, Vec::new()).await?;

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
    let target_agent_id = agent_id!("StreamingRpcTarget", name);
    let target = executor
        .start_agent(&component.id, target_agent_id.clone())
        .await?;
    wait_for_agent_initialization(&executor, &target).await?;

    let caller_agent_id = agent_id!("StreamingRpcCaller", name);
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
    executor.complete_promise(&gate, Vec::new()).await?;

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
        let caller_id = agent_id!("StreamingRpcCaller", name.clone());
        let target_id = agent_id!("StreamingRpcTarget", name);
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
                data_value!(gate.clone(), caller.agent_id.clone(), false),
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
                            && !executor.worker_is_loaded(&OwnedAgentId::new(context.default_environment_id, owner)).await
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
        let loads = executor.instance_load_count(consumer);
        tokio::select! {
            result = &mut invocation => panic!("stream completed before its gate: {result:?}"),
            resumed = tokio::time::timeout(Duration::from_secs(15), async {
                while executor.instance_load_count(consumer) <= loads {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }) => { resumed?; }
        }
        executor.complete_promise(&gate, Vec::new()).await?;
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
                    assert_eq!(
                        terminal.terminal,
                        golem_common::model::durable_stream::StreamConsumerTerminal::End(
                            golem_common::model::durable_stream::StreamEndResult::Ok,
                        ),
                    );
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
    let caller_agent_id = agent_id!("StreamingRpcCaller", "durable-live-await");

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
    let ts_caller_id = agent_id!("TestAgent", "pinned-ts-rpc-caller");
    let ts_target_id = agent_id!("ChildAgent", 0_f64);
    executor
        .start_agent(&ts_component.id, ts_caller_id.clone())
        .await?;
    executor.start_agent(&ts_component.id, ts_target_id).await?;
    executor
        .update_component(&ts_component.id, &agent_rpc_rust.wasm_name)
        .await?;

    let ts_result = executor
        .invoke_and_await_agent(&ts_component, &ts_caller_id, "run", data_value!(1_f64))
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
    let rust_caller_id = agent_id!("StreamingRpcCaller", rust_name);
    let rust_target_id = agent_id!("StreamingRpcTarget", rust_name);
    executor
        .start_agent(&rust_component.id, rust_caller_id.clone())
        .await?;
    executor
        .start_agent(&rust_component.id, rust_target_id)
        .await?;
    executor
        .update_component(&rust_component.id, &agent_rpc.wasm_name)
        .await?;

    let rust_result = executor
        .invoke_and_await_agent(
            &rust_component,
            &rust_caller_id,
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
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            create_direct_invocation_auth: Some(Arc::new(|| Arc::new(DenyDirectInvocationAuth))),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc)
        .store()
        .await?;
    let caller_id = agent_id!("TestAgent", "denied-rpc-caller");
    executor
        .start_agent(&component.id, caller_id.clone())
        .await?;
    executor
        .update_component(&component.id, &agent_rpc_rust.wasm_name)
        .await?;

    let error = executor
        .invoke_and_await_agent(&component, &caller_id, "run", data_value!(1_f64))
        .await
        .expect_err("direct RPC must be denied");
    assert!(
        error
            .to_string()
            .contains("direct invocation denied before schema lookup"),
        "unexpected error: {error}"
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

    let parent_agent_id = agent_id!("RustParent", "rust_rpc_with_payload");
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

    let child_agent_id = agent_id!("RustChild", uuid);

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

    let parent_agent_id = agent_id!("RustParent", "rust_rpc_with_payload");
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

    let parent_agent_id = agent_id!("RustParent", "fallible-create-missing-target");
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

    let agent_id = agent_id!("RpcCaller", "counter_resource_test_1");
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

    let agent_id = agent_id!("RpcCaller", "counter_resource_test_2");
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

    let agent_id = agent_id!("RpcCaller", "counter_resource_test_2_with_restart");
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
    let caller = agent_id!("GolemHostApi", "fire-and-forget-replay-caller");
    let counter = agent_id!("Counter", "fire-and-forget-replay-target");

    let caller_worker = executor
        .start_agent(&caller_component.id, caller.clone())
        .await?;
    let invoked = executor
        .invoke_and_await_agent(
            &caller_component,
            &caller,
            "outbound_agent_rpc_invoke_result",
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
        let caller_id = agent_id!("GolemHostApi", format!("fire-and-forget-{suffix}-caller"));
        let caller = executor
            .start_agent(&caller_component.id, caller_id.clone())
            .await?;
        let counter_name = format!("fire-and-forget-{suffix}-target");
        let counter_id = agent_id!("Counter", counter_name.clone());
        let invocation_key = IdempotencyKey::fresh();
        let mut gate = executor.gate_next_rpc_commit(&caller, checkpoint).await;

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
                        "outbound_agent_rpc_invoke_result",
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
                    if start.function_name == "golem::rpc::wasm-rpc::invoke" =>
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
                "outbound_agent_rpc_invoke_result",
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

fn rpc_start_indices(
    oplog: &[golem_common::model::oplog::PublicOplogEntryWithIndex],
) -> Vec<OplogIndex> {
    oplog
        .iter()
        .filter_map(|entry| {
            matches!(
                &entry.entry,
                PublicOplogEntry::Start(start)
                    if start.function_name == "golem::rpc::wasm-rpc::invoke"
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

    let agent_id = agent_id!("RpcCaller", "counter_resource_test_3");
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

    let agent_id = agent_id!("RpcCaller", "counter_resource_test_3_with_restart");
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

    let agent_id = agent_id!("RpcCaller", "context_inheritance");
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

    let env_keys: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
    assert!(
        env_keys.contains(&"GOLEM_AGENT_ID"),
        "Expected GOLEM_AGENT_ID in env, got: {env:?}"
    );
    assert!(
        env_keys.contains(&"GOLEM_WORKER_NAME"),
        "Expected GOLEM_WORKER_NAME in env, got: {env:?}"
    );
    assert!(
        env_keys.contains(&"GOLEM_COMPONENT_ID"),
        "Expected GOLEM_COMPONENT_ID in env, got: {env:?}"
    );
    assert!(
        env_keys.contains(&"GOLEM_COMPONENT_REVISION"),
        "Expected GOLEM_COMPONENT_REVISION in env, got: {env:?}"
    );
    assert!(
        env_keys.contains(&"GOLEM_AGENT_TYPE"),
        "Expected GOLEM_AGENT_TYPE in env, got: {env:?}"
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

    let agent_id = agent_id!("RpcCaller", "counter_resource_test_5");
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

    let agent_id = agent_id!("RpcCaller", "wasm_rpc_bug_32_test");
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

    let agent_id = agent_id!("RpcCaller", "golem_bug_1265_test");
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
    let agent_id = agent_id!("Counter", "ephemeral_worker_invocation_via_rpc1");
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
    let agent_id = agent_id!("Counter", "ephemeral_worker_invocation_via_rpc2");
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
    let agent_id = agent_id!("Counter", "ephemeral_rpc_distinct_ids");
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
    let agent_id = agent_id!("EphemeralCounter", "ephemeral_self_rpc");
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

    let agent_id = agent_id!("EphemeralCounter", "ephemeral_crash_retry");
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

    let target_agent_id = agent_id!("Counter", "ephemeral_crash_retry_target");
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

#[test]
#[tracing::instrument]
async fn cancel_pending_async_rpc_returns_error(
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

    let agent_id = agent_id!("CancelTester", "cancel_pending_test");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    // Call test_cancel_before_await - initiates async RPC to inc_by, then cancels
    executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "test_cancel_before_await",
            data_value!("cancel_pending_counter"),
        )
        .await?;

    let oplog = executor.get_oplog(&worker_id, OplogIndex::INITIAL).await?;
    assert_converted_rpc_span_lifecycle(&oplog, 1);
    assert!(
        oplog.iter().any(|entry| matches!(&entry.entry,
            PublicOplogEntry::Cancelled(cancelled) if cancelled.span_finished.as_ref().is_some_and(
                |span| span.outcome == golem_common::model::oplog::PublicSpanOutcome::Cancelled
            )
        )),
        "explicit cancellation must close the RPC span on its Cancelled terminal"
    );
    executor.check_oplog_is_queryable(&worker_id).await?;

    // Cancel is "best-effort" — the remote invocation may or may not have already
    // executed by the time cancel is processed.

    Ok(())
}

#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn dropping_polled_pending_async_rpc_get_closes_embedded_span(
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

    let target_id = agent_id!("RpcBlockingCounter", "drop-pending-get-target");
    executor
        .start_agent(&component.id, target_id.clone())
        .await?;
    let promise = executor
        .invoke_and_await_agent(&component, &target_id, "create_promise", data_value!())
        .await?
        .into_typed::<PromiseId>()?;
    let caller_id = agent_id!("CancelTester", "drop-pending-get-caller");
    let caller = executor
        .start_agent(&component.id, caller_id.clone())
        .await?;

    executor
        .invoke_and_await_agent(
            &component,
            &caller_id,
            "drop_pending_get",
            data_value!("drop-pending-get-target", promise.clone()),
        )
        .await?;

    let oplog = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    assert_converted_rpc_span_lifecycle(&oplog, 1);
    let invoke_start = oplog
        .iter()
        .find(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Start(start)
            if start.function_name == "golem::rpc::wasm-rpc::invoke_and_await")
        })
        .expect("missing async RPC Start");
    let invoke_span = match &invoke_start.entry {
        PublicOplogEntry::Start(start) => start.span_started.as_ref().unwrap().span_id.clone(),
        _ => unreachable!(),
    };
    assert!(oplog.iter().any(|entry| matches!(&entry.entry,
        PublicOplogEntry::Cancelled(cancelled)
            if cancelled.start_index == invoke_start.oplog_index
                && cancelled.span_finished.as_ref().is_some_and(|span| span.span_id == invoke_span)
    )), "dropped pending get must record Cancelled with its embedded span close: {oplog:#?}");
    executor.complete_promise(&promise, Vec::new()).await?;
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

#[test]
#[tracing::instrument]
async fn cancel_completed_async_rpc_is_noop(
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

    let agent_id = agent_id!("CancelTester", "cancel_completed_test");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "test_cancel_completed",
            data_value!("cancel_completed_counter"),
        )
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    let result_value = result.into_typed::<u64>()?;

    // The counter was incremented by 5, so get_value should return 5
    assert_eq!(result_value, 5);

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

    let agent_id = agent_id!("TsCancelTester", "ts_abort_test1");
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

    let agent_id = agent_id!("TsCancelTester", "ts_abort_test2");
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
    let agent_id = agent_id!("TestAgent", "ts_ephemeral_final_identity_cannot_be_reused");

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
        idempotency_key,
        category,
        error_tag,
        details,
    ] = fields.as_slice()
    else {
        panic!("expected six fields in the ephemeral reuse report");
    };

    assert_eq!(value, &SchemaValue::String("captured".to_string()));
    assert!(
        matches!(final_agent_id, SchemaValue::String(value) if !value.is_empty()),
        "final ephemeral agent ID must be non-empty"
    );
    assert!(
        matches!(idempotency_key, SchemaValue::String(value) if !value.is_empty()),
        "ephemeral invocation idempotency key must be non-empty"
    );
    assert_eq!(
        category,
        &SchemaValue::String("remote-agent-error".to_string())
    );
    assert_eq!(error_tag, &SchemaValue::String("invalid-input".to_string()));
    assert!(
        matches!(details, SchemaValue::String(value) if value.contains("An ephemeral agent cannot accept another invocation or be resumed")),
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
    let agent_id = agent_id!(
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
    let agent_id = agent_id!(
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
    let [value, final_agent_id, idempotency_key, proxy_has_agent_id] = fields.as_slice() else {
        panic!("expected four fields in the reflected ephemeral report");
    };

    assert_eq!(value, &SchemaValue::String("reflected".to_string()));
    assert!(
        matches!(final_agent_id, SchemaValue::String(value) if !value.is_empty()),
        "final reflected ephemeral agent ID must be non-empty"
    );
    assert!(
        matches!(idempotency_key, SchemaValue::String(value) if !value.is_empty()),
        "reflected ephemeral idempotency key must be non-empty"
    );
    assert_eq!(proxy_has_agent_id, &SchemaValue::Bool(false));

    Ok(())
}

fn extract_oplog_idx_from_promise_id(promise_id_value: &SchemaValue) -> OplogIndex {
    let SchemaValue::Record { fields } = promise_id_value else {
        panic!("Expected a record for PromiseId");
    };
    let SchemaValue::U64(oplog_idx) = fields[1] else {
        panic!("Expected u64 oplog-idx field");
    };
    OplogIndex::from_u64(oplog_idx)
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
    let b_agent_id = agent_id!("TsBlockingAgent", b_name);
    let b_worker_id = executor
        .start_agent(&component.id, b_agent_id.clone())
        .await?;

    let prepare_result = executor
        .invoke_and_await_agent(&component, &b_agent_id, "prepareBlock", data_value!())
        .await?;

    let promise_id_value = prepare_result
        .into_return_value()
        .expect("Expected a single return value from prepareBlock");

    let oplog_idx = extract_oplog_idx_from_promise_id(&promise_id_value);

    // Start agent A (TsCancelCallerAgent)
    let a_name = "cancel_unblocks_a";
    let a_agent_id = agent_id!("TsCancelCallerAgent", a_name);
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
            &PromiseId {
                agent_id: b_worker_id.clone(),
                oplog_idx,
            },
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
    let b_agent_id = agent_id!("TsBlockingAgent", b_name);
    let b_worker_id = executor
        .start_agent(&component.id, b_agent_id.clone())
        .await?;

    let prepare_result = executor
        .invoke_and_await_agent(&component, &b_agent_id, "prepareBlock", data_value!())
        .await?;

    let promise_id_value = prepare_result
        .into_return_value()
        .expect("Expected a single return value from prepareBlock");

    let oplog_idx = extract_oplog_idx_from_promise_id(&promise_id_value);

    // Start agent A (TsCancelCallerAgent)
    let a_name = "cancel_restart_a";
    let a_agent_id = agent_id!("TsCancelCallerAgent", a_name);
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
            &PromiseId {
                agent_id: b_worker_id.clone(),
                oplog_idx,
            },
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

const RPC_RESOLVE: &str = "golem::rpc::wasm-rpc::resolve-agent-type";

#[derive(Clone, Debug, PartialEq)]
enum ComponentTraceEvent {
    Metadata(
        golem_common::model::component::ComponentId,
        Option<golem_common::model::component::ComponentRevision>,
    ),
    Discovery,
}

/// Records which component revisions the executor reads and when it asks agent type discovery
/// (the local agent types service reads `all_cached_metadata`).
struct TracingComponentService {
    inner: Arc<dyn golem_worker_executor::services::component::ComponentService>,
    events: Arc<Mutex<Vec<ComponentTraceEvent>>>,
    outage: Option<Arc<RpcMetadataOutage>>,
}

#[derive(Default)]
struct RpcMetadataOutage {
    provider: Mutex<Option<golem_common::model::component::ComponentId>>,
    failures_remaining: AtomicUsize,
}

#[async_trait]
impl golem_worker_executor::services::component::ComponentService for TracingComponentService {
    async fn get(
        &self,
        engine: &wasmtime::Engine,
        component_id: golem_common::model::component::ComponentId,
        component_revision: golem_common::model::component::ComponentRevision,
    ) -> Result<
        (
            wasmtime::component::Component,
            golem_service_base::model::component::Component,
        ),
        golem_service_base::error::worker_executor::WorkerExecutorError,
    > {
        self.inner
            .get(engine, component_id, component_revision)
            .await
    }

    async fn get_metadata(
        &self,
        component_id: golem_common::model::component::ComponentId,
        forced_revision: Option<golem_common::model::component::ComponentRevision>,
    ) -> Result<
        golem_service_base::model::component::Component,
        golem_service_base::error::worker_executor::WorkerExecutorError,
    > {
        self.events
            .lock()
            .unwrap()
            .push(ComponentTraceEvent::Metadata(component_id, forced_revision));
        if let Some(outage) = &self.outage
            && Some(component_id) == *outage.provider.lock().unwrap()
            && forced_revision.is_some()
            && outage
                .failures_remaining
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                    remaining.checked_sub(1)
                })
                .is_ok()
        {
            return Err(golem_service_base::error::worker_executor::WorkerExecutorError::ComponentServiceUnavailable {
                component_id,
                component_revision: forced_revision,
                reason: "injected provider metadata outage".to_string(),
            });
        }
        self.inner.get_metadata(component_id, forced_revision).await
    }

    async fn resolve_component(
        &self,
        component_reference: String,
        resolving_environment: golem_common::model::environment::EnvironmentId,
        resolving_application: golem_common::model::application::ApplicationId,
        resolving_account: AccountId,
    ) -> Result<
        Option<golem_common::model::component::ComponentId>,
        golem_service_base::error::worker_executor::WorkerExecutorError,
    > {
        self.inner
            .resolve_component(
                component_reference,
                resolving_environment,
                resolving_application,
                resolving_account,
            )
            .await
    }

    async fn all_cached_metadata(&self) -> Vec<golem_service_base::model::component::Component> {
        self.events
            .lock()
            .unwrap()
            .push(ComponentTraceEvent::Discovery);
        let mut components = self.inner.all_cached_metadata().await;
        if let Some(outage) = &self.outage
            && let Some(provider) = *outage.provider.lock().unwrap()
        {
            // Model registry discovery selecting a provider distinct from the caller, even though
            // both fixture components declare RustChild.
            components.retain(|component| component.id == provider);
        }
        components
    }

    async fn invalidate_current_deployed_metadata(&self) {
        self.inner.invalidate_current_deployed_metadata().await;
    }

    async fn invalidate_current_deployed_metadata_for_environment(
        &self,
        environment_id: golem_common::model::environment::EnvironmentId,
    ) {
        self.inner
            .invalidate_current_deployed_metadata_for_environment(environment_id)
            .await;
    }

    async fn invalidate_all_metadata_for_environment(
        &self,
        environment_id: golem_common::model::environment::EnvironmentId,
    ) {
        self.inner
            .invalidate_all_metadata_for_environment(environment_id)
            .await;
    }

    async fn invalidate_all(&self) {
        self.inner.invalidate_all().await;
    }
}

/// Every RPC target resolution in `oplog`, with its single terminal response.
fn rpc_resolutions(oplog: &[PublicOplogEntryWithIndex]) -> Vec<(OplogIndex, String)> {
    resolutions_named(oplog, RPC_RESOLVE)
}

fn assert_no_reflection_lookup(oplog: &[PublicOplogEntryWithIndex]) {
    assert!(
        !oplog.iter().any(|entry| matches!(&entry.entry,
            PublicOplogEntry::Start(start) if start.function_name.starts_with("golem::agent::get_agent_type")
                || start.function_name == "golem::agent::get_all_agent_types")),
        "ordinary RPC must not record guest reflection"
    );
}

#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn rpc_target_resolution_records_the_implementer_and_replays_its_revision(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let events = Arc::new(Mutex::new(Vec::new()));
    let overrides = TestExecutorOverrides {
        wrap_component_service: Some(Arc::new({
            let events = events.clone();
            move |inner| {
                Arc::new(TracingComponentService {
                    inner,
                    events: events.clone(),
                    outage: None,
                })
            }
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let recorded_revision = component.revision;
    let caller_id = agent_id!("RustParent", "compact-rpc-resolution");
    let caller = executor
        .start_agent(&component.id, caller_id.clone())
        .await?;
    let uuid = executor
        .invoke_and_await_agent(&component, &caller_id, "spawn_child", data_value!("first"))
        .await?
        .into_typed::<uuid::Uuid>()?;

    let oplog = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    assert_no_reflection_lookup(&oplog);
    let resolutions = rpc_resolutions(&oplog);
    // The generated client resolves once for `make-agent-id` and once for `WasmRpc.create`; both
    // record only the implementer.
    assert_eq!(resolutions.len(), 2, "{resolutions:?}");
    for (_, response) in &resolutions {
        assert!(
            response.contains(&component.component_name.0)
                && response.contains(&component.id.0.to_string()),
            "the End records the implementer: {response}"
        );
        assert!(
            !response.contains("RustChild") && !response.contains("Payload"),
            "the End must not record the agent type schema: {response}"
        );
    }
    let new_start = oplog
        .iter()
        .find(|entry| matches!(&entry.entry, PublicOplogEntry::Start(start) if start.function_name == "golem::rpc::wasm-rpc::new"))
        .expect("connection Start")
        .oplog_index;
    assert!(
        resolutions.iter().all(|(start, _)| *start < new_start),
        "both resolutions precede the connection Start"
    );
    let recorded_resolutions = resolutions.clone();

    // The new revision has no `RustChild`: replay must load the recorded revision, not current
    // discovery or the latest revision.
    let updated = executor
        .update_component(&component.id, &host_api_tests.wasm_name)
        .await?;
    assert_ne!(updated.revision, recorded_revision);
    drop(executor);
    events.lock().unwrap().clear();

    let executor = start_with_overrides(deps, &context, overrides).await?;
    let missing = executor
        .invoke_and_await_agent(
            &component,
            &caller_id,
            "inspect_missing_rpc_type",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;
    assert!(missing.contains("InvalidType"), "{missing}");
    let trace = events.lock().unwrap().clone();
    // Admission reads the latest metadata with `None` for every invocation, so only a pinned read
    // of another revision would show that replay selected a target other than the recorded one.
    // Replay reaching the fresh invocation at all shows the schema came from the recorded
    // revision: the new revision has no `RustChild`.
    assert!(
        !trace.iter().any(|event| matches!(event,
            ComponentTraceEvent::Metadata(id, Some(revision))
                if *id == component.id && *revision != recorded_revision)),
        "replay never pins a revision other than the recorded one: {trace:?}"
    );
    assert_eq!(
        trace
            .iter()
            .filter(|event| **event == ComponentTraceEvent::Discovery)
            .count(),
        1,
        "only the fresh resolution asks discovery: {trace:?}"
    );

    let oplog = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    assert_no_reflection_lookup(&oplog);
    let resolutions = rpc_resolutions(&oplog);
    assert_eq!(resolutions.len(), 3, "{resolutions:?}");
    assert_eq!(resolutions[..2], recorded_resolutions[..]);
    assert!(
        !resolutions[2].1.contains(&component.id.0.to_string()),
        "the missing type resolves to no implementer: {:?}",
        resolutions[2]
    );

    let child = executor
        .invoke_and_await_agent(
            &component,
            &agent_id!("RustChild", uuid),
            "get",
            data_value!(),
        )
        .await?;
    assert!(child.into_return_value().is_some());
    Ok(())
}

#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn incomplete_rpc_target_resolution_finishes_live_at_its_start(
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
    let caller_id = agent_id!("RustParent", "incomplete-rpc-resolution");
    let caller = executor
        .start_agent(&component.id, caller_id.clone())
        .await?;
    // Lose the resolution End: recovery must finish the original Start live.
    let (entered, release) = executor.gate_next_oplog_function_end(
        &caller,
        golem_common::model::oplog::host_functions::HostFunctionName::GolemRpcWasmRpcResolveAgentType,
        true,
    );
    let invocation =
        executor.invoke_and_await_agent(&component, &caller_id, "spawn_child", data_value!("x"));
    let fail_end = async {
        entered.await.expect("resolution must reach its End");
        release.send(()).expect("resolution End must still wait");
    };
    let (result, ()) = tokio::join!(invocation, fail_end);
    let uuid = result?.into_typed::<uuid::Uuid>()?;

    let oplog = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    let resolutions = rpc_resolutions(&oplog);
    // The gate drops the End of the first resolution (`make-agent-id`); recovery completes that
    // Start in place, and `WasmRpc.create` resolves once more.
    assert_eq!(
        resolutions.len(),
        2,
        "each resolution Start is completed once: {resolutions:?}"
    );
    assert_eq!(
        oplog
            .iter()
            .filter(|entry| matches!(&entry.entry, PublicOplogEntry::Start(start) if start.function_name == "golem::rpc::wasm-rpc::new"))
            .count(),
        1
    );
    let child = executor
        .invoke_and_await_agent(
            &component,
            &agent_id!("RustChild", uuid),
            "get",
            data_value!(),
        )
        .await?;
    assert!(child.into_return_value().is_some());
    Ok(())
}

#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn invalid_rpc_constructor_is_rejected_after_resolution_before_connection(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let events = Arc::new(Mutex::new(Vec::new()));
    let outage = Arc::new(RpcMetadataOutage::default());
    let overrides = TestExecutorOverrides {
        wrap_component_service: Some(Arc::new({
            let events = events.clone();
            let outage = outage.clone();
            move |inner| {
                Arc::new(TracingComponentService {
                    inner,
                    events: events.clone(),
                    outage: Some(outage.clone()),
                })
            }
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let provider = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .name("constructor-validation-provider")
        .unique()
        .store()
        .await?;
    assert_ne!(component.id, provider.id);
    *outage.provider.lock().unwrap() = Some(provider.id);
    let caller_id = agent_id!("RustParent", "invalid-rpc-constructor");
    let caller = executor
        .start_agent(&component.id, caller_id.clone())
        .await?;
    outage
        .failures_remaining
        .store(usize::MAX, Ordering::SeqCst);
    events.lock().unwrap().clear();
    let rejected = executor
        .invoke_and_await_agent(
            &component,
            &caller_id,
            "inspect_invalid_rpc_constructor",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;
    assert_eq!(
        rejected,
        "RpcError::RemoteAgentError(AgentError::InvalidInput(\"Invalid constructor input: expected 1 parameters, got 0\"))"
    );

    let oplog = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    assert_no_reflection_lookup(&oplog);
    assert_eq!(rpc_resolutions(&oplog).len(), 1);
    assert!(!oplog.iter().any(|entry| matches!(&entry.entry,
        PublicOplogEntry::Start(start) if start.function_name == "golem::rpc::wasm-rpc::new")));

    // Lose the rejection End after validation. Repair must rediscover and validate at that same
    // Start, without trying to reconstruct the schema from unavailable provider metadata.
    let (entered, release) = executor.gate_next_oplog_function_end(
        &caller,
        golem_common::model::oplog::host_functions::HostFunctionName::GolemRpcWasmRpcResolveAgentType,
        true,
    );
    let invocation = executor.invoke_and_await_agent(
        &component,
        &caller_id,
        "inspect_invalid_rpc_constructor",
        data_value!(),
    );
    let fail_end = async {
        entered.await.expect("validation reaches its End");
        release.send(()).expect("rejection End still waits");
    };
    let (repeated, ()) = tokio::join!(invocation, fail_end);
    let repeated = repeated?.into_typed::<String>()?;
    assert_eq!(repeated, rejected);
    // A rejected constructor transfers its stream to the host. Both a reached stream of the
    // wrong type and an unreachable node must close the reader, live and during cold replay.
    for unreachable in [false, true] {
        let (error, reader_closed) = executor
            .invoke_and_await_agent(
                &component,
                &caller_id,
                "inspect_invalid_rpc_constructor_streams",
                data_value!(unreachable),
            )
            .await?
            .into_typed::<(String, bool)>()?;
        assert!(error.contains("InvalidInput"), "{error}");
        assert!(
            reader_closed,
            "rejected constructor must release its stream"
        );
    }
    let recorded = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    let resolutions = rpc_resolutions(&recorded);
    assert_eq!(resolutions.len(), 4);
    assert!(
        resolutions[..2]
            .iter()
            .all(|(_, response)| response.contains("expected 1 parameters, got 0"))
    );
    assert!(resolutions.iter().all(
        |(_, response)| response.contains(&provider.id.0.to_string())
            && !response.contains("Payload")
    ));
    assert!(!events.lock().unwrap().iter().any(|event| matches!(event,
        ComponentTraceEvent::Metadata(id, Some(_)) if *id == provider.id)));

    drop(executor);
    events.lock().unwrap().clear();
    let executor = start_with_overrides(deps, &context, overrides).await?;
    // A fresh missing-type call drives cold reconstruction of the rejections, without adding a
    // valid target that legitimately needs provider metadata.
    let missing = executor
        .invoke_and_await_agent(
            &component,
            &caller_id,
            "inspect_missing_rpc_type",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;
    assert!(missing.contains("InvalidType"), "{missing}");
    let trace = events.lock().unwrap().clone();
    assert!(
        !trace.iter().any(|event| matches!(event,
        ComponentTraceEvent::Metadata(id, Some(_)) if *id == provider.id)),
        "replayed rejection must not load provider metadata: {trace:?}"
    );
    assert_eq!(
        trace
            .iter()
            .filter(|event| **event == ComponentTraceEvent::Discovery)
            .count(),
        1,
        "only the fresh missing-type call discovers: {trace:?}"
    );
    let oplog = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    assert_eq!(&rpc_resolutions(&oplog)[..4], &resolutions);
    assert_eq!(rpc_resolutions(&oplog).len(), 5);
    assert!(!oplog.iter().any(|entry| matches!(&entry.entry,
        PublicOplogEntry::Start(start) if start.function_name == "golem::rpc::wasm-rpc::new")));
    Ok(())
}

#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn valid_rpc_constructor_recovers_from_metadata_outage_after_resolution(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let events = Arc::new(Mutex::new(Vec::new()));
    let outage = Arc::new(RpcMetadataOutage::default());
    let overrides = TestExecutorOverrides {
        wrap_component_service: Some(Arc::new({
            let events = events.clone();
            let outage = outage.clone();
            move |inner| {
                Arc::new(TracingComponentService {
                    inner,
                    events: events.clone(),
                    outage: Some(outage.clone()),
                })
            }
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let provider = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .name("valid-constructor-provider")
        .unique()
        .store()
        .await?;
    assert_ne!(component.id, provider.id);
    *outage.provider.lock().unwrap() = Some(provider.id);
    let caller_id = agent_id!("RustParent", "valid-constructor-outage");
    let caller = executor
        .start_agent(&component.id, caller_id.clone())
        .await?;
    outage.failures_remaining.store(1, Ordering::SeqCst);
    events.lock().unwrap().clear();

    let uuid = executor
        .invoke_and_await_agent(
            &component,
            &caller_id,
            "spawn_child",
            data_value!("survived metadata outage"),
        )
        .await?
        .into_typed::<uuid::Uuid>()?;
    assert_eq!(
        outage.failures_remaining.load(Ordering::SeqCst),
        0,
        "valid input must reach provider metadata"
    );
    let trace = events.lock().unwrap().clone();
    assert_eq!(
        trace
            .iter()
            .filter(|event| **event == ComponentTraceEvent::Discovery)
            .count(),
        2,
        "repair must replay both completed resolutions without rediscovery: {trace:?}"
    );
    let oplog = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    let resolutions = rpc_resolutions(&oplog);
    assert_eq!(
        resolutions.len(),
        2,
        "the metadata failure must not start another resolution"
    );
    assert!(resolutions.iter().all(
        |(_, response)| response.contains(&provider.id.0.to_string())
            && !response.contains("Payload")
            && !response.contains("Invalid constructor")
    ));
    assert_eq!(oplog.iter().filter(|entry| matches!(&entry.entry, PublicOplogEntry::Start(start) if start.function_name == "golem::rpc::wasm-rpc::new")).count(), 1);
    let child = executor
        .invoke_and_await_agent(
            &provider,
            &agent_id!("RustChild", uuid),
            "get",
            data_value!(),
        )
        .await?
        .into_return_value()
        .expect("child stores the payload");
    let SchemaValue::Option {
        inner: Some(payload),
    } = child
    else {
        panic!("expected the stored child payload");
    };
    let SchemaValue::Record { fields } = *payload else {
        panic!("expected a payload record");
    };
    assert_eq!(
        fields[0],
        SchemaValue::String("survived metadata outage".to_string())
    );
    Ok(())
}

const LEGACY_RPC_RESOLVE: &str = "golem::agent::get_agent_type";

/// A history that a 1.6.4 executor recorded for `RustParent`: `spawn_child`, then
/// `inspect_missing_rpc_type`. That executor recorded each RPC target resolution as the reflection
/// call `golem::agent::get_agent_type`, with the full agent type schema in its `End`. The
/// component is `golem_it_agent_rpc_rust` as built at 1.6.4.
///
/// The history comes from a worker executor test run at the `v1.6.4` tag, with the test component
/// built there: the test invoked both methods and then read the stored oplog entries of the agent
/// with the indexed storage of the test context. To capture it again, repeat that at the tag and
/// replace both golden files.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct V164RpcHistory {
    account_id: AccountId,
    application_id: golem_common::model::application::ApplicationId,
    environment_id: golem_common::model::environment::EnvironmentId,
    component_id: golem_common::model::component::ComponentId,
    component_name: String,
    /// The provisioning of each agent type, with the initial permission card that the recorded
    /// owner wallet refers to.
    agent_type_provision_configs: BTreeMap<
        golem_common::model::agent::AgentTypeName,
        golem_common::base_model::component_metadata::AgentTypeProvisionConfig,
    >,
    agent_id: AgentId,
    /// The SHA-256 of `golem_it_agent_rpc_rust_v1_6_4.wasm`, the component that recorded `oplog`.
    component_sha256: String,
    spawn_child_key: IdempotencyKey,
    child_id: uuid::Uuid,
    oplog: Vec<V164OplogEntry>,
}

#[derive(serde::Deserialize)]
struct V164OplogEntry {
    index: u64,
    entry: String,
}

impl V164RpcHistory {
    const COMPONENT: &'static str = "tests/goldenfiles/golem_it_agent_rpc_rust_v1_6_4.wasm";

    fn load() -> anyhow::Result<Self> {
        use sha2::Digest;
        let history: Self = serde_json::from_slice(&std::fs::read(
            "tests/goldenfiles/rpc_resolution_v1_6_4.json",
        )?)?;
        assert_eq!(
            hex::encode(sha2::Sha256::digest(std::fs::read(Self::COMPONENT)?)),
            history.component_sha256,
            "the component that recorded the history"
        );
        Ok(history)
    }

    fn raw_oplog(&self) -> anyhow::Result<Vec<(u64, Vec<u8>)>> {
        use base64::Engine;
        self.oplog
            .iter()
            .map(|entry| {
                Ok((
                    entry.index,
                    base64::engine::general_purpose::STANDARD.decode(&entry.entry)?,
                ))
            })
            .collect()
    }

    /// Restores `oplog` as the history of the agent on a fresh context with the recorded
    /// identities, stores the 1.6.4 component under its recorded id, and starts an executor.
    async fn restore(
        &self,
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        overrides: TestExecutorOverrides,
        oplog: &[(u64, Vec<u8>)],
    ) -> anyhow::Result<(
        TestContext,
        TestWorkerExecutor,
        ComponentDto,
        ParsedAgentId,
        AgentId,
    )> {
        let mut context = TestContext::new(last_unique_id);
        context.account_id = self.account_id;
        context.application_id = self.application_id;
        context.default_environment_id = self.environment_id;
        let caller_id = agent_id!("RustParent", "v1-6-4-rpc-resolution");
        assert_eq!(
            AgentId::from_agent_id(self.component_id, &caller_id).map_err(anyhow::Error::msg)?,
            self.agent_id
        );
        golem_worker_executor_test_utils::restore_agent_oplog(
            deps,
            &context,
            &OwnedAgentId::new(self.environment_id, &self.agent_id),
            oplog,
        )
        .await?;
        let executor = start_with_overrides(deps, &context, overrides).await?;
        let component = executor
            .store_component_with_id(
                std::path::Path::new(Self::COMPONENT),
                &self.component_name,
                &self.component_id,
                self.agent_type_provision_configs.clone(),
                &self.environment_id,
            )
            .await?
            .into();
        Ok((
            context,
            executor,
            component,
            caller_id,
            self.agent_id.clone(),
        ))
    }
}

/// Every resolution that `oplog` records under `function_name`, with its single `End` response.
fn resolutions_named(
    oplog: &[PublicOplogEntryWithIndex],
    function_name: &str,
) -> Vec<(OplogIndex, String)> {
    oplog
        .iter()
        .filter(|entry| {
            matches!(&entry.entry, PublicOplogEntry::Start(start) if start.function_name == function_name)
        })
        .map(|start| {
            let ends: Vec<_> = oplog
                .iter()
                .filter_map(|entry| match &entry.entry {
                    PublicOplogEntry::End(end) if end.start_index == start.oplog_index => {
                        Some(format!("{:?}", end.response))
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(ends.len(), 1, "resolution {} needs one End", start.oplog_index);
            (start.oplog_index, ends.into_iter().next().unwrap())
        })
        .collect()
}

#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn v1_6_4_rpc_resolutions_replay_and_new_ones_record_the_implementer(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let history = V164RpcHistory::load()?;
    let events = Arc::new(Mutex::new(Vec::new()));
    let overrides = TestExecutorOverrides {
        wrap_component_service: Some(Arc::new({
            let events = events.clone();
            move |inner| {
                Arc::new(TracingComponentService {
                    inner,
                    events: events.clone(),
                    outage: None,
                })
            }
        })),
        ..Default::default()
    };
    let raw = history.raw_oplog()?;
    let (context, executor, component, caller_id, caller) = history
        .restore(last_unique_id, deps, overrides, &raw)
        .await?;
    let recorded = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    let legacy = resolutions_named(&recorded, LEGACY_RPC_RESOLVE);
    // `spawn_child` resolves for `make-agent-id` and for `WasmRpc.create`, and
    // `inspect_missing_rpc_type` resolves once, to no implementer.
    assert_eq!(legacy.len(), 3, "{legacy:?}");
    assert!(
        legacy[..2]
            .iter()
            .all(|(_, response)| response.contains("RustChild")),
        "1.6.4 records the full schema: {legacy:?}"
    );
    assert!(rpc_resolutions(&recorded).is_empty());

    // The new invocation replays the whole 1.6.4 history first.
    let uuid = executor
        .invoke_and_await_agent(
            &component,
            &caller_id,
            "spawn_child",
            data_value!("after upgrade"),
        )
        .await?
        .into_typed::<uuid::Uuid>()?;

    let stored = golem_worker_executor_test_utils::agent_oplog_entries(
        deps,
        &context,
        &OwnedAgentId::new(history.environment_id, &history.agent_id),
    )
    .await?;
    assert!(
        stored[..raw.len()] == raw[..],
        "replay leaves the stored 1.6.4 entries unchanged"
    );
    let oplog = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    assert_eq!(resolutions_named(&oplog, LEGACY_RPC_RESOLVE), legacy);
    let resolutions = rpc_resolutions(&oplog);
    assert_eq!(resolutions.len(), 2, "{resolutions:?}");
    for (start, response) in &resolutions {
        assert!(u64::from(*start) > recorded.len() as u64);
        assert!(
            response.contains(&component.id.0.to_string()) && !response.contains("Payload"),
            "a new resolution records only the implementer: {response}"
        );
    }
    assert_eq!(
        events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| **event == ComponentTraceEvent::Discovery)
            .count(),
        2,
        "only the two new resolutions ask discovery"
    );

    let child = executor
        .invoke_and_await_agent(
            &component,
            &agent_id!("RustChild", uuid),
            "get",
            data_value!(),
        )
        .await?;
    assert!(child.into_return_value().is_some());
    Ok(())
}

#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn incomplete_v1_6_4_rpc_resolution_finishes_in_the_shape_of_its_start(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let history = V164RpcHistory::load()?;
    let full = history.raw_oplog()?;
    // A 1.6.4 executor that crashed right after it committed the `Start` of the first resolution
    // of `spawn_child`.
    let first_resolution = full
        .iter()
        .position(|(_, entry)| {
            matches!(
                golem_common::serialization::deserialize::<golem_common::model::oplog::OplogEntry>(entry),
                Ok(golem_common::model::oplog::OplogEntry::Start {
                    function_name: golem_common::model::oplog::host_functions::HostFunctionName::GolemAgentGetAgentType,
                    ..
                })
            )
        })
        .expect("the history records a resolution");
    let (_context, executor, component, caller_id, caller) = history
        .restore(
            last_unique_id,
            deps,
            TestExecutorOverrides::default(),
            &full[..=first_resolution],
        )
        .await?;

    let uuid = executor
        .invoke_and_await_agent_with_key(
            &component,
            &caller_id,
            &history.spawn_child_key,
            "spawn_child",
            data_value!("v1.6.4"),
        )
        .await?
        .into_typed::<uuid::Uuid>()?;
    assert_eq!(
        uuid, history.child_id,
        "the replayed prefix keeps its random id"
    );

    let oplog = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    let legacy = resolutions_named(&oplog, LEGACY_RPC_RESOLVE);
    assert_eq!(legacy.len(), 1, "{legacy:?}");
    assert_eq!(u64::from(legacy[0].0), full[first_resolution].0);
    assert!(
        legacy[0].1.contains("RustChild") && legacy[0].1.contains("Payload"),
        "the 1.6.4 Start completes with the full schema: {legacy:?}"
    );
    let resolutions = rpc_resolutions(&oplog);
    assert_eq!(resolutions.len(), 1, "{resolutions:?}");
    assert!(
        !resolutions[0].1.contains("Payload"),
        "the next resolution records only the implementer: {resolutions:?}"
    );

    let child = executor
        .invoke_and_await_agent(
            &component,
            &agent_id!("RustChild", uuid),
            "get",
            data_value!(),
        )
        .await?;
    assert!(child.into_return_value().is_some());
    Ok(())
}

#[test]
#[timeout("3m")]
#[tracing::instrument]
async fn v1_6_4_rpc_resolution_of_another_type_fails_replay_before_dispatch(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::oplog::host_functions::HostFunctionName;
    use golem_common::model::oplog::{HostResponse, OplogEntry, OplogPayload};
    use golem_common::serialization::{deserialize, serialize};

    let history = V164RpcHistory::load()?;
    let mut oplog = history.raw_oplog()?;
    // The first resolution of `spawn_child` selects `RustChild`. Its `End` now holds the schema
    // of `RustParent` instead.
    let start = oplog
        .iter()
        .find(|(_, entry)| {
            matches!(
                deserialize::<OplogEntry>(entry),
                Ok(OplogEntry::Start {
                    function_name: HostFunctionName::GolemAgentGetAgentType,
                    ..
                })
            )
        })
        .expect("the history records a resolution")
        .0;
    let (_, end) = oplog
        .iter_mut()
        .find(|(_, entry)| {
            matches!(
                deserialize::<OplogEntry>(entry),
                Ok(OplogEntry::End { start_index, .. }) if u64::from(start_index) == start
            )
        })
        .expect("the resolution is complete");
    let OplogEntry::End {
        timestamp,
        start_index,
        response: Some(OplogPayload::SerializedInline { bytes, .. }),
        forced_commit,
        span_finished,
        span_attributes,
    } = deserialize::<OplogEntry>(end).map_err(anyhow::Error::msg)?
    else {
        panic!("the resolution End holds its response inline");
    };
    let HostResponse::GolemAgentAgentType(mut response) =
        deserialize::<HostResponse>(&bytes).map_err(anyhow::Error::msg)?
    else {
        panic!("the resolution End holds the full schema");
    };
    let registered = response
        .result
        .as_mut()
        .ok()
        .and_then(Option::as_mut)
        .expect("the resolution selects an implementer");
    assert_eq!(registered.agent_type.type_name.0, "RustChild");
    registered.agent_type.type_name =
        golem_common::model::agent::AgentTypeName("RustParent".to_string());
    *end = serialize(&OplogEntry::End {
        timestamp,
        start_index,
        response: Some(OplogPayload::Inline(Box::new(
            HostResponse::GolemAgentAgentType(response),
        ))),
        forced_commit,
        span_finished,
        span_attributes,
    })
    .map_err(anyhow::Error::msg)?;

    let sets = Arc::new(Mutex::new(Vec::new()));
    let overrides = TestExecutorOverrides {
        wrap_rpc: Some(Arc::new({
            let sets = sets.clone();
            move |rpc| Arc::new(RecordingRpc::new(rpc, "set", sets.clone()))
        })),
        ..Default::default()
    };
    let (_context, executor, component, caller_id, _caller) = history
        .restore(last_unique_id, deps, overrides, &oplog)
        .await?;

    let error = executor
        .invoke_and_await_agent(
            &component,
            &caller_id,
            "spawn_child",
            data_value!("after upgrade"),
        )
        .await
        .expect_err("replay rejects a resolution of another type");
    let error = format!("{error:?}");
    assert!(
        error.contains("Unexpected oplog entry")
            && error.contains("End with the RustParent agent type schema"),
        "{error}"
    );
    assert!(
        sets.lock().unwrap().is_empty(),
        "no RPC dispatch follows the rejected resolution"
    );
    Ok(())
}

#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn rpc_target_resolution_replays_the_target_revision_of_another_component(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    replay_resolutions_after_target_update(
        last_unique_id,
        deps,
        agent_rpc_rust,
        host_api_tests,
        false,
    )
    .await
}

#[test]
#[timeout("4m")]
#[tracing::instrument]
async fn replayed_rpc_target_resolution_recovers_from_pinned_metadata_outage(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    #[tagged_as("host_api_tests")] host_api_tests: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    replay_resolutions_after_target_update(
        last_unique_id,
        deps,
        agent_rpc_rust,
        host_api_tests,
        true,
    )
    .await
}

/// A `GolemHostApi` caller parses a `RustParent` id, parses an id of its own type, and calls
/// `RustParent` through `WasmRpc.create`. Then only the target component gets a revision without
/// `RustParent`, and the caller replays after an executor restart. With `outage`, the first
/// pinned metadata read of the target during replay fails once.
async fn replay_resolutions_after_target_update(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_rpc_rust: &PrecompiledComponent,
    host_api_tests: &PrecompiledComponent,
    outage: bool,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let events = Arc::new(Mutex::new(Vec::new()));
    let metadata_outage = Arc::new(RpcMetadataOutage::default());
    let overrides = TestExecutorOverrides {
        wrap_component_service: Some(Arc::new({
            let events = events.clone();
            let metadata_outage = metadata_outage.clone();
            move |inner| {
                Arc::new(TracingComponentService {
                    inner,
                    events: events.clone(),
                    outage: Some(metadata_outage.clone()),
                })
            }
        })),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides.clone()).await?;
    let caller_component = executor
        .component_dep(&context.default_environment_id, host_api_tests)
        .store()
        .await?;
    let target = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    assert_ne!(caller_component.id, target.id);
    let recorded_revision = target.revision;
    let caller_id = agent_id!("GolemHostApi", "target-revision-replay");
    let caller = executor
        .start_agent(&caller_component.id, caller_id.clone())
        .await?;

    let parse = |agent_id: &'static str| {
        let executor = &executor;
        let caller_component = &caller_component;
        let caller_id = &caller_id;
        async move {
            executor
                .invoke_and_await_agent(
                    caller_component,
                    caller_id,
                    "parse_agent_id_result",
                    data_value!(agent_id),
                )
                .await?
                .into_typed::<Result<String, String>>()
        }
    };
    let remote = parse("RustParent(\"alice\")").await?;
    let remote = remote.expect("the RustParent id parses");
    assert!(
        remote.starts_with("RustParent ") && remote.contains("alice"),
        "{remote}"
    );
    let oplog = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    assert_eq!(rpc_resolutions(&oplog).len(), 1, "a remote type resolves");
    let local = parse("GolemHostApi(\"bob\")").await?;
    let local = local.expect("the local id parses");
    assert!(
        local.starts_with("GolemHostApi ") && local.contains("bob"),
        "{local}"
    );
    let oplog = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    assert_eq!(
        rpc_resolutions(&oplog).len(),
        1,
        "a type of the caller resolves without a resolution"
    );
    let called = executor
        .invoke_and_await_agent(
            &caller_component,
            &caller_id,
            "outbound_phantom_agent_rpc_invoke_and_await_result",
            data_value!(
                "RustParent",
                "carol",
                uuid::Uuid::new_v4(),
                "inspect_missing_rpc_type"
            ),
        )
        .await?
        .into_typed::<Result<(), String>>()?;
    assert_eq!(called, Ok(()));

    let oplog = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    assert_no_reflection_lookup(&oplog);
    let recorded = rpc_resolutions(&oplog);
    assert_eq!(recorded.len(), 2, "{recorded:?}");
    for (_, response) in &recorded {
        assert!(
            response.contains(&target.id.0.to_string()) && !response.contains("RustChild"),
            "the End records only the target implementer: {response}"
        );
    }

    // Only the target changes: its new revision has no `RustParent`, while the caller keeps its
    // revision.
    let updated = executor
        .update_component(&target.id, &host_api_tests.wasm_name)
        .await?;
    assert_ne!(updated.revision, recorded_revision);
    drop(executor);
    events.lock().unwrap().clear();
    if outage {
        *metadata_outage.provider.lock().unwrap() = Some(target.id);
        metadata_outage
            .failures_remaining
            .store(1, Ordering::SeqCst);
    }

    let executor = start_with_overrides(deps, &context, overrides).await?;
    // The new invocation replays the history first, then resolves a type that no revision
    // declares.
    let after_update = executor
        .invoke_and_await_agent(
            &caller_component,
            &caller_id,
            "parse_agent_id_result",
            data_value!("MissingReflectedType(\"x\")"),
        )
        .await?
        .into_typed::<Result<String, String>>()?;
    assert!(
        after_update
            .as_ref()
            .is_err_and(|error| error.contains("Agent type not found")),
        "{after_update:?}"
    );
    if outage {
        assert_eq!(
            metadata_outage.failures_remaining.load(Ordering::SeqCst),
            0,
            "replay reads the pinned target metadata"
        );
    }
    let trace = events.lock().unwrap().clone();
    assert!(
        trace.contains(&ComponentTraceEvent::Metadata(
            target.id,
            Some(recorded_revision)
        )),
        "replay reads the recorded target revision: {trace:?}"
    );
    assert!(
        !trace.iter().any(|event| matches!(event,
            ComponentTraceEvent::Metadata(id, Some(revision))
                if *id == target.id && *revision != recorded_revision)),
        "replay never pins another target revision: {trace:?}"
    );
    assert_eq!(
        trace
            .iter()
            .filter(|event| **event == ComponentTraceEvent::Discovery)
            .count(),
        1,
        "only the fresh parse asks discovery: {trace:?}"
    );

    let oplog = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    assert_no_reflection_lookup(&oplog);
    let resolutions = rpc_resolutions(&oplog);
    assert_eq!(resolutions.len(), 3, "{resolutions:?}");
    assert_eq!(resolutions[..2], recorded[..]);
    assert!(
        !resolutions[2].1.contains(&target.id.0.to_string()),
        "the fresh parse resolves to no implementer: {:?}",
        resolutions[2]
    );
    Ok(())
}

/// Rewrites a recorded `WasmRpc.create` rejection into the record formats that store no
/// validation outcome, and checks which rejection text each format returns. A newly recorded
/// rejection keeps only the redacted text, live and on replay. A full-schema `Start`, as 1.6.4
/// and 1.6.5 executors write it, and a compact `End` without a validation outcome return the
/// detailed text that those executors returned.
#[test]
#[timeout("5m")]
#[tracing::instrument]
async fn rpc_constructor_rejection_text_follows_its_record_format(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    use golem_common::model::oplog::host_functions::HostFunctionName;
    use golem_common::model::oplog::{
        HostResponse, HostResponseGolemRpcAgentTypeImplementer, OplogEntry, OplogPayload,
    };
    use golem_common::serialization::{deserialize, serialize};

    // The guest returns the `Debug` form of the error, which escapes the quotes of the field name.
    const REDACTED: &str = "Invalid constructor input: invalid input parameter value at $.field(";
    const DETAILED: &str =
        "Invalid constructor input: invalid input parameter value: shape mismatch";

    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_rpc_rust)
        .store()
        .await?;
    let caller_id = agent_id!("RustParent", "mistyped-constructor");
    let caller = executor
        .start_agent(&component.id, caller_id.clone())
        .await?;
    let key = IdempotencyKey::fresh();
    let live = executor
        .invoke_and_await_agent_with_key(
            &component,
            &caller_id,
            &key,
            "inspect_mistyped_rpc_constructor",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;
    assert!(
        live.contains(REDACTED) && !live.contains("shape mismatch"),
        "{live}"
    );
    let oplog = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    let resolutions = rpc_resolutions(&oplog);
    assert_eq!(resolutions.len(), 1, "{resolutions:?}");
    assert!(
        resolutions[0].1.contains("$.field(") && !resolutions[0].1.contains("shape mismatch"),
        "the End records only the redacted rejection: {:?}",
        resolutions[0]
    );
    drop(executor);

    // A fresh invocation after the restart reconstructs the caller first. Replay of the recorded
    // rejection must return the redacted text without discovery, or it diverges from the
    // recorded result.
    let events = Arc::new(Mutex::new(Vec::new()));
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_component_service: Some(Arc::new({
                let events = events.clone();
                move |inner| {
                    Arc::new(TracingComponentService {
                        inner,
                        events: events.clone(),
                        outage: None,
                    })
                }
            })),
            ..Default::default()
        },
    )
    .await?;
    let fresh = executor
        .invoke_and_await_agent(
            &component,
            &caller_id,
            "inspect_mistyped_rpc_constructor",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;
    assert_eq!(fresh, live);
    assert_eq!(
        events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| **event == ComponentTraceEvent::Discovery)
            .count(),
        1,
        "only the fresh resolution asks discovery"
    );
    let oplog = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    let replayed_resolutions = rpc_resolutions(&oplog);
    assert_eq!(replayed_resolutions.len(), 2, "{replayed_resolutions:?}");
    assert_eq!(replayed_resolutions[0], resolutions[0]);
    // The recorded result of the first invocation stays the same.
    let again = executor
        .invoke_and_await_agent_with_key(
            &component,
            &caller_id,
            &key,
            "inspect_mistyped_rpc_constructor",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;
    assert_eq!(again, live);
    drop(executor);

    let owned = OwnedAgentId::new(context.default_environment_id, &caller);
    let raw = golem_worker_executor_test_utils::agent_oplog_entries(deps, &context, &owned).await?;
    let start_position = raw
        .iter()
        .position(|(_, entry)| {
            matches!(
                deserialize::<OplogEntry>(entry),
                Ok(OplogEntry::Start {
                    function_name: HostFunctionName::GolemRpcWasmRpcResolveAgentType,
                    ..
                })
            )
        })
        .expect("the history records a resolution");
    let start_index = raw[start_position].0;
    let end_position = raw
        .iter()
        .position(|(_, entry)| {
            matches!(
                deserialize::<OplogEntry>(entry),
                Ok(OplogEntry::End { start_index: index, .. }) if u64::from(index) == start_index
            )
        })
        .expect("the resolution is complete");
    let OplogEntry::End {
        timestamp,
        start_index: end_start,
        response: Some(OplogPayload::SerializedInline { bytes, .. }),
        forced_commit,
        span_finished,
        span_attributes,
    } = deserialize::<OplogEntry>(&raw[end_position].1).map_err(anyhow::Error::msg)?
    else {
        panic!("the resolution End holds its response inline");
    };
    let HostResponse::GolemRpcInvalidConstructor(rejected) =
        deserialize::<HostResponse>(&bytes).map_err(anyhow::Error::msg)?
    else {
        panic!("the resolution End records the rejection");
    };

    // A full-schema `Start` that a crash left without its `End`.
    let mut full_schema = raw[..=start_position].to_vec();
    let mut legacy_start =
        deserialize::<OplogEntry>(&full_schema[start_position].1).map_err(anyhow::Error::msg)?;
    let OplogEntry::Start { function_name, .. } = &mut legacy_start else {
        unreachable!("the position holds a Start");
    };
    *function_name = HostFunctionName::GolemAgentGetAgentType;
    full_schema[start_position].1 = serialize(&legacy_start).map_err(anyhow::Error::msg)?;

    // A compact `End` that records the implementer and no validation outcome, before the
    // invocation finished.
    let mut compact = raw[..=end_position].to_vec();
    compact[end_position].1 = serialize(&OplogEntry::End {
        timestamp,
        start_index: end_start,
        response: Some(OplogPayload::Inline(Box::new(
            HostResponse::GolemRpcAgentTypeImplementer(HostResponseGolemRpcAgentTypeImplementer {
                result: Ok(Some(rejected.implemented_by.clone())),
            }),
        ))),
        forced_commit,
        span_finished,
        span_attributes,
    })
    .map_err(anyhow::Error::msg)?;

    for (history, full_schema_start) in [(full_schema, true), (compact, false)] {
        let mut restored = TestContext::new(last_unique_id);
        restored.account_id = context.account_id;
        restored.application_id = context.application_id;
        restored.default_environment_id = context.default_environment_id;
        golem_worker_executor_test_utils::restore_agent_oplog(deps, &restored, &owned, &history)
            .await?;
        let executor = start(deps, &restored).await?;
        let component: ComponentDto = executor
            .store_component_with_id(
                &std::path::Path::new("../test-components")
                    .join(format!("{}.wasm", agent_rpc_rust.wasm_name)),
                &component.component_name.0,
                &component.id,
                component.metadata.agent_type_provision_configs().clone(),
                &context.default_environment_id,
            )
            .await?
            .into();
        let recovered = executor
            .invoke_and_await_agent_with_key(
                &component,
                &caller_id,
                &key,
                "inspect_mistyped_rpc_constructor",
                data_value!(),
            )
            .await?
            .into_typed::<String>()?;
        assert!(
            recovered.contains(DETAILED) && !recovered.contains(REDACTED),
            "full-schema Start: {full_schema_start}: {recovered}"
        );
        let oplog = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
        if full_schema_start {
            let legacy = resolutions_named(&oplog, LEGACY_RPC_RESOLVE);
            assert_eq!(legacy.len(), 1, "{legacy:?}");
            assert!(
                legacy[0].1.contains("RustChild") && !legacy[0].1.contains("shape mismatch"),
                "the full-schema Start completes with the schema: {legacy:?}"
            );
        } else {
            assert_eq!(rpc_resolutions(&oplog).len(), 1);
        }
        drop(executor);

        // Cold replay returns the same detailed text, or it diverges from the recorded result.
        let executor = start(deps, &restored).await?;
        let replayed = executor
            .invoke_and_await_agent_with_key(
                &component,
                &caller_id,
                &key,
                "inspect_mistyped_rpc_constructor",
                data_value!(),
            )
            .await?
            .into_typed::<String>()?;
        assert_eq!(replayed, recovered);
        let fresh = executor
            .invoke_and_await_agent(
                &component,
                &caller_id,
                "inspect_mistyped_rpc_constructor",
                data_value!(),
            )
            .await?
            .into_typed::<String>()?;
        assert!(
            fresh.contains(REDACTED),
            "a new resolution records the redacted text: {fresh}"
        );
    }
    Ok(())
}
