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
use crate::rpc::guest_invocation_handles::RpcCallOutcome;
use anyhow::anyhow;
use async_trait::async_trait;
use axum::Router;
use axum::routing::post;
use futures::{SinkExt, StreamExt};
use golem_api_grpc::invocation_session_protocol::InvocationSessionState;
use golem_api_grpc::proto::golem::worker::{
    AwaitedRpcRelayRequest, InputStreamItem, InvocationAccepted, InvocationContext,
    InvocationFailureKind, InvocationRequest, InvocationResponse, InvocationStart, LogEvent,
    ResumeAttach, ResumeOperation, StreamCursor, StreamDirection, StreamEnd,
    StreamInvocationIdentity, StreamTerminalAuthor, awaited_rpc_relay_request,
    awaited_rpc_relay_response, input_stream_item, invocation_request, invocation_response,
    invocation_session_completion, invocation_session_result, log_event, stream_terminal,
};
use golem_api_grpc::proto::golem::workerexecutor::v1::{
    ForkStreamSlotRequest, ReadStreamSlotRequest, StreamSlotReadAdmission,
    fork_stream_slot_response, read_stream_slot_response, stream_slot_item,
};
use golem_common::model::account::AccountId;
use golem_common::model::agent::{
    AgentTypeName, ParsedAgentKey, RevertToOplogIndex, RevertWorkerTarget,
};
use golem_common::model::caller::Caller;
use golem_common::model::card::{AgentResourcePattern, AgentVerb};
use golem_common::model::component::{ComponentDto, ComponentId};
use golem_common::model::durable_stream::{
    AttachmentId, AttemptId, ResumeAttemptDescriptor, SessionStreamRole,
    StreamAttachmentFinalizationReason, StreamEndpointSide, StreamError, StreamId,
    StreamItemsPayload, StreamItemsRecord, StreamRecordReference, StreamResumeOperation,
    StreamSessionKey, StreamSessionRecord, StreamTerminal,
    StreamTerminalAuthor as RecordedTerminalAuthor, StreamTerminalOrigin, StreamTerminalRecord,
};
use golem_common::model::environment::EnvironmentId;
use golem_common::model::invocation_context::SpanId;
use golem_common::model::oplog::host_functions::HostFunctionName;
use golem_common::model::oplog::payload::HostRequestGolemRpcInvoke;
use golem_common::model::oplog::payload::HostResponseGolemRpcResolvedAgentType;
use golem_common::model::oplog::{
    AwaitedRpcRecord, HostResponse, OplogEntry, OplogIndex, PublicAgentInvocation,
    PublicOplogEntry, PublicOplogEntryWithIndex, PublicParentInvocation, PublicParentInvocationId,
    PublicSpanOutcome,
};
use golem_common::model::{
    AgentEvent, AgentFingerprint, AgentId, AgentStatus, IdempotencyKey, InvocationId,
    InvocationRequestKey, OwnedAgentId, OwnedInvocationId, PromiseId,
};
use golem_common::schema::schema_value::ResultValuePayload;
use golem_common::schema::{FromSchema, IntoSchema, SchemaValue, TypedSchemaValue};
use golem_common::{agent_key, data_value};
use golem_schema::proto::golem::schema::{
    OptionValue, RecordValue, SchemaValue as ProtoSchemaValue, schema_value,
};
use golem_service_base::error::worker_executor::WorkerExecutorError;
use golem_service_base::model::auth::AuthCtx;
use golem_service_support::retriable_error::is_grpc_message_size_limit;
use golem_test_framework::dsl::invocation_error::InvocationErrorExt;
use golem_test_framework::dsl::{
    AgentResult, CALL_TIMEOUT, GATE_TIMEOUT, OutputLedger, SETTLE_TIMEOUT, TestDsl, within,
};
use golem_test_framework::local_http::LocalHttpServer;
use golem_test_framework::oplog::{Calls, Count, OplogRules, OplogView, Terminals};
use golem_worker_executor::model::ExecutionStatus;
use golem_worker_executor::services::HasOplog;
use golem_worker_executor::services::direct_invocation_auth::{
    DirectInvocationAuthService, EnvironmentOwnerAccountId,
};
use golem_worker_executor::services::golem_config::{GolemConfig, SnapshotPolicy};
use golem_worker_executor::services::oplog::TEST_READ;
use golem_worker_executor::services::rpc::{Rpc, RpcError};
use golem_worker_executor::worker::EvictionClass;
use golem_worker_executor_test_utils::{
    DecoratedRpc, ExecutorTest, LastUniqueId, PrecompiledComponent, RecordingRpc,
    RemoteRpcEvidence, RpcCheckpoint, RpcDecorator, StoredOplogView, Teardown, TestContext,
    TestExecutorOverrides, TestWorkerExecutor, WorkerExecutorTestDependencies, start,
    start_with_concurrent_agent_limit_and_overrides, start_with_overrides,
};
use golem_worker_executor_test_utils::{
    InvocationError, InvocationSession, InvocationSessionResultExt, SessionTerminal, id_target,
    resume_attach, stream_reference,
};
use golem_worker_executor_test_utils::{assert_worker_error, callers};
use pretty_assertions::assert_eq;
use prost::Message;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use test_r::{inherit_test_dep, test, timeout};
use tokio::sync::mpsc::{self, UnboundedReceiver};
use tokio_stream::wrappers::ReceiverStream;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::Instrument;

mod create_crash_window;
mod gc_timed_cleanup;
pub(crate) mod guest_invocation_handles;
mod held_response_restart;
mod hint_before_rpc_start;
mod input_gc;
mod interrupted_open_input_session;
mod invocation_result;
mod kept_handle_deleting_child;
mod replay_barrier_probe;
mod task_updates;
mod transient_remote_failures;
mod type_resolution;
mod wake_rpc_waiters;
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

/// How long a caller whose RPC waits may take to suspend and unload.
const SUSPEND_UNLOAD_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a resumed or replayed invocation may take to return its result.
const RESULT_TIMEOUT: Duration = Duration::from_secs(45);
/// How long an agent may take to recover and finish after an autonomous resume.
const RECOVERY_TIMEOUT: Duration = Duration::from_secs(60);
/// How long an unloaded agent may take to be loaded again by its own wake-up.
const RELOAD_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a short step, such as an interrupt or a first stream frame, may take.
const SHORT_TIMEOUT: Duration = Duration::from_secs(5);
/// The pause between two polls of an agent, oplog or counter condition.
const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Suspends an RPC caller after 1 s and resumes it after 3 s, checking every 100 ms.
fn fast_rpc_suspension(config: &mut GolemConfig) {
    config.suspend.rpc_suspend_after = Duration::from_secs(1);
    config.suspend.rpc_poll_after = Duration::from_secs(3);
    config.suspend.wait_suspend_check_interval = Duration::from_millis(100);
}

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
        TestExecutorOverrides::configured(|config| {
            config.grpc.max_message_size = 1024;
        }),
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
        // The oversized frame fails with the transport's own size-limit error.
        assert_eq!(
            status.code(),
            if compressed {
                tonic::Code::ResourceExhausted
            } else {
                tonic::Code::OutOfRange
            },
            "compressed: {compressed}"
        );
        assert!(
            is_grpc_message_size_limit(&status),
            "expected the original gRPC size-limit error, got {status}"
        );
        assert!(
            status.message().contains("1024"),
            "the error names the configured limit: {status}"
        );
    }

    // A decodable but invalid opening frame is rejected without waiting for request EOF.
    let (request_tx, request_rx) = mpsc::channel(1);
    request_tx.send(InvocationRequest::default()).await?;
    let mut responses = client
        .clone()
        .invoke_agent_session(ReceiverStream::new(request_rx))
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        fixture,
        TestExecutorOverrides::configured(fast_rpc_suspension),
    )
    .await?;
    let target_id = agent_key!("RpcBlockingCounter", "unobserved-target");
    executor
        .start_agent(&component.id, target_id.clone())
        .await?;
    let promise = executor
        .invoke_and_await_typed::<PromiseId>(
            &component,
            &target_id,
            "create_promise",
            data_value!(),
        )
        .await?;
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
        unloaded = executor.wait_for_suspended_unload(&caller, SUSPEND_UNLOAD_TIMEOUT) => unloaded?,
    }
    executor
        .complete_promise(&executor.context.default_environment_id, &promise, vec![])
        .await?;
    let value = within(RESULT_TIMEOUT, "the resumed caller's result", invocation)
        .await??
        .into_typed::<u64>()?;

    // The caller resumed in a new instance and returned the target's counter.
    assert_eq!(value, 7);
    assert!(
        executor.instance_load_count(&caller.agent_id) > loads,
        "the caller was loaded again after its suspension"
    );
    // The target and the caller still answer with their state.
    let count = executor
        .invoke_and_await_typed::<u64>(&component, &target_id, "get_value", data_value!())
        .await?;
    assert_eq!(count, 7);
    let name = executor
        .invoke_and_await_typed::<String>(&component, &caller_id, "name", data_value!())
        .await?;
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
        wrap_rpc: Some(Arc::new(RecordingRpc::new("spin", attempts.clone())).wrap_rpc()),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides).await?;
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
    let prefix = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;

    // The call was denied locally: the guest got the denial case, the call's Start has its End,
    // and nothing was dispatched.
    assert!(
        matches!(first.value(), Some(SchemaValue::Variant(value)) if value.case == 1),
        "{first:?}"
    );
    let start = prefix
        .starts_of("golem::rpc::wasm-rpc::invoke_and_await")
        .first()
        .expect("invocation denial, not activation denial")
        .oplog_index;
    assert!(
        !prefix.call(start).ends.is_empty(),
        "the denied call has its End"
    );
    assert!(attempts.lock().unwrap().is_empty());

    let executor = executor.restart(Teardown::Drop).await?;
    // A new invocation reconstructs the old denial instead of returning a cached result.
    let second = within(
        SETTLE_TIMEOUT,
        "the invocation after the restart",
        executor.invoke_and_await_agent(
            &component,
            &caller_id,
            "try_ephemeral_call",
            data_value!(),
        ),
    )
    .await??;
    assert_eq!(second.value(), first.value());
    assert!(
        attempts.lock().unwrap().is_empty(),
        "the replayed denial dispatches nothing"
    );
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
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let overrides = TestExecutorOverrides {
        wrap_rpc: Some(
            Arc::new(RecordingRpc::new(
                "method-that-does-not-exist",
                attempts.clone(),
            ))
            .wrap_rpc(),
        ),
        ..Default::default()
    };
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(deps, last_unique_id, fixture, overrides).await?;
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

    let executor = executor.restart(Teardown::Drop).await?;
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
        wrap_rpc: Some(Arc::new(RecordingRpc::new("spin", attempts.clone())).wrap_rpc()),
        ..Default::default()
    };
    let executor = start_with_overrides(deps, &context, overrides).await?;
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
    let invocation = executor.spawn_invoke_and_await_with_key(
        &component,
        &caller_id,
        &key,
        method,
        data_value!(),
    );
    within(
        SETTLE_TIMEOUT,
        "the committed denial Start",
        gate.committed(),
    )
    .await?;

    let prefix = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    let start = *prefix
        .starts_of("golem::rpc::wasm-rpc::invoke_and_await")
        .first()
        .expect("invocation denial, not activation denial");
    let PublicOplogEntry::Start(start_entry) = &start.entry else {
        unreachable!()
    };
    let span_id = start_entry
        .span_started
        .as_ref()
        .map(|span| span.span_id.clone());
    let start_index = start.oplog_index;

    // The crash prefix holds the denial's Start, with its span, and no End; nothing was
    // dispatched.
    assert!(
        span_id.is_some(),
        "the RPC Start must embed its invocation span"
    );
    assert!(
        prefix.call(start_index).ends.is_empty(),
        "the prefix ends before the denial's End"
    );
    assert!(attempts.lock().unwrap().is_empty());

    gate.abort_return();
    invocation.abort();
    let _ = invocation.await;
    drop(gate);

    let executor = executor.restart(Teardown::Drop).await?;
    let denied = within(
        SETTLE_TIMEOUT,
        "the recovered denial",
        executor.invoke_and_await_agent_with_key(
            &component,
            &caller_id,
            &key,
            method,
            data_value!(),
        ),
    )
    .await??;
    let recovered = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;

    // Recovery completed the recorded Start with the denial, closed the same span as denied,
    // and dispatched nothing.
    assert!(
        matches!(denied.value(), Some(SchemaValue::Variant(value)) if value.case == 1),
        "{denied:?}"
    );
    let ends = recovered.call(start_index).ends;
    let PublicOplogEntry::End(terminal) = &ends
        .first()
        .expect("the recorded denial must be completed")
        .entry
    else {
        unreachable!()
    };
    assert_eq!(
        terminal
            .span_finished
            .as_ref()
            .map(|span| span.span_id.clone()),
        span_id,
        "the End closes the span the Start opened"
    );
    if let Some(span) = &terminal.span_finished {
        assert_eq!(span.outcome, PublicSpanOutcome::Denied);
    }
    assert_eq!(ends.len(), 1, "the recovered Start has one End");
    assert!(attempts.lock().unwrap().is_empty());

    // A second restart replays the completed denial without dispatching or another End.
    let executor = executor.restart(Teardown::Drop).await?;
    let replayed = executor
        .invoke_and_await_agent(&component, &caller_id, method, data_value!())
        .await?;
    let replayed_oplog = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    assert_eq!(replayed.value(), denied.value());
    assert!(
        attempts.lock().unwrap().is_empty(),
        "neither incomplete nor completed denial replay may dispatch RPC"
    );
    assert_eq!(
        replayed_oplog.call(start_index).ends.len(),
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
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let overrides = TestExecutorOverrides {
            wrap_rpc: Some(Arc::new(RecordingRpc::new("inc_by", attempts.clone())).wrap_rpc()),
            ..Default::default()
        };
        let ExecutorTest {
            executor,
            component,
            ..
        } = ExecutorTest::start_with_overrides(deps, last_unique_id, fixture, overrides).await?;
        let caller_id = agent_key!("CancelTester", "sync-prefix-caller");
        let caller = executor
            .start_agent(&component.id, caller_id.clone())
            .await?;
        let key = IdempotencyKey::fresh();
        let mut gate = executor
            .gate_next_rpc_commit(&caller.agent_id, checkpoint)
            .await;
        let invocation = executor.spawn_invoke_and_await_with_key(
            &component,
            &caller_id,
            &key,
            "grow_memory_before_rpc_activation",
            data_value!("sync-prefix-target"),
        );
        within(
            SETTLE_TIMEOUT,
            format!("the committed {checkpoint:?}"),
            gate.committed(),
        )
        .await?;
        let prefix = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
        let starts = prefix.starts_of("golem::rpc::wasm-rpc::invoke_and_await");

        // The crash prefix holds the RPC's Start with its span, and its End only when the
        // crash comes after it.
        assert_eq!(starts.len(), 1, "{checkpoint:?}");
        let start = starts[0].oplog_index;
        let invocation_span = match &starts[0].entry {
            PublicOplogEntry::Start(entry) => {
                entry.span_started.as_ref().map(|span| span.span_id.clone())
            }
            _ => None,
        }
        .expect("the RPC Start must embed its invocation span");
        assert_eq!(
            prefix.call(start).ends.len(),
            usize::from(checkpoint == RpcCheckpoint::End),
            "{checkpoint:?}"
        );
        let attempts_before = attempts.lock().unwrap().clone();
        gate.abort_return();
        invocation.abort();
        let _ = invocation.await;
        drop(gate);

        let executor = executor.restart(Teardown::Drop).await?;
        within(
            SETTLE_TIMEOUT,
            format!("the recovered invocation after the {checkpoint:?} crash"),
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
            .invoke_and_await_typed::<u64>(
                &component,
                &agent_key!("RpcCounter", "sync-prefix-target"),
                "get_value",
                data_value!(),
            )
            .await?;
        let recovered = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;

        // The target counted the call once, and the RPC was dispatched once with a key.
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
        // Recovery kept the one Start and gave it one End that closes its span.
        assert_eq!(
            recovered
                .starts_of("golem::rpc::wasm-rpc::invoke_and_await")
                .len(),
            1,
            "{checkpoint:?}"
        );
        let ends = recovered.call(start).ends;
        assert_eq!(ends.len(), 1, "{checkpoint:?}");
        assert!(
            matches!(&ends[0].entry,
                PublicOplogEntry::End(end)
                    if end.span_finished.as_ref().is_some_and(|span| span.span_id == invocation_span)
            ),
            "the End closes the invocation span ({checkpoint:?})"
        );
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
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let recorded_attempts = attempts.clone();
    let type_lookups = Arc::new(Mutex::new(Vec::new()));
    let recorded_type_lookups = type_lookups.clone();
    let overrides = TestExecutorOverrides {
        wrap_component_service: Some(Arc::new(move |inner| {
            Arc::new(type_resolution::TypeResolutionComponents {
                inner,
                lookups: recorded_type_lookups.clone(),
            })
        })),
        configure: Some(Arc::new(move |config| {
            // A slow call must not suspend a caller that is expected to stay loaded.
            config.suspend.rpc_suspend_after = Duration::from_secs(if suspend { 2 } else { 600 });
            config.suspend.rpc_poll_after = Duration::from_secs(1);
        })),
        wrap_rpc: Some(
            Arc::new(RecordingRpc::new(
                "inc_after_promise",
                recorded_attempts.clone(),
            ))
            .wrap_rpc(),
        ),
        ..Default::default()
    };
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(deps, last_unique_id, fixture, overrides).await?;
    let provider = executor
        .component_dep(&executor.context.default_environment_id, fixture)
        .name("rpc-resolution-provider")
        .unique()
        .store()
        .await?;
    // The discovery wrapper prefers the newest revision. Keep the provider ahead of the caller
    // so both deployments can declare these types without sharing a component identity.
    let provider = executor
        .update_component(&provider.id, &fixture.wasm_name)
        .await?;
    assert_ne!(provider.id, component.id);
    let target_name = "raw-rpc-target";
    let target_id = agent_key!("RpcBlockingCounter", target_name);
    let target = executor
        .start_agent(&provider.id, target_id.clone())
        .await?;
    let promise = executor
        .invoke_and_await_typed::<PromiseId>(&provider, &target_id, "create_promise", data_value!())
        .await?;
    if !suspend {
        executor
            .complete_promise(&executor.context.default_environment_id, &promise, vec![])
            .await?;
    }

    let caller_id = agent_key!("CancelTester", "raw-rpc-caller");
    let caller = executor
        .start_agent(&component.id, caller_id.clone())
        .await?;
    let mut invocation = executor.spawn_invoke_and_await(
        &component,
        &caller_id,
        "await_counter",
        data_value!(target_name, promise.clone()),
    );

    if suspend {
        executor
            .wait_for_status(&caller, AgentStatus::Suspended, SETTLE_TIMEOUT)
            .await?;
        let prefix = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
        eprintln!("Pending caller:");
        print_rpc_memory_oplog(&prefix);
        // The suspended caller recorded the RPC's Start and no End.
        let starts = prefix.starts_of("golem::rpc::wasm-rpc::invoke_and_await");
        assert_eq!(starts.len(), 1);
        assert!(prefix.call(starts[0].oplog_index).ends.is_empty());
        executor
            .complete_promise(&executor.context.default_environment_id, &promise, vec![])
            .await?;
    }

    let result = within(RESULT_TIMEOUT, "the caller's result", &mut invocation).await;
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
        .invoke_and_await_typed::<u64>(&provider, &target_id, "get_value", data_value!())
        .await?;

    // The target ran the call once, and every attempt carried the same key.
    assert_eq!(
        count, 7,
        "target must execute exactly once even if caller hangs"
    );
    assert_eq!(target_oplog.method_starts("inc_after_promise").len(), 1);
    {
        let attempts = attempts.lock().unwrap();
        assert!(!attempts.is_empty());
        assert!(attempts[0].is_some());
        assert!(attempts.iter().all(|key| key == &attempts[0]));
    }
    // The caller returned the count; only a suspended caller recorded a Suspend.
    let value = result
        .map_err(|_| anyhow!("caller did not return (suspend={suspend})"))???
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

        let resolution = caller_oplog.starts_of("golem::rpc::wasm-rpc::resolve-agent-type");
        assert_eq!(resolution.len(), 1);
        assert!(
            caller_oplog
                .starts_of("golem::agent::get_agent_type")
                .is_empty(),
            "typed RPC must not record a reflection call"
        );
        let recorded = caller_oplog
            .call(resolution[0].oplog_index)
            .end_response::<HostResponseGolemRpcResolvedAgentType>()?
            .result
            .map_err(anyhow::Error::msg)?
            .expect("target type exists");
        assert_eq!(
            recorded.agent_type_name,
            AgentTypeName("RpcBlockingCounter".into())
        );
        assert_eq!(recorded.implemented_by.component_id, provider.id);
        assert_eq!(
            recorded.implemented_by.component_revision,
            provider.revision
        );

        // Redeploy without changing the caller's revision. Completed resolution must keep
        // the old selection, while the new invocation resolves the new deployment.
        let updated = executor
            .update_component(&provider.id, &fixture.wasm_name)
            .await?;
        let executor = executor.restart(Teardown::Drop).await?;
        type_lookups.lock().unwrap().clear();
        // A fresh invocation forces reconstruction rather than returning a stored result.
        // Address the caller by ID to exclude keyed ingress discovery from the trace.
        let result = within(
            RESULT_TIMEOUT,
            "the fresh invocation on the restarted executor",
            executor.invoke_and_await_agent_by_id(
                &component,
                &caller,
                None,
                "await_counter",
                data_value!(target_name, promise),
            ),
        )
        .await;
        let value = result
            .map_err(|_| anyhow!("completed caller history did not replay"))??
            .into_typed::<u64>()?;
        {
            use type_resolution::TypeResolutionLookup;
            let lookups = type_lookups.lock().unwrap();
            assert_eq!(
                lookups
                    .iter()
                    .filter(|lookup| matches!(lookup, TypeResolutionLookup::Discovery))
                    .count(),
                1,
                "only the fresh invocation may discover the deployed type: {lookups:?}"
            );
            let fresh_discovery = lookups
                .iter()
                .position(|lookup| matches!(lookup, TypeResolutionLookup::Discovery))
                .expect("the fresh invocation resolves the current deployment");
            let historical_revisions: Vec<_> = lookups[..fresh_discovery]
                .iter()
                .filter_map(|lookup| match lookup {
                    TypeResolutionLookup::Metadata(id, revision) if *id == provider.id => {
                        Some(*revision)
                    }
                    _ => None,
                })
                .collect();
            assert!(
                !historical_revisions.is_empty(),
                "RPC replay must read provider metadata independently of caller acquisition: {lookups:?}"
            );
            assert!(
                historical_revisions
                    .iter()
                    .all(|revision| *revision == Some(provider.revision)),
                "reconstruction must load the recorded revision before fresh discovery: {lookups:?}"
            );
        }
        let oplog = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
        eprintln!("Caller after fresh invocation on restarted executor:");
        print_rpc_memory_oplog(&oplog);
        eprintln!("RPC attempts after restart: {:?}", attempts.lock().unwrap());
        let count = executor
            .invoke_and_await_typed::<u64>(&provider, &target_id, "get_value", data_value!())
            .await?;

        // The replayed history dispatched only the fresh call, and kept its span identities.
        assert_eq!(value, 14);
        assert_eq!(
            attempts.lock().unwrap().len(),
            attempts_before + 1,
            "only the fresh invocation dispatches"
        );
        assert_eq!(
            count, 14,
            "replaying the completed call must not repeat its effect"
        );
        let resolutions = oplog.starts_of("golem::rpc::wasm-rpc::resolve-agent-type");
        assert_eq!(
            resolutions.len(),
            2,
            "completed replay must not record another resolution"
        );
        let fresh = oplog
            .call(resolutions[1].oplog_index)
            .end_response::<HostResponseGolemRpcResolvedAgentType>()?
            .result
            .map_err(anyhow::Error::msg)?
            .expect("target type still exists");
        assert_eq!(fresh.implemented_by.component_revision, updated.revision);
        assert_ne!(
            fresh.implemented_by.component_revision,
            recorded.implemented_by.component_revision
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

fn converted_rpc_span_ids(oplog: &[PublicOplogEntryWithIndex]) -> Vec<SpanId> {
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
        span_ids.iter().collect::<HashSet<_>>().len(),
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

    for upsert in oplog.starts_of("golem::rpc::wasm-rpc::upsert") {
        let call = oplog.call(upsert.oplog_index);
        assert!(
            matches!(call.ends.first().map(|end| &end.entry),
                Some(PublicOplogEntry::End(end)) if end.span_finished.is_none()),
            "connection creation must leave its lifetime span open for resource cleanup"
        );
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, fixture).await?;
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
    let boundary_matches = oplog.windows(4).any(|entries| {
        matches!(&entries[0].entry, PublicOplogEntry::Start(start)
            if start.function_name == "golem::rpc::wasm-rpc::upsert")
            && matches!(&entries[1].entry, PublicOplogEntry::End(end)
                if end.start_index == entries[0].oplog_index)
            && matches!(&entries[2].entry, PublicOplogEntry::CompletionDelivered(delivered)
                if delivered.start_index == entries[0].oplog_index)
            && matches!(&entries[3].entry, PublicOplogEntry::Error(error)
                if error.error == "Out of memory")
    });
    eprintln!("Before restart: result={result:?}, injected={triggered}");
    print_rpc_memory_oplog(&oplog);

    let executor = executor.restart(Teardown::Drop).await?;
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

    // The injected OOM hit right after the RPC connection was created.
    assert_eq!(triggered, inject_oom, "the OOM was injected: {inject_oom}");
    if inject_oom {
        assert!(
            boundary_matches,
            "OOM did not immediately follow RPC creation"
        );
    }
    // Both invocations succeeded, and the target counted the call once.
    result?;
    restarted?;
    let count = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_key!("RpcCounter", "memory-growth-target"),
            "get_value",
            data_value!(),
        )
        .await?;
    assert_eq!(count, 1, "the RPC ran once across the OOM and the restart");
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, fixture).await?;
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
    // The injected OOM hit right after the boundary, and the invocation still returned.
    if inject_oom {
        assert!(
            rpc_memory_boundary_matches(&oplog, boundary),
            "OOM did not immediately follow the RPC's {}",
            match boundary {
                RpcMemoryTestBoundary::Completion => "End",
                RpcMemoryTestBoundary::Delivery => "CompletionDelivered",
            }
        );
    }
    assert_eq!(triggered, inject_oom, "the OOM was injected: {inject_oom}");
    check_rpc_memory_result(result?, expected)?;

    let executor = executor.restart(Teardown::Drop).await?;
    let restarted = executor
        .invoke_and_await_agent_with_key(
            &component,
            &caller,
            &key,
            method,
            data_value!(target_name.clone()),
        )
        .await?;

    // The replayed invocation returns the same result, and the target counted the call once.
    check_rpc_memory_result(restarted, expected)?;
    let count = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_key!("RpcCounter", target_name),
            "get_value",
            data_value!(),
        )
        .await?;
    assert_eq!(count, 1, "the RPC ran once across the OOM and the restart");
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
    let rpc_start = oplog
        .starts_of("golem::rpc::wasm-rpc::invoke_and_await")
        .first()
        .map(|entry| entry.oplog_index);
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, fixture).await?;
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

    let executor = executor.restart(Teardown::Drop).await?;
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
        .invoke_and_await_typed::<u64>(
            &component,
            &agent_key!("RpcCounter", target_name.clone()),
            "get_value",
            data_value!(),
        )
        .await?;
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
        _component_id: ComponentId,
        _agent_type: Option<AgentTypeName>,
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
    // A start without an auth context or environment, which the protocol state would refuse.
    let invalid_start = InvocationStart {
        target: Some(id_target(&OwnedAgentId::new(
            context.default_environment_id,
            &AgentId::random_reserved(),
        ))),
        method_name: Some("run".to_string()),
        input: Some(SchemaValue::U8(1).try_into().map_err(anyhow::Error::msg)?),
        idempotency_key: Some(IdempotencyKey::fresh().into()),
        auth_ctx: None,
        caller: Some(callers::anonymous().into()),
        ..Default::default()
    };

    let mut session = executor.open_unvalidated_session(invalid_start).await?;
    let first = session.next().await?;

    assert!(
        matches!(first, Some(invocation_response::Response::Rejected(_))),
        "invalid invocation start must be rejected before acceptance, got {first:?}"
    );
    assert!(
        session.next().await?.is_none(),
        "the rejection ends the session"
    );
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;
    let agent_id = agent_key!("StreamingRpcTarget", "cancel-sibling-output");
    let worker_agent_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let metadata = executor.get_worker_metadata(&worker_agent_id).await?;
    let start = executor
        .invocation(&component, "produce_siblings")
        .on_agent(&worker_agent_id)
        .input(data_value!())?
        .with_request_key()
        .allow_streams()
        .fresh_attempt()
        .expect_fingerprint(metadata.fingerprint.0)
        .build()?;
    let mut session = executor.open_session(start).await?;
    session.accepted().await?;

    // Action: cancel the first sibling output once the result names it.
    let result = session.wait_for_result().await?;
    let output = result.first_output_stream()?;
    session
        .cancel_output(
            output.transport_stream_id,
            output.handle.as_ref().and_then(|handle| handle.stream_id),
            "consumer stopped reading",
        )
        .await?;
    let outcome = session.collect_with_output().await?;

    // Checks: a consumer that stops reading an output is a valid terminal of the session.
    assert!(
        outcome.terminal.is_success(),
        "output consumer cancellation must not fail the invocation: {:?}",
        outcome.terminal
    );
    assert!(outcome.complete, "the protocol state saw the whole session");
    Ok(())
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
    let ExecutorTest {
        mut executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, fixture).await?;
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
            .invoke_and_await_typed::<PromiseId>(
                &component,
                &agent,
                "create_output_gate",
                data_value!(),
            )
            .await?;
        let key = IdempotencyKey::fresh();
        let invocation = executor
            .invocation(&component, "observe_input_terminal")
            .on_agent(&worker)
            .idempotency_key(&key)
            .with_request_key()
            .allow_streams()
            .fresh_attempt()
            .expect_fingerprint(metadata.fingerprint.0)
            .input_record(vec![
                stream_reference(1),
                gate.to_value().try_into().map_err(anyhow::Error::msg)?,
            ])
            .build()?;
        let mut session = executor.open_unvalidated_session(invocation).await?;
        let accepted = session.accepted().await?;
        session.send_input(1, 0, SchemaValue::U32(17)).await?;
        let acknowledgment = session.next().await?.expect("input item acknowledgment");
        assert!(
            matches!(&acknowledgment,
                invocation_response::Response::InputAck(ack)
                    if ack.transport_stream_id == 1 && ack.highest_contiguous_sequence == 0
            ),
            "{acknowledgment:?}"
        );
        session.end_input(1, 1, terminal.clone()).await?;
        loop {
            let response = session
                .next()
                .await?
                .expect("input terminal acknowledgment");
            match response {
                invocation_response::Response::InputAck(ack)
                    if ack.highest_contiguous_sequence == 1 =>
                {
                    break;
                }
                invocation_response::Response::InputAck(_) => {}
                other => anyhow::bail!("terminal read escaped the promise gate: {other:?}"),
            }
        }
        let before =
            selected_stream_terminals(&executor.get_oplog(&worker, OplogIndex::INITIAL).await?);

        // The source selected the guest's terminal before the guest read it.
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].terminal, terminal);
        assert_eq!(before[0].authored_by, RecordedTerminalAuthor::Guest);
        assert_eq!(before[0].origin, StreamTerminalOrigin::Source);
        let history = executor
            .wait_for_oplog(
                &worker,
                SETTLE_TIMEOUT,
                "the consumer's item value",
                |history| {
                    stream_session_records(history)
                        .iter()
                        .any(|record| matches!(record, StreamSessionRecord::ConsumerItemValue(_)))
                },
            )
            .await?;
        assert!(
            !stream_session_records(&history)
                .iter()
                .any(|record| matches!(record, StreamSessionRecord::ConsumerTerminal(_))),
            "the guest has not read the terminal while the promise gate holds it"
        );
        if restart {
            // The selected terminal is durable, but the guest cannot read it before this crash.
            // Resume restarts the pending invocation, rather than looking up a failed result.
            drop(session);
            wait_for_detached_session(&executor, &worker, accepted.epoch).await?;
            executor = executor.restart(Teardown::Drop).await?;
            let resume = ResumeAttach {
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
            };
            session = executor.resume_unvalidated_session(resume).await?;
            let response = session.next().await?.expect("recovered input acceptance");
            assert!(
                matches!(response, invocation_response::Response::Accepted(_)),
                "{response:?}"
            );
        }
        executor
            .complete_promise(&executor.context.default_environment_id, &gate, Vec::new())
            .await?;
        let mut observed = None;
        let mut finished = false;
        while let Some(response) = session.next().await? {
            match response {
                invocation_response::Response::InputAck(_) => {}
                invocation_response::Response::Result(result) => {
                    let Some(invocation_session_result::Result::MethodResult(value)) =
                        result.result
                    else {
                        anyhow::bail!("missing terminal observation result")
                    };
                    observed = Some(SchemaValue::try_from(value).map_err(anyhow::Error::msg)?);
                }
                invocation_response::Response::Finished(completion) => {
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
        assert!(finished, "the session finished");
        drop(session);
        let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;

        // The selected terminal is unchanged, the guest observed it once, and the invocation
        // ran once, also across the restart.
        assert_eq!(selected_stream_terminals(&history), before);
        let observed_terminals = stream_session_records(&history)
            .into_iter()
            .filter_map(|record| match record {
                StreamSessionRecord::ConsumerTerminal(record) => Some(record),
                _ => None,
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
        assert_eq!(
            history.invocation(&invocation_id).started.len(),
            1,
            "restart={restart}"
        );
    }
    Ok(())
}

/// The decoded records of the `StreamSession` entries of `oplog`.
fn stream_session_records(oplog: &[PublicOplogEntryWithIndex]) -> Vec<StreamSessionRecord> {
    oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::StreamSession(session) => {
                Some(StreamSessionRecord::from_value(session.record.value()).unwrap())
            }
            _ => None,
        })
        .collect()
}

#[test]
#[timeout("2 minutes")]
async fn guest_output_drop_unblocks_writer_and_retains_terminal_after_replay(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, fixture).await?;
    let target = agent_key!("StreamingRpcTarget", "guest-drop-probe");
    let caller = agent_key!("StreamingRpcCaller", "guest-drop-probe");
    let worker = executor.start_agent(&component.id, target.clone()).await?;
    let caller_worker = executor.start_agent(&component.id, caller.clone()).await?;
    let gate = executor
        .invoke_and_await_typed::<PromiseId>(
            &component,
            &target,
            "create_output_gate",
            data_value!(),
        )
        .await?;
    let caller_key = IdempotencyKey::fresh();
    assert_eq!(
        executor
            .invoke_and_await_typed_with_key::<u64>(
                &component,
                &caller,
                &caller_key,
                "drop_gated_output",
                data_value!(gate.clone())
            )
            .await?,
        42
    );
    let before = selected_stream_terminals(
        &executor
            .wait_for_oplog(
                &worker,
                SETTLE_TIMEOUT,
                "the selected output terminal",
                |history| !selected_stream_terminals(history).is_empty(),
            )
            .await?,
    );

    // The guest's reader drop selected one consumer-cancelled terminal through control.
    assert_eq!(before.len(), 1);
    assert!(matches!(
        before[0].terminal,
        StreamTerminal::ConsumerCancelled { .. }
    ));
    assert_eq!(before[0].authored_by, RecordedTerminalAuthor::Guest);
    assert_eq!(before[0].origin, StreamTerminalOrigin::Control);
    // Only release the next guest write once the real reader drop has committed.
    executor
        .complete_promise(&executor.context.default_environment_id, &gate, Vec::new())
        .await?;
    assert_eq!(
        executor
            .invoke_and_await_typed::<u64>(&component, &target, "increment_scalar", data_value!())
            .await?,
        2
    );
    let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    assert_eq!(
        selected_stream_terminals(&history),
        before,
        "the released writer does not select another terminal"
    );
    let caller_prefix = executor
        .get_oplog(&caller_worker, OplogIndex::INITIAL)
        .await?;
    let PublicOplogEntry::Start(rpc_start) = &caller_prefix
        .starts_of("golem::rpc::wasm-rpc::invoke_and_await")
        .first()
        .expect("drop probe RPC Start")
        .entry
    else {
        unreachable!()
    };
    let rpc_request =
        HostRequestGolemRpcInvoke::from_value(rpc_start.request.as_ref().unwrap().value()).unwrap();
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

    let executor = executor.restart(Teardown::Drop).await?;
    assert_eq!(
        executor
            .invoke_and_await_typed::<u64>(&component, &target, "increment_scalar", data_value!())
            .await?,
        3
    );
    // Reconstruct the consumer too; returning its cached drop result would not replay the drop.
    executor
        .invoke_and_await_agent(&component, &caller, "create_input_gate", data_value!())
        .await?;
    let history = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
    let caller_history = executor
        .get_oplog(&caller_worker, OplogIndex::INITIAL)
        .await?;

    // Replay keeps the one selected terminal, and neither the producer nor the consumer
    // invocation runs again.
    assert_eq!(selected_stream_terminals(&history), before);
    assert_eq!(history.invocation(&rpc_key).started.len(), 1);
    assert_eq!(finished_count(&history, "produce_drop_probe"), 1);
    assert_eq!(
        caller_history
            .invocation(&caller_invocation_id)
            .started
            .len(),
        1
    );
    assert_eq!(finished_count(&caller_history, "drop_gated_output"), 1);
    Ok(())
}

/// The number of `AgentInvocationFinished` entries of `method_name` in `oplog`.
fn finished_count(oplog: &[PublicOplogEntryWithIndex], method_name: &str) -> usize {
    oplog
        .iter()
        .filter(|entry| {
            matches!(&entry.entry,
            PublicOplogEntry::AgentInvocationFinished(finished)
                if finished.method_name.as_deref() == Some(method_name))
        })
        .count()
}

/// Overrides that take an automatic snapshot after every `count`th invocation.
fn snapshot_every_nth_invocation(count: u16) -> TestExecutorOverrides {
    TestExecutorOverrides {
        configure: Some(Arc::new(move |config| {
            config.oplog.default_snapshotting = SnapshotPolicy::EveryNInvocation { count };
            config.suspend.wait_suspend_check_interval = Duration::from_millis(100);
        })),
        ..Default::default()
    }
}

/// Reads `events` until the `InvocationFinished` of `before_function`, and checks that the agent
/// loaded a snapshot before it, the one at `at` when given, and rejected none.
async fn expect_snapshot_loaded(
    events: &mut UnboundedReceiver<LogEvent>,
    at: Option<OplogIndex>,
    before_function: &str,
) {
    let mut loaded = false;
    while let Some(event) = events.recv().await {
        match AgentEvent::try_from(event) {
            Ok(AgentEvent::SnapshotRecoveryFailed { error, .. }) => {
                panic!("no snapshot may be rejected: {error}")
            }
            Ok(AgentEvent::SnapshotRecoverySucceeded { snapshot_index, .. }) => {
                if let Some(at) = at {
                    assert_eq!(snapshot_index, at, "the loaded snapshot");
                }
                loaded = true;
            }
            Ok(AgentEvent::InvocationFinished { function, .. }) if function == before_function => {
                assert!(
                    loaded,
                    "a snapshot must load before {before_function} finishes"
                );
                return;
            }
            _ => {}
        }
    }
    panic!("missing snapshot recovery result");
}

/// Reads `events` until the agent rejects the snapshot at `at`, or any snapshot when `at` is
/// `None`, and checks that every rejection until then is a replay divergence.
async fn expect_snapshot_rejected(
    events: &mut UnboundedReceiver<LogEvent>,
    at: Option<OplogIndex>,
) {
    while let Some(event) = events.recv().await {
        if let Ok(AgentEvent::SnapshotRecoveryFailed {
            snapshot_index,
            error,
            ..
        }) = AgentEvent::try_from(event)
        {
            assert!(
                error.contains("Unexpected oplog entry"),
                "the snapshot must be rejected for replay divergence: {error}"
            );
            if at.is_none_or(|at| at == snapshot_index) {
                return;
            }
        }
    }
    panic!("missing divergence rejection of snapshot {at:?}");
}

/// The caller that a callee sees when an agent calls it: `root`, the caller of the root
/// invocation, as the original caller, and the calling agent as the immediate caller.
fn agent_caller(
    root: Caller,
    agent_id: AgentId,
    agent_type: AgentTypeName,
    fingerprint: AgentFingerprint,
    environment_id: EnvironmentId,
) -> Caller {
    Caller {
        immediate: callers::agent_in(agent_id, agent_type, fingerprint, environment_id).immediate,
        ..root
    }
}

#[test]
#[timeout("2 minutes")]
async fn durable_output_producer_suspends_after_result_and_autonomously_resumes(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        fixture,
        TestExecutorOverrides::configured(|config| {
            config.suspend.suspend_after = Duration::from_secs(1);
            config.suspend.wait_suspend_check_interval = Duration::from_millis(100);
        }),
    )
    .await?;
    let parsed_id = agent_key!("StreamingRpcTarget", "post-result-timer");
    let agent_id = executor
        .start_agent(&component.id, parsed_id.clone())
        .await?;
    let metadata = executor.get_worker_metadata(&agent_id).await?;
    let loads = executor.instance_load_count(&agent_id.agent_id);
    let start_key = IdempotencyKey::fresh();
    let start = executor
        .invocation(&component, "produce_after_timer")
        .on_agent(&agent_id)
        .allow_streams()
        .idempotency_key(&start_key)
        .with_request_key()
        .fresh_attempt()
        .expect_fingerprint(metadata.fingerprint.0)
        .input(data_value!())?
        .build()?;
    let mut session = executor.open_session(start).await?;
    let mut ledger = OutputLedger::default();
    let stream_id = within(SHORT_TIMEOUT, "the method result", async {
        loop {
            let response = session
                .message()
                .await?
                .ok_or_else(|| anyhow!("closed before result"))?;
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
                    ledger.mappings(&result.new_stream_mappings)?;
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
        response = session.message() => anyhow::bail!("output advanced before observed unload: {response:?}"),
        unloaded = executor.wait_for_suspended_unload(&agent_id, GATE_TIMEOUT) => unloaded?,
    }
    let mut values = Vec::new();
    let mut ends = 0;
    let mut finishes = 0;
    within(RECOVERY_TIMEOUT, "the resumed output", async {
        while let Some(response) = session.message().await? {
            match response.response {
                Some(invocation_response::Response::OutputItem(item)) => {
                    assert_eq!(item.transport_stream_id, stream_id);
                    assert_eq!(item.producer_sequence, values.len() as u64);
                    ledger.item(&item)?;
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
                    ledger.end(&end)?;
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

    // The resumed producer delivered the whole output once and the session finished.
    assert!(session.is_complete());
    ledger.ensure_complete()?;
    assert_eq!(values, vec![23, 169, 7]);
    assert_eq!(ends, 1);
    assert_eq!(finishes, 1);
    let offsets = wire_offsets(&ledger);
    assert_eq!(offsets.len(), 4);
    assert!(
        executor.instance_load_count(&agent_id.agent_id) > loads,
        "the producer was loaded again after its suspension"
    );

    // The oplog records the same offsets, one Finished terminal and no error.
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
        .invoke_and_await_typed::<u64>(&component, &parsed_id, "ping", data_value!())
        .await?;
    assert_eq!(ping, 42, "the agent still answers");
    Ok(())
}

/// The durable offsets of the items and ends the ledger recorded.
fn wire_offsets(ledger: &OutputLedger) -> BTreeSet<Vec<u8>> {
    ledger
        .items()
        .iter()
        .map(|item| item.durable_offset.clone())
        .chain(ledger.ends().iter().map(|end| end.durable_offset.clone()))
        .collect()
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
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        fixture,
        TestExecutorOverrides::configured(|config| {
            config.suspend.suspend_after = Duration::from_secs(1);
            config.suspend.wait_suspend_check_interval = Duration::from_millis(100);
        }),
    )
    .await?;
    let parsed_id = agent_key!("StreamingRpcTarget", "prefix-timer");
    let agent_id = executor
        .start_agent(&component.id, parsed_id.clone())
        .await?;
    let metadata = executor.get_worker_metadata(&agent_id).await?;
    let loads = executor.instance_load_count(&agent_id.agent_id);
    let streams = ProducerStreams {
        environment_id: context.default_environment_id,
        agent_id: agent_id.agent_id,
        fingerprint: metadata.fingerprint,
    };
    let method = if nested {
        "produce_nested_after_prefix_timer"
    } else {
        "produce_bytes_after_prefix_timer"
    };
    let start = executor
        .invocation(&component, method)
        .on_agent(&agent_id)
        .allow_streams()
        .input(data_value!())?
        .with_request_key()
        .fresh_attempt()
        .expect_fingerprint(metadata.fingerprint.0)
        .build()?;
    let mut session = executor.open_session(start).await?;

    // Action: read the whole output. Once the prefix arrived, the producer suspends and
    // unloads on its timer before it writes the rest.
    let mut ledger = OutputLedger::default();
    let mut root = None;
    let mut nested_id = None;
    let mut values = Vec::new();
    let mut finished = 0;
    let mut unloaded = false;
    within(RECOVERY_TIMEOUT, "the whole output", async {
        while let Some(response) = session.message().await? {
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
                    ledger.mappings(&result.new_stream_mappings)?;
                }
                Some(invocation_response::Response::OutputItem(item)) => {
                    assert!(
                        ledger.mapped_id(item.transport_stream_id).is_some(),
                        "an item's stream is mapped before the item"
                    );
                    for mapping in &item.new_stream_mappings {
                        assert!(
                            ledger.mapped_id(mapping.transport_stream_id).is_none(),
                            "a stream is mapped once"
                        );
                    }
                    ledger.item(&item)?;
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
                    assert!(
                        ledger.mapped_id(end.transport_stream_id).is_some(),
                        "an ended stream was mapped"
                    );
                    ledger.end(&end)?;
                }
                Some(invocation_response::Response::Finished(completion)) => {
                    ledger.ensure_complete()?;
                    assert!(matches!(
                        completion.outcome,
                        Some(invocation_session_completion::Outcome::Success(_))
                    ));
                    finished += 1;
                }
                other => anyhow::bail!("unexpected output: {other:?}"),
            }
            let prefix_arrived = if nested {
                nested_id.is_some()
            } else {
                values.len() == 2
            };
            if !unloaded && prefix_arrived {
                assert_eq!(values, if nested { vec![] } else { vec![23, 169] });
                assert!(
                    executor
                        .worker_is_loaded(&OwnedAgentId::new(
                            context.default_environment_id,
                            &agent_id.agent_id
                        ))
                        .await,
                    "the producer is still loaded when the prefix arrives"
                );
                executor
                    .wait_for_suspended_unload(&agent_id, GATE_TIMEOUT)
                    .await?;
                let oplog = executor.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
                check_suspended_prefix(&oplog, &streams, &ledger, root, nested_id)?;
                unloaded = true;
            }
        }
        Ok::<(), anyhow::Error>(())
    })
    .await??;

    // The producer resumed in a new instance and the session delivered the whole output.
    assert!(unloaded);
    assert!(session.is_complete());
    assert_eq!(finished, 1);
    assert_eq!(
        values,
        if nested {
            vec![169, 7, 201]
        } else {
            vec![23, 169, 7, 201]
        }
    );
    assert_eq!(ledger.mapped_streams().count(), if nested { 2 } else { 1 });
    assert!(
        executor.instance_load_count(&agent_id.agent_id) > loads,
        "the producer was loaded again after its suspension"
    );

    // The journal records each item and end once, with the offsets the wire carried.
    let child = nested_id.map(|id| (id, ledger.mapped_id(id).unwrap().into()));
    let journal = OutputJournal::read(
        &executor.get_oplog(&agent_id, OplogIndex::INITIAL).await?,
        &streams,
        child,
    )?;
    let offsets = wire_offsets(&ledger);
    assert_eq!(journal.offsets.len(), if nested { 6 } else { 5 });
    assert!(offsets.is_subset(&journal.offsets));
    if nested {
        assert_eq!(journal.offsets, offsets);
    }
    assert_eq!(journal.ends.len(), ledger.mapped_streams().count());

    // Every wire item and end matches its journal record by stream and sequence.
    let mut covered = 0;
    for item in ledger.items() {
        let id: uuid::Uuid = item.durable_stream_id.unwrap().into();
        let frame_values = if let Some(value) = item.value.clone() {
            vec![value]
        } else {
            item.packed_u8
                .iter()
                .map(|byte| ProtoSchemaValue {
                    value: Some(schema_value::Value::U8Value(u32::from(*byte))),
                })
                .collect()
        };
        assert_eq!(frame_values.len() as u64, item.logical_item_count);
        for (index, value) in frame_values.into_iter().enumerate() {
            let (recorded, offset) = &journal.items[&(id, item.producer_sequence + index as u64)];
            assert_eq!(&value, recorded);
            if index as u64 + 1 == item.logical_item_count {
                assert_eq!(&item.durable_offset, offset);
            }
            covered += 1;
        }
    }
    assert_eq!(covered, journal.items.len());
    for end in ledger.ends() {
        let id: uuid::Uuid = end.durable_stream_id.unwrap().into();
        assert_eq!(
            end.durable_offset,
            journal.ends[&(id, end.producer_sequence)]
        );
    }
    assert_eq!(
        executor
            .invoke_and_await_typed::<u64>(&component, &parsed_id, "ping", data_value!())
            .await?,
        42,
        "the agent still answers"
    );
    Ok(())
}

/// Derives the durable stream IDs of one producer's streams from its oplog records.
struct ProducerStreams {
    environment_id: EnvironmentId,
    agent_id: AgentId,
    fingerprint: AgentFingerprint,
}

impl ProducerStreams {
    /// The ID of the stream the producer registered at `registration`.
    fn id(&self, registration: OplogIndex) -> uuid::Uuid {
        StreamId::derive(
            self.environment_id,
            &self.agent_id,
            self.fingerprint,
            registration,
        )
        .0
    }

    /// The ID of a stream a record refers to.
    fn referenced(&self, reference: &StreamRecordReference) -> uuid::Uuid {
        match reference {
            StreamRecordReference::Local(local) => self.id(local.0),
            StreamRecordReference::Foreign(handle) => handle.stream_id.0,
        }
    }
}

/// Checks the oplog of a producer that suspended after its output prefix: it holds the
/// prefix items of the leaf stream (and for a nested output, the parent record that refers
/// to the leaf), and no terminal or failure.
fn check_suspended_prefix(
    oplog: &[PublicOplogEntryWithIndex],
    streams: &ProducerStreams,
    ledger: &OutputLedger,
    root: Option<u64>,
    nested_id: Option<u64>,
) -> anyhow::Result<()> {
    let nested = nested_id.is_some();
    let mut prefix = BTreeMap::new();
    for entry in oplog {
        match &entry.entry {
            PublicOplogEntry::StreamItems(params) => {
                let record = StreamItemsRecord::from_value(params.record.value())
                    .map_err(anyhow::Error::msg)?;
                prefix
                    .entry(streams.id(record.stream_id.0))
                    .or_insert_with(Vec::new)
                    .push(record);
            }
            PublicOplogEntry::StreamTerminal(_) | PublicOplogEntry::Error(_) => {
                anyhow::bail!("terminal or failure while unloaded")
            }
            _ => {}
        }
    }
    let leaf = nested_id.or(root).unwrap();
    let leaf_id: uuid::Uuid = ledger.mapped_id(leaf).unwrap().into();
    let records = &prefix[&leaf_id];
    assert_eq!(
        records
            .iter()
            .map(|record| record.payload.logical_item_count())
            .sum::<usize>(),
        if nested { 1 } else { 2 },
        "the journal holds the leaf's prefix items"
    );
    if nested {
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].first_sequence, 0);
        let StreamItemsPayload::Values(encoded) = &records[0].payload else {
            anyhow::bail!("child prefix is not a value");
        };
        assert_eq!(encoded.len(), 1);
        assert_eq!(
            ProtoSchemaValue::decode(encoded[0].as_slice())?.value,
            Some(schema_value::Value::U32Value(169))
        );
        let root_id: uuid::Uuid = ledger.mapped_id(root.unwrap()).unwrap().into();
        assert_eq!(prefix[&root_id].len(), 1);
        assert_eq!(prefix[&root_id][0].first_sequence, 0);
        let parent = &prefix[&root_id][0];
        let StreamItemsPayload::Values(encoded) = &parent.payload else {
            anyhow::bail!("parent prefix is not a value");
        };
        assert_eq!(encoded.len(), 1);
        let value = ProtoSchemaValue::decode(encoded[0].as_slice())?;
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
        assert_eq!(
            streams.referenced(&parent.nested_stream_ids[reference.stream_id as usize]),
            leaf_id,
            "the persisted parent refers to the leaf stream"
        );
    }
    Ok(())
}

/// The output items and terminals a producer's oplog records, keyed by durable stream ID and
/// sequence.
struct OutputJournal {
    /// The decoded value and the offset of each item. A nested stream reference names the
    /// transport stream of the child, as on the wire.
    items: BTreeMap<(uuid::Uuid, u64), (ProtoSchemaValue, Vec<u8>)>,
    ends: BTreeMap<(uuid::Uuid, u64), Vec<u8>>,
    offsets: BTreeSet<Vec<u8>>,
}

impl OutputJournal {
    /// Reads the journal and checks that no key or offset repeats, every terminal is
    /// `Finished`, and the oplog has no error. `child` is the transport stream and the
    /// announced durable ID of the one nested stream, if any.
    fn read(
        oplog: &[PublicOplogEntryWithIndex],
        streams: &ProducerStreams,
        child: Option<(u64, uuid::Uuid)>,
    ) -> anyhow::Result<Self> {
        let mut journal = Self {
            items: BTreeMap::new(),
            ends: BTreeMap::new(),
            offsets: BTreeSet::new(),
        };
        for entry in oplog {
            match &entry.entry {
                PublicOplogEntry::StreamItems(params) => {
                    let record = StreamItemsRecord::from_value(params.record.value())
                        .map_err(anyhow::Error::msg)?;
                    let id = streams.id(record.stream_id.0);
                    let decoded = match &record.payload {
                        StreamItemsPayload::Values(values) => values
                            .iter()
                            .map(|encoded| ProtoSchemaValue::decode(encoded.as_slice()))
                            .collect::<Result<Vec<_>, _>>()?,
                        StreamItemsPayload::PackedU8(bytes) => bytes
                            .iter()
                            .map(|byte| ProtoSchemaValue {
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
                            let (child, announced) =
                                child.ok_or_else(|| anyhow!("unexpected nested record"))?;
                            assert_eq!(
                                streams.referenced(
                                    &record.nested_stream_ids[reference.stream_id as usize]
                                ),
                                announced,
                                "the persisted parent refers to the announced child"
                            );
                            reference.stream_id = child;
                        }
                        assert!(
                            journal
                                .items
                                .insert(
                                    (id, record.first_sequence + index as u64),
                                    (value, offset.as_bytes().to_vec())
                                )
                                .is_none()
                        );
                        assert!(journal.offsets.insert(offset.as_bytes().to_vec()));
                    }
                }
                PublicOplogEntry::StreamTerminal(params) => {
                    let record = StreamTerminalRecord::from_value(params.record.value())
                        .map_err(anyhow::Error::msg)?;
                    assert_eq!(record.terminal, StreamTerminal::Finished);
                    assert!(
                        journal
                            .ends
                            .insert(
                                (streams.id(record.stream_id.0), record.sequence),
                                record.offset.as_bytes().to_vec()
                            )
                            .is_none()
                    );
                    assert!(journal.offsets.insert(record.offset.as_bytes().to_vec()));
                }
                PublicOplogEntry::Error(_) => {
                    anyhow::bail!("producer failed or cancelled")
                }
                _ => {}
            }
        }
        Ok(journal)
    }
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;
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
    let start = executor
        .invocation(&component, "produce_then_spin")
        .on_agent(&agent_id)
        .allow_streams()
        .idempotency_key(&key)
        .with_request_key()
        .fresh_attempt()
        .expect_fingerprint(metadata.fingerprint.0)
        .input_record(vec![stream_reference(1)])
        .build()?;
    let mut session = executor.open_session(start.clone()).await?;
    within(SETTLE_TIMEOUT, "the post-result spin handshake", async {
        let mut result_seen = false;
        let mut first_item_seen = false;
        let mut accepted = None;
        let mut restarted = false;
        loop {
            let response = session
                .message()
                .await?
                .ok_or_else(|| anyhow!("producer ended before the spin handshake"))?;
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
                        session = executor
                            .resume_session(resume_attach(&start, acceptance))
                            .await?;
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
                session
                    .send_input(1, sequence, SchemaValue::U32(value))
                    .await?;
            }
        }
    })
    .await??;

    // Action: the producer now spins without another stream write or cooperative guest wait.
    within(
        SHORT_TIMEOUT,
        "the post-result interruption",
        executor.interrupt(&agent_id),
    )
    .await??;

    // The interruption is durable and is not an invocation error.
    assert_eq!(
        executor.get_worker_metadata(&agent_id).await?.status,
        AgentStatus::Interrupted
    );
    let oplog = executor.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
    assert!(
        oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Interrupted(_))),
        "the oplog records the interruption"
    );
    assert!(
        !oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Error(_))),
        "interruption must not become an invocation error or retry"
    );
    // The attachment closes, and a same-key redispatch fails without restarting the producer.
    assert_interrupted_transport_closed(&mut session).await?;
    drop(session);
    assert_failed_redispatch(&executor, start).await?;
    let oplog = executor.get_oplog(&agent_id, OplogIndex::INITIAL).await?;
    assert_eq!(
        oplog.method_starts("produce_then_spin").len(),
        1,
        "redispatch restarted the interrupted producer"
    );
    Ok(())
}

async fn assert_interrupted_transport_closed(
    session: &mut InvocationSession,
) -> anyhow::Result<()> {
    // Owner retirement does not wait for transport delivery. Durable interruption and
    // same-key redispatch are checked separately from this disposable attachment.
    within(GATE_TIMEOUT, "the interrupted transport to close", async {
        loop {
            let response = match session.message().await {
                Ok(Some(response)) => response,
                Ok(None) => return Ok(()),
                Err(error)
                    if error.downcast_ref::<tonic::Status>().is_some_and(|status| {
                        matches!(
                            status.code(),
                            tonic::Code::Cancelled | tonic::Code::Unavailable
                        )
                    }) =>
                {
                    return Ok(());
                }
                Err(error) => return Err(error),
            };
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
    .await?
}

async fn assert_failed_redispatch(
    executor: &TestWorkerExecutor,
    mut start: InvocationStart,
) -> anyhow::Result<String> {
    start.attempt_id = Some(uuid::Uuid::new_v4().into());
    let mut session = executor.open_session(start).await?;
    let failure = within(GATE_TIMEOUT, "the same-key redispatch's terminal", async {
        let failure = loop {
            let response = session
                .message()
                .await?
                .ok_or_else(|| anyhow!("same-key redispatch closed without a terminal"))?;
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
        assert!(session.is_complete());
        Ok::<_, anyhow::Error>(failure)
    })
    .await??;
    drop(session);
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;
    let agent_id = agent_key!("StreamingRpcTarget", "stream-local-sibling-error");
    let worker_agent_id = executor.start_agent(&component.id, agent_id).await?;
    let metadata = executor.get_worker_metadata(&worker_agent_id).await?;
    let start_key = IdempotencyKey::fresh();
    let start = executor
        .invocation(&component, "produce_sibling_error")
        .on_agent(&worker_agent_id)
        .allow_streams()
        .idempotency_key(&start_key)
        .with_request_key()
        .fresh_attempt()
        .expect_fingerprint(metadata.fingerprint.0)
        .input(data_value!())?
        .build()?;
    let mut session = executor.open_session(start).await?;
    let mut mapped_outputs = 0;
    let mut output_items = 0;
    let mut output_errors = 0;
    let mut output_ends = 0;
    let mut finished_successfully = false;

    while let Some(response) = session.message().await? {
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

    // One sibling output failed and the other finished, and the invocation still succeeded.
    assert!(session.is_complete());
    assert_eq!(mapped_outputs, 2);
    assert_eq!(output_items, 65);
    assert_eq!(output_errors, 1, "one output stream failed");
    assert_eq!(output_ends, 1, "the sibling output finished");
    assert!(
        finished_successfully,
        "a stream-local failure does not fail the invocation"
    );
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
    let ExecutorTest {
        mut executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;
    let caller = agent_key!("StreamingRpcCaller", "stream-context-lifetime");
    let target = agent_key!("StreamingRpcTarget", "stream-context-lifetime");
    let target_worker = executor.start_agent(&component.id, target.clone()).await?;
    let mut previous_span_id = None;

    for attempt in 0..2 {
        let gate = executor
            .invoke_and_await_typed::<PromiseId>(
                &component,
                &target,
                "create_output_gate",
                data_value!(),
            )
            .await?;
        let checkpoint = executor.oplog_max_index(&target_worker).await?;
        let collect = executor.invoke_and_await_agent(
            &component,
            &caller,
            "collect_context_stream",
            data_value!(gate.clone()),
        );
        let release = async {
            executor
                .wait_for_oplog(
                    &target_worker,
                    GATE_TIMEOUT,
                    "the producer's first persisted output item",
                    |oplog| {
                        oplog.iter().any(|entry| {
                            entry.oplog_index >= checkpoint
                                && matches!(entry.entry, PublicOplogEntry::StreamItems(_))
                        })
                    },
                )
                .await?;
            executor
                .complete_promise(&executor.context.default_environment_id, &gate, Vec::new())
                .await
        };
        let (result, released) = tokio::join!(collect, release);
        released?;
        let snapshots = result?.into_typed::<Vec<(String, String, String)>>()?;

        // The stream child runs in its own span under the caller's trace, and the parent
        // context survives the guest's return and the child's end.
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
        assert_ne!(
            previous_span_id.as_ref(),
            Some(&snapshots[0].1),
            "each attempt has its own span"
        );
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
                .any(|entry| matches!(entry.entry, PublicOplogEntry::Error(_))),
            "the producer records no error"
        );
        // Initialization and each gate, stream and scalar invocation finish exactly once.
        OplogRules::of(&oplog)
            .finished(Count::exactly(1 + 3 * (attempt + 1)))
            .check();
        if attempt == 0 {
            executor = executor.restart(Teardown::Shutdown).await?;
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;
    let caller = agent_key!("StreamingRpcCaller", "embedded-span-terminal");
    let caller_worker = executor.start_agent(&component.id, caller.clone()).await?;

    assert_eq!(
        executor
            .invoke_and_await_typed::<Vec<u64>>(
                &component,
                &caller,
                "streaming_increment",
                data_value!(true),
            )
            .await?,
        vec![1]
    );

    let oplog = executor
        .get_oplog(&caller_worker, OplogIndex::INITIAL)
        .await?;
    // The streaming call's End closes its span.
    assert_converted_rpc_span_lifecycle(&oplog, 1);

    // After a restart, a second call replays the first and closes its own span.
    let executor = executor.restart(Teardown::Drop).await?;
    assert_eq!(
        executor
            .invoke_and_await_typed::<Vec<u64>>(
                &component,
                &caller,
                "streaming_increment",
                data_value!(true)
            )
            .await?,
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, fixture).await?;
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
            .invoke_and_await_typed::<PromiseId>(
                &component,
                &target_id,
                "create_output_gate",
                data_value!(),
            )
            .await?;
        let caller_id = agent_key!("StreamingRpcCaller", name);
        let worker = executor
            .start_agent(&component.id, caller_id.clone())
            .await?;
        let resume_gate = executor
            .invoke_and_await_typed::<PromiseId>(
                &component,
                &caller_id,
                "create_input_gate",
                data_value!(),
            )
            .await?;
        let pending_gate = if pending {
            Some(
                executor
                    .invoke_and_await_typed::<PromiseId>(
                        &component,
                        &caller_id,
                        "create_input_gate",
                        data_value!(),
                    )
                    .await?,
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
                if let Some(log_event::Event::Log(log)) = event.event {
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
            let expected_deliveries = if after_delivery { 2 } else { 1 };
            executor
                .wait_for_oplog(
                    &worker,
                    SETTLE_TIMEOUT,
                    format!("{expected_deliveries} deliveries and the resume gate wait"),
                    |entries| {
                        let deliveries = stream_session_records(entries)
                            .iter()
                            .filter(|record| {
                                matches!(record, StreamSessionRecord::ConsumerItemValue(_))
                            })
                            .count();
                        let waiting = !entries
                            .starts_of("golem::api::get_promise_result")
                            .is_empty();
                        waiting && deliveries == expected_deliveries
                    },
                )
                .await?;
            Ok::<(), anyhow::Error>(())
        };
        tokio::select! {
            result = invocation.as_mut() => panic!("retention settled before crash: {result:?}"),
            checkpoint = within(SETTLE_TIMEOUT, "the cancellation checkpoint", checkpoint) => checkpoint??,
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
        let values = within(
            SETTLE_TIMEOUT,
            "the recovered read result",
            invocation.as_mut(),
        )
        .await??
        .into_typed::<Vec<u32>>()?;
        let records =
            stream_session_records(&executor.get_oplog(&worker, OplogIndex::INITIAL).await?);

        // The guest read every item once, and the recorded read ordinals stay contiguous
        // across the cancellation and the crash.
        assert_eq!(values, [17, 20, 23, 26, 29, 32, 35]);
        if crash {
            assert!(
                executor.instance_load_count(&worker.agent_id) > loads,
                "the crash reloaded the caller"
            );
        }
        let ordinals = ConsumerReadOrdinals::of(&records);
        assert_eq!(ordinals.items, [0, 1, 2, 3, 4, 5, 6]);
        assert_eq!(ordinals.terminals, [7]);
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, fixture).await?;
    for (crash, before_cancel) in [(false, false), (true, false), (true, true)] {
        let name = format!("ready-cancellation-{crash}-{before_cancel}");
        let target_id = agent_key!("StreamingRpcTarget", name.clone());
        executor
            .start_agent(&component.id, target_id.clone())
            .await?;
        let source_gate = executor
            .invoke_and_await_typed::<PromiseId>(
                &component,
                &target_id,
                "create_output_gate",
                data_value!(),
            )
            .await?;
        let caller_id = agent_key!("StreamingRpcCaller", name);
        let worker = executor
            .start_agent(&component.id, caller_id.clone())
            .await?;
        let cancel_gate = executor
            .invoke_and_await_typed::<PromiseId>(
                &component,
                &caller_id,
                "create_input_gate",
                data_value!(),
            )
            .await?;
        let resume_gate = executor
            .invoke_and_await_typed::<PromiseId>(
                &component,
                &caller_id,
                "create_input_gate",
                data_value!(),
            )
            .await?;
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
                let expected_reads = if phase == 0 { 1 } else { 2 };
                let expected_waits = if phase == 2 { 2 } else { 1 };
                executor
                    .wait_for_oplog(
                        &worker,
                        SETTLE_TIMEOUT,
                        format!("{expected_reads} reads and {expected_waits} promise waits"),
                        |entries| {
                            let reads = stream_session_records(entries)
                                .iter()
                                .filter(|record| {
                                    matches!(record, StreamSessionRecord::ConsumerItemValue(_))
                                })
                                .count();
                            let waits = entries.starts_of("golem::api::get_promise_result").len();
                            reads == expected_reads && waits == expected_waits
                        },
                    )
                    .await?;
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
            checkpoint = within(SETTLE_TIMEOUT, "the ready cancellation checkpoint", checkpoint) => checkpoint??,
        }
        let before = executor.get_oplog(&worker, OplogIndex::INITIAL).await?;
        let promise_start = before
            .starts_of("golem::api::get_promise_result")
            .first()
            .expect("cancellation promise Start")
            .oplog_index;
        let promise_delivery = before
            .call(promise_start)
            .deliveries
            .first()
            .expect("cancellation promise delivery")
            .oplog_index;
        let read_observation = before.iter().find_map(|entry| {
            matches!(&entry.entry, PublicOplogEntry::StreamSession(session)
                if matches!(StreamSessionRecord::from_value(session.record.value()).unwrap(),
                    StreamSessionRecord::ConsumerItemValue(record) if record.consumer_read_ordinal == 1))
                .then_some(entry.oplog_index)
        }).expect("ready read observation");

        // The ready read was observed while the cancellation promise waited.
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
        let values = within(
            SETTLE_TIMEOUT,
            "the recovered read result",
            invocation.as_mut(),
        )
        .await??
        .into_typed::<Vec<u32>>()?;
        let records =
            stream_session_records(&executor.get_oplog(&worker, OplogIndex::INITIAL).await?);

        // The guest read every item once, and the read ordinals stay contiguous.
        assert_eq!(values, [17, 20, 23, 26, 29, 32, 35]);
        if crash {
            assert!(
                executor.instance_load_count(&worker.agent_id) > loads,
                "the crash reloaded the caller"
            );
        }
        let ordinals = ConsumerReadOrdinals::of(&records);
        assert_eq!(ordinals.items, [0, 1, 2, 3, 4, 5, 6]);
        assert_eq!(ordinals.terminals, [7]);
        executor.delete_worker(&worker).await?;
    }
    Ok(())
}

/// The consumer read ordinals that a consumer's stream session records journal.
struct ConsumerReadOrdinals {
    /// The ordinals of the item reads, in oplog order.
    items: Vec<u64>,
    /// The ordinals of the terminal reads, in oplog order.
    terminals: Vec<u64>,
}

impl ConsumerReadOrdinals {
    fn of(records: &[StreamSessionRecord]) -> Self {
        let mut ordinals = Self {
            items: Vec::new(),
            terminals: Vec::new(),
        };
        for record in records {
            match record {
                StreamSessionRecord::ConsumerItemValue(record) => {
                    ordinals.items.push(record.consumer_read_ordinal)
                }
                StreamSessionRecord::ConsumerTerminal(record) => {
                    ordinals.terminals.push(record.consumer_read_ordinal)
                }
                _ => {}
            }
        }
        ordinals
    }
}

async fn streaming_output_resume_restores_exact_cursors(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_rpc_rust: &PrecompiledComponent,
    restart_executor: bool,
) -> anyhow::Result<()> {
    let overrides = TestExecutorOverrides::configured(move |config| {
        // Ephemeral results have no catch-up index; evict history only for durable recovery.
        if restart_executor {
            config.invocation_results.recent_capacity = 0;
            config.invocation_results.bloom_bits = 1;
            config.invocation_results.bloom_hashes = 1;
        }
        // Keep the promise gate valid beyond this test's two-minute deadline.
        config.suspend.ephemeral_max_sleep = Duration::from_secs(180);
    });
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start_with_overrides(deps, last_unique_id, agent_rpc_rust, overrides).await?;
    let idempotency_key = IdempotencyKey::fresh();
    let (worker_agent_id, method_name, input, mut gate) = if restart_executor {
        let agent_id = agent_key!("StreamingRpcTarget", "output-restart");
        let worker_agent_id = executor
            .start_agent(&component.id, agent_id.clone())
            .await?;
        let gate = executor
            .invoke_and_await_typed::<PromiseId>(
                &component,
                &agent_id,
                "create_output_gate",
                data_value!(),
            )
            .await?;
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
    let start = executor
        .invocation(&component, method_name)
        .on_agent(&worker_agent_id)
        .allow_streams()
        .idempotency_key(&idempotency_key)
        .with_request_key()
        .fresh_attempt()
        .expect_fingerprint(metadata.fingerprint.0)
        .input(input)?
        .build()?;
    let mut session = executor.open_session(start.clone()).await?;
    let accepted = session.accepted().await?;

    // Phase 1: read the first ten output items and keep a cursor per stream.
    let mut ledger = OutputLedger::default();
    let mut observed_output_items = 0;
    let mut cursors = BTreeMap::new();
    let mut observed_values = BTreeMap::<u64, Vec<SchemaValue>>::new();
    while observed_output_items < 10 {
        let response = session
            .message()
            .await?
            .ok_or_else(|| anyhow!("streaming output ended before cursor checkpoint"))?;
        if let Some(invocation_response::Response::Result(result)) = &response.response {
            ledger.mappings(&result.new_stream_mappings)?;
        }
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
            ledger.item(&item)?;
            let value = item
                .value
                .ok_or_else(|| anyhow!("durable output item omitted its value"))?
                .try_into()
                .map_err(anyhow::Error::msg)?;
            observed_values
                .entry(item.transport_stream_id)
                .or_default()
                .push(value);
            let stream_id = item
                .durable_stream_id
                .ok_or_else(|| anyhow!("durable output item omitted its stream ID"))?;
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
    let gate = gate.ok_or_else(|| anyhow!("streaming output omitted its promise gate"))?;

    // Phase 2: lose the session, and for a durable agent the executor too. The session drops
    // between the shutdown and the restart.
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
    drop(session);
    let executor = if restart_executor {
        executor.restart(Teardown::Drop).await?
    } else {
        executor
    };
    if !restart_executor {
        wait_for_detached_session(&executor, &worker_agent_id, accepted.epoch).await?;
        // The gated ephemeral invocation stays resident and unfinished until the resume.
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
            !stream_session_records(&oplog)
                .iter()
                .any(|record| matches!(record, StreamSessionRecord::Finished(_))),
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
    // After a restart the resume takes over the start's target; a resident ephemeral resume
    // names the final agent from the acceptance.
    let mut resume = resume_attach(&start, &accepted);
    if restart_executor {
        resume.operation = ResumeOperation::Takeover as i32;
    } else {
        resume.agent_id = accepted.agent_id;
    }
    resume.cursors = cursors.into_values().collect();

    // Phase 3: a resume whose caller differs from the pinned one, here only in its original
    // caller, is refused: no resume replaces the recorded caller.
    let mut changed_caller = Caller::try_from(
        start
            .caller
            .clone()
            .ok_or_else(|| anyhow!("the start names its caller"))?,
    )
    .map_err(anyhow::Error::msg)?;
    changed_caller.original = callers::account_principal(AccountId::new());
    let mut changed_resume = resume.clone();
    changed_resume.caller = Some(changed_caller.into());
    changed_resume.attempt_id = Some(uuid::Uuid::new_v4().into());
    let (changed_requests, changed_receiver) = mpsc::channel(1);
    changed_requests
        .send(InvocationRequest {
            request: Some(invocation_request::Request::ResumeAttach(changed_resume)),
        })
        .await?;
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

    // Phase 4: resume from the cursors and read the rest of the output.
    let mut session = executor.resume_session(resume).await?;
    let mut mapped_outputs = 0;
    let mut output_items = 0;
    let mut output_ends = 0;
    let mut finished_successfully = false;
    while let Some(response) = session.message().await? {
        match response.response {
            Some(invocation_response::Response::Accepted(resumed)) => {
                assert_eq!(resumed.epoch, accepted.epoch + 1);
                executor
                    .complete_promise(&executor.context.default_environment_id, &gate, Vec::new())
                    .await?;
            }
            Some(invocation_response::Response::Result(result)) => {
                mapped_outputs = result.new_stream_mappings.len();
                ledger.mappings(&result.new_stream_mappings)?;
            }
            Some(invocation_response::Response::OutputItem(item)) => {
                // The ledger fails on a redelivered durable offset or a gap in the sequence.
                ledger.item(&item)?;
                let value = item
                    .value
                    .ok_or_else(|| anyhow!("resumed output item omitted its value"))?
                    .try_into()
                    .map_err(anyhow::Error::msg)?;
                observed_values
                    .entry(item.transport_stream_id)
                    .or_default()
                    .push(value);
                output_items += 1;
            }
            Some(invocation_response::Response::StreamEnd(end)) => {
                ledger.end(&end)?;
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

    // The resumed session delivered exactly the rest of both sibling outputs and finished.
    assert!(session.is_complete());
    ledger.ensure_complete()?;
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
                .ok_or_else(|| anyhow!("ephemeral acceptance omitted final agent ID"))?,
        )
        .map_err(anyhow::Error::msg)?,
    );
    let final_oplog = executor
        .get_oplog(&final_agent_id, OplogIndex::INITIAL)
        .await?;
    // The initialization and one method start; ResumeAttach does not execute again.
    OplogRules::of(&final_oplog)
        .invocation_starts(Count::exactly(2))
        .check();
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;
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

    let invocation = executor.spawn_invoke_and_await_with_key(
        &component,
        &logical_agent_id,
        &idempotency_key,
        "spin",
        data_value!(),
    );
    executor
        .wait_for_oplog(
            &final_agent_id,
            GATE_TIMEOUT,
            "spin's method start",
            |oplog| !oplog.method_starts("spin").is_empty(),
        )
        .await?;

    // Action: interrupt the running compute, then redispatch with the same key.
    executor.interrupt(&final_agent_id).await?;
    let first = within(
        GATE_TIMEOUT,
        "the active ephemeral invocation to observe the interruption",
        invocation,
    )
    .await??;

    let redispatch = executor
        .invoke_and_await_agent_with_key(
            &component,
            &logical_agent_id,
            &idempotency_key,
            "spin",
            data_value!(),
        )
        .await;
    let oplog = executor
        .get_oplog(&final_agent_id, OplogIndex::INITIAL)
        .await?;

    // Both attempts fail, and the method started only once.
    assert!(first.is_err(), "interrupted compute unexpectedly succeeded");
    assert!(
        redispatch.is_err(),
        "same-key redispatch restarted interrupted ephemeral compute"
    );
    assert_eq!(
        oplog.method_starts("spin").len(),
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;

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
    let mut session = open_invocation_session_with_key(
        &executor,
        &component,
        &target_logical,
        &target_key,
        "spin",
        data_value!(),
    )
    .await?;
    let accepted = within(
        GATE_TIMEOUT,
        "the pending invocation's acceptance",
        session.next(),
    )
    .await??
    .ok_or_else(|| anyhow!("pending invocation ended before acceptance"))?;
    if !matches!(accepted, invocation_response::Response::Accepted(_)) {
        anyhow::bail!("expected pending acceptance after absent interrupt, got {accepted:?}");
    }

    within(
        GATE_TIMEOUT,
        "initialization to reach its success barrier",
        initialization_success.entered(),
    )
    .await?;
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
    within(GATE_TIMEOUT, "the initialization interrupt signal", async {
        while !matches!(
            &*execution_status.read().unwrap(),
            ExecutionStatus::Interrupting { .. }
        ) {
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    })
    .await?;
    assert!(
        !interrupt.is_finished(),
        "interrupt acknowledged before initialization settled"
    );
    initialization_success.release();
    within(
        GATE_TIMEOUT,
        "the initialization interrupt's acknowledgement",
        interrupt,
    )
    .await???;
    let finished = within(GATE_TIMEOUT, "the pending cancellation's terminal", async {
        loop {
            let response = session
                .next()
                .await?
                .ok_or_else(|| anyhow!("pending invocation closed without a terminal"))?;
            if let invocation_response::Response::Finished(finished) = response {
                return Ok::<_, anyhow::Error>(finished);
            }
        }
    })
    .await??;
    executor
        .wait_for_status(&target_final, AgentStatus::Interrupted, GATE_TIMEOUT)
        .await?;
    let oplog = executor
        .get_oplog(&target_final, OplogIndex::INITIAL)
        .await?;

    // The accepted invocation failed, the agent is interrupted, and spin never started.
    assert!(matches!(
        finished.outcome,
        Some(invocation_session_completion::Outcome::Failure(_))
    ));
    assert!(session.is_complete());
    assert_eq!(
        oplog.method_starts("spin").len(),
        0,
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;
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
    let start = executor
        .invocation(&component, "hold_input")
        .on_agent(&worker_agent_id)
        .allow_streams()
        .idempotency_key(&idempotency_key)
        .with_request_key()
        .fresh_attempt()
        .expect_fingerprint(metadata.fingerprint.0)
        .input_record(vec![stream_reference(1)])
        .build()?;
    let mut session = executor.open_session(start.clone()).await?;
    let accepted = within(GATE_TIMEOUT, "the held-input acceptance", session.message())
        .await??
        .ok_or_else(|| anyhow!("held-input session ended before acceptance"))?;
    let Some(invocation_response::Response::Accepted(accepted)) = accepted.response else {
        anyhow::bail!("expected held-input acceptance, got {accepted:?}");
    };
    // A queued acceptance is followed by readiness when the selected revision starts the method.
    within(
        GATE_TIMEOUT,
        "the held-input invocation to become ready",
        session.ready(accepted),
    )
    .await??;
    executor
        .wait_for_oplog(
            &worker_agent_id,
            GATE_TIMEOUT,
            "hold_input's method start",
            |oplog| oplog.method_starts("hold_input").len() == 1,
        )
        .await?;
    if let Ok(response) = tokio::time::timeout(Duration::from_millis(100), session.message()).await
    {
        panic!("host-wait invocation terminated before interruption: {response:?}");
    }

    // Action: interrupt the agent while it waits for input.
    executor.interrupt(&worker_agent_id).await?;
    assert_interrupted_transport_closed(&mut session).await?;
    assert_eq!(
        executor.get_worker_metadata(&worker_agent_id).await?.status,
        AgentStatus::Interrupted
    );
    drop(session);

    // An explicit resume is refused, because an interrupted ephemeral agent is inactive. The
    // resume API reports the executor error only as text.
    let resume = executor.resume(&worker_agent_id, false).await;
    assert!(
        resume.is_err(),
        "interrupted ephemeral agent unexpectedly resumed"
    );
    let resume_error = resume.unwrap_err().to_string();
    assert!(
        resume_error.contains("An ephemeral agent cannot accept another invocation or be resumed"),
        "explicit resume failed with the wrong category: {resume_error}"
    );

    // Start with a new attempt cannot replace the persisted streaming session; it is rejected
    // at attachment admission before ephemeral lifecycle checks. The rejection is an invalid
    // request that names its category only in its text.
    let redispatch_error = assert_failed_redispatch(&executor, start.clone()).await?;
    assert!(
        redispatch_error.contains("AttemptConflict"),
        "same-key redispatch failed with the wrong category: {redispatch_error}"
    );
    let oplog = executor
        .get_oplog(&worker_agent_id, OplogIndex::INITIAL)
        .await?;
    assert_eq!(
        oplog.method_starts("hold_input").len(),
        1,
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
    mut session: InvocationSession,
) -> anyhow::Result<(NestedSiblingOutputSnapshot, InvocationAccepted)> {
    let mut root_stream_ids = BTreeSet::new();
    let mut observed_root_stream_ids = BTreeSet::new();
    let mut labels_by_nested_stream = BTreeMap::new();
    let mut pending_values_by_nested_stream = BTreeMap::<u64, Vec<u32>>::new();
    let mut durable_stream_ids = BTreeMap::new();
    let mut values = BTreeMap::<String, Vec<u32>>::new();
    let mut terminal_count = 0;
    let mut finished_successfully = false;
    let mut acceptance = None;
    // Nested values may arrive before the parent item that maps their stream.
    let mut ledger = OutputLedger::default();

    while let Some(response) = session.message().await? {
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
                ledger.mappings(&result.new_stream_mappings)?;
            }
            Some(invocation_response::Response::OutputItem(item)) => {
                ledger.item(&item)?;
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
                            anyhow!("nested sibling mapping has no durable stream ID")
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
                ledger.end(&end)?;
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

    // The session finished, every root and nested stream ended once, and each nested stream
    // delivered its values under its label.
    assert!(session.is_complete());
    assert!(finished_successfully);
    ledger.ensure_complete()?;
    assert_eq!(terminal_count, 4);
    assert_eq!(observed_root_stream_ids, root_stream_ids);
    assert!(
        pending_values_by_nested_stream.is_empty(),
        "every nested value was assigned to a label"
    );
    assert_eq!(durable_stream_ids.len(), 2);
    assert_eq!(values.get("left"), Some(&vec![1, 2]));
    assert_eq!(values.get("right"), Some(&vec![10, 20, 30]));
    Ok((
        NestedSiblingOutputSnapshot {
            durable_stream_ids,
            values,
        },
        acceptance.ok_or_else(|| anyhow!("nested sibling invocation was not accepted"))?,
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;
    let agent_id = agent_key!("StreamingRpcTarget", "nested-sibling-output-restart");
    let worker_agent_id = executor.start_agent(&component.id, agent_id).await?;
    let metadata = executor.get_worker_metadata(&worker_agent_id).await?;
    let start_key = IdempotencyKey::fresh();
    let start_request = executor
        .invocation(&component, "produce_nested_siblings")
        .on_agent(&worker_agent_id)
        .allow_streams()
        .idempotency_key(&start_key)
        .with_request_key()
        .fresh_attempt()
        .expect_fingerprint(metadata.fingerprint.0)
        .input(data_value!())?
        .build()?;

    let (first, accepted) =
        read_nested_sibling_output(executor.open_session(start_request.clone()).await?).await?;

    let executor = executor.restart(Teardown::Drop).await?;
    let (replayed, _) = read_nested_sibling_output(
        executor
            .resume_session(resume_attach(&start_request, &accepted))
            .await?,
    )
    .await?;
    assert_eq!(
        replayed, first,
        "the resumed session replays the same streams and values"
    );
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;
    let agent_id = agent_key!("StreamingRpcTarget", "malformed-after-result");
    let worker_agent_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let metadata = executor.get_worker_metadata(&worker_agent_id).await?;
    let start_key = IdempotencyKey::fresh();
    let start = executor
        .invocation(&component, "transform")
        .on_agent(&worker_agent_id)
        .allow_streams()
        .idempotency_key(&start_key)
        .with_request_key()
        .fresh_attempt()
        .expect_fingerprint(metadata.fingerprint.0)
        .input_record(vec![stream_reference(1)])
        .build()?;
    let mut session = executor.open_session(start.clone()).await?;
    let mut expected_stream_ids = vec![1];
    let mut terminal_stream_ids = Vec::new();
    let mut accepted = false;
    let mut result_received = false;

    while let Some(response) = session.message().await? {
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
                // A second Start on the open session is the malformed request.
                session
                    .send_unvalidated(invocation_request::Request::Start(start.clone()))
                    .await?;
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
                // The malformed request fails the invocation as a protocol failure and
                // terminates every open stream.
                assert_eq!(failure.kind, InvocationFailureKind::Protocol as i32);
                expected_stream_ids.sort_unstable();
                terminal_stream_ids.sort_unstable();
                assert_eq!(terminal_stream_ids, expected_stream_ids);
                assert!(session.is_complete());
                assert!(session.message().await?.is_none());
                let oplog = executor
                    .get_oplog(&worker_agent_id, OplogIndex::INITIAL)
                    .await?;
                assert!(
                    !oplog.method_starts("transform").is_empty(),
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
    let mut start = executor
        .invocation(component, method)
        .on_agent(target)
        .allow_streams()
        .input_record(vec![stream_reference(1)])
        .idempotency_key(key)
        .with_request_key()
        .caller(callers::agent(
            caller.agent_id,
            AgentTypeName(caller_type.to_string()),
        ))
        .fresh_attempt()
        .expect_fingerprint(fingerprint)
        .build()
        .expect("the origin observer start is valid");
    start.context = Some(InvocationContext {
        parent: Some(caller.agent_id.into()),
        ..Default::default()
    });
    start.origin_invocation = Some(StreamInvocationIdentity {
        callee_environment_id: Some(component.environment_id.into()),
        callee: Some(caller.agent_id.into()),
        callee_fingerprint: Some(uuid::Uuid::new_v4().into()),
        idempotency_key: Some(InvocationId::new().into()),
    });
    start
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
                    agent_id: golem_test_framework::dsl::invocation_session::start_target_id(
                        &start,
                    ),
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
                // Takeover requires an attached session. Stop the executor while the client
                // is still connected so it cannot first journal a client-initiated detach.
                executor.shutdown_and_wait_for_invocation_loops().await?;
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
                        TEST_READ,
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
                OplogRules::of(&oplog)
                    .failed(Count::exactly(1))
                    .settled(Count::at_least(1))
                    .check();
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;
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
    // Setup: a gate session holds the agent, so the next sessions queue behind it.
    let mut gate = executor
        .open_unvalidated_session(start_request("consume"))
        .await?;
    gate.accepted().await?;
    let mut queued = Vec::new();
    for method in ["consume", "missing_queued_method"] {
        let mut session = executor.open_session(start_request(method)).await?;
        let accepted = within(GATE_TIMEOUT, "the queued acceptance", session.acceptance())
            .await
            .expect("queued acceptance before the gate releases")?;
        assert!(
            accepted.component_revision.is_none(),
            "a queued acceptance selects no revision yet"
        );
        assert!(
            accepted.stream_mappings.is_empty(),
            "a queued acceptance binds no streams yet"
        );
        queued.push((session, accepted));
    }

    // Action: release the gate.
    gate.finish_input(1, 0).await?;
    while let Some(response) = gate.next().await? {
        if matches!(response, invocation_response::Response::Finished(_)) {
            break;
        }
    }

    // Checks: the first queued session becomes ready and completes with its input.
    let (mut selected, accepted) = queued.remove(0);
    let ready = selected.ready(accepted).await?;
    assert_eq!(ready.component_revision, Some(component.revision.get()));
    selected.send_input(1, 0, SchemaValue::U32(37)).await?;
    selected.finish_input(1, 1).await?;
    let mut output = None;
    while !selected.is_complete() {
        let response = selected
            .next()
            .await?
            .expect("selected invocation completion");
        if let invocation_response::Response::Result(result) = response {
            output = Some(result.method_result()?);
        }
    }
    assert_eq!(
        output,
        Some(SchemaValue::List {
            elements: vec![SchemaValue::U32(37)]
        })
    );

    // Checks: the second queued session, for a missing method, fails at selection.
    let (mut failing, _) = queued.remove(0);
    let failure = failing.next().await?.expect("selected validation failure");
    assert!(matches!(failure,
        invocation_response::Response::Finished(ref completion)
            if matches!(completion.outcome, Some(invocation_session_completion::Outcome::Failure(_)))));
    assert!(failing.is_complete());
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
    queued_scalar_projection_retirement(last_unique_id, deps, agent_rpc_rust, false).await
}

#[test]
#[timeout("2 minutes")]
async fn resumed_queued_scalar_session_keeps_its_projection_across_execution_retirement(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] agent_rpc_rust: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    queued_scalar_projection_retirement(last_unique_id, deps, agent_rpc_rust, true).await
}

async fn queued_scalar_projection_retirement(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_rpc_rust: &PrecompiledComponent,
    resume: bool,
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
    start.input = Some(
        data_value!()
            .value()
            .clone()
            .try_into()
            .map_err(anyhow::Error::msg)?,
    );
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
        within(
            GATE_TIMEOUT,
            "the original scalar attachment to detach",
            async {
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
            },
        )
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
    within(GATE_TIMEOUT, "the scalar session authority gate", entered).await??;
    // Keep the handler's prepared authority response paused, but let the scalar execution
    // finish durably before Interrupt so only its pending projection crosses retirement.
    let prepared = within(GATE_TIMEOUT, "the scalar result and session to finish durably", async {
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
    within(
        GATE_TIMEOUT,
        "the control invocation to run before interruption",
        async {
            while executor.get_worker_metadata(&target).await?.status != AgentStatus::Running {
                tokio::task::yield_now().await;
            }
            anyhow::Ok(())
        },
    )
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
    // An explicit resume right after the acknowledged interrupt waits until the retiring
    // generation has delivered its admitted projection, then starts the next generation instead
    // of being refused by the retiring one.
    let resumed = executor.resume(&target, false);
    tokio::pin!(resumed);
    tokio::select! {
        result = &mut resumed => anyhow::bail!(
            "resume finished while the retiring generation still held its projection: {result:?}"
        ),
        _ = tokio::time::sleep(Duration::from_millis(500)) => {}
    }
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
    within(
        GATE_TIMEOUT,
        "the resume after the retiring projection drained",
        resumed,
    )
    .await??;
    assert!(!Arc::ptr_eq(
        &active,
        &executor.active_agent(&target).await.unwrap()
    ));
    drop(frames);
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

    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;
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
    let mut original = executor.open_unvalidated_session(start.clone()).await?;
    let original_accepted = original.accepted().await?;
    let original_result = within(CALL_TIMEOUT, "the original's Result", async {
        loop {
            let response = original
                .next()
                .await?
                .ok_or_else(|| anyhow!("original closed before Result"))?;
            if matches!(response, invocation_response::Response::Result(_)) {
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
    let invocation_response::Response::Result(original_value) = &original_result else {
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
    // A second start on the open session is a protocol failure of the original.
    original
        .send_unvalidated(invocation_request::Request::Start(start))
        .await?;
    within(CALL_TIMEOUT, "the original's failed Finished", async {
        loop {
            let response = original
                .next()
                .await?
                .ok_or_else(|| anyhow!("original closed before failed Finished"))?;
            if let invocation_response::Response::Finished(finished) = response {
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
    let mut observer = executor.open_unvalidated_session(observer).await?;
    let observer_accepted = observer.accepted().await?;
    assert!(observer_accepted.joined_origin_observer);
    assert!(observer_accepted.attachment_id.is_none());
    let mut saw_result = false;
    let failure = within(CALL_TIMEOUT, "the observer's failed Finished", async {
        loop {
            let response = observer
                .next()
                .await?
                .ok_or_else(|| anyhow!("observer closed before failed Finished"))?;
            match response {
                invocation_response::Response::Result(result) => {
                    saw_result = true;
                    assert!(
                        !result.new_stream_mappings.is_empty(),
                        "observer Result omitted stream handles"
                    );
                }
                invocation_response::Response::Finished(finished) => {
                    break Ok::<_, anyhow::Error>(finished);
                }
                _ => {}
            }
        }
    })
    .await??;
    let error = executor
        .open_unvalidated_session(fresh)
        .await?
        .accepted()
        .await
        .expect_err("a fresh invocation must not start on a failed worker");

    // The joined observer saw the persisted Result before the original's failure.
    assert!(saw_result, "failed Finished preceded persisted Result");
    assert!(matches!(
        failure.outcome,
        Some(invocation_session_completion::Outcome::Failure(_))
    ));
    assert!(matches!(
        original_result,
        invocation_response::Response::Result(_)
    ));
    // The failure is the agent's: a fresh invocation is refused.
    assert_worker_error!(
        error,
        WorkerExecutorError::PreviousInvocationFailed { .. },
        "a fresh invocation on the failed worker"
    );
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;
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
    let mut original = executor.open_unvalidated_session(start.clone()).await?;
    let accepted = original.accepted().await?;
    let mut observer = start.clone();
    observer.attempt_id = Some(uuid::Uuid::new_v4().into());
    observer.durable_input_mappings = accepted.stream_mappings;
    let mut observer = executor.open_unvalidated_session(observer).await?;
    let observer_accepted = observer.accepted().await?;
    assert!(observer_accepted.joined_origin_observer);
    // A second start on the open session is a protocol failure of the original.
    original
        .send_unvalidated(invocation_request::Request::Start(start))
        .await?;
    let response = within(GATE_TIMEOUT, "the observer's Finished", observer.next())
        .await??
        .ok_or_else(|| anyhow!("observer closed before Finished"))?;
    assert!(
        matches!(response, invocation_response::Response::Finished(ref finished) if matches!(finished.outcome, Some(invocation_session_completion::Outcome::Failure(_))))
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
        let ExecutorTest {
            executor,
            component,
            ..
        } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;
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
        let mut original = executor.open_unvalidated_session(start.clone()).await?;
        let accepted = original.accepted().await?;
        let mapping = accepted.stream_mappings[0].clone();
        let stream_id = mapping
            .handle
            .as_ref()
            .and_then(|handle| handle.stream_id)
            .expect("stream id");
        let mut observer = start;
        observer.attempt_id = Some(uuid::Uuid::new_v4().into());
        observer.durable_input_mappings = accepted.stream_mappings;
        let mut observer = executor.open_unvalidated_session(observer).await?;
        let observer_accepted = observer.accepted().await?;
        assert!(observer_accepted.joined_origin_observer);
        if forbidden_control {
            // A joined observer must not send stream control; it fails only the observer.
            observer
                .send_unvalidated(invocation_request::Request::StreamEnd(StreamEnd {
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
                }))
                .await?;
            let failed = within(
                GATE_TIMEOUT,
                "the observer's protocol failure",
                observer.next(),
            )
            .await??
            .expect("observer protocol failure");
            assert!(
                matches!(failed, invocation_response::Response::Finished(ref finished) if matches!(finished.outcome, Some(invocation_session_completion::Outcome::Failure(_))))
            );
        } else {
            drop(observer);
        }
        original.send_input(1, 0, SchemaValue::U32(7)).await?;
        original.finish_input(1, 1).await?;
        let result = within(CALL_TIMEOUT, "the original's Result", async {
            loop {
                let response = original
                    .next()
                    .await?
                    .ok_or_else(|| anyhow!("original closed before success"))?;
                if let invocation_response::Response::Result(result) = response {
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
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;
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
    let start = executor
        .invocation(&component, "transform")
        .on_agent(&worker_agent_id)
        .allow_streams()
        .idempotency_key(&idempotency_key)
        .with_request_key()
        .fresh_attempt()
        .expect_fingerprint(metadata.fingerprint.0)
        .input_record(vec![stream_reference(1)])
        .build()?;
    let mut session = executor.open_session(start.clone()).await?;
    let accepted = session.accepted().await?;
    let mapping = accepted
        .stream_mappings
        .first()
        .cloned()
        .ok_or_else(|| anyhow!("ephemeral acceptance omitted its input mapping"))?;
    let durable_stream_id = mapping
        .handle
        .as_ref()
        .and_then(|handle| handle.stream_id)
        .ok_or_else(|| anyhow!("ephemeral input mapping omitted its stream ID"))?;
    let durable_stream_uuid: uuid::Uuid = durable_stream_id.into();
    let streams = ProducerStreams {
        environment_id: context.default_environment_id,
        agent_id: worker_agent_id.agent_id,
        fingerprint: AgentFingerprint(
            mapping
                .handle
                .as_ref()
                .unwrap()
                .expected_producer_fingerprint
                .unwrap()
                .into(),
        ),
    };

    session.send_input(1, 0, SchemaValue::U32(7)).await?;
    let mut values = Vec::<SchemaValue>::new();
    let mut offsets = BTreeSet::new();
    let first_ack = loop {
        let response = session
            .message()
            .await?
            .ok_or_else(|| anyhow!("ephemeral input ended before its first ACK"))?;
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

    // Action: the ACK of the second item is lost with the transport.
    session.send_input(1, 1, SchemaValue::U32(19)).await?;
    executor
        .wait_for_oplog(
            &worker_agent_id,
            GATE_TIMEOUT,
            "the second input item to be recorded before the transport loss",
            |oplog| {
                oplog.iter().any(|entry| {
                    matches!(
                        &entry.entry,
                        PublicOplogEntry::StreamItems(params)
                            if matches!(
                                StreamItemsRecord::from_value(params.record.value()),
                                Ok(record)
                                    if streams.id(record.stream_id.0) == durable_stream_uuid
                                        && record.first_sequence == 1
                            )
                    )
                })
            },
        )
        .await?;
    drop(session);
    wait_for_detached_session(&executor, &worker_agent_id, accepted.epoch).await?;

    let mut resume = resume_attach(&start, &accepted);
    resume.agent_id = accepted.agent_id;
    let mut session = executor.resume_session(resume).await?;
    let resumed = session.acceptance().await?;
    // The resume restores the lost ACK's high water on the same handle.
    assert_eq!(resumed.attachment_id, accepted.attachment_id);
    assert_eq!(resumed.epoch, accepted.epoch + 1);
    let resumed_mapping = resumed
        .stream_mappings
        .first()
        .ok_or_else(|| anyhow!("resumed acceptance omitted its input mapping"))?;
    assert_eq!(resumed_mapping.handle, mapping.handle);
    assert!(matches!(
        &resumed_mapping.high_water,
        Some(high_water)
            if high_water.highest_contiguous_sequence == 1
                && high_water.resulting_offset != first_ack.resulting_offset
                && !high_water.terminal
    ));

    // The resumed acceptance carries the same handle, so the session sends the rest of the input
    // on the same durable stream with the resumed epoch.
    session.send_input(1, 2, SchemaValue::U32(3)).await?;
    session.finish_input(1, 3).await?;

    while !session.is_complete() {
        let response = session
            .message()
            .await?
            .ok_or_else(|| anyhow!("resumed ephemeral input closed before completion"))?;
        match response.response {
            Some(invocation_response::Response::OutputItem(item)) => {
                assert!(
                    offsets.insert(item.durable_offset),
                    "duplicate output offset"
                );
                values.push(
                    item.value
                        .ok_or_else(|| anyhow!("output omitted its value"))?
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
    let oplog = executor
        .get_oplog(&worker_agent_id, OplogIndex::INITIAL)
        .await?;

    // Every input item was transformed once, and the resume did not restart the method.
    assert_eq!(
        values,
        vec![
            SchemaValue::U32(70),
            SchemaValue::U32(190),
            SchemaValue::U32(30)
        ]
    );
    assert_eq!(offsets.len(), 3);
    assert_eq!(
        oplog.method_starts("transform").len(),
        1,
        "ResumeAttach must not restart transform"
    );
    Ok(())
}

/// Waits until the agent's oplog records that its session of `epoch` detached, and returns
/// that oplog.
async fn wait_for_detached_session(
    executor: &TestWorkerExecutor,
    agent_id: &OwnedAgentId,
    epoch: u64,
) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
    executor
        .wait_for_oplog(
            agent_id,
            GATE_TIMEOUT,
            format!("the session of epoch {epoch} to detach"),
            |oplog| {
                stream_session_records(oplog).iter().any(|record| {
                    matches!(record, StreamSessionRecord::Detached(record) if record.epoch == epoch)
                })
            },
        )
        .await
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
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        fixture,
        TestExecutorOverrides::configured(|config| {
            config.suspend.suspend_after = Duration::from_secs(1);
            fast_rpc_suspension(config);
        }),
    )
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

    // Action: the caller suspends on its timer and unloads while it transfers its input.
    tokio::select! {
        result = &mut invocation => anyhow::bail!("transfer completed before unload: {result:?}"),
        unloaded = executor.wait_for_suspended_unload(&caller, SUSPEND_UNLOAD_TIMEOUT) => unloaded?,
    }
    let before = executor
        .wait_for_oplog(
            &target,
            GATE_TIMEOUT,
            "the target to consume two items before the suspension",
            |oplog| {
                let history = input_consumer_history(oplog).expect("the consumer records decode");
                consumed_item_count(&history) >= 2
            },
        )
        .await?;

    // The target consumed exactly the two items the caller produced before it suspended.
    assert!(
        !before.method_starts("consume").is_empty(),
        "the target started consume"
    );
    assert_eq!(
        finished_count(&before, "consume"),
        0,
        "consume has not finished"
    );
    let prefix = input_consumer_history(&before)?;
    assert_eq!(consumed_item_count(&prefix), 2);
    assert!(
        !prefix
            .iter()
            .any(|record| matches!(record, StreamSessionRecord::ConsumerTerminal(_)))
    );

    // The resumed caller finishes the transfer.
    let values = within(RECOVERY_TIMEOUT, "the resumed caller's result", invocation)
        .await??
        .into_typed::<Vec<u32>>()?;
    assert_eq!(values, vec![23, 169, 7, 201]);
    assert!(
        executor.instance_load_count(&caller.agent_id) > loads,
        "the caller was loaded again after its suspension"
    );
    assert_eq!(
        executor.get_worker_metadata(&caller).await?.fingerprint,
        metadata.fingerprint
    );
    // The target observed every item and the terminal the caller produced, once, at the
    // produced offsets, and kept the prefix.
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
    let caller_streams = ProducerStreams {
        environment_id: context.default_environment_id,
        agent_id: caller.agent_id,
        fingerprint: metadata.fingerprint,
    };
    let mut produced = BTreeMap::new();
    for entry in executor.get_oplog(&caller, OplogIndex::INITIAL).await? {
        match entry.entry {
            PublicOplogEntry::StreamItems(params) => {
                let record = StreamItemsRecord::from_value(params.record.value())
                    .map_err(anyhow::Error::msg)?;
                let stream = caller_streams.id(record.stream_id.0);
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
                let stream = caller_streams.id(record.stream_id.0);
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

    // Each side ran its method once, with no error and only Finished terminals.
    for (id, method_name) in [
        (&caller, "transfer_input_after_timer"),
        (&target, "consume"),
    ] {
        let oplog = executor.get_oplog(id, OplogIndex::INITIAL).await?;
        assert_eq!(oplog.method_starts(method_name).len(), 1, "{method_name}");
        assert_eq!(finished_count(&oplog, method_name), 1, "{method_name}");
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
            .invoke_and_await_typed::<u64>(&component, &parsed, "call_stream_free", data_value!())
            .await?,
        1
    );
    assert_eq!(
        executor
            .invoke_and_await_typed::<u64>(&component, &target_parsed, "ping", data_value!())
            .await?,
        42
    );
    Ok(())
}

/// The number of items the consumer records of `history` consumed, counting each byte of a
/// packed read.
fn consumed_item_count(history: &[StreamSessionRecord]) -> usize {
    history
        .iter()
        .map(|record| match record {
            StreamSessionRecord::ConsumerItemValue(record) => record.logical_item_count(),
            _ => 0,
        })
        .sum()
}

async fn consumed_input_boundary(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    fixture: &PrecompiledComponent,
    kind: &str,
) -> anyhow::Result<()> {
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        fixture,
        TestExecutorOverrides::configured(|config| {
            config.suspend.suspend_after = Duration::from_secs(1);
            config.suspend.wait_suspend_check_interval = Duration::from_millis(100);
        }),
    )
    .await?;
    let parsed = agent_key!("StreamingRpcTarget", format!("consumed-{kind}"));
    let id = executor.start_agent(&component.id, parsed.clone()).await?;
    let metadata = executor.get_worker_metadata(&id).await?;
    let loads = executor.instance_load_count(&id.agent_id);
    let ConsumedInput {
        method,
        argument,
        streams,
        expected,
    } = ConsumedInput::of(kind);
    let start_key = IdempotencyKey::fresh();
    let start = executor
        .invocation(&component, method)
        .on_agent(&id)
        .allow_streams()
        .idempotency_key(&start_key)
        .with_request_key()
        .fresh_attempt()
        .expect_fingerprint(metadata.fingerprint.0)
        .input_record(vec![argument])
        .build()?;
    let mut session = executor.open_session(start).await?;
    let accepted = session.accepted().await?;
    assert_eq!(accepted.stream_mappings.len(), streams.len());

    // Phase 1: send every input stream and record each acknowledged offset. After the first
    // consumed item the agent suspends while external input is outstanding, and the next item
    // wakes it.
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
            session
                .send_input(transport_stream_id, sequence as u64, value.clone())
                .await?;
            let response = session.message().await?.unwrap();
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
                executor
                    .wait_for_oplog(&id, GATE_TIMEOUT, "the first consumed input", |oplog| {
                        input_consumer_history(oplog)
                            .expect("the consumer records decode")
                            .iter()
                            .any(|record| {
                                matches!(record, StreamSessionRecord::ConsumerItemValue(_))
                            })
                    })
                    .await?;
                // A wait for outstanding external input is passive: the agent suspends, and
                // the next item wakes it.
                executor
                    .wait_for_status(&id, AgentStatus::Suspended, GATE_TIMEOUT)
                    .await?;
                within(GATE_TIMEOUT, "the suspended agent to unload", async {
                    while executor
                        .worker_is_loaded(&OwnedAgentId::new(
                            context.default_environment_id,
                            &id.agent_id,
                        ))
                        .await
                    {
                        tokio::time::sleep(POLL_INTERVAL).await;
                    }
                })
                .await?;
                assert_eq!(executor.instance_load_count(&id.agent_id), loads);
                assert!(
                    executor
                        .get_oplog(&id, OplogIndex::INITIAL)
                        .await?
                        .iter()
                        .any(|entry| matches!(entry.entry, PublicOplogEntry::Suspend(_))),
                    "the agent suspends while it waits for outstanding input"
                );
            }
            if index == 0 && sequence == 1 {
                // The second item wakes the suspended agent.
                within(
                    GATE_TIMEOUT,
                    "the reload for the second input item",
                    async {
                        while executor.instance_load_count(&id.agent_id) == loads {
                            tokio::time::sleep(POLL_INTERVAL).await;
                        }
                    },
                )
                .await?;
            }
        }
        session
            .finish_input(transport_stream_id, values.len() as u64)
            .await?;
        let response = session.message().await?.unwrap();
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
    // Phase 2: with all input consumed, the agent suspends on its timer and unloads before
    // it returns.
    tokio::select! {
        response = session.message() => anyhow::bail!("result before unload: {response:?}"),
        unloaded = executor.wait_for_suspended_unload(&id, GATE_TIMEOUT) => unloaded?,
    }
    let oplog = executor.get_oplog(&id, OplogIndex::INITIAL).await?;

    // The suspended journal holds every consumed item and terminal once, at the acknowledged
    // offsets, and no finished invocation.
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
    // Phase 3: the resumed agent returns its result on the same session.
    let mut results = 0;
    let mut finishes = 0;
    while !session.is_complete() {
        let response = session.message().await?.unwrap();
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
    assert!(
        executor.instance_load_count(&id.agent_id) > loads,
        "the agent was loaded again after its suspension"
    );
    assert_eq!(
        executor.get_worker_metadata(&id).await?.fingerprint,
        metadata.fingerprint
    );
    assert_eq!(
        executor
            .invoke_and_await_typed::<u64>(&component, &parsed, "scalar_value", data_value!())
            .await?,
        1
    );
    assert_eq!(
        executor
            .invoke_and_await_typed::<u64>(&component, &parsed, "ping", data_value!())
            .await?,
        42
    );
    let oplog = executor.get_oplog(&id, OplogIndex::INITIAL).await?;

    // The resume consumed nothing again, and recorded no error and only Finished terminals.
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

/// The method, argument, input streams and expected result of one `consumed_input_boundary`
/// case.
struct ConsumedInput {
    method: &'static str,
    argument: ProtoSchemaValue,
    streams: Vec<Vec<SchemaValue>>,
    expected: SchemaValue,
}

impl ConsumedInput {
    fn of(kind: &str) -> Self {
        let numbers = [23, 169, 7, 201];
        let u32_values = || {
            numbers
                .iter()
                .map(|value| SchemaValue::U32(*value))
                .collect::<Vec<_>>()
        };
        match kind {
            "byte" => {
                let values = numbers
                    .iter()
                    .map(|value| SchemaValue::U8(*value as u8))
                    .collect::<Vec<_>>();
                Self {
                    method: "consume_bytes_before_timer",
                    argument: stream_reference(1),
                    streams: vec![values.clone()],
                    expected: SchemaValue::List { elements: values },
                }
            }
            "nested" => {
                let labels = vec![
                    SchemaValue::String("left".into()),
                    SchemaValue::String("right".into()),
                ];
                let values = u32_values();
                let argument = ProtoSchemaValue {
                    value: Some(schema_value::Value::RecordValue(RecordValue {
                        fields: vec![
                            stream_reference(1),
                            ProtoSchemaValue {
                                value: Some(schema_value::Value::OptionValue(Box::new(
                                    OptionValue {
                                        inner: Some(Box::new(stream_reference(2))),
                                    },
                                ))),
                            },
                        ],
                    })),
                };
                Self {
                    method: "consume_nested_before_timer",
                    argument,
                    streams: vec![labels.clone(), values.clone()],
                    expected: SchemaValue::Tuple {
                        elements: vec![
                            SchemaValue::List { elements: labels },
                            SchemaValue::List { elements: values },
                        ],
                    },
                }
            }
            _ => {
                let values = u32_values();
                Self {
                    method: "consume_before_timer",
                    argument: stream_reference(1),
                    streams: vec![values.clone()],
                    expected: SchemaValue::List { elements: values },
                }
            }
        }
    }
}

fn decode_input_value(bytes: &[u8]) -> anyhow::Result<SchemaValue> {
    SchemaValue::try_from(ProtoSchemaValue::decode(bytes)?).map_err(anyhow::Error::msg)
}

type InputObservations = BTreeMap<(uuid::Uuid, u64), (Option<SchemaValue>, Vec<u8>)>;

fn input_observations(
    oplog: &[PublicOplogEntryWithIndex],
    environment_id: EnvironmentId,
    agent_id: &AgentId,
    fingerprint: AgentFingerprint,
) -> anyhow::Result<InputObservations> {
    let streams = ProducerStreams {
        environment_id,
        agent_id: *agent_id,
        fingerprint,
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
            .ok_or_else(|| anyhow!("consumer reader binding entry missing"))?;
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
            .ok_or_else(|| anyhow!("consumer binding slot missing"))?;
        let stream = streams.referenced(&binding.source);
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;
    let agent_id = agent_key!("StreamingRpcTarget", "disconnect-after-acceptance");
    let worker_agent_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let metadata = executor.get_worker_metadata(&worker_agent_id).await?;
    let idempotency_key = IdempotencyKey::fresh();
    let start = executor
        .invocation(&component, "consume")
        .on_agent(&worker_agent_id)
        .allow_streams()
        .idempotency_key(&idempotency_key)
        .with_request_key()
        .fresh_attempt()
        .expect_fingerprint(metadata.fingerprint.0)
        .input_record(vec![stream_reference(1)])
        .build()?;
    let mut session = executor.open_session(start.clone()).await?;
    let first_accepted = session.accepted().await?;
    let first_mapping = first_accepted
        .stream_mappings
        .first()
        .cloned()
        .ok_or_else(|| anyhow!("durable acceptance omitted its input mapping"))?;
    anyhow::ensure!(
        first_mapping
            .handle
            .as_ref()
            .and_then(|handle| handle.stream_id)
            .is_some(),
        "durable input mapping omitted its stream ID"
    );
    session.send_input(1, 0, SchemaValue::U32(1)).await?;
    let first_ack = session
        .message()
        .await?
        .ok_or_else(|| anyhow!("durable input ended before its first ACK"))?;
    let first_ack_value = match &first_ack.response {
        Some(invocation_response::Response::InputAck(ack)) => ack.clone(),
        other => anyhow::bail!("expected first durable input ACK, got {other:?}"),
    };

    for (sequence, value) in [(1_u64, 2_u32), (2, 3)] {
        session
            .send_input(1, sequence, SchemaValue::U32(value))
            .await?;
        let ack = session
            .message()
            .await?
            .ok_or_else(|| anyhow!("durable input ended before its ACK"))?;
        assert!(matches!(
            &ack.response,
            Some(invocation_response::Response::InputAck(ack))
                if ack.highest_contiguous_sequence == sequence
                    && ack.logical_item_count == 1
                    && !ack.resulting_offset.is_empty()
        ));
    }
    session.finish_input(1, 3).await?;
    // Action: the client closes its request stream but leaves the terminal ACK unread.
    session.close_requests();
    executor
        .wait_for_oplog(
            &worker_agent_id,
            GATE_TIMEOUT,
            "the invocation to finish with its terminal ACK unread",
            |oplog| {
                let terminal_committed = indexed_stream_terminals(oplog)
                    .iter()
                    .any(|(_, record)| record.terminal == StreamTerminal::Finished);
                terminal_committed && finished_count(oplog, "consume") > 0
            },
        )
        .await?;
    let before_restart = executor
        .get_oplog(&worker_agent_id, OplogIndex::INITIAL)
        .await?;
    let committed_terminals = indexed_stream_terminals(&before_restart);
    assert_eq!(committed_terminals.len(), 1);
    assert_eq!(committed_terminals[0].1.terminal, StreamTerminal::Finished);
    let consumed_before_restart = input_consumer_history(&before_restart)?;
    drop(session);

    // A restart, then a resume of the finished session, which retries its terminal ACK.
    let executor = executor.restart(Teardown::Drop).await?;
    let mut session = executor
        .resume_session(resume_attach(&start, &first_accepted))
        .await?;
    let accepted = session.acceptance().await?;
    assert_eq!(accepted.attachment_id, first_accepted.attachment_id);
    assert_ne!(accepted.attempt_id, first_accepted.attempt_id);
    assert_eq!(accepted.epoch, first_accepted.epoch + 1);
    assert_eq!(accepted.stream_mappings.len(), 1);
    let mapping = accepted
        .stream_mappings
        .first()
        .ok_or_else(|| anyhow!("terminal retry acceptance omitted its input mapping"))?;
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
    while !session.is_complete() {
        let response = session
            .message()
            .await?
            .ok_or_else(|| anyhow!("terminal retry closed before completion"))?;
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
    // The resumed session returns the stored result without another terminal ACK.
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
            .invoke_and_await_typed::<u64>(&component, &agent_id, "ping", data_value!())
            .await?,
        42
    );
    assert!(executor.instance_load_count(&worker_agent_id.agent_id) > 0);
    let oplog = executor
        .get_oplog(&worker_agent_id, OplogIndex::INITIAL)
        .await?;

    // Reconstruction keeps the terminal and the consumed input, and neither queues nor
    // repeats the consume invocation.
    assert_eq!(indexed_stream_terminals(&oplog), committed_terminals);
    assert_eq!(input_consumer_history(&oplog)?, consumed_before_restart);
    assert_eq!(
        oplog.method_starts("consume").len(),
        1,
        "reconstruction must not queue another consume invocation"
    );
    assert_eq!(
        finished_count(&oplog, "consume"),
        1,
        "reconstruction must preserve the completed consume invocation"
    );
    Ok(())
}

/// The decoded `StreamTerminal` records of `oplog` with their oplog indices.
fn indexed_stream_terminals(
    oplog: &[PublicOplogEntryWithIndex],
) -> Vec<(OplogIndex, StreamTerminalRecord)> {
    oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::StreamTerminal(params) => Some((
                entry.oplog_index,
                StreamTerminalRecord::from_value(params.record.value()).unwrap(),
            )),
            _ => None,
        })
        .collect()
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;
    let agent_id = agent_key!("StreamingRpcTarget", "resume-after-guest-drop");
    let worker_agent_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let metadata = executor.get_worker_metadata(&worker_agent_id).await?;
    let start_key = IdempotencyKey::fresh();
    let start = executor
        .invocation(&component, "drop_input")
        .on_agent(&worker_agent_id)
        .allow_streams()
        .idempotency_key(&start_key)
        .with_request_key()
        .fresh_attempt()
        .expect_fingerprint(metadata.fingerprint.0)
        .input_record(vec![stream_reference(1)])
        .build()?;
    let mut session = executor.open_session(start.clone()).await?;
    let first_accepted = session.accepted().await?;
    let first_mapping = first_accepted
        .stream_mappings
        .first()
        .cloned()
        .ok_or_else(|| anyhow!("durable acceptance omitted its input mapping"))?;

    let mut first_input_cancelled = false;
    let mut first_result = None;
    while !session.is_complete() {
        let response = session
            .message()
            .await?
            .ok_or_else(|| anyhow!("first attempt closed before completion"))?;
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
    drop(session);

    // Finished precedes asynchronous attachment cleanup; Resume requires the persisted detach.
    wait_for_detached_session(&executor, &worker_agent_id, first_accepted.epoch).await?;

    let mut session = executor
        .resume_session(resume_attach(&start, &first_accepted))
        .await?;
    let accepted = session.acceptance().await?;
    assert_eq!(accepted.attachment_id, first_accepted.attachment_id);
    assert_ne!(accepted.attempt_id, first_accepted.attempt_id);
    assert_eq!(accepted.epoch, first_accepted.epoch + 1);
    assert_eq!(accepted.stream_mappings.len(), 1);
    let mapping = accepted
        .stream_mappings
        .first()
        .ok_or_else(|| anyhow!("resume acceptance omitted its input mapping"))?;
    assert_eq!(mapping.transport_stream_id, 1);
    assert_eq!(mapping.handle, first_mapping.handle);
    assert!(
        matches!(&mapping.high_water, Some(high_water) if high_water.terminal),
        "resume acceptance did not announce the cancelled input as terminal: {mapping:?}"
    );

    let resumed = receive_invocation_session(session).await?;
    assert_eq!(
        resumed,
        Ok(SchemaValue::U64(42)),
        "the resumed session must replay the successful completion"
    );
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

    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        large_dynamic_memory,
        TestExecutorOverrides::configured(|config| {
            config.memory.system_memory_override = Some(EXECUTOR_MEMORY_BYTES);
            config.memory.worker_memory_ratio = 1.0;
            config.memory.component_size_coefficient = 0.0;
        }),
    )
    .await?;

    let victim_agent = agent_key!("LargeDynamicMemoryAgent", "live-queue-reacquire-victim");
    let victim_worker = executor
        .start_agent(&component.id, victim_agent.clone())
        .await?;
    let victim_owned = OwnedAgentId::new(context.default_environment_id, &victim_worker.agent_id);
    within(
        GATE_TIMEOUT,
        "the victim to become loaded and idle",
        async {
            while executor.worker_eviction_class(&victim_owned).await
                != Some(EvictionClass::LoadedIdle)
            {
                tokio::task::yield_now().await;
            }
        },
    )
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

    let blocker = executor.spawn_invoke_and_await(
        &component,
        &target_agent,
        "run_with_memory_and_work",
        data_value!(0u64, QUEUE_GATE_MILLIS),
    );
    executor
        .wait_for_status(&target_worker, AgentStatus::Running, GATE_TIMEOUT)
        .await?;

    executor
        .invoke_agent(
            &component,
            &target_agent,
            "run_with_memory_and_work",
            data_value!(GROWTH_MIB, 0u64),
        )
        .await?;

    let mut session = open_invocation_session(
        &executor,
        &component,
        &target_agent,
        "run_with_memory_and_work",
        data_value!(0u64, 0u64),
    )
    .await?;
    // Acceptance must come well within the queue gate of the blocking invocation.
    let accepted = within(
        Duration::from_secs(3),
        "live invocation was not accepted while durable work ran",
        session.next(),
    )
    .await??
    .ok_or_else(|| anyhow!("live invocation ended before acceptance"))?;
    assert!(
        matches!(accepted, invocation_response::Response::Accepted(_)),
        "the live invocation must be accepted while the queue gate holds: {accepted:?}"
    );
    assert!(
        !blocker.is_finished(),
        "the queue gate ended before the live invocation was accepted"
    );

    let blocker_result = blocker.await??;
    assert_eq!(blocker_result.into_typed::<u64>()?, 0);

    let live_result = within(
        RECOVERY_TIMEOUT,
        "accepted live invocation was stranded by permit reacquisition restart",
        receive_invocation_session(session),
    )
    .await??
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
        let mut fork_executor = ForkExecutor::start(deps, &context, remote).await?;
        let component = fork_executor
            .executor
            .component_dep(&context.default_environment_id, agent_rpc_rust)
            .store()
            .await?;
        for (synchronous, cut_point) in [
            (false, ForkCut::Start),
            (false, ForkCut::CallerAttempt),
            (false, ForkCut::End),
            (true, ForkCut::Start),
            (true, ForkCut::CallerAttempt),
            (true, ForkCut::End),
        ] {
            let case = ForkJoinCase {
                name: format!("fork-rpc-{remote}-{synchronous}-{}", cut_point.name()),
                synchronous,
                cut_point,
                key: IdempotencyKey::fresh(),
            };
            fork_executor =
                fork_join_case(deps, &context, fork_executor, &component, &case).await?;
        }
    }
    Ok(())
}

/// Where a fork of the caller cuts its streaming RPC call.
#[derive(Clone, Copy, PartialEq)]
enum ForkCut {
    Start,
    CallerAttempt,
    End,
}

impl ForkCut {
    fn name(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::CallerAttempt => "caller-attempt",
            Self::End => "end",
        }
    }
}

struct ForkJoinCase {
    name: String,
    synchronous: bool,
    cut_point: ForkCut,
    key: IdempotencyKey,
}

/// An executor for the fork tests, whose streaming RPC goes through an emulated worker service
/// with `remote` and stays local otherwise.
struct ForkExecutor {
    executor: TestWorkerExecutor,
    remote_evidence: Option<Arc<RemoteRpcEvidence>>,
    remote: bool,
}

impl ForkExecutor {
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        context: &TestContext,
        remote: bool,
    ) -> anyhow::Result<Self> {
        let (executor, remote_evidence) = if remote {
            let crate::fork::RemoteStreamingRpc { executor, evidence } =
                crate::fork::start_with_remote_streaming_rpc(deps, context).await?;
            (executor, Some(evidence))
        } else {
            (
                crate::fork::start_with_local_resume(deps, context, false).await?,
                None,
            )
        };
        Ok(Self {
            executor,
            remote_evidence,
            remote,
        })
    }
}

async fn fork_join_case(
    deps: &WorkerExecutorTestDependencies,
    context: &TestContext,
    fork_executor: ForkExecutor,
    component: &ComponentDto,
    case: &ForkJoinCase,
) -> anyhow::Result<ForkExecutor> {
    let ForkJoinCase {
        name,
        synchronous,
        cut_point,
        key,
    } = case;
    let synchronous = *synchronous;
    let executor = &fork_executor.executor;
    let caller = agent_key!("StreamingRpcCaller", name.clone());
    let provider = agent_key!("StreamingRpcTarget", name.clone());
    let caller_id = executor.start_agent(&component.id, caller.clone()).await?;
    let provider_id = executor
        .start_agent(&component.id, provider.clone())
        .await?;

    // The original call, the fork of the caller at the cut, and the revert of the caller to it.
    assert_eq!(
        executor
            .invoke_and_await_typed_with_key::<Vec<u64>>(
                component,
                &caller,
                key,
                "streaming_increment",
                data_value!(synchronous),
            )
            .await?,
        vec![1]
    );
    let history = executor.get_oplog(&caller_id, OplogIndex::INITIAL).await?;
    let rpc_start = *history
        .starts_of("golem::rpc::wasm-rpc::invoke_and_await")
        .first()
        .expect("streaming RPC Start");
    let request = match &rpc_start.entry {
        PublicOplogEntry::Start(start) => {
            HostRequestGolemRpcInvoke::from_value(start.request.as_ref().unwrap().value()).unwrap()
        }
        _ => unreachable!("starts_of selects Start entries"),
    };
    let cut = match cut_point {
        ForkCut::End => {
            history
                .call(rpc_start.oplog_index)
                .ends
                .first()
                .expect("streaming RPC End")
                .oplog_index
        }
        ForkCut::CallerAttempt => history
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
        ForkCut::Start => rpc_start.oplog_index,
    };
    let fork = executor.fork_worker(&caller_id, cut).await?;
    assert_eq!(
        crate::agent::invoke_and_await_agent_by_id(
            executor,
            component,
            &fork,
            Some(key),
            "streaming_increment",
            data_value!(synchronous),
        )
        .await?
        .into_typed::<Vec<u64>>()?,
        vec![1],
        "the fork must join the original provider invocation"
    );
    if let Some(evidence) = &fork_executor.remote_evidence {
        assert!(evidence.session_requests.load(Ordering::SeqCst) > 0);
        if *cut_point != ForkCut::End {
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
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: cut,
            }),
        )
        .await?;
    assert_eq!(
        executor
            .invoke_and_await_typed_with_key::<Vec<u64>>(
                component,
                &caller,
                key,
                "streaming_increment",
                data_value!(synchronous),
            )
            .await?,
        vec![1],
        "the reverted caller must join the same provider invocation"
    );

    // After a restart, both the caller and the fork still join the same provider invocation.
    let remote = fork_executor.remote;
    drop(fork_executor);
    let fork_executor = ForkExecutor::start(deps, context, remote).await?;
    let executor = &fork_executor.executor;
    executor
        .invoke_and_await_agent(component, &caller, "create_input_gate", data_value!())
        .await?;
    assert_eq!(
        executor
            .invoke_and_await_typed_with_key::<Vec<u64>>(
                component,
                &caller,
                key,
                "streaming_increment",
                data_value!(synchronous),
            )
            .await?,
        vec![1]
    );
    crate::agent::invoke_and_await_agent_by_id(
        executor,
        component,
        &fork,
        None,
        "create_input_gate",
        data_value!(),
    )
    .await?;
    assert_eq!(
        crate::agent::invoke_and_await_agent_by_id(
            executor,
            component,
            &fork,
            Some(key),
            "streaming_increment",
            data_value!(synchronous),
        )
        .await?
        .into_typed::<Vec<u64>>()?,
        vec![1]
    );

    // The provider executed the streaming call exactly once, and no agent retried a trap.
    assert_eq!(
        executor
            .invoke_and_await_typed::<u64>(component, &provider, "scalar_value", data_value!())
            .await?,
        1,
    );
    let provider_history = executor
        .get_oplog(&provider_id, OplogIndex::INITIAL)
        .await?;
    let executions = provider_history
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(started) => match &started.invocation {
                PublicAgentInvocation::AgentMethodInvocation(method)
                    if method.method_name == "increment_stream_input"
                        || method.method_name == "increment_stream" =>
                {
                    Some(method.invocation_id)
                }
                _ => None,
            },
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
            .invoke_and_await_typed::<u64>(component, &provider, "increment_scalar", data_value!())
            .await?,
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
    Ok(fork_executor)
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
            .invoke_and_await_typed::<Vec<u64>>(
                &component,
                &caller,
                "streaming_increment",
                data_value!(false)
            )
            .await?,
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
            within(
                CALL_TIMEOUT,
                "the queued invocation on the fork",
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
            .invoke_and_await_typed::<u64>(&component, &source, "increment_scalar", data_value!())
            .await?,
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
        fork_drop_case(
            last_unique_id,
            deps,
            agent_rpc_rust,
            cut_at_start,
            forwarded_drop,
        )
        .await?;
    }
    Ok(())
}

/// The number of `ConsumerCancelled` stream terminals in `oplog`.
fn consumer_cancelled_terminals(oplog: &[PublicOplogEntryWithIndex]) -> usize {
    oplog
        .iter()
        .filter(|entry| {
            matches!(&entry.entry, PublicOplogEntry::StreamTerminal(params)
                if matches!(StreamTerminalRecord::from_value(params.record.value()).unwrap().terminal,
                    StreamTerminal::ConsumerCancelled { .. }))
        })
        .count()
}

async fn fork_drop_case(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    agent_rpc_rust: &PrecompiledComponent,
    cut_at_start: bool,
    forwarded_drop: bool,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let crate::fork::RemoteStreamingRpc { executor, .. } =
        crate::fork::start_with_remote_streaming_rpc(deps, &context).await?;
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
        .invoke_and_await_typed::<PromiseId>(
            &component,
            &provider,
            "create_output_gate",
            data_value!(),
        )
        .await?;
    let invocation_key = IdempotencyKey::fresh();
    let invocation = executor.spawn_invoke_and_await_with_key(
        &component,
        &original,
        &invocation_key,
        "fork_drop_inherited_output",
        data_value!(
            gate.clone(),
            original_id.agent_id.to_string(),
            forwarded_drop
        ),
    );

    // The fork cuts the caller at the RPC Start or End, once the provider committed an item.
    let (cut, rpc_request) = within(
        SETTLE_TIMEOUT,
        "RPC did not reach End with an open output",
        async {
            loop {
                let caller_history = executor
                    .get_oplog(&original_id, OplogIndex::INITIAL)
                    .await?;
                let rpc = caller_history
                    .starts_of("golem::rpc::wasm-rpc::invoke_and_await")
                    .first()
                    .map(|entry| match &entry.entry {
                        PublicOplogEntry::Start(start) => (
                            entry.oplog_index,
                            HostRequestGolemRpcInvoke::from_value(
                                start.request.as_ref().unwrap().value(),
                            )
                            .unwrap(),
                        ),
                        _ => unreachable!("starts_of selects Start entries"),
                    });
                if let Some((start, rpc_request)) = rpc {
                    let end = caller_history
                        .call(start)
                        .ends
                        .first()
                        .map(|end| end.oplog_index);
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
        },
    )
    .await??;

    // The fork drops its inherited reader, directly or through a downstream agent.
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
    within(
        SETTLE_TIMEOUT,
        "fork reader finalization was not committed",
        async {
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
        },
    )
    .await??;

    assert_eq!(
        consumer_cancelled_terminals(
            &executor
                .get_oplog(&provider_id, OplogIndex::INITIAL)
                .await?
        ),
        0,
        "dropping an inherited output must not cancel the shared source"
    );

    // After a cold restart, the original consumer still drains the shared source.
    invocation.abort();
    let _ = invocation.await;
    drop(executor);
    let crate::fork::RemoteStreamingRpc { executor, .. } =
        crate::fork::start_with_remote_streaming_rpc(deps, &context).await?;
    executor
        .complete_promise(&executor.context.default_environment_id, &gate, Vec::new())
        .await?;
    assert_eq!(
        executor
            .invoke_and_await_typed_with_key::<Vec<u64>>(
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
            .await?,
        vec![1, 1],
        "the original consumer must drain the source after cold recovery"
    );

    // A new RPC made by the fork keeps the normal cancellation of its own source.
    let cancel_count_before_new_rpc = consumer_cancelled_terminals(
        &executor
            .get_oplog(&provider_id, OplogIndex::INITIAL)
            .await?,
    );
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
        consumer_cancelled_terminals(&provider_history),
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
            .invoke_and_await_typed::<u64>(&component, &provider, "increment_scalar", data_value!())
            .await?,
        3,
        "the inherited RPC and the fork's new RPC must each execute exactly once"
    );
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
    let start_key = IdempotencyKey::fresh();
    let start = executor
        .invocation(&component, "increment_stream")
        .on_agent(&source_id)
        .allow_streams()
        .idempotency_key(&start_key)
        .with_request_key()
        .fresh_attempt()
        .expect_fingerprint(metadata.fingerprint.0)
        .input(data_value!())?
        .build()?;
    let mut session = executor.open_session(start).await?;
    let mut items = Vec::new();
    let mut ends = 0;
    let mut finished = false;
    while let Some(response) = session.message().await? {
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
    assert!(finished && session.is_complete());
    drop(session);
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
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: cut,
            }),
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        agent_rpc_rust,
        TestExecutorOverrides::configured(move |config| {
            if let Some(max_payload_size) = max_payload_size {
                config.oplog.max_payload_size = max_payload_size;
            }
        }),
    )
    .await?;
    let agent = agent_key!("StreamingRpcTarget", "retained-start-revert");
    let worker_id = executor.start_agent(&component.id, agent).await?;
    wait_for_agent_initialization(&executor, &worker_id).await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    let key = IdempotencyKey::fresh();
    let stored_key = executor
        .external_invocation_key(&worker_id.agent_id, &key, "consume")
        .await?;
    let start = executor
        .invocation(&component, "consume")
        .on_agent(&worker_id)
        .allow_streams()
        .idempotency_key(&key)
        .with_request_key()
        .fresh_attempt()
        .expect_fingerprint(metadata.fingerprint.0)
        .input_record(vec![stream_reference(1)])
        .build()?;
    // The attachments before the resume skip client-side frame validation.
    let mut original = executor.open_unvalidated_session(start.clone()).await?;
    let accepted = original.acceptance().await?;
    let accepted = original.ready(accepted).await?;
    assert_eq!(accepted.epoch, 1);
    // Revert must retain the running invocation, not delete its start: processed invocations
    // are deliberately not put back on the pending queue by ordinary revert.
    let history = executor
        .wait_for_oplog(
            &worker_id,
            GATE_TIMEOUT,
            "the running invocation's cut point",
            |oplog| !oplog.invocation(&stored_key).started.is_empty(),
        )
        .await?;
    let cut = history.invocation(&stored_key).started[0].oplog_index;
    // Persist a suffix to remove, independently of the guest's incidental host calls.
    original.send_input(1, 0, SchemaValue::U32(17)).await?;
    assert!(matches!(
        original.next().await?.unwrap(),
        invocation_response::Response::InputAck(_)
    ));
    executor
        .revert(
            &worker_id,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: cut,
            }),
        )
        .await?;
    drop(original);

    // A replayed Start after the revert reaches the retained invocation in a new epoch.
    let mut reattached = executor.open_unvalidated_session(start.clone()).await?;
    let accepted = reattached.acceptance().await?;
    assert_eq!(accepted.epoch, 2);
    assert!(matches!(
        reattached.next().await?.unwrap(),
        invocation_response::Response::AttachmentRevoked(_)
    ));
    drop(reattached);

    let resume = resume_attach(&start, &accepted);
    let mut resumed = executor.resume_session(resume.clone()).await?;
    let accepted = resumed.acceptance().await?;
    assert_eq!(accepted.epoch, 3);

    // Replaying Start while another attempt is still attached must report its current epoch.
    let mut replayed_session = executor.open_unvalidated_session(start.clone()).await?;
    let replayed = replayed_session.acceptance().await?;
    assert_eq!(replayed.epoch, 3);
    assert!(matches!(
        replayed_session.next().await?.unwrap(),
        invocation_response::Response::AttachmentRevoked(_)
    ));
    let mut takeover = resume;
    takeover.expected_epoch = replayed.epoch;
    takeover.attempt_id = Some(uuid::Uuid::new_v4().into());
    takeover.operation = ResumeOperation::Takeover as i32;
    let mut session = executor.resume_session(takeover).await?;
    let accepted = session.acceptance().await?;
    assert_eq!(accepted.epoch, 4);
    drop(resumed);
    drop(replayed_session);

    // The takeover finishes the retained invocation with only the input sent after the revert.
    session.send_input(1, 0, SchemaValue::U32(29)).await?;
    session.finish_input(1, 1).await?;
    let mut result = None;
    while !session.is_complete() {
        let response = session.next().await?.expect("resumed session completion");
        if let invocation_response::Response::Result(result_frame) = response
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;
    let agent = agent_key!("StreamingRpcTarget", "revert-stream-acceptance");
    let worker_id = executor.start_agent(&component.id, agent.clone()).await?;
    wait_for_agent_initialization(&executor, &worker_id).await?;
    let metadata = executor.get_worker_metadata(&worker_id).await?;
    let cut = metadata.last_oplog_index;
    let start_key = IdempotencyKey::fresh();
    let invocation = executor
        .invocation(&component, "consume")
        .on_agent(&worker_id)
        .allow_streams()
        .idempotency_key(&start_key)
        .with_request_key()
        .fresh_attempt()
        .expect_fingerprint(metadata.fingerprint.0)
        .input_record(vec![stream_reference(1)])
        .build()?;
    // The connections before the revert skip client-side frame validation.
    let mut old_connections = Vec::new();
    for queued in [false, true] {
        let mut start = invocation.clone();
        if queued {
            start.idempotency_key = Some(IdempotencyKey::fresh().into());
        }
        let mut connection = executor.open_unvalidated_session(start).await?;
        let accepted = connection.acceptance().await?;
        if queued {
            assert!(accepted.component_revision.is_none());
            assert!(accepted.stream_mappings.is_empty());
            old_connections.push((connection, None));
            continue;
        }
        let accepted = connection.ready(accepted).await?;
        assert_eq!(accepted.epoch, 1);
        let stream = accepted.stream_mappings[0]
            .handle
            .as_ref()
            .unwrap()
            .stream_id;
        connection.send_input(1, 0, SchemaValue::U32(13)).await?;
        assert!(matches!(
            connection.next().await?.unwrap(),
            invocation_response::Response::InputAck(_)
        ));
        old_connections.push((connection, stream));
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
    // Each old connection sends an item of the reverted epoch 1; its send may fail when the
    // executor already closed the connection.
    for (connection, stream) in &mut old_connections {
        let _ = connection
            .send_unvalidated(invocation_request::Request::InputItem(InputStreamItem {
                transport_stream_id: 1,
                sequence: 1,
                durable_stream_id: *stream,
                epoch: 1,
                payload: Some(input_stream_item::Payload::Value(
                    SchemaValue::U32(71)
                        .try_into()
                        .map_err(anyhow::Error::msg)?,
                )),
            }))
            .await;
    }
    drop(old_connections);

    let executor = executor.restart(Teardown::Drop).await?;
    let mut session = executor.open_session(invocation).await?;
    let accepted = session.accepted().await?;
    assert_eq!(accepted.epoch, 2);
    session.send_input(1, 0, SchemaValue::U32(29)).await?;
    session.finish_input(1, 1).await?;
    let mut result = None;
    while !session.is_complete() {
        let response = session.message().await?.expect("session completion");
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

/// Invokes `method_name` of the agent of `agent_id` in a session that allows streams, and returns
/// its method result, or the message of its failure or rejection.
async fn invoke_agent_session(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &ParsedAgentKey,
    method_name: &str,
    params: TypedSchemaValue,
) -> anyhow::Result<Result<SchemaValue, String>> {
    let session =
        open_invocation_session(executor, component, agent_id, method_name, params).await?;
    receive_invocation_session(session).await
}

async fn wait_for_agent_initialization(
    executor: &TestWorkerExecutor,
    agent_id: &OwnedAgentId,
) -> anyhow::Result<()> {
    within(
        SETTLE_TIMEOUT,
        format!("{agent_id} initialization"),
        async {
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
        },
    )
    .await?
}

async fn open_invocation_session(
    executor: &TestWorkerExecutor,
    component: &ComponentDto,
    agent_id: &ParsedAgentKey,
    method_name: &str,
    params: TypedSchemaValue,
) -> anyhow::Result<InvocationSession> {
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
) -> anyhow::Result<InvocationSession> {
    let start = executor
        .invocation(component, method_name)
        .on_key(agent_id)
        .with_component_id()
        .input(params)?
        .idempotency_key(idempotency_key)
        .with_request_key()
        .allow_streams()
        .fresh_attempt()
        .build()?;
    executor.open_session(start).await
}

/// Reads the session to its end: its method result, or the message of its failure or rejection.
async fn receive_invocation_session(
    session: InvocationSession,
) -> anyhow::Result<Result<SchemaValue, String>> {
    let outcome = session.collect().await?;
    // A result frame must carry a method result, whatever the terminal.
    let value = outcome
        .result
        .map(|result| result.method_result())
        .transpose()?;
    Ok(match outcome.terminal {
        SessionTerminal::Succeeded => {
            Ok(value.ok_or_else(|| anyhow!("invocation session ended without a result"))?)
        }
        SessionTerminal::Failed(InvocationError::Failed { failure, .. }) => Err(failure.message),
        SessionTerminal::Rejected(InvocationError::Rejected { rejected, .. }) => {
            Err(rejected.error)
        }
        other => anyhow::bail!("unexpected session terminal {other:?}"),
    })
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc).await?;
    let agent_id = agent_key!("TsStreamingRpcTarget", "typescript-guest-abi");
    let worker_agent_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;
    let metadata = executor.get_worker_metadata(&worker_agent_id).await?;
    let start_key = IdempotencyKey::fresh();
    let start = executor
        .invocation(&component, "transform")
        .on_agent(&worker_agent_id)
        .allow_streams()
        .idempotency_key(&start_key)
        .with_request_key()
        .fresh_attempt()
        .expect_fingerprint(metadata.fingerprint.0)
        .input_record(vec![stream_reference(1)])
        .build()?;
    let mut session = executor.open_session(start).await?;

    let accepted = session.accepted().await?;
    let [input_mapping] = accepted.stream_mappings.as_slice() else {
        anyhow::bail!(
            "expected one TypeScript input stream mapping, got {}",
            accepted.stream_mappings.len()
        );
    };
    assert_eq!(input_mapping.transport_stream_id, 1);
    anyhow::ensure!(
        input_mapping
            .handle
            .as_ref()
            .and_then(|handle| handle.stream_id)
            .is_some(),
        "TypeScript input mapping omitted its durable stream ID"
    );

    session.send_input(1, 0, SchemaValue::U32(2)).await?;
    session.send_input(1, 1, SchemaValue::U32(3)).await?;
    session.finish_input(1, 2).await?;

    let mut ledger = OutputLedger::default();
    let mut output_stream_id = None;
    let mut output_values = Vec::new();
    let mut input_acks = 0;
    let mut output_ends = 0;
    let mut finished_successfully = false;
    while let Some(response) = session.message().await? {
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
                ledger.mappings(&result.new_stream_mappings)?;
                output_stream_id = Some(stream_id);
            }
            Some(invocation_response::Response::OutputItem(item)) => {
                assert_eq!(Some(item.transport_stream_id), output_stream_id);
                ledger.item(&item)?;
                let value = match item.value.and_then(|value| value.value) {
                    Some(schema_value::Value::U32Value(value)) => value,
                    other => anyhow::bail!("expected TypeScript transform u32 item, got {other:?}"),
                };
                output_values.push(value);
            }
            Some(invocation_response::Response::StreamEnd(end)) => {
                ledger.end(&end)?;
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

    // Each input item and the input end is acknowledged, and the output stream carries each
    // input times ten and ends once.
    ledger.ensure_complete()?;
    assert!(session.is_complete());
    assert_eq!(input_acks, 3);
    assert_eq!(output_values, vec![20, 30]);
    assert_eq!(output_ends, 1);
    assert!(finished_successfully);
    Ok(())
}

#[test]
#[test_r::tag(latency)]
#[timeout("3 minutes")]
async fn effect_concurrent_stream_with_pending_websocket_readers(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_effect_caller")] effect: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let test_started = Instant::now();
    tracing::info!(phase = "executor setup", "Concurrent stream probe phase");
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, effect).await?;
    tracing::info!(
        phase = "peer setup",
        elapsed = ?test_started.elapsed(),
        "Concurrent stream probe phase"
    );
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
                            socket.send(WsMessage::Text("initial frame".into())).await?;
                        }
                        connected.send(path)?;
                        // Never echo: after the initial frame, guest readers must stay pending.
                        while let Some(message) = socket.next().await {
                            match message? {
                                WsMessage::Binary(bytes) => written.send(bytes.to_vec())?,
                                WsMessage::Close(_) => break,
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

    let mut completed = 0;
    let mut setup_elapsed = Duration::ZERO;
    let mut stream_elapsed = Duration::ZERO;
    // Warm up without readers, then repeat both contended variants with fresh agents.
    for (readers, runs) in [(0, 1), (1, 10), (2, 20)] {
        for run in 0..runs {
            let iteration_started = Instant::now();
            let mut phase = "iteration setup";
            let mut phase_started = iteration_started;
            let mut record_phase = |next: &'static str| {
                let now = Instant::now();
                tracing::info!(
                    readers,
                    run,
                    completed,
                    phase = next,
                    previous_phase = phase,
                    previous_phase_elapsed = ?now.duration_since(phase_started),
                    iteration_elapsed = ?now.duration_since(iteration_started),
                    elapsed = ?now.duration_since(test_started),
                    "Concurrent stream probe phase"
                );
                phase = next;
                phase_started = now;
            };
            let name = format!("stream-probe-{readers}-{run}");
            let expected = format!("hello-{readers}-{run}");
            let agent_id = agent_key!("ConcurrentStreamProbe", name, readers as f64, port as f64);
            record_phase("start agent");
            let worker_id = executor.start_agent(&component.id, agent_id).await?;
            record_phase("worker metadata");
            let metadata = executor.get_worker_metadata(&worker_id).await?;
            let start_key = IdempotencyKey::fresh();
            let start = executor
                .invocation(&component, "echo")
                .on_agent(&worker_id)
                .allow_streams()
                .idempotency_key(&start_key)
                .with_request_key()
                .fresh_attempt()
                .expect_fingerprint(metadata.fingerprint.0)
                .input_record(vec![stream_reference(1)])
                .build()?;
            record_phase("open session");
            let mut session = executor.open_session(start).await?;
            let stream_started = Instant::now();
            setup_elapsed += stream_started.duration_since(iteration_started);
            // The warm-up run may compile the component; a contended run must not stall.
            let budget = if readers == 0 {
                RECOVERY_TIMEOUT
            } else {
                GATE_TIMEOUT
            };
            let mut ledger = OutputLedger::default();
            let mut output_stream_id = None;
            let mut values = Vec::new();
            let mut ends = 0;
            let mut finished = false;
            within(
                budget,
                format!("the stream with {readers} readers in run {run}"),
                async {
                    record_phase("session acceptance");
                    let accepted = session.accepted().await?;
                    let [mapping] = accepted.stream_mappings.as_slice() else {
                        anyhow::bail!("expected one input stream mapping");
                    };
                    assert_eq!(mapping.transport_stream_id, 1);
                    assert!(
                        mapping
                            .handle
                            .as_ref()
                            .and_then(|handle| handle.stream_id)
                            .is_some()
                    );
                    record_phase("send input");
                    session
                        .send_input(1, 0, SchemaValue::String(expected.clone()))
                        .await?;
                    record_phase("finish input");
                    session.finish_input(1, 1).await?;

                    record_phase("session response");
                    while let Some(response) = session.message().await? {
                        match response.response {
                            Some(invocation_response::Response::InputAck(_)) => {
                                record_phase("received input acknowledgement");
                            }
                            Some(invocation_response::Response::Result(result)) => {
                                record_phase("received method result");
                                let Some(invocation_session_result::Result::MethodResult(value)) =
                                    result.result
                                else {
                                    anyhow::bail!("expected method result");
                                };
                                let Some(schema_value::Value::StreamReference(reference)) =
                                    value.value
                                else {
                                    anyhow::bail!("expected output stream");
                                };
                                ledger.mappings(&result.new_stream_mappings)?;
                                output_stream_id = Some(reference.stream_id);
                            }
                            Some(invocation_response::Response::OutputItem(item)) => {
                                record_phase("received output item");
                                assert_eq!(Some(item.transport_stream_id), output_stream_id);
                                ledger.item(&item)?;
                                let Some(schema_value::Value::StringValue(value)) =
                                    item.value.and_then(|value| value.value)
                                else {
                                    anyhow::bail!("expected string output item");
                                };
                                values.push(value);
                            }
                            Some(invocation_response::Response::StreamEnd(end)) => {
                                record_phase("received stream end");
                                ledger.end(&end)?;
                                assert!(matches!(
                                    end.outcome.and_then(|outcome| outcome.terminal),
                                    Some(stream_terminal::Terminal::Finished(_))
                                ));
                                assert_eq!(Some(end.transport_stream_id), output_stream_id);
                                ends += 1;
                            }
                            Some(invocation_response::Response::Finished(completion)) => {
                                record_phase("received invocation completion");
                                assert!(matches!(
                                    completion.outcome,
                                    Some(invocation_session_completion::Outcome::Success(_))
                                ));
                                finished = true;
                            }
                            other => anyhow::bail!("unexpected streaming response: {other:?}"),
                        }
                        record_phase("session response");
                    }
                    record_phase("session EOF checks");
                    // The echo completes, and each reader connected and the writer sent the input.
                    ledger.ensure_complete()?;
                    assert!(session.is_complete());
                    assert!(finished);
                    assert_eq!(values, vec![expected.clone()]);
                    assert_eq!(ends, 1);
                    let mut paths = Vec::new();
                    for _ in 0..readers {
                        record_phase("peer connection");
                        paths.push(connected_rx.recv().await.expect("WebSocket peer stopped"));
                    }
                    paths.sort();
                    assert_eq!(paths, ["/first", "/second"][..readers as usize]);
                    if readers > 0 {
                        record_phase("peer write");
                        assert_eq!(
                            written_rx.recv().await.expect("WebSocket peer stopped"),
                            expected.as_bytes()
                        );
                    }
                    Ok::<_, anyhow::Error>(())
                },
            )
            .await
            .and_then(|result| result)
            .map_err(|error| {
                error.context(format!(
                    "phase={phase}, phase_elapsed={:?}, readers={readers}, run={run}, \
                     completed={completed}, elapsed={:?}, setup_elapsed={setup_elapsed:?}, \
                     completed_stream_elapsed={stream_elapsed:?}, current_stream_elapsed={:?}, \
                     output_stream_id={output_stream_id:?}, output_items={}, \
                     output_ends={ends}, invocation_finished={finished}",
                    phase_started.elapsed(),
                    test_started.elapsed(),
                    stream_started.elapsed(),
                    values.len(),
                ))
            })?;
            stream_elapsed += stream_started.elapsed();
            completed += 1;
            tracing::info!(
                readers,
                run,
                completed,
                iteration_elapsed = ?iteration_started.elapsed(),
                elapsed = ?test_started.elapsed(),
                setup_elapsed = ?setup_elapsed,
                stream_elapsed = ?stream_elapsed,
                "Concurrent stream probe iteration complete"
            );
        }
    }
    tracing::info!(
        phase = "peer cleanup",
        completed,
        elapsed = ?test_started.elapsed(),
        "Concurrent stream probe phase"
    );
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;
    let caller = agent_key!("StreamingRpcCaller", "fresh-ephemeral-streaming");
    let caller_id = executor.start_agent(&component.id, caller.clone()).await?;

    for synchronous in [false, true] {
        assert_eq!(
            executor
                .invoke_and_await_typed::<Vec<u32>>(
                    &component,
                    &caller,
                    "run_ephemeral",
                    data_value!(synchronous)
                )
                .await?,
            vec![20, 70, 130]
        );
    }
    // Each ephemeral call targets its own new agent, whose oplog is created fresh and never
    // looked up.
    let history = executor.get_oplog(&caller_id, OplogIndex::INITIAL).await?;
    let targets = history
        .starts_of("golem::rpc::wasm-rpc::invoke_and_await")
        .into_iter()
        .map(|entry| match &entry.entry {
            PublicOplogEntry::Start(start) => {
                HostRequestGolemRpcInvoke::from_value(start.request.as_ref().unwrap().value())
                    .unwrap()
                    .remote_agent_id
            }
            _ => unreachable!("starts_of selects Start entries"),
        })
        .collect::<Vec<_>>();
    assert_eq!(targets.len(), 2);
    assert_ne!(targets[0], targets[1]);
    for target in targets {
        assert_eq!(
            (
                executor.oplog_service_call_count(&target, "create_fresh"),
                executor.oplog_service_call_count(&target, "create"),
                executor.oplog_service_call_count(&target, "exists"),
            ),
            (1, 0, 0),
            "the oplog calls (create_fresh, create, exists) of {target}"
        );
    }
    Ok(())
}

/// The report of `StreamingRpcCaller.run` in the `agent_rpc_rust` component.
#[derive(Debug, PartialEq, FromSchema)]
struct StreamingRpcReport {
    input_only: Vec<u32>,
    output_only: Vec<u32>,
    simultaneous: Vec<u32>,
    nested_labels: Vec<String>,
    nested_values: Vec<u32>,
    nested_item_labels: Vec<String>,
    nested_item_values: Vec<Vec<u32>>,
    first_sibling: Vec<String>,
    second_sibling: Vec<u32>,
    after_consumer_drop: u64,
}

#[test]
#[timeout("4 minutes")]
#[tracing::instrument]
async fn ephemeral_awaited_binding_repairs_its_preparation_before_reading_streams(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    check_bound_preparation_reconstruction(last_unique_id, deps, fixture, "none").await
}

#[test]
#[timeout("2 minutes")]
async fn durable_streaming_awaited_rpc_reservation_refusal_never_dispatches(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let refusals = Arc::new(AtomicUsize::new(0));
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_rpc: Some(
                Arc::new(
                    RecordingRpc::new("transform", attempts.clone()).with_reservation_error(
                        WorkerExecutorError::invalid_request("source proof refused"),
                        refusals.clone(),
                    ),
                )
                .wrap_rpc(),
            ),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let caller_key = agent_key!("StreamingRpcCaller", "streaming-reservation-refused");
    let caller = executor
        .start_agent(&component.id, caller_key.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &caller_key, "run_ephemeral", data_value!(true))
        .await
        .expect_err("a durable streaming source must not dispatch without a reservation");
    assert!(refusals.load(Ordering::SeqCst) > 0);
    assert!(attempts.lock().unwrap().is_empty());
    let mut bindings = Vec::new();
    for entry in executor.stored_oplog(&caller.agent_id).await {
        if let OplogEntry::AwaitedRpc { record, .. } = entry {
            let AwaitedRpcRecord::Bound { binding } =
                executor.stored_payload(&caller.agent_id, record).await?
            else {
                anyhow::bail!("expected a source binding");
            };
            bindings.push(binding);
        }
    }
    assert_eq!(bindings.len(), 1);
    let target_entries = executor
        .get_oplog(&bindings[0].target, OplogIndex::INITIAL)
        .await?;
    assert!(
        target_entries
            .iter()
            .all(|entry| !matches!(&entry.entry,
                PublicOplogEntry::PendingAgentInvocation(record)
                    if matches!(&record.invocation, PublicAgentInvocation::AgentMethodInvocation(_)))),
        "reservation refusal must precede every target method admission"
    );
    Ok(())
}

#[test]
#[timeout("4 minutes")]
async fn ephemeral_awaited_binding_repairs_missing_preparation_is_refused(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    check_bound_preparation_reconstruction(last_unique_id, deps, fixture, "missing").await
}

#[test]
#[timeout("4 minutes")]
async fn ephemeral_awaited_binding_repairs_incomplete_preparation_is_refused(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    check_bound_preparation_reconstruction(last_unique_id, deps, fixture, "incomplete").await
}

#[test]
#[timeout("4 minutes")]
async fn ephemeral_awaited_binding_repairs_mismatched_preparation_is_refused(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    check_bound_preparation_reconstruction(last_unique_id, deps, fixture, "fingerprint").await
}

async fn check_bound_preparation_reconstruction(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    fixture: &PrecompiledComponent,
    damage: &str,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let executor = start(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let caller_key = agent_key!("StreamingRpcCaller", "bound-ephemeral-repair");
    let caller = executor
        .start_agent(&component.id, caller_key.clone())
        .await?;
    let key = IdempotencyKey::fresh();
    let mut gate = executor
        .gate_next_rpc_commit(&caller.agent_id, RpcCheckpoint::AwaitedBinding)
        .await;
    let invocation = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let caller_key = caller_key.clone();
        let key = key.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &caller_key,
                    &key,
                    "run_ephemeral",
                    data_value!(true),
                )
                .await
        }
    });
    gate.committed().await;
    let before = executor.stored_oplog(&caller.agent_id).await;
    let mut bound = None;
    let mut preparation = None;
    let mut preparation_entry = None;
    for (position, entry) in before.iter().enumerate() {
        match entry {
            OplogEntry::AwaitedRpc { record, .. } => {
                let AwaitedRpcRecord::Bound { binding } = executor
                    .stored_payload(&caller.agent_id, record.clone())
                    .await?
                else {
                    anyhow::bail!("expected a source binding before dispatch");
                };
                bound = Some(binding);
            }
            OplogEntry::End {
                response: Some(response),
                ..
            } => {
                if let HostResponse::GolemRpcPrepareInvocation(response) = executor
                    .stored_payload(&caller.agent_id, response.clone())
                    .await?
                {
                    preparation_entry = Some((position, entry.clone()));
                    preparation = Some(
                        response
                            .result
                            .expect("preparation must succeed before binding"),
                    );
                }
            }
            _ => {}
        }
    }
    let bound = bound.expect("the checkpoint must commit the binding");
    assert_eq!(preparation, Some(bound.target_fingerprint));
    let target_before = executor
        .get_oplog(&bound.target, OplogIndex::INITIAL)
        .await?;
    assert!(
        !before.iter().any(|entry| matches!(entry,
            OplogEntry::End { start_index, .. } if *start_index == bound.source.start_index
        )),
        "the crash must precede the awaited call's terminal"
    );
    gate.abort_return();
    invocation.abort();
    let _ = invocation.await;
    drop(gate);
    executor.shutdown_and_wait_for_invocation_loops().await?;
    drop(executor);

    if damage != "none" {
        let (position, mut entry) = preparation_entry.expect("a completed preparation exists");
        let OplogEntry::End {
            start_index,
            response,
            ..
        } = &mut entry
        else {
            unreachable!()
        };
        let child_start = *start_index;
        if damage == "fingerprint" {
            *response = Some(golem_common::model::oplog::OplogPayload::SerializedInline {
                bytes: golem_common::serialization::serialize(
                    &HostResponse::GolemRpcPrepareInvocation(
                        golem_common::model::oplog::HostResponseGolemRpcPrepareInvocation {
                            result: Ok(AgentFingerprint(uuid::Uuid::new_v4())),
                        },
                    ),
                )
                .map_err(anyhow::Error::msg)?,
                cached: None,
            });
        } else {
            entry = OplogEntry::suspend();
        }
        let storage = golem_worker_executor::derive_disjoint_sqlite_config(
            &golem_worker_executor_test_utils::sqlite_storage_config(deps, &context),
            "indexed",
        );
        let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", storage.database)).await?;
        let mut replacements = vec![(position as u64 + 1, entry)];
        if damage == "missing" {
            replacements.push((child_start.as_u64(), OplogEntry::suspend()));
        }
        for (index, replacement) in replacements {
            assert_eq!(
                sqlx::query("UPDATE index_storage SET value = ? WHERE namespace = 'durable-worker-oplog' AND key = ? AND id = ?")
                    .bind(golem_common::serialization::serialize(&replacement).map_err(anyhow::Error::msg)?)
                    .bind(caller.storage_key())
                    .bind(i64::try_from(index)?)
                    .execute(&pool)
                    .await?
                    .rows_affected(),
                1,
            );
        }
        pool.close().await;
    }

    let executor = start(deps, &context).await?;
    let mut preparation_claim = executor.gate_next_replay_access_admission(
        &caller.agent_id,
        "prepare-invocation",
        golem_worker_executor_test_utils::ReplayAdmissionStage::AfterDeferredStart,
    );
    let repaired = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        let caller_key = caller_key.clone();
        let key = key.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &caller_key,
                    &key,
                    "run_ephemeral",
                    data_value!(true),
                )
                .await
        }
    });
    if damage != "missing" {
        tokio::time::timeout(Duration::from_secs(30), preparation_claim.entered()).await?;
    }
    preparation_claim.release();
    if damage != "none" {
        let error = repaired
            .await?
            .expect_err("invalid preparation must refuse repair");
        let Some(WorkerExecutorError::InvocationFailed { error: cause, .. }) = error.worker_error()
        else {
            panic!("{damage}: expected a typed invocation failure, got {error:?}");
        };
        use golem_common::model::oplog::AgentError as Trap;
        assert!(
            match (damage, cause) {
                ("missing", Trap::InternalError(details)) => details.ends_with(
                    "expected recorded golem::rpc::wasm-rpc::prepare-invocation Start, got completed parent has no recorded host-internal child"
                ),
                ("incomplete", Trap::InternalError(details)) => details.ends_with(
                    "expected completed host-internal child, got completed parent has an unfinished host-internal child"
                ),
                ("fingerprint", Trap::Unknown(details)) => details.ends_with(
                    "awaited RPC binding differs from its recorded preparation"
                ),
                _ => false,
            },
            "{damage}: {error:?}"
        );
        assert_eq!(
            executor.oplog_service_call_count(&bound.target.agent_id, "create_fresh"),
            0
        );
        assert_eq!(
            executor
                .get_oplog(&bound.target, OplogIndex::INITIAL)
                .await?
                .iter()
                .filter(|entry| matches!(entry.entry, PublicOplogEntry::PendingAgentInvocation(_)))
                .count(),
            target_before
                .iter()
                .filter(|entry| matches!(entry.entry, PublicOplogEntry::PendingAgentInvocation(_)))
                .count(),
            "invalid preparation must not dispatch the method"
        );
        return Ok(());
    }
    assert_eq!(
        repaired.await??.into_typed::<Vec<u32>>()?,
        vec![20, 70, 130]
    );
    let after = executor.stored_oplog(&caller.agent_id).await;
    assert_eq!(
        after
            .iter()
            .filter(|entry| matches!(
                entry,
                OplogEntry::Start {
                    function_name: HostFunctionName::GolemRpcWasmRpcPrepareInvocation,
                    ..
                }
            ))
            .count(),
        1,
        "reconstruction must consume, not repeat, the preparation child"
    );
    assert_eq!(
        after
            .iter()
            .filter(|entry| matches!(entry,
                OplogEntry::End { start_index, .. } if *start_index == bound.source.start_index
            ))
            .count(),
        1
    );
    assert_eq!(
        executor.oplog_service_call_count(&bound.target.agent_id, "create_fresh"),
        0,
        "repair must use the recorded target, not create a replacement"
    );
    let mut recovered_bindings = Vec::new();
    for entry in &after {
        if let OplogEntry::AwaitedRpc { record, .. } = entry {
            recovered_bindings.push(
                executor
                    .stored_payload::<AwaitedRpcRecord>(&caller.agent_id, record.clone())
                    .await?,
            );
        }
    }
    assert_eq!(
        recovered_bindings,
        vec![AwaitedRpcRecord::Bound { binding: bound }]
    );
    Ok(())
}

/// Holds the reply to the first accepted reservation until the test releases it, so the source
/// dispatches only then.
#[derive(Default)]
struct HeldReservationReply {
    accepted: AtomicUsize,
    held: tokio::sync::Notify,
    released: tokio::sync::Notify,
}

#[async_trait]
impl RpcDecorator for HeldReservationReply {
    async fn relay_awaited_rpc(
        &self,
        inner: &dyn Rpc,
        request: AwaitedRpcRelayRequest,
    ) -> Result<awaited_rpc_relay_response::Result, WorkerExecutorError> {
        let reservation = matches!(
            request.operation,
            Some(awaited_rpc_relay_request::Operation::Reserve(_))
        );
        let result = inner.relay_awaited_rpc(request).await;
        if reservation && result.is_ok() && self.accepted.fetch_add(1, Ordering::SeqCst) == 0 {
            self.held.notify_one();
            self.released.notified().await;
        }
        result
    }
}

/// The target is reverted after it reserved a streaming call and before the call arrives. The
/// target accepted nothing, so the source reserves and sends the call with its streams again.
#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn a_streaming_call_whose_reservation_a_revert_removed_is_sent_again(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let reservations = Arc::new(HeldReservationReply::default());
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_rpc: Some(reservations.clone().wrap_rpc()),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let target_key = agent_key!("StreamingRpcTarget", "lost-reservation");
    let target = executor
        .start_agent(&component.id, target_key.clone())
        .await?;
    executor
        .invoke_and_await_agent(&component, &target_key, "scalar_value", data_value!())
        .await?;
    let before_reservation = OplogIndex::from_u64(executor.get_oplog_last_index(&target).await?);

    let call = tokio::spawn({
        let executor = executor.clone();
        let component = component.clone();
        async move {
            executor
                .invoke_and_await_typed::<Vec<u64>>(
                    &component,
                    &agent_key!("StreamingRpcCaller", "lost-reservation"),
                    "streaming_increment",
                    data_value!(false),
                )
                .await
        }
    });
    within(
        GATE_TIMEOUT,
        "the target to reserve the call",
        reservations.held.notified(),
    )
    .await?;
    executor
        .revert(
            &target,
            RevertWorkerTarget::RevertToOplogIndex(RevertToOplogIndex {
                last_oplog_index: before_reservation,
            }),
        )
        .await?;
    reservations.released.notify_one();

    call.await??;
    assert_eq!(
        reservations.accepted.load(Ordering::SeqCst),
        2,
        "the source must reserve again before it sends the call again"
    );
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &target_key, "scalar_value", data_value!())
            .await?
            .into_typed::<u64>()?,
        1,
        "the target must run the call once"
    );
    Ok(())
}

#[test]
#[timeout("2 minutes")]
async fn awaited_scalar_and_streaming_rpc_proofs_cross_the_wire(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc_rust")] fixture: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let crate::fork::RemoteStreamingRpc {
        executor,
        evidence: wire,
    } = crate::fork::start_with_remote_streaming_rpc(deps, &context).await?;
    let component = executor
        .component_dep(&context.default_environment_id, fixture)
        .store()
        .await?;
    let caller_key = agent_key!("StreamingRpcCaller", "awaited-proof-wire");
    let caller = executor
        .start_agent(&component.id, caller_key.clone())
        .await?;
    let scalar = executor
        .invoke_and_await_agent(&component, &caller_key, "call_stream_free", data_value!())
        .await?
        .into_typed::<u64>()?;
    assert_eq!(scalar, 1);
    let scalar_sessions = wire.session_requests.load(Ordering::SeqCst);
    assert!(
        scalar_sessions > 0,
        "scalar proof must travel through the session transport"
    );
    let stream = executor
        .invoke_and_await_agent(&component, &caller_key, "run_ephemeral", data_value!(true))
        .await?
        .into_typed::<Vec<u32>>()?;
    assert_eq!(stream, vec![20, 70, 130]);
    assert!(wire.session_requests.load(Ordering::SeqCst) > scalar_sessions);
    assert_eq!(
        executor
            .stored_oplog(&caller.agent_id)
            .await
            .iter()
            .filter(|entry| matches!(entry, OplogEntry::AwaitedRpc { .. }))
            .count(),
        2,
        "each wire dispatch must retain its immutable source binding"
    );
    let target_key = agent_key!("StreamingRpcTarget", "awaited-proof-wire");
    assert_eq!(
        executor
            .invoke_and_await_agent(&component, &target_key, "scalar_value", data_value!())
            .await?
            .into_typed::<u64>()?,
        1
    );

    // The target names the caller's invocation as the parent of the scalar call that crossed the
    // wire, and no parent for the call from outside Golem.
    let caller_oplog = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
    let call = caller_oplog
        .iter()
        .find_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(started) => match &started.invocation {
                PublicAgentInvocation::AgentMethodInvocation(method)
                    if method.method_name == "call_stream_free" =>
                {
                    Some(method.invocation_id)
                }
                _ => None,
            },
            _ => None,
        })
        .ok_or_else(|| anyhow!("the caller started call_stream_free"))?;
    let mut targets = Vec::new();
    for entry in executor.stored_oplog(&caller.agent_id).await {
        if let OplogEntry::AwaitedRpc { record, .. } = entry
            && let AwaitedRpcRecord::Bound { binding } =
                executor.stored_payload(&caller.agent_id, record).await?
        {
            targets.push(binding.target);
        }
    }
    let target_oplog = executor.get_oplog(&targets[0], OplogIndex::INITIAL).await?;
    let parents: Vec<_> = target_oplog
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::AgentInvocationStarted(started) => match &started.invocation {
                PublicAgentInvocation::AgentMethodInvocation(method) => {
                    Some((method.method_name.clone(), method.parent_invocation.clone()))
                }
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert_eq!(
        parents,
        vec![
            (
                "increment_scalar".to_string(),
                Some(PublicParentInvocation::Invocation(
                    PublicParentInvocationId {
                        invocation_id: OwnedInvocationId::new(caller.agent_id, call).to_string(),
                    }
                ))
            ),
            ("scalar_value".to_string(), None),
        ],
        "the scalar call records the invocation that made it"
    );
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;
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
    let SchemaValue::Record { fields } = &result else {
        panic!("expected streaming RPC report record");
    };
    assert_eq!(fields.len(), 10, "the report record has ten fields");
    assert_eq!(
        StreamingRpcReport::from_value(&result)?,
        StreamingRpcReport {
            input_only: vec![1, 2, 3],
            output_only: vec![4, 5, 6],
            simultaneous: vec![70, 80, 90],
            nested_labels: vec!["left".to_string(), "right".to_string()],
            nested_values: vec![10, 11],
            nested_item_labels: vec!["first".to_string(), "second".to_string()],
            nested_item_values: vec![vec![1, 2], vec![3, 4, 5]],
            first_sibling: vec!["a".to_string(), "b".to_string()],
            second_sibling: (0..64).collect(),
            after_consumer_drop: 42,
        }
    );

    let producer_error = invoke_agent_session(
        &executor,
        &component,
        &caller_agent_id,
        "call_producer_error",
        data_value!(),
    )
    .await?
    .expect_err("producer stream error must fail the invocation session");
    // The session reports only the failure message, so the trap is matched in its text.
    assert!(
        producer_error.contains("Component trapped"),
        "unexpected producer error: {producer_error}"
    );

    let stream_free_caller_id = agent_key!("StreamingRpcCaller", "stream_free_after_stream_error");
    executor
        .start_agent(&component.id, stream_free_caller_id.clone())
        .await?;
    let first = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &stream_free_caller_id,
            "call_stream_free",
            data_value!(),
        )
        .await?;
    let second = executor
        .invoke_and_await_typed::<u64>(
            &component,
            &stream_free_caller_id,
            "call_stream_free",
            data_value!(),
        )
        .await?;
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;
    for (kind, outcome) in [(0u8, 73u32), (1, 1), (2, 2), (3, 2)] {
        let name = format!("outcome-{kind}");
        let caller_id = agent_key!("StreamingRpcCaller", name.clone());
        let caller = executor
            .start_agent(&component.id, caller_id.clone())
            .await?;
        let result = executor
            .invoke_and_await_typed::<Vec<u32>>(
                &component,
                &caller_id,
                "catch_producer_outcome",
                data_value!(kind),
            )
            .await?;
        assert_eq!(result, vec![17, 29, outcome, 1]);

        executor.simulated_crash(&caller).await?;
        // A fresh call reconstructs the completed reading invocation, including its outcome
        // observation and the effect that was conditional on that outcome.
        executor
            .invoke_and_await_agent(&component, &caller_id, "create_input_gate", data_value!())
            .await?;
        let effect_id = agent_key!("StreamingRpcTarget", format!("{name}-outcome-effect"));
        let count = executor
            .invoke_and_await_typed::<u64>(&component, &effect_id, "scalar_value", data_value!())
            .await?;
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
            wrap_rpc: Some(
                Arc::new(RecordingRpc::new(
                    "increment_scalar",
                    rpc_attempt_keys.clone(),
                ))
                .wrap_rpc(),
            ),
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
    let app = {
        let request_received = request_received.clone();
        let response_gate = response_gate.clone();
        let request_count = request_count.clone();
        Router::new().route(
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
        )
    };
    let server = LocalHttpServer::serve(app).await?;
    let port = server.port();

    let invocation = executor.spawn_invoke_and_await(
        &component,
        &caller_id,
        "call_stream_free_while_fetching",
        data_value!("127.0.0.1", port),
    );
    within(
        GATE_TIMEOUT,
        "caller did not issue the HTTP request",
        request_received.acquire(),
    )
    .await??
    .forget();

    // Longer than the default RPC suspension delay, so a suspension attempt happens while the
    // HTTP request is still in flight.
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
        target_oplog.method_starts("increment_scalar").is_empty(),
        "the target increment ran while it was waiting for the only active-agent slot"
    );

    // Releasing the HTTP response lets the retried suspension persist.
    response_gate.add_permits(1);
    executor
        .wait_for_oplog(
            &caller,
            CALL_TIMEOUT,
            "the RPC suspension retry after HTTP completed",
            |oplog| {
                oplog
                    .iter()
                    .any(|entry| matches!(entry.entry, PublicOplogEntry::Suspend(_)))
            },
        )
        .await?;

    let first = within(
        GATE_TIMEOUT,
        "RPC did not complete after its scheduled wake",
        invocation,
    )
    .await???
    .into_typed::<u64>()?;
    // The RPC completed once, after retried dispatches with one idempotency key, and the target
    // ran it exactly once.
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
        .invoke_and_await_typed::<u64>(&component, &target_id, "increment_scalar", data_value!())
        .await?;
    assert_eq!(second, 2);

    drop(server);
    Ok(())
}

/// The report of `TsStreamingRpcCaller.run` in the `agent_rpc` component.
#[derive(Debug, PartialEq, FromSchema)]
struct TsStreamingRpcReport {
    input_only: Vec<u32>,
    output_only: Vec<u32>,
    simultaneous: Vec<u32>,
    forwarded: Vec<u32>,
    nested_labels: Vec<String>,
    nested_values: Vec<u32>,
    nested_item_labels: Vec<String>,
    nested_item_values: Vec<Vec<u32>>,
    first_sibling: Vec<String>,
    second_sibling: Vec<u32>,
    output_first: u32,
    after_consumer_return: u32,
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc).await?;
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
    let SchemaValue::Record { fields } = &result else {
        panic!("expected TypeScript streaming RPC report record");
    };
    assert_eq!(fields.len(), 12, "the report record has twelve fields");
    assert_eq!(
        TsStreamingRpcReport::from_value(&result)?,
        TsStreamingRpcReport {
            input_only: vec![1, 2, 3],
            output_only: vec![4, 5, 6],
            simultaneous: vec![70, 80, 90],
            forwarded: vec![12, 13, 14],
            nested_labels: vec!["left".to_string(), "right".to_string()],
            nested_values: vec![10, 11],
            nested_item_labels: vec!["first".to_string(), "second".to_string()],
            nested_item_values: vec![vec![1, 2], vec![3, 4, 5]],
            first_sibling: vec!["a".to_string(), "b".to_string()],
            second_sibling: (0..64).collect(),
            output_first: 100,
            after_consumer_return: 42,
        }
    );

    let producer_error = invoke_agent_session(
        &executor,
        &component,
        &caller_agent_id,
        "callProducerError",
        data_value!(),
    )
    .await?
    .expect_err("TypeScript producer stream error must fail the invocation session");
    // The session reports only the failure message, so the trap is matched in its text.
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
        .invoke_and_await_typed::<u32>(
            &component,
            &stream_free_caller_id,
            "callStreamFree",
            data_value!(),
        )
        .await?;
    let second = executor
        .invoke_and_await_typed::<u32>(
            &component,
            &stream_free_caller_id,
            "callStreamFree",
            data_value!(),
        )
        .await?;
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc).await?;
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

    let invocation = executor.spawn_invoke_and_await(
        &component,
        &caller_agent_id,
        "earlyOutputDropThenPing",
        data_value!(),
    );
    within(
        SETTLE_TIMEOUT,
        "transform did not reach its success barrier",
        transform_success.entered(),
    )
    .await?;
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
        .ok_or_else(|| anyhow!("target transform has no Started entry"))?;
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
            anyhow!("target transform {transform_key} has no matching Finished entry")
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
        .ok_or_else(|| anyhow!("target ping has no Started entry"))?;
    OplogRules::of(&oplog[transform_finished + 1..ping_started])
        .count("Start or End", Count::exactly(0), is_start_or_end)
        .check();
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
        .ok_or_else(|| anyhow!("subsequent invocation has no Finished entry"))?;
    OplogRules::of(&oplog[ping_finished + 1..])
        .count("Start or End", Count::exactly(0), is_start_or_end)
        .check();
    Ok(())
}

fn is_start_or_end(entry: &PublicOplogEntry) -> bool {
    matches!(entry, PublicOplogEntry::Start(_) | PublicOplogEntry::End(_))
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;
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
        .map_err(|error| anyhow!("failed to create caller input gate: {error}"))?
        .into_typed::<PromiseId>()?;
    let invocation = executor.spawn_invoke_and_await(
        &component,
        &caller_agent_id,
        "recover_input_after_caller_crash",
        data_value!(gate.clone()),
    );
    executor
        .wait_for_status(&caller, AgentStatus::Suspended, SETTLE_TIMEOUT)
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
        .map_err(|error| anyhow!("caller recovery invocation failed: {error}"))?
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;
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
        .invoke_and_await_typed::<PromiseId>(
            &component,
            &caller_agent_id,
            "create_input_gate",
            data_value!(),
        )
        .await?;
    let invocation = executor.spawn_invoke_and_await(
        &component,
        &caller_agent_id,
        "recover_input_after_caller_crash",
        data_value!(gate.clone()),
    );
    executor
        .wait_for_oplog(
            &target,
            SETTLE_TIMEOUT,
            "the callee's first committed output item",
            |oplog| {
                oplog
                    .iter()
                    .any(|entry| matches!(entry.entry, PublicOplogEntry::StreamItems(_)))
            },
        )
        .await?;

    let _ = executor.simulated_crash(&target).await;
    executor
        .complete_promise(&executor.context.default_environment_id, &gate, Vec::new())
        .await?;

    let result = invocation
        .await?
        .map_err(|error| anyhow!("callee recovery invocation failed: {error}"))?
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
        durable_read_case(last_unique_id, deps, fixture, independent_output).await?;
    }
    Ok(())
}

/// A durable stream read between `StreamingRpcCaller` and `StreamingRpcTarget`, gated by a
/// promise. With `independent_output`, the caller reads the target's output and the target owns
/// the gate; otherwise, the target reads the caller's input and the caller owns the gate.
async fn durable_read_case(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    fixture: &PrecompiledComponent,
    independent_output: bool,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        fixture,
        TestExecutorOverrides::configured(|config| {
            config.suspend.wait_suspend_grace = Duration::from_millis(100);
            config.suspend.wait_suspend_check_interval = Duration::from_millis(100);
            config.suspend.rpc_poll_after = Duration::from_secs(2);
        }),
    )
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
        .invoke_and_await_typed::<PromiseId>(&component, gate_owner, gate_method, data_value!())
        .await?;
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
    let consumer = if independent_output { &caller } else { &target };

    // Each phase must finish while the gated invocation is still running.
    let invocation = executor.invoke_and_await_agent(&component, &caller_id, method, input);
    tokio::pin!(invocation);
    tokio::select! {
        result = &mut invocation => panic!("stream completed before its gate: {result:?}"),
        established = within(
            SETTLE_TIMEOUT,
            "the RPC End and the consumer's first item",
            stream_established(&executor, &caller, consumer),
        ) => { established??; }
    }
    tokio::select! {
        result = &mut invocation => panic!("stream completed before its gate: {result:?}"),
        parked = within(
            SETTLE_TIMEOUT,
            "both owners to be suspended and unloaded",
            both_observed_unloaded(&executor, [&caller, &target]),
        ) => { parked??; }
    }
    // A promise wakes its waiter, not an arbitrary remote stream consumer. The consumer
    // must independently reconstruct from its persisted recheck before the gate is released.
    let loads = executor.instance_load_count(&consumer.agent_id);
    tokio::select! {
        result = &mut invocation => panic!("stream completed before its gate: {result:?}"),
        resumed = within(RELOAD_TIMEOUT, "the consumer to load again", async {
            while executor.instance_load_count(&consumer.agent_id) <= loads {
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        }) => { resumed?; }
    }
    executor
        .complete_promise(&executor.context.default_environment_id, &gate, Vec::new())
        .await?;
    let result = within(SETTLE_TIMEOUT, "the invocation result", invocation).await??;

    // The consumer read every item once, in order, then the finished terminal.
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
        .invoke_and_await_typed::<u64>(&component, &caller_id, "call_stream_free", data_value!())
        .await?;
    assert_eq!(follow_up, if independent_output { 2 } else { 1 });
    Ok(())
}

/// Polls until the caller's RPC has its `End` and the consumer has read its first item.
async fn stream_established(
    executor: &TestWorkerExecutor,
    caller: &OwnedAgentId,
    consumer: &OwnedAgentId,
) -> anyhow::Result<()> {
    loop {
        let history = executor.get_oplog(caller, OplogIndex::INITIAL).await?;
        let rpc_ended = history
            .starts_of("golem::rpc::wasm-rpc::invoke_and_await")
            .first()
            .is_some_and(|start| !history.call(start.oplog_index).ends.is_empty());
        let consumed =
            input_consumer_history(&executor.get_oplog(consumer, OplogIndex::INITIAL).await?)?;
        if rpc_ended
            && consumed
                .iter()
                .any(|record| matches!(record, StreamSessionRecord::ConsumerItemValue(_)))
        {
            return Ok(());
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// Polls until each of `owners` has been seen `Suspended` and unloaded in one poll, not
/// necessarily at the same time as the other.
async fn both_observed_unloaded(
    executor: &TestWorkerExecutor,
    owners: [&OwnedAgentId; 2],
) -> anyhow::Result<()> {
    let mut observed_unloaded = [false; 2];
    loop {
        for (index, owner) in owners.into_iter().enumerate() {
            if executor.get_worker_metadata(owner).await?.status == AgentStatus::Suspended
                && !executor.worker_is_loaded(owner).await
            {
                observed_unloaded[index] = true;
            }
        }
        if observed_unloaded == [true, true] {
            return Ok(());
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;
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

    let SchemaValue::Record { fields } = &result else {
        panic!("expected streaming RPC report record");
    };
    assert_eq!(fields.len(), 10, "the report record has ten fields");
    assert_eq!(
        StreamingRpcReport::from_value(&result)?.after_consumer_drop,
        42
    );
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
    let ExecutorTest {
        context,
        executor,
        component: ts_component,
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc).await?;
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
    let checks = Arc::new(AtomicUsize::new(0));
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(
        deps,
        last_unique_id,
        agent_rpc,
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;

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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;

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

    let oplog = executor.get_oplog(&parent, OplogIndex::INITIAL).await?;
    assert!(
        oplog
            .iter()
            .any(|entry| matches!(entry.entry, PublicOplogEntry::Error(_)))
    );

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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;

    let parent_agent_id = agent_key!("RustParent", "fallible-create-missing-target");
    let parent = executor
        .start_agent(&component.id, parent_agent_id.clone())
        .await?;

    let result = executor
        .invoke_and_await_typed::<String>(
            &component,
            &parent_agent_id,
            "inspect_missing_rpc_type",
            data_value!(),
        )
        .await?;

    assert!(result.contains("RemoteAgentError"));
    assert!(result.contains("InvalidType"));
    assert!(result.contains("MissingReflectedType"));

    let oplog = executor.get_oplog(&parent, OplogIndex::INITIAL).await?;
    assert!(
        oplog
            .iter()
            .all(|entry| !matches!(entry.entry, PublicOplogEntry::Error(_)))
    );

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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;

    let agent_id = agent_key!("RpcCaller", "counter_resource_test_1");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "test1", data_value!())
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    assert_eq!(
        result.into_typed::<Vec<(String, u64)>>()?,
        vec![
            ("counter_resource_test_1_test1_counter3".to_string(), 3),
            ("counter_resource_test_1_test1_counter2".to_string(), 3),
            ("counter_resource_test_1_test1_counter1".to_string(), 3),
        ]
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;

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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;

    let agent_id = agent_key!("RpcCaller", "counter_resource_test_2_with_restart");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let result1 = executor
        .invoke_and_await_agent(&component, &agent_id, "test2", data_value!())
        .await?;

    let executor = executor.restart(Teardown::Drop).await?;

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
    let ExecutorTest {
        context,
        executor,
        component: caller_component,
    } = ExecutorTest::start(deps, last_unique_id, host_api_tests).await?;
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
        .invoke_and_await_typed::<Result<(), String>>(
            &caller_component,
            &caller,
            "outbound_agent_rpc_trigger_result",
            data_value!("Counter", "fire-and-forget-replay-target", "increment"),
        )
        .await?;
    assert_eq!(invoked, Ok(()));

    let recorded = executor
        .get_oplog(&caller_worker, OplogIndex::INITIAL)
        .await?;
    assert_converted_rpc_span_lifecycle(&recorded, 1);

    let after_delivery = executor
        .invoke_and_await_typed::<u32>(&counter_component, &counter, "increment", data_value!())
        .await?;
    assert_eq!(after_delivery, 2);

    let executor = executor.restart(Teardown::Drop).await?;

    executor
        .invoke_and_await_agent(&caller_component, &caller, "get_self_uri", data_value!())
        .await?;

    let after_replay = executor
        .invoke_and_await_typed::<u32>(&counter_component, &counter, "increment", data_value!())
        .await?;
    assert_eq!(after_replay, 3);

    Ok(())
}

/// Whether the guest answered with the text of an `RpcError::NotFound`.
fn is_rpc_not_found<T>(result: &Result<T, String>) -> bool {
    matches!(result, Err(error) if error.starts_with("RpcError::NotFound("))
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
    let caller_id = crate::agent::keyed_agent_id(caller_component.environment_id, caller);
    let caller_fingerprint = executor.get_worker_metadata(&caller_id).await?.fingerprint;
    let result = executor
        .invoke_and_await_typed::<Result<(), String>>(
            caller_component,
            caller,
            method,
            data_value!("increment"),
        )
        .await?;
    assert!(
        is_rpc_not_found(&result),
        "{method} through a handle to a deleted incarnation must fail as not found: {result:?}"
    );
    executor
        .invoke_and_await_agent(caller_component, caller, "get_self_uri", data_value!())
        .await?;
    assert_eq!(
        executor.get_worker_metadata(&caller_id).await?.fingerprint,
        caller_fingerprint,
        "{method} must leave the caller usable as the same incarnation, not a recreated one"
    );
    Ok(())
}

/// A `GolemHostApi` caller that keeps an RPC handle to the `target_type` agent of
/// `target_name` in the `target` component, after one successful call of `method` through it.
struct KeptHandle {
    context: TestContext,
    executor: TestWorkerExecutor,
    caller_component: ComponentDto,
    target_component: ComponentDto,
    caller: ParsedAgentKey,
    target: ParsedAgentKey,
    target_worker: OwnedAgentId,
}

impl KeptHandle {
    async fn keep(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        host_api_tests: &PrecompiledComponent,
        target: &PrecompiledComponent,
        caller_name: &str,
        target_call: (&str, &str, &str),
    ) -> anyhow::Result<Self> {
        let context = TestContext::new(last_unique_id);
        let executor = start(deps, &context).await?;
        Self::keep_on(
            context,
            executor,
            host_api_tests,
            target,
            caller_name,
            target_call,
        )
        .await
    }

    /// As [`KeptHandle::keep`], on an executor started with `overrides`.
    async fn keep_with(
        last_unique_id: &LastUniqueId,
        deps: &WorkerExecutorTestDependencies,
        host_api_tests: &PrecompiledComponent,
        target: &PrecompiledComponent,
        caller_name: &str,
        target_call: (&str, &str, &str),
        overrides: TestExecutorOverrides,
    ) -> anyhow::Result<Self> {
        let context = TestContext::new(last_unique_id);
        let executor = start_with_overrides(deps, &context, overrides).await?;
        Self::keep_on(
            context,
            executor,
            host_api_tests,
            target,
            caller_name,
            target_call,
        )
        .await
    }

    async fn keep_on(
        context: TestContext,
        executor: TestWorkerExecutor,
        host_api_tests: &PrecompiledComponent,
        target: &PrecompiledComponent,
        caller_name: &str,
        (target_type, target_name, method): (&str, &str, &str),
    ) -> anyhow::Result<Self> {
        let caller_component = executor
            .component_dep(&context.default_environment_id, host_api_tests)
            .store()
            .await?;
        let target_component = executor
            .component_dep(&context.default_environment_id, target)
            .store()
            .await?;
        let caller = agent_key!("GolemHostApi", caller_name);
        let target = agent_key!(target_type, target_name);
        executor
            .start_agent(&caller_component.id, caller.clone())
            .await?;
        let kept = executor
            .invoke_and_await_typed::<Result<(), String>>(
                &caller_component,
                &caller,
                "keep_agent_rpc",
                data_value!(target_type, target_name, method),
            )
            .await?;
        assert_eq!(kept, Ok(()), "keeping the RPC handle must succeed");
        let target_worker = crate::agent::keyed_agent_id(target_component.environment_id, &target);
        Ok(Self {
            context,
            executor,
            caller_component,
            target_component,
            caller,
            target,
            target_worker,
        })
    }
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
    let KeptHandle {
        executor,
        caller_component,
        target_component: counter_component,
        caller,
        target: counter,
        target_worker: counter_worker,
        ..
    } = KeptHandle::keep(
        last_unique_id,
        deps,
        host_api_tests,
        agent_counters,
        "kept-handle-recreated-caller",
        ("Counter", "kept-handle-recreated-child", "increment"),
    )
    .await?;

    executor.delete_worker(&counter_worker).await?;
    let recreated = executor
        .invoke_and_await_typed::<u32>(&counter_component, &counter, "increment", data_value!())
        .await?;
    assert_eq!(recreated, 1);
    assert!(
        executor
            .worker_is_loaded(&crate::agent::keyed_agent_id(
                caller_component.environment_id,
                &caller
            ))
            .await,
        "the stale-client check must run with the caller still loaded"
    );

    for method in KEPT_RPC_CALLS {
        assert_kept_rpc_call_is_not_found(&executor, &caller_component, &caller, method).await?;
    }

    let after = executor
        .invoke_and_await_typed::<u32>(&counter_component, &counter, "increment", data_value!())
        .await?;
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
    let KeptHandle {
        context,
        executor,
        caller_component,
        caller,
        target_worker: counter_worker,
        ..
    } = KeptHandle::keep(
        last_unique_id,
        deps,
        host_api_tests,
        agent_counters,
        "kept-handle-deleted-caller",
        ("Counter", "kept-handle-deleted-child", "increment"),
    )
    .await?;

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
    let KeptHandle {
        executor,
        caller_component,
        target_component: counter_component,
        caller,
        target_worker: counter_worker,
        ..
    } = KeptHandle::keep(
        last_unique_id,
        deps,
        host_api_tests,
        agent_counters,
        "kept-handle-updated-caller",
        ("Counter", "kept-handle-updated-child", "increment"),
    )
    .await?;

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

    let KeptHandle {
        context,
        executor,
        caller_component,
        caller,
        target_worker,
        ..
    } = KeptHandle::keep(
        last_unique_id,
        deps,
        host_api_tests,
        agent_rpc_rust,
        "kept-handle-streaming-caller",
        ("StreamingRpcTarget", "kept-handle-streaming-child", "ping"),
    )
    .await?;

    let streamed = executor
        .invoke_and_await_typed::<Result<Vec<u64>, String>>(
            &caller_component,
            &caller,
            STREAMING_CALL,
            data_value!("increment_stream"),
        )
        .await?;
    assert_eq!(streamed, Ok(vec![1]));

    executor.delete_worker(&target_worker).await?;
    let mut executor = executor;

    for restarted in [false, true] {
        if restarted {
            drop(executor);
            executor = start(deps, &context).await?;
        }
        let result = executor
            .invoke_and_await_typed::<Result<Vec<u64>, String>>(
                &caller_component,
                &caller,
                STREAMING_CALL,
                data_value!("increment_stream"),
            )
            .await?;
        assert!(
            is_rpc_not_found(&result),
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

    let KeptHandle {
        context,
        executor,
        caller_component,
        target_component,
        caller,
        target,
        target_worker,
    } = KeptHandle::keep(
        last_unique_id,
        deps,
        host_api_tests,
        agent_rpc_rust,
        "kept-stream-recreated-caller",
        ("StreamingRpcTarget", "kept-stream-recreated-child", "ping"),
    )
    .await?;

    let streamed = executor
        .invoke_and_await_typed::<Result<Vec<u64>, String>>(
            &caller_component,
            &caller,
            STREAMING_CALL,
            data_value!("increment_stream"),
        )
        .await?;
    assert_eq!(streamed, Ok(vec![1]));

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
        .invoke_and_await_typed::<u64>(
            &target_component,
            &target,
            "increment_scalar",
            data_value!(),
        )
        .await?;
    assert_eq!(fresh, 1);

    let mut executor = executor;
    for restarted in [false, true] {
        if restarted {
            drop(executor);
            executor = start(deps, &context).await?;
        }
        let result = executor
            .invoke_and_await_typed::<Result<Vec<u64>, String>>(
                &caller_component,
                &caller,
                STREAMING_CALL,
                data_value!("increment_stream"),
            )
            .await?;
        assert!(
            is_rpc_not_found(&result),
            "a stream through the old handle must fail as not found (restarted: {restarted}): {result:?}"
        );
        let value = executor
            .invoke_and_await_typed::<u64>(
                &target_component,
                &target,
                "scalar_value",
                data_value!(),
            )
            .await?;
        assert_eq!(
            value, 1,
            "the stream must not reach the replacement (restarted: {restarted})"
        );
    }
    let fresh = executor
        .invoke_and_await_typed::<u64>(
            &target_component,
            &target,
            "increment_scalar",
            data_value!(),
        )
        .await?;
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

        let invocation = executor.spawn_invoke_and_await_with_key(
            &caller_component,
            &caller_id,
            &invocation_key,
            "outbound_agent_rpc_trigger_result",
            data_value!("Counter", counter_name.clone(), "increment"),
        );
        gate.committed().await;

        // The crash prefix holds the RPC Start with its embedded span, and the End only when
        // the checkpoint is the End.

        let prefix = executor.get_oplog(&caller, OplogIndex::INITIAL).await?;
        let rpc_starts = rpc_start_indices(&prefix);
        assert_eq!(rpc_starts.len(), 1, "checkpoint {checkpoint:?}");
        let invocation_span = prefix
            .starts_of("golem::rpc::wasm-rpc::trigger")
            .into_iter()
            .find_map(|entry| match &entry.entry {
                PublicOplogEntry::Start(start) => {
                    start.span_started.as_ref().map(|span| span.span_id.clone())
                }
                _ => None,
            })
            .expect("fire-and-forget RPC Start must embed its invocation span");
        assert_eq!(
            prefix.call(rpc_starts[0]).ends.len(),
            usize::from(checkpoint == RpcCheckpoint::End),
            "wrong terminal prefix at {checkpoint:?}: {prefix:#?}"
        );
        gate.abort_return();
        invocation.abort();
        drop(gate);

        // Recovery reuses the RPC identity, runs the callee once and closes the span.
        let executor = executor.restart(Teardown::Drop).await?;

        let reused = executor
            .invoke_and_await_typed_with_key::<Result<(), String>>(
                &caller_component,
                &caller_id,
                &invocation_key,
                "outbound_agent_rpc_trigger_result",
                data_value!("Counter", counter_name, "increment"),
            )
            .await?;
        assert_eq!(reused, Ok(()), "checkpoint {checkpoint:?}");

        let next_counter_value = executor
            .invoke_and_await_typed::<u32>(
                &counter_component,
                &counter_id,
                "increment",
                data_value!(),
            )
            .await?;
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
        let rpc_ends = recovered.call(rpc_starts[0]).ends;
        assert_eq!(
            rpc_ends.len(),
            1,
            "recovery must attach one terminal to the original RPC Start at {checkpoint:?}"
        );
        assert!(
            rpc_ends.iter().any(|entry| matches!(&entry.entry,
                PublicOplogEntry::End(end)
                    if end.span_finished.as_ref().is_some_and(|span| span.span_id == invocation_span))),
            "recovery must close the embedded invocation span at {checkpoint:?}"
        );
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
        OplogRules::of(&public)
            .calls(Calls::named("golem::rpc::wasm-rpc::invoke_and_await"))
            .any_has(Terminals::at_least(1).ends_only())
            .check();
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

fn rpc_start_indices(oplog: &[PublicOplogEntryWithIndex]) -> Vec<OplogIndex> {
    oplog
        .starts_of("golem::rpc::wasm-rpc::trigger")
        .into_iter()
        .map(|entry| entry.oplog_index)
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;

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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;

    let agent_id = agent_key!("RpcCaller", "counter_resource_test_3_with_restart");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let result1 = executor
        .invoke_and_await_agent(&component, &agent_id, "test3", data_value!())
        .await?;

    let executor = executor.restart(Teardown::Drop).await?;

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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;

    let agent_id = agent_key!("RpcCaller", "context_inheritance");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "test4", data_value!())
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    let (args, mut env) = result.into_typed::<(Vec<String>, Vec<(String, String)>)>()?;
    env.sort_by_key(|(k, _v)| k.clone());

    assert_eq!(args, Vec::<String>::new());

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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;

    let agent_id = agent_key!("RpcCaller", "counter_resource_test_5");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let result = executor
        .invoke_and_await_agent(&component, &agent_id, "test5", data_value!())
        .await?;

    executor.check_oplog_is_queryable(&worker_id).await?;

    assert_eq!(result.into_typed::<Vec<u64>>()?, vec![3, 3, 3]);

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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;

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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;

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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_counters).await?;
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_counters).await?;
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_counters).await?;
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
#[timeout("2 minutes")]
async fn durable_awaited_rpc_reservation_refusal_never_dispatches(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_counters")] agent_counters: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let refusals = Arc::new(AtomicUsize::new(0));
    let executor = start_with_overrides(
        deps,
        &context,
        TestExecutorOverrides {
            wrap_rpc: Some(
                Arc::new(
                    RecordingRpc::new("increment", attempts.clone()).with_reservation_error(
                        WorkerExecutorError::invalid_request("source proof refused"),
                        refusals.clone(),
                    ),
                )
                .wrap_rpc(),
            ),
            ..Default::default()
        },
    )
    .await?;
    let component = executor
        .component_dep(&context.default_environment_id, agent_counters)
        .store()
        .await?;

    executor
        .invoke_and_await_agent(
            &component,
            &agent_key!("Counter", "reservation-refused"),
            "increment_through_rpc",
            data_value!(),
        )
        .await
        .expect_err("a durable source must refuse rather than retry without proof");
    assert!(
        refusals.load(Ordering::SeqCst) > 0,
        "the source must reach reservation"
    );
    assert!(attempts.lock().unwrap().is_empty());
    let target = agent_key!("Counter", "reservation-refused-inner");
    let count = executor
        .invoke_and_await_agent(&component, &target, "count", data_value!())
        .await?
        .into_typed::<u32>()?;
    assert_eq!(
        count, 0,
        "a reservation refusal must cause no target effect"
    );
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
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let refusals = Arc::new(AtomicUsize::new(0));
    let overrides = TestExecutorOverrides {
        wrap_rpc: Some(
            Arc::new(
                RecordingRpc::new("increment", attempts.clone()).with_reservation_error(
                    WorkerExecutorError::invalid_request(
                        "an ephemeral source cannot reserve with durable proof",
                    ),
                    refusals.clone(),
                ),
            )
            .wrap_rpc(),
        ),
        ..Default::default()
    };
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start_with_overrides(deps, last_unique_id, agent_counters, overrides).await?;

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
    assert_eq!(attempts.lock().unwrap().len(), 1);
    assert_eq!(refusals.load(Ordering::SeqCst), 0);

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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_counters).await?;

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

    let executor = executor.restart(Teardown::Drop).await?;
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
        .invoke_and_await_typed::<u32>(&component, &target_agent_id, "increment", data_value!())
        .await?;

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
        .await?
        .into_typed::<(bool, RpcCallOutcome)>()?;
    assert!(
        matches!(result, (true, RpcCallOutcome::Cancelled { .. })),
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;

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
                |span| span.outcome == PublicSpanOutcome::Cancelled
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
        wrap_rpc: Some(
            Arc::new(RecordingRpc::new(
                "inc_after_promise",
                recorded_attempts.clone(),
            ))
            .wrap_rpc(),
        ),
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
        .invoke_and_await_typed::<PromiseId>(
            &component,
            &target_id,
            "create_promise",
            data_value!(),
        )
        .await?;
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
    let invoke_start = *oplog
        .starts_of("golem::rpc::wasm-rpc::invoke_and_await")
        .first()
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
        .invoke_and_await_typed::<String>(&component, &caller_id, "name", data_value!())
        .await?;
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;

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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc).await?;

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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc).await?;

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

/// The TypeScript SDK answers `true` when a triggered invocation is cancelled after it started:
/// its cancel request is recorded. The invocation ignores the request and completes.
#[test]
#[timeout("2 minutes")]
#[tracing::instrument]
async fn ts_invocation_handle_requests_the_cancel_of_a_running_invocation(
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

    let agent_id = agent_key!("TsCancelTester", "ts_cancel_running");
    let worker_id = executor
        .start_agent(&component.id, agent_id.clone())
        .await?;

    let result = executor
        .invoke_and_await_agent(
            &component,
            &agent_id,
            "testCancelRunning",
            data_value!("ts_cancel_running_blocker"),
        )
        .await?;
    executor.check_oplog_is_queryable(&worker_id).await?;

    let Some(SchemaValue::Record { fields }) = result.value() else {
        panic!("expected the cancel-running report record: {result:?}");
    };
    let [
        SchemaValue::String(running_status),
        SchemaValue::String(cancel_answer),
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
    assert_eq!(cancel_answer, "requested");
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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc).await?;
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

/// The report of `TestAgent.reflectionDiscoveryTest` in the `agent_rpc` component.
#[derive(Debug, PartialEq, FromSchema)]
struct ReflectionDiscoveryReport {
    listed: bool,
    type_name: String,
    method_name: String,
    first_value: String,
    second_value: String,
    missing_name: bool,
    missing_id: bool,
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
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc).await?;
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
    let SchemaValue::Record { fields } = &report else {
        panic!("expected a reflection discovery report record");
    };
    assert_eq!(
        fields.len(),
        7,
        "expected seven fields in the reflection discovery report"
    );
    let value = "counter-reflection-ts_reflection_discovers_binds_and_invokes_durable_agent";
    assert_eq!(
        ReflectionDiscoveryReport::from_value(&report)?,
        ReflectionDiscoveryReport {
            listed: true,
            type_name: "Counter".to_string(),
            method_name: "get_value".to_string(),
            first_value: value.to_string(),
            second_value: value.to_string(),
            missing_name: true,
            missing_id: true,
        }
    );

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
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc).await?;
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

/// A promise ID as the TS `agent-rpc` component encodes it, with each UUID as a
/// `{highBits, lowBits}` record.
#[derive(Clone, FromSchema, IntoSchema)]
#[schema(rename_all = "camelCase")]
struct TsPromiseId {
    agent_id: TsAgentId,
    fingerprint: TsUuid,
    oplog_idx: u64,
}

#[derive(Clone, FromSchema, IntoSchema)]
struct TsAgentId {
    uuid: TsUuid,
}

#[derive(Clone, FromSchema, IntoSchema)]
#[schema(rename_all = "camelCase")]
struct TsUuid {
    high_bits: u64,
    low_bits: u64,
}

impl TsPromiseId {
    /// The promise ID of the promise that `agent_id` created.
    fn promise_id(&self, agent_id: AgentId) -> PromiseId {
        PromiseId {
            agent_id,
            fingerprint: AgentFingerprint(uuid::Uuid::from_u64_pair(
                self.fingerprint.high_bits,
                self.fingerprint.low_bits,
            )),
            oplog_idx: OplogIndex::from_u64(self.oplog_idx),
        }
    }
}

async fn wait_for_ts_block(
    executor: &TestWorkerExecutor,
    worker: &OwnedAgentId,
) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let oplog = executor.get_oplog(worker, OplogIndex::INITIAL).await?;
            if oplog.iter().any(|entry| {
                matches!(&entry.entry, PublicOplogEntry::AgentInvocationStarted(started)
                    if matches!(&started.invocation, PublicAgentInvocation::AgentMethodInvocation(call)
                        if call.method_name == "doBlock"))
            }) {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("TsBlockingAgent did not start doBlock"))?
}

#[test]
#[tracing::instrument]
async fn ts_cancel_unblocks_caller_while_callee_blocked(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc")] agent_rpc: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc).await?;
    let cancelled = TsCancelledCall::abort(
        &executor,
        &component,
        "cancel_unblocks_b",
        "cancel_unblocks_a",
    )
    .await?;

    // Cancellation activates B, but its ignoring method still waits for the promise.
    let b_status = executor
        .get_worker_metadata(&cancelled.b_worker_id)
        .await?
        .status;
    assert_eq!(b_status, AgentStatus::Running);

    cancelled.unblock_callee(&executor, &component).await
}

#[test]
#[tracing::instrument]
async fn ts_cancel_survives_executor_restart(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_rpc")] agent_rpc: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let ExecutorTest {
        executor,
        component,
        ..
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc).await?;
    let cancelled = TsCancelledCall::abort(
        &executor,
        &component,
        "cancel_restart_b",
        "cancel_restart_a",
    )
    .await?;

    // After a restart, cancellation still activates B; its method continues to ignore it.
    let executor = executor.restart(Teardown::Drop).await?;
    executor
        .wait_for_status(&cancelled.b_worker_id, AgentStatus::Running, SETTLE_TIMEOUT)
        .await?;
    let outcome_value = executor
        .invoke_and_await_agent(
            &component,
            &cancelled.a_agent_id,
            "getLastOutcome",
            data_value!(),
        )
        .await?
        .into_typed::<String>()?;
    assert_eq!(outcome_value, "aborted".to_string());

    cancelled.unblock_callee(&executor, &component).await
}

/// A `TsCancelCallerAgent` call to a `TsBlockingAgent` that blocks on a promise, which the
/// caller aborted after the callee started its method.
struct TsCancelledCall {
    b_agent_id: ParsedAgentKey,
    b_worker_id: OwnedAgentId,
    a_agent_id: ParsedAgentKey,
    promise_id: PromiseId,
}

impl TsCancelledCall {
    /// Blocks agent B on a promise, makes agent A call it and abort the call once B blocks,
    /// and checks that A reports the abort.
    async fn abort(
        executor: &TestWorkerExecutor,
        component: &ComponentDto,
        b_name: &str,
        a_name: &str,
    ) -> anyhow::Result<Self> {
        let b_agent_id = agent_key!("TsBlockingAgent", b_name);
        let b_worker_id = executor
            .start_agent(&component.id, b_agent_id.clone())
            .await?;
        let promise_id = executor
            .invoke_and_await_typed::<TsPromiseId>(
                component,
                &b_agent_id,
                "prepareBlock",
                data_value!(),
            )
            .await?
            .promise_id(b_worker_id.agent_id);

        let a_agent_id = agent_key!("TsCancelCallerAgent", a_name);
        let a_worker_id = executor
            .start_agent(&component.id, a_agent_id.clone())
            .await?;
        let abort_promise = executor
            .invoke_and_await_typed::<TsPromiseId>(
                component,
                &a_agent_id,
                "prepareAbort",
                data_value!(),
            )
            .await?
            .promise_id(a_worker_id.agent_id);
        let fiber = executor.spawn_invoke_and_await(
            component,
            &a_agent_id,
            "callAndAbort",
            data_value!(b_name),
        );
        // Release the abort only after the target has started its method.
        wait_for_ts_block(executor, &b_worker_id).await?;
        executor
            .complete_promise(
                &executor.context.default_environment_id,
                &abort_promise,
                vec![],
            )
            .await?;
        // The await rejects before the ignoring callee's promise is released.
        let a_value = tokio::time::timeout(SETTLE_TIMEOUT, fiber)
            .await???
            .into_typed::<String>()?;
        assert_eq!(a_value, "aborted".to_string());
        Ok(Self {
            b_agent_id,
            b_worker_id,
            a_agent_id,
            promise_id,
        })
    }

    /// Completes B's promise and checks that B processed the aborted call once.
    async fn unblock_callee(
        &self,
        executor: &TestWorkerExecutor,
        component: &ComponentDto,
    ) -> anyhow::Result<()> {
        executor
            .complete_promise(
                &executor.context.default_environment_id,
                &self.promise_id,
                vec![],
            )
            .await?;
        executor
            .wait_for_status(&self.b_worker_id, AgentStatus::Idle, GATE_TIMEOUT)
            .await?;
        let count_value = executor
            .invoke_and_await_agent(
                component,
                &self.b_agent_id,
                "getCompletedCount",
                data_value!(),
            )
            .await?
            .into_typed::<f64>()?;
        assert_eq!(count_value, 1.0);
        Ok(())
    }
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
    let ExecutorTest {
        context,
        executor,
        component,
    } = ExecutorTest::start(deps, last_unique_id, agent_rpc_rust).await?;
    let other_environment_id = EnvironmentId::new();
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

    // The next invocation after a restart replays both recorded not-found lookups first.
    let executor = executor.restart(Teardown::Drop).await?;
    let result = executor
        .invoke_and_await_agent(
            &component,
            &parent,
            "get_child_by_id",
            data_value!(live.agent_id.as_uuid()),
        )
        .await?
        .into_typed::<String>()?;
    assert_eq!(result, "found", "the parent replays its not-found lookups");
    assert!(executor.get_worker_metadata_opt(&deleted).await?.is_none());
    Ok(())
}

async fn await_session_readiness(
    responses: &mut tonic::Streaming<InvocationResponse>,
    mut state: Option<&mut golem_api_grpc::invocation_session_protocol::InvocationSessionState>,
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
