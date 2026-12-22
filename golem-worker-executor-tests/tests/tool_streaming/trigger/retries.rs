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

use super::super::support::NativeOrderHttpServer;
use super::*;
use golem_common::model::{NamedRetryPolicy, Predicate, PredicateValue, RetryPolicy};
use golem_worker_executor_test_utils::assert_worker_error;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use test_r::test;
use tokio::time::Instant;

const RETRY_AFTER: Duration = Duration::from_secs(3);

#[derive(Default)]
struct PendingBoundGate {
    requests: Mutex<Vec<(InvocationStart, Instant)>>,
    exhaust: bool,
    hold_acceptance: AtomicBool,
    accepted: Mutex<Vec<InvocationAccepted>>,
    arrived: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl RpcDecorator for PendingBoundGate {
    async fn admit_external_tool(
        &self,
        inner: &dyn Rpc,
        request: InvocationStart,
    ) -> Result<InvocationAccepted, RpcError> {
        let attempt = {
            let mut requests = self.requests.lock().unwrap();
            requests.push((request.clone(), Instant::now()));
            requests.len()
        };
        if self.exhaust || attempt == 1 {
            return Err(RpcError::PendingBoundFull {
                details: "target pending bound is full".into(),
                retry_after: RETRY_AFTER,
            });
        }
        let accepted = inner.admit_external_tool(request).await?;
        self.accepted.lock().unwrap().push(accepted.clone());
        if self.hold_acceptance.swap(false, Ordering::SeqCst) {
            self.arrived.notify_one();
            std::future::pending::<()>().await;
        }
        Ok(accepted)
    }
}

struct RetryFixture {
    fixture: RustProviderFixture,
    http: NativeOrderHttpServer,
    gate: Arc<PendingBoundGate>,
}

async fn retry_fixture(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    provider: &PrecompiledComponent,
    caller: &PrecompiledComponent,
    exhaust: bool,
) -> anyhow::Result<RetryFixture> {
    let gate = Arc::new(PendingBoundGate {
        exhaust,
        hold_acceptance: AtomicBool::new(!exhaust),
        ..Default::default()
    });
    let http = start_native_order_http_server(None).await;
    let fixture = RustProviderFixture::start(
        deps,
        last_unique_id,
        provider,
        caller,
        TestExecutorOverrides {
            wrap_rpc: Some(gate.clone().wrap_rpc()),
            configure: Some(Arc::new(|config| {
                config.max_in_function_retry_delay = Duration::from_secs(1);
            })),
            ..Default::default()
        },
    )
    .await?;
    fixture.environment_state.set_retry_policies(vec![
        NamedRetryPolicy {
            name: "pending-tool-trigger".into(),
            priority: 100,
            predicate: Predicate::And(
                Box::new(Predicate::PropEq {
                    property: "error-kind".into(),
                    value: PredicateValue::Text("pending-bound-full".into()),
                }),
                Box::new(Predicate::PropEq {
                    property: "status-code".into(),
                    value: PredicateValue::Integer(429),
                }),
            ),
            policy: RetryPolicy::CountBox {
                max_retries: 1,
                inner: Box::new(RetryPolicy::Immediate),
            },
        },
        NamedRetryPolicy {
            name: "no-other-retries".into(),
            priority: 10,
            predicate: Predicate::True,
            policy: RetryPolicy::Never,
        },
    ]);
    let mut deployment = fixture.provider_deployment();
    set_tool_filesystem_access(&mut deployment, "streaming", ToolFilesystemAccess::Allowed);
    let tool = ToolName::try_from("streaming").unwrap();
    fixture.environment_state.set_tool_type_id(
        fixture.context.default_environment_id,
        tool.clone(),
        deployment.registered_tools[&tool].type_id,
    );
    fixture.deploy(deployment);
    Ok(RetryFixture {
        fixture,
        http,
        gate,
    })
}

fn assert_pending_bound_retry(
    history: &[PublicOplogEntryWithIndex],
    gate: &PendingBoundGate,
) -> OplogIndex {
    let starts = history.starts_of(TRIGGER_FN);
    assert_eq!(starts.len(), 1, "retries retain the trigger Start");
    let start = starts[0].oplog_index;
    let retries: Vec<_> = history
        .iter()
        .filter_map(|entry| match &entry.entry {
            PublicOplogEntry::Error(error) if error.retrying_start_index == Some(start) => {
                error.retry_at.map(|at| (error.timestamp, at))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        retries.len(),
        1,
        "the property-selected policy retries once"
    );
    let (failed_at, retry_at) = retries[0];
    // The error entry can be stamped after the retry decision under executor load.
    const STAMP_SLACK: Duration = Duration::from_millis(500);
    assert!(
        retry_at.to_millis() + STAMP_SLACK.as_millis() as u64
            >= failed_at.to_millis() + RETRY_AFTER.as_millis() as u64,
        "the durable retry time must respect Retry-After, not Immediate"
    );
    let requests = gate.requests.lock().unwrap();
    assert!(requests.len() >= 2);
    assert!(
        requests[1].1.duration_since(requests[0].1) >= RETRY_AFTER,
        "actual admission attempts must respect Retry-After"
    );
    let first = &requests[0].0;
    assert!(first.request_key.is_some());
    let ancestors = first.ancestors.as_ref().expect("outgoing ancestry");
    assert!(!ancestors.agents.is_empty(), "the caller is an ancestor");
    for (request, _) in requests.iter().skip(1) {
        assert_eq!(request.request_key, first.request_key);
        assert_eq!(request.idempotency_key, first.idempotency_key);
        assert_eq!(request.external_tool, first.external_tool);
        assert_eq!(request.ancestors, first.ancestors);
    }
    start
}

#[test]
#[timeout("3m")]
async fn pending_bound_tool_trigger_retries_and_repairs_with_the_same_identity(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let RetryFixture {
        mut fixture,
        http,
        gate,
    } = retry_fixture(last_unique_id, deps, provider, caller, false).await?;
    let key = agent_key!("ToolStreamingCaller", "retry-pending-trigger");
    let owner = fixture
        .executor
        .start_agent_with(
            &fixture.caller.id,
            key.clone(),
            HashMap::from([("NATIVE_ORDER_HTTP_PORT".into(), http.port.to_string())]),
            Vec::new(),
        )
        .await?;
    let invocation_key = IdempotencyKey::fresh();
    let calling = tokio::spawn({
        let executor = fixture.executor.clone();
        let component = fixture.caller.clone();
        let key = key.clone();
        let invocation_key = invocation_key.clone();
        async move {
            executor
                .invoke_and_await_agent_with_key(
                    &component,
                    &key,
                    &invocation_key,
                    "trigger_scalar",
                    data_value!("native-order"),
                )
                .await
        }
    });
    within(
        SETTLE_TIMEOUT,
        "real target acceptance after the pending-bound retry",
        gate.arrived.notified(),
    )
    .await?;
    let before = fixture
        .executor
        .get_oplog(&owner, OplogIndex::INITIAL)
        .await?;
    let start = assert_pending_bound_retry(&before, &gate);
    assert_eq!(before.call(start).terminal_count(), 0);
    assert_eq!(gate.requests.lock().unwrap().len(), 2);
    assert_eq!(http.effects.load(Ordering::SeqCst), 0);
    let child: InvocationId = gate.accepted.lock().unwrap()[0]
        .idempotency_key
        .unwrap()
        .into();
    assert!(before.invocation(&child).started.is_empty());

    fixture.executor = fixture
        .executor
        .abort_and_restart(calling, Teardown::Drop)
        .await?;
    let id = within(
        CALL_TIMEOUT,
        "repair of the retried trigger's incomplete acceptance",
        fixture.executor.invoke_and_await_agent_with_key(
            &fixture.caller,
            &key,
            &invocation_key,
            "trigger_scalar",
            data_value!("native-order"),
        ),
    )
    .await??
    .into_typed::<String>()?;
    assert_eq!(
        id,
        OwnedInvocationId::new(InvocationOwner::Agent(owner.agent_id), child).to_string()
    );
    let value = fixture
        .executor
        .invoke_and_await_agent(&fixture.caller, &key, "await_trigger", data_value!(id))
        .await?
        .into_typed::<String>()?;
    assert_eq!(value, "no-stream:native-order");
    let after = settled_trigger_history(&fixture.executor, &owner).await?;
    assert_eq!(assert_pending_bound_retry(&after, &gate), start);
    assert_eq!(after.call(start).terminal_count(), 1);
    assert_eq!(
        gate.requests.lock().unwrap().len(),
        3,
        "one refused attempt, one acceptance, one repair"
    );
    assert_eq!(after.invocation(&child).started.len(), 1);
    assert_eq!(after.invocation(&child).terminals.len(), 1);
    assert_eq!(http.effects.load(Ordering::SeqCst), 1);

    fixture.executor = fixture.executor.restart(Teardown::Drop).await?;
    fixture
        .executor
        .invoke_and_await_agent(&fixture.caller, &key, "replay_probe", data_value!())
        .await?;
    settled_trigger_history(&fixture.executor, &owner).await?;
    assert_eq!(
        gate.requests.lock().unwrap().len(),
        3,
        "completed replay does not admit again"
    );
    assert_eq!(
        http.effects.load(Ordering::SeqCst),
        1,
        "completed replay does not repeat the effect"
    );
    fixture
        .executor
        .shutdown_and_wait_for_invocation_loops()
        .await?;
    Ok(())
}

#[test]
#[timeout("3m")]
async fn pending_bound_tool_trigger_exhaustion_leaves_start_incomplete(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("tool_streaming_rust_provider")] provider: &PrecompiledComponent,
    #[tagged_as("tool_streaming_rust_caller")] caller: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let RetryFixture {
        fixture,
        http,
        gate,
    } = retry_fixture(last_unique_id, deps, provider, caller, true).await?;
    let key = agent_key!("ToolStreamingCaller", "exhaust-pending-trigger");
    let owner = fixture
        .executor
        .start_agent(&fixture.caller.id, key.clone())
        .await?;
    let result = within(
        CALL_TIMEOUT,
        "pending-bound retry exhaustion",
        fixture.executor.invoke_and_await_agent(
            &fixture.caller,
            &key,
            "trigger_scalar",
            data_value!("native-order"),
        ),
    )
    .await?;
    let error = result.expect_err("transient exhaustion traps instead of delivering a guest error");
    assert_worker_error!(error, WorkerExecutorError::InvocationFailed { .. });
    fixture
        .executor
        .shutdown_and_wait_for_invocation_loops()
        .await?;
    let history = fixture
        .executor
        .get_oplog(&owner, OplogIndex::INITIAL)
        .await?;
    let start = assert_pending_bound_retry(&history, &gate);
    let call = history.call(start);
    assert_eq!(
        call.terminal_count(),
        0,
        "a transient refusal must not become a recorded End"
    );
    assert!(call.deliveries.is_empty());
    assert!(call.discards.is_empty());
    assert_eq!(
        gate.requests.lock().unwrap().len(),
        2,
        "the selected policy exhausts after one retry"
    );
    assert!(gate.accepted.lock().unwrap().is_empty());
    assert_eq!(http.effects.load(Ordering::SeqCst), 0);
    let method_starts = history.method_starts("trigger_scalar");
    assert_eq!(method_starts.len(), 1);
    let PublicOplogEntry::AgentInvocationStarted(started) = &method_starts[0].entry else {
        unreachable!()
    };
    let invocation = history.invocation(&started.invocation_id);
    assert!(
        invocation.terminals.is_empty(),
        "a host-call trap does not record a method terminal"
    );
    assert!(
        invocation.settled.is_empty(),
        "the trapped invocation remains unfinished for reconstruction"
    );
    OplogShape::of(&history)
        .crashed_during(start)
        .in_flight(&started.invocation_id)
        .ensure_settled()?;
    Ok(())
}
